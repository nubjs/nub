//! `aube audit` — check installed packages against the registry advisory DB.
//!
//! Walks the lockfile's resolved package set (filtered by `--prod`/`--dev`),
//! posts `{name: [versions]}` to the registry's
//! `/-/npm/v1/security/advisories/bulk` endpoint, and prints the matching
//! advisories. Mirrors `pnpm audit`'s default table layout, and its
//! `--json` shape: `{ "advisories": { "<id>": {advisory…}, … },
//! "metadata": { "vulnerabilities": {info,low,moderate,high,critical},
//! dependencies, devDependencies, optionalDependencies, totalDependencies
//! } }`. The `advisories` map is keyed by the numeric npm advisory `id`
//! (as a string), so a single advisory affecting several packages
//! collapses to one entry; `metadata.vulnerabilities` counts one per
//! unique advisory.
//!
//! Read-only unless `--fix` is passed.

use super::DepFilter;
use super::specifier;
use crate::diagnostic::IntoDiagnostic;
use aube_registry::client::RegistryClient;
use aube_registry::config::normalize_registry_url_pub;
use aube_registry::{Packument, RegistryPackage};
use aube_util::overrides::{self, Above, Blocks, Declared, OverrideMap, OverrideSelection};
use miette::{Context, miette};
use node_semver::Version;
use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::Path;

pub const AFTER_LONG_HELP: &str = "\
Examples:

  $ aube audit
  Severity  Package    Vulnerable  Title
  moderate  minimatch  <3.0.5      Regular Expression Denial of Service
                                   https://github.com/advisories/GHSA-f8q6-p94x

  1 vulnerability found

  # Only fail on high and above
  $ aube audit --audit-level high

  # Skip optional deps and dev deps
  $ aube audit --prod --no-optional

  # Pipe into jq
  $ aube audit --json | jq '.advisories | length'

  # Clean
  $ aube audit
  No known vulnerabilities found
";

#[derive(Debug, usage_rs::Args)]
pub struct AuditArgs {
    /// Lowest severity to report.
    ///
    /// One of: `info`, `low`, `moderate`, `high`, `critical`.
    /// Defaults to `audit.level` (or legacy `auditLevel`), then `low`.
    #[usage(long, value_name = "LEVEL", value_enum)]
    pub audit_level: Option<Severity>,

    /// Check only `devDependencies`.
    #[usage(short = 'D', long, conflicts = "--prod")]
    pub dev: bool,

    /// Fix vulnerable packages, with overrides or a lockfile update.
    ///
    /// Bare `--fix` writes overrides where the project's package manager reads
    /// them; `--fix=update` refreshes the lockfile without writing overrides.
    #[usage(long, value_name = "HOW", value_enum, default_missing = "override")]
    pub fix: Option<FixMode>,

    /// Leave out this advisory, by npm or GitHub ID.
    ///
    /// Takes npm's number or a `GHSA-…` ID, and a `CVE-…` ID where the
    /// registry sends one. Repeat it or separate IDs with commas to leave out
    /// more.
    #[usage(long, value_name = "ID", delimiter = ',')]
    pub ignore: Vec<String>,

    /// Succeed when the registry returns an error.
    ///
    /// Useful when audit checks run in CI and the registry has a hiccup.
    #[usage(long)]
    pub ignore_registry_errors: bool,

    /// Leave out advisories that have no fixed version.
    ///
    /// Filters out advisories for which no non-vulnerable version is
    /// available in the package's packument. Same "best non-vulnerable"
    /// logic as `--fix`: an advisory is kept only when an upgrade path
    /// exists.
    #[usage(long)]
    pub ignore_unfixable: bool,

    /// Choose which advisories to fix from a list.
    #[usage(short = 'i', long)]
    pub interactive: bool,

    /// Print JSON.
    #[usage(long)]
    pub json: bool,

    /// Skip `optionalDependencies`.
    #[usage(long)]
    pub no_optional: bool,

    /// Skip `devDependencies`.
    #[usage(short = 'P', long, long = "production", conflicts = "--dev")]
    pub prod: bool,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    usage_rs::ValueEnum,
    strum::Display,
    strum::EnumString,
)]
#[usage(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum Severity {
    // Declaration order IS severity order (`Ord` is derived): `Info` is
    // the lowest, matching pnpm's `AUDIT_LEVEL_NUMBER` (`info: 0`). npm's
    // bulk advisory endpoint can return `severity: "info"` advisories, so
    // the variant must exist for them to count in `metadata` AND appear
    // in the `advisories` map under `--audit-level info`.
    Info,
    Low,
    Moderate,
    High,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum, strum::EnumString)]
#[strum(serialize_all = "lowercase")]
pub enum FixMode {
    /// Refresh the lockfile to patched versions allowed by existing ranges.
    Update,
    /// Write overrides that force patched versions.
    Override,
}

pub async fn run(args: AuditArgs) -> miette::Result<Option<i32>> {
    args.network.install_overrides();
    // The whole lockfile is audited, whichever of its projects this runs in.
    let cwd = super::lockfile_project_dir(&crate::dirs::project_or_workspace_root()?);
    let audit_level = resolve_audit_level(&cwd, args.audit_level)?;

    let manifest = super::load_manifest_or_default(&cwd)?;

    let graph = super::load_graph(
        &cwd,
        &manifest,
        &format!(
            "no lockfile found — run `{}` before `{}`",
            aube_util::cmd("install"),
            aube_util::cmd("audit")
        ),
    )?;

    let filter = DepFilter::from_flags(args.prod, args.dev);
    let closure = audited_closure(&graph, filter, args.no_optional);

    // Build the bulk request body: { name: [version, ...] } with versions
    // deduped so the registry doesn't do extra work on a diamond dep.
    // Key the query on `registry_name()`, not `pkg.name`: an `npm:` alias
    // carries the alias as `name`, which the advisory endpoint has never
    // heard of, so the package came back clean no matter how many
    // advisories it had — and `resolved_versions_by_name` below already
    // reads the response back by `registry_name()`, so the alias spelling
    // could never have matched anyway.
    let mut pkg_versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pkg in closure.values() {
        let entry = pkg_versions
            .entry(pkg.registry_name().to_string())
            .or_default();
        if !entry.contains(&pkg.version) {
            entry.push(pkg.version.clone());
        }
    }

    if pkg_versions.is_empty() {
        if args.json {
            // Same well-formed shape consumers get on a non-empty run,
            // so `.advisories` / `.metadata` are always present.
            let report = build_audit_report(
                &serde_json::json!({}),
                audit_level,
                count_dependencies(&graph, filter, &closure),
            );
            let out = serde_json::to_string_pretty(&report).into_diagnostic()?;
            println!("{out}");
        } else {
            println!("No dependencies to audit.");
        }
        return Ok(None);
    }

    let client = build_client(&cwd, args.network.registry.as_deref());
    let raw = match client.fetch_advisories_bulk(&pkg_versions).await {
        Ok(v) => v,
        Err(e) => {
            if args.ignore_registry_errors {
                // Success, as in pnpm, but never as a clean audit: the output
                // says that the advisories are unknown.
                eprintln!("warn: advisory fetch failed: {e}");
                if args.json {
                    // Build the JSON via serde_json so the error
                    // message gets properly escaped. Hand-rolled
                    // string interpolation broke on errors that
                    // contained `"` (connection refused sometimes
                    // surfaces quoted URL text), producing
                    // malformed JSON that downstream consumers
                    // could not parse.
                    let reason = format!("advisory fetch failed: {e}");
                    let body = serde_json::json!({
                        "status": "degraded",
                        "reason": reason,
                    });
                    println!("{body}");
                } else {
                    eprintln!(
                        "audit degraded: advisory fetch failed, vulnerability status unknown"
                    );
                }
                return Ok(None);
            }
            return Err(miette!("advisory fetch failed: {e}"));
        }
    };

    let ignored_ids = configured_audit_ignores(&cwd, &manifest, &args.ignore);

    // `--ignore` / auditConfig ignores are cheap JSON filters. Run
    // them first so we don't bother fetching packuments for advisories
    // the user already said to drop.
    let raw = if ignored_ids.is_empty() {
        raw
    } else {
        filter_ignored_ids(&raw, &ignored_ids)
    };

    // `--ignore-unfixable` is expensive (one packument fetch per
    // vulnerable package), so table output scopes those fetches to the
    // displayed threshold. JSON metadata counts advisories before the
    // level filter, so JSON filtering must consider every known severity.
    let raw = if args.ignore_unfixable {
        filter_unfixable(
            &raw,
            &client,
            unfixable_filter_threshold(args.json, audit_level),
        )
        .await?
    } else {
        raw
    };

    let rows = flatten_advisories(&raw, audit_level);

    if args.interactive && args.json {
        return Err(miette!("--interactive cannot be used with --json"));
    }

    let fix_mode = args.fix.or(args.interactive.then_some(FixMode::Override));
    if let Some(mode) = fix_mode
        && !rows.is_empty()
    {
        let selected = if args.interactive {
            match select_fix_rows(&rows)? {
                Some(sel) => sel,
                // Picker cancelled (Ctrl-C / Esc): exit 130 via the return path.
                None => return Ok(Some(130)),
            }
        } else {
            rows.clone()
        };
        match mode {
            FixMode::Update => {
                let remaining = write_fix_lockfile_update(
                    &cwd,
                    &manifest,
                    &graph,
                    filter,
                    args.no_optional,
                    &selected,
                    true,
                )
                .await?;
                if remaining.is_empty() {
                    return Ok(None);
                }
                render_fix_remaining(&selected, &remaining);
                // Some advisories remain unfixed: exit 1. Return the code for
                // the binary's single `std::process::exit` rather than
                // terminating here, keeping the command embed-safe.
                return Ok(Some(1));
            }
            FixMode::Override => {
                let remaining = write_fix_overrides(
                    &cwd,
                    &manifest,
                    &graph,
                    filter,
                    args.no_optional,
                    &selected,
                    &client,
                )
                .await?;
                if remaining.is_empty() {
                    return Ok(None);
                }
                render_fix_remaining(&selected, &remaining);
                return Ok(Some(1));
            }
        }
    }

    if args.json {
        // pnpm audit --json shape: `{ advisories: { "<id>": {…} },
        // metadata: { vulnerabilities, dependencies, … } }`. Built from
        // the post-ignore `raw`; `metadata.vulnerabilities` counts every
        // (post-ignore) advisory, while the `advisories` map is
        // additionally level-filtered.
        let report = build_audit_report(
            &raw,
            audit_level,
            count_dependencies(&graph, filter, &closure),
        );
        let out = serde_json::to_string_pretty(&report).into_diagnostic()?;
        println!("{out}");
    } else {
        render_table(&rows);
    }

    if rows.is_empty() {
        Ok(None)
    } else {
        // pnpm-compat: exit 1 when any advisory matches the threshold. Return
        // the code for the binary's single `std::process::exit` rather than
        // terminating here, keeping the command embed-safe.
        Ok(Some(1))
    }
}

/// Interactively pick which advisories to fix. `Ok(Some(rows))` is the
/// selection (all rows when not a TTY); `Ok(None)` means the user cancelled
/// the picker (Ctrl-C / Esc), which the caller maps to exit code 130 —
/// returned up to the binary's single `std::process::exit` rather than
/// terminating here, keeping the command embed-safe.
fn select_fix_rows(rows: &[Row]) -> miette::Result<Option<Vec<Row>>> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(Some(rows.to_vec()));
    }

    let picked = match advisory_picker(rows).run() {
        Ok(picked) => picked,
        // Cancelled: signal to the caller, which returns exit code 130.
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
        Err(e) => {
            return Err(e)
                .into_diagnostic()
                .wrap_err("failed to read audit selection");
        }
    };
    Ok(Some(
        picked.into_iter().map(|idx| rows[idx].clone()).collect(),
    ))
}

fn advisory_picker(rows: &[Row]) -> demand::MultiSelect<'_, usize> {
    let mut picker = demand::MultiSelect::new("Choose which vulnerabilities to fix")
        .description("Space to toggle, Enter to confirm")
        .filterable(true)
        .min(1);
    for (idx, row) in rows.iter().enumerate() {
        let label = format!(
            "{} {} {} {}",
            row.severity, row.name, row.vulnerable_versions, row.title
        );
        let mut option = demand::DemandOption::new(idx).label(&label).selected(true);
        if !row.url.is_empty() {
            option = option.description(&row.url);
        }
        picker = picker.option(option);
    }
    picker
}

fn render_fix_remaining(selected: &[Row], remaining: &[Row]) {
    let fixed = selected.len().saturating_sub(remaining.len());
    eprintln!(
        "{} fixed, {} remain.",
        pluralizer::pluralize("vulnerability", fixed as isize, true),
        remaining.len()
    );
    if !remaining.is_empty() {
        eprintln!();
        eprintln!("Remaining vulnerabilities:");
        for row in remaining {
            eprintln!("- ({}) \"{}\" {}", row.severity, row.title, row.name);
        }
    }
}

/// Construct the registry client, optionally pointing the default
/// registry (used for the bulk advisory POST and non-scoped packument
/// fetches) at `registry_override`. Scoped registries from `.npmrc`
/// / `aube-workspace.yaml` still win for their own packument lookups
/// — they exist precisely because advisory tooling can't know which
/// mirror a scope is pinned to.
fn build_client(cwd: &std::path::Path, registry_override: Option<&str>) -> RegistryClient {
    let mut config = super::load_npm_config(cwd);
    if let Some(url) = registry_override {
        config.registry = normalize_registry_url_pub(url);
    }
    tracing::debug!("registry: {}", config.registry);
    for (scope, url) in &config.scoped_registries {
        tracing::debug!("scoped registry: {scope} -> {url}");
    }
    let policy = super::resolve_fetch_policy(cwd);
    RegistryClient::from_config_with_policy(config, policy)
}

/// Drop advisories whose ID matches any `ignore` value. Matches
/// against the npm numeric `id`, the `github_advisory_id`, and each
/// entry in `cves[]`. IDs are compared case-insensitively as strings
/// so users can pass either `GHSA-abcd-...` or the same in uppercase
/// / lowercase, or the CVE form. Packages whose advisories all get
/// filtered out drop from the response entirely.
fn configured_audit_ignores(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    cli: &[String],
) -> Vec<String> {
    let mut out = cli.to_vec();
    let canonical = super::with_settings_ctx(cwd, aube_settings::resolved::audit_ignore);
    if let Some(canonical) = canonical {
        out.extend(canonical);
    } else {
        // Manifest-ROOT `auditConfig` is read only by a NAMESPACED embedder.
        // An un-namespaced top-level `auditConfig` is a name no package manager
        // reads — npm has no audit-ignore mechanism at all, bun's is the CLI
        // flag `bun audit --ignore <CVE>`, and pnpm's is a settings key whose
        // workspace-yaml home is read below. So for a manifest-root embedder
        // this block would honour a key only that embedder had ever written, at
        // a `package.json` name the ecosystem is still free to claim.
        // `--ignore` is the surface that stays.
        if !aube_util::embedder().manifest_namespace.is_empty()
            && let Some(config) = manifest
                .extra
                .get("auditConfig")
                .and_then(|v| v.as_object())
        {
            for key in ["ignoreGhsas", "ignoreCves"] {
                if let Some(values) = config.get(key).and_then(|v| v.as_array()) {
                    out.extend(values.iter().filter_map(|v| v.as_str().map(str::to_string)));
                }
            }
        }
        super::with_settings_ctx(cwd, |ctx| {
            out.extend(aube_settings::resolved::audit_config_ignore_ghsas(ctx).unwrap_or_default());
            out.extend(aube_settings::resolved::audit_config_ignore_cves(ctx).unwrap_or_default());
        });
    }
    out
}

fn resolve_audit_level(cwd: &std::path::Path, cli: Option<Severity>) -> miette::Result<Severity> {
    if let Some(level) = cli {
        return Ok(level);
    }
    let configured = super::with_settings_ctx(cwd, aube_settings::resolved::audit_level)
        .map(|value| ("audit.level", value))
        .or_else(|| {
            let raw = super::workspace_yaml_settings(cwd);
            aube_settings::workspace_yaml_value(&raw, "auditLevel")
                .and_then(yaml_serde::Value::as_str)
                .map(|value| ("auditLevel", value.to_string()))
        });
    configured.map_or(Ok(Severity::Low), |(key, raw)| {
        raw.parse::<Severity>().map_err(|_| {
            miette!("invalid {key} {raw:?}; expected one of: info, low, moderate, high, critical")
        })
    })
}

fn filter_ignored_ids(v: &serde_json::Value, ignore: &[String]) -> serde_json::Value {
    use serde_json::{Map, Value};
    let Some(obj) = v.as_object() else {
        return v.clone();
    };
    let needles: BTreeSet<String> = ignore.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut out: Map<String, Value> = Map::new();
    for (name, advisories) in obj {
        let Some(arr) = advisories.as_array() else {
            continue;
        };
        let kept: Vec<Value> = arr
            .iter()
            .filter(|adv| !advisory_matches_ignore(adv, &needles))
            .cloned()
            .collect();
        if !kept.is_empty() {
            out.insert(name.clone(), Value::Array(kept));
        }
    }
    Value::Object(out)
}

/// An advisory's `GHSA-…` ID. npm's registry gives it in the advisory's link
/// and in no field of its own.
fn github_advisory_id(adv: &serde_json::Value) -> Option<&str> {
    let field = |name| adv.get(name).and_then(|v| v.as_str());
    field("github_advisory_id").or_else(|| {
        let (_, id) = field("url")?.rsplit_once('/')?;
        id.get(..5)?.eq_ignore_ascii_case("GHSA-").then_some(id)
    })
}

fn advisory_matches_ignore(adv: &serde_json::Value, needles: &BTreeSet<String>) -> bool {
    if let Some(id) = adv.get("id") {
        let id_str = match id {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if !id_str.is_empty() && needles.contains(&id_str.to_ascii_lowercase()) {
            return true;
        }
    }
    if let Some(ghsa) = github_advisory_id(adv)
        && needles.contains(&ghsa.to_ascii_lowercase())
    {
        return true;
    }
    if let Some(cves) = adv.get("cves").and_then(|v| v.as_array()) {
        for cve in cves {
            if let Some(s) = cve.as_str()
                && needles.contains(&s.to_ascii_lowercase())
            {
                return true;
            }
        }
    }
    false
}

fn unfixable_filter_threshold(json: bool, audit_level: Severity) -> Severity {
    if json { Severity::Info } else { audit_level }
}

/// Drop advisories whose `vulnerable_versions` range cannot be
/// escaped: we ask `best_non_vulnerable` whether the packument has a
/// clean version outside the range, and when the answer is "no" the
/// advisory is considered unfixable and filtered out. Any packument
/// fetch error leaves the advisories untouched — being wrong about
/// "unfixable" is worse than a harmless overreport, matching the
/// spirit of `--ignore-registry-errors`.
async fn filter_unfixable(
    v: &serde_json::Value,
    client: &RegistryClient,
    threshold: Severity,
) -> miette::Result<serde_json::Value> {
    use serde_json::{Map, Value};
    let Some(obj) = v.as_object() else {
        return Ok(v.clone());
    };
    let cache_dir = super::packument_cache_dir();
    let mut out: Map<String, Value> = Map::new();
    for (name, advisories) in obj {
        let Some(arr) = advisories.as_array() else {
            continue;
        };
        // Skip the packument fetch if every advisory on this package
        // is below the user's severity threshold — they'd all be
        // dropped by the level filter in `flatten_advisories` /
        // `build_audit_report` anyway.
        let has_in_threshold = arr.iter().any(|adv| {
            adv.get("severity")
                .and_then(|s| s.as_str())
                .and_then(|s| s.parse::<Severity>().ok())
                .is_some_and(|s| s >= threshold)
        });
        if !has_in_threshold {
            out.insert(name.clone(), Value::Array(arr.clone()));
            continue;
        }
        let packument = match client
            .fetch_packument_cached(&RegistryPackage::configured(name), &cache_dir)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_AUDIT_FETCH_FAILED,
                    "audit --ignore-unfixable: keeping advisories for {name}: packument fetch failed: {e}"
                );
                out.insert(name.clone(), Value::Array(arr.clone()));
                continue;
            }
        };
        let kept: Vec<Value> = arr
            .iter()
            .filter(|adv| {
                let Some(range) = adv.get("vulnerable_versions").and_then(|s| s.as_str()) else {
                    return true;
                };
                best_non_vulnerable(&packument, &[range.to_string()]).is_some()
            })
            .cloned()
            .collect();
        if !kept.is_empty() {
            out.insert(name.clone(), Value::Array(kept));
        }
    }
    Ok(Value::Object(out))
}

/// The packages `filter` reaches, without the folders on this disk.
fn audited_closure(
    graph: &aube_lockfile::LockfileGraph,
    filter: DepFilter,
    no_optional: bool,
) -> BTreeMap<String, &aube_lockfile::LockedPackage> {
    let mut closure = super::collect_dep_closure(graph, filter, no_optional);
    closure.retain(|_, pkg| !is_local_folder(pkg));
    closure
}

/// Whether `pkg` is a folder on this disk. As in npm and pnpm the registry isn't
/// asked about one: it can't know it, and its name may be private.
fn is_local_folder(pkg: &aube_lockfile::LockedPackage) -> bool {
    use aube_lockfile::LocalSource::{Directory, Exec, Link, Portal};
    matches!(
        pkg.local_source,
        Some(Directory(_) | Exec(_) | Link(_) | Portal(_))
    )
}

/// Write overrides that force a patched version, and return the advisories left
/// where one that would do it can't be used: npm refuses it, or it would lower
/// another copy. As in pnpm a package without a patched version is no failure of
/// its own.
async fn write_fix_overrides(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &aube_lockfile::LockfileGraph,
    filter: DepFilter,
    no_optional: bool,
    rows: &[Row],
    client: &RegistryClient,
) -> miette::Result<Vec<Row>> {
    let cache_dir = super::packument_cache_dir();

    // Bun and Yarn have no selector for one line of versions.
    use aube_lockfile::LockfileKind::{Bun, Npm, NpmShrinkwrap, Yarn, YarnBerry};
    let kind = aube_lockfile::detect_existing_lockfile_kind(cwd);
    let by_line = !matches!(kind, Some(Bun | Yarn | YarnBerry));
    let is_npm = matches!(kind, Some(Npm | NpmShrinkwrap));
    let audited = audited_closure(graph, filter, no_optional);
    let mut fixes = OverrideMap::new();
    let mut patched = 0;
    let mut declared = Vec::new();
    let mut unpatched = Vec::new();
    let mut left = Vec::new();
    for (name, ranges) in vulnerable_ranges_by_name(rows) {
        let packument = client
            .fetch_packument_cached(&RegistryPackage::configured(&name), &cache_dir)
            .await
            .map_err(|e| {
                super::install::fetch_failure(&e, format!("failed to fetch {name}: {e}"))
            })?;
        let installed: Vec<_> = graph
            .packages
            .values()
            .filter(|pkg| pkg.registry_name() == name && pkg.local_source.is_none())
            .filter_map(|pkg| Version::parse(&pkg.version).ok())
            .collect();
        let mut found = fixes_by_selector(&name, &packument, &ranges, &installed, by_line);
        if found.is_empty() {
            eprintln!("warn: no patched version found for {name}");
            unpatched.push(name);
            continue;
        }
        if is_npm && overrides_declared_dependency(manifest, &name, &found) {
            declared.push(name);
            continue;
        }
        let lowers = |fix: &String| {
            Version::parse(fix).is_ok_and(|fix| installed.iter().any(|version| *version > fix))
        };
        if found.values().any(lowers) {
            let requests = requests_for(&name, graph, client, &cache_dir).await;
            let dropped = drop_lowering(&name, &mut found, &requests);
            for (selector, fix, version) in &dropped {
                eprintln!(
                    "warn: {name} is not fixed: `{selector}: {fix}` would also replace {version}"
                );
            }
            let stays = |pkg: &&aube_lockfile::LockedPackage| {
                let Ok(version) = Version::parse(&pkg.version) else {
                    return false;
                };
                let of_line = format!("{name}@{}", line(&version));
                let mut selectors = dropped.iter().map(|(selector, ..)| selector);
                pkg.registry_name() == name
                    && selectors.any(|selector| *selector == name || *selector == of_line)
            };
            let staying: Vec<_> = audited.values().copied().filter(stays).collect();
            left.extend(rows.iter().filter(|row| {
                let range = std::slice::from_ref(&row.vulnerable_versions);
                let mut staying = staying.iter();
                row.name == name && staying.any(|pkg| version_is_vulnerable(&pkg.version, range))
            }));
        }
        patched += usize::from(!found.is_empty());
        fixes.extend(found);
    }

    if !fixes.is_empty() {
        // A project with a lockfile of its own still reads them from its workspace.
        let root = crate::dirs::find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
        let (path, field) = aube_manifest::workspace::add_overrides(&root, &fixes)
            .map_err(miette::Report::new)
            .wrap_err("failed to write the overrides")?;
        eprintln!(
            "Updated {} {field} for {patched} {}.",
            path.file_name().unwrap_or_default().to_string_lossy(),
            if patched == 1 { "package" } else { "packages" },
        );
    } else if declared.is_empty() {
        eprintln!("No audit fixes available.");
    }
    let named = |names: &[String]| -> Vec<Row> {
        let named = rows.iter().filter(|row| names.contains(&row.name));
        named.cloned().collect()
    };
    let mut remaining: Vec<Row> = left.into_iter().cloned().collect();
    if !declared.is_empty() {
        let rows = named(&declared);
        // npm raises what `package.json` pins only with `--force`.
        let pinned =
            write_fix_lockfile_update(cwd, manifest, graph, filter, no_optional, &rows, false)
                .await?;
        let names: BTreeSet<_> = pinned.iter().map(|row| &row.name).collect();
        for name in names {
            eprintln!(
                "warn: {name} is not fixed: npm refuses an override of what package.json depends on, so the range there has to change"
            );
        }
        remaining.extend(pinned);
    }
    if !remaining.is_empty() {
        remaining.extend(named(&unpatched));
    }
    Ok(remaining)
}

/// Whether one of `fixes` changes what npm's root project itself asks of `name`.
/// npm refuses to install with such an override (`EOVERRIDE`).
fn overrides_declared_dependency(
    manifest: &aube_manifest::PackageJson,
    name: &str,
    fixes: &OverrideMap,
) -> bool {
    let rules = overrides::compile(fixes);
    let above = Above {
        parents: &[],
        blocks: &Blocks::default(),
    };
    [
        &manifest.dependencies,
        &manifest.dev_dependencies,
        &manifest.optional_dependencies,
        &manifest.peer_dependencies,
    ]
    .iter()
    .filter_map(|section| section.get(name))
    .any(|spec| {
        OverrideSelection::NPM
            .pick(&rules, Declared::new(name, spec, None), above)
            .is_some_and(|fix| fix != spec)
    })
}

/// The range each project and package of `graph` asks of `name`, and the version
/// it has. A range nothing tells is empty, which any selector claims.
async fn requests_for(
    name: &str,
    graph: &aube_lockfile::LockfileGraph,
    client: &RegistryClient,
    cache_dir: &Path,
) -> Vec<(String, Version)> {
    let version_at = |dep_path: &str| {
        let pkg = graph.get_package(dep_path)?;
        Version::parse(&pkg.version).ok()
    };
    let mut requests = Vec::new();
    for dep in graph.importers.values().flatten() {
        if dep.name == name
            && let Some(version) = version_at(&dep.dep_path)
        {
            requests.push((dep.specifier.clone().unwrap_or_default(), version));
        }
    }
    for pkg in graph.packages.values() {
        // A peer takes the version its surroundings have.
        if !pkg.is_own_dependency(name) {
            continue;
        }
        let edge = pkg.dependencies.get(name);
        let Some(version) = edge
            .and_then(|edge| graph.edge_target(name, edge))
            .and_then(|dep_path| version_at(&dep_path))
        else {
            continue;
        };
        let mut range = pkg.declared_dependencies.get(name).cloned();
        // A pnpm lockfile records no ranges of packages.
        if range.is_none()
            && pkg.local_source.is_none()
            && let Ok(package) = super::locked_package(client, pkg)
        {
            range = client
                .fetch_packument_cached(&package, cache_dir)
                .await
                .ok()
                .and_then(|packument| {
                    let meta = packument.versions.get(&pkg.version)?;
                    let optional = meta.optional_dependencies.get(name);
                    optional.or(meta.dependencies.get(name)).cloned()
                });
        }
        requests.push((range.unwrap_or_default(), version));
    }
    requests
}

/// Take out each fix that would give one of `requests` an older version than it
/// has, and return them with that version. A selector claims every request whose
/// range meets it, not only those that got the vulnerable version.
fn drop_lowering(
    name: &str,
    fixes: &mut OverrideMap,
    requests: &[(String, Version)],
) -> Vec<(String, String, Version)> {
    let selection = aube_util::engine_context().override_selections[0];
    let above = Above {
        parents: &[],
        blocks: &Blocks::default(),
    };
    let mut dropped = Vec::new();
    loop {
        let rules = overrides::compile(fixes);
        let lowered = requests.iter().find_map(|(range, version)| {
            let fix = selection.pick(&rules, Declared::new(name, range, None), above)?;
            (Version::parse(fix).ok()? < *version).then(|| (fix.to_string(), version.clone()))
        });
        let Some((fix, version)) = lowered else {
            return dropped;
        };
        fixes.retain(|selector, value| {
            let keeps = *value != fix;
            if !keeps {
                dropped.push((selector.clone(), fix.clone(), version.clone()));
            }
            keeps
        });
    }
}

async fn write_fix_lockfile_update(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &aube_lockfile::LockfileGraph,
    filter: DepFilter,
    no_optional: bool,
    rows: &[Row],
    raise_pins: bool,
) -> miette::Result<Vec<Row>> {
    let vulnerable_ranges = vulnerable_ranges_by_name(rows);
    let vulnerable_names: BTreeSet<String> = vulnerable_ranges.keys().cloned().collect();
    let before = resolved_versions_by_name(graph, filter, no_optional, &vulnerable_names);
    // Every project the lockfile covers: the one at `cwd`, and the others of a
    // workspace that shares it.
    let root = crate::dirs::find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let mut projects = vec![(".".to_string(), manifest.clone())];
    if graph.importers.len() > 1 {
        let members = aube_workspace::find_workspace_packages(cwd)
            .map_err(miette::Report::new)
            .wrap_err("failed to discover workspace packages")?;
        projects.extend(super::member_manifests(cwd, &members)?);
    }
    let mut resolved = projects.clone();
    for (importer, project) in resolved.iter_mut().filter(|_| raise_pins) {
        let direct = direct_versions(graph, importer);
        widen_vulnerable_direct_pins(project, &direct, &vulnerable_ranges);
    }

    // The settings and the versions of the projects are those of the workspace.
    let root_manifest = if root == cwd {
        manifest.clone()
    } else {
        super::load_manifest_or_default(&root)?
    };
    let members = super::update::workspace_members(cwd)?;
    let workspace_catalogs = super::load_workspace_catalogs(cwd)?;
    let kind = super::lockfile_kind_for_write(cwd)?;
    let client = super::make_client(cwd);
    let completed = super::install::with_later_npm_fields(Some(graph), &client, cwd).await?;
    let graph = completed.as_ref().unwrap_or(graph);
    let resolver = super::build_resolver(&root, &root_manifest, workspace_catalogs, None, kind)?
        .with_project_root(cwd.to_path_buf())
        .with_vulnerable_ranges(vulnerable_ranges.clone());
    let pnpmfile_flags = crate::pnpmfile::PnpmfileFlags::default();
    let (mut resolver, hooks) = super::ResolveHooks::attach(
        resolver,
        &root,
        &pnpmfile_flags,
        Some(graph),
        &root_manifest,
    )
    .await?;
    let mut new_graph = resolver
        .resolve_workspace(&resolved, Some(graph), &members)
        .await
        .map_err(miette::Report::new)
        .wrap_err("failed to resolve audit fixes")?;
    super::member_links::assert_members_linked(
        cwd,
        kind,
        &resolved,
        &new_graph,
        Some(graph),
        &Default::default(),
    );
    hooks
        .finish(resolver, &root, &root_manifest, &mut new_graph)
        .await?;

    let after = resolved_versions_by_name(&new_graph, filter, no_optional, &vulnerable_names);
    let remaining: Vec<Row> = rows
        .iter()
        .filter(|row| {
            after.get(&row.name).is_some_and(|versions| {
                versions.iter().any(|version| {
                    version_is_vulnerable(version, std::slice::from_ref(&row.vulnerable_versions))
                })
            })
        })
        .cloned()
        .collect();
    let updated = updated_package_names(rows, &before, &after);

    if updated.is_empty() {
        eprintln!("No audit lockfile updates available.");
        return Ok(remaining);
    }

    for ((importer, project), (_, resolved)) in projects.iter_mut().zip(&resolved) {
        let old = direct_versions(graph, importer);
        let new = direct_versions(&new_graph, importer);
        if update_direct_manifest_specs(project, &old, &new, &updated) {
            let manifest_path = Path::new(importer.as_str()).join("package.json");
            super::write_manifest_dep_sections(&cwd.join(&manifest_path), project)?;
            let manifest_path =
                aube_util::path::normalize_dep_path(&manifest_path.to_string_lossy());
            eprintln!("Updated {manifest_path}");
        }
        sync_dep_specifiers(&mut new_graph, importer, resolved, project);
    }
    let output_manifest = &projects[0].1;
    crate::commands::install::finalize_lockfile_graph(
        &root,
        &mut new_graph,
        if root == cwd {
            output_manifest
        } else {
            &root_manifest
        },
        &pnpmfile_flags,
    )
    .await?;
    super::write_and_log_lockfile(cwd, &new_graph, output_manifest)?;
    for name in &updated {
        let old = before
            .get(name)
            .map(|v| v.iter().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_else(|| "(not locked)".to_string());
        let new = after
            .get(name)
            .map(|v| v.iter().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_else(|| "(removed)".to_string());
        eprintln!("  {name}: {old} -> {new}");
    }
    eprintln!("Updated lockfile for {} package(s).", updated.len());
    Ok(remaining)
}

fn vulnerable_ranges_by_name(rows: &[Row]) -> BTreeMap<String, Vec<String>> {
    let mut vulnerable_ranges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        vulnerable_ranges
            .entry(row.name.clone())
            .or_default()
            .push(row.vulnerable_versions.clone());
    }
    vulnerable_ranges
}

fn updated_package_names(
    selected: &[Row],
    before: &BTreeMap<String, BTreeSet<String>>,
    after: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    selected
        .iter()
        .filter(|row| before.get(&row.name) != after.get(&row.name))
        .map(|row| row.name.clone())
        .collect()
}

fn widen_vulnerable_direct_pins(
    manifest: &mut aube_manifest::PackageJson,
    direct_versions: &BTreeMap<String, String>,
    vulnerable_ranges: &BTreeMap<String, Vec<String>>,
) {
    for (key, spec) in mutable_manifest_dep_entries(manifest) {
        let real_name = specifier::real_name(&key, spec).to_string();
        let Some(version) = direct_versions.get(&key) else {
            continue;
        };
        let Some(ranges) = vulnerable_ranges.get(&real_name) else {
            continue;
        };
        if !version_is_vulnerable(version, ranges)
            || !looks_like_exact_version(specifier::range_of(spec))
        {
            continue;
        }
        *spec = rewrite_specifier(spec, &real_name, version, Some(">="));
    }
}

fn update_direct_manifest_specs(
    manifest: &mut aube_manifest::PackageJson,
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    updated_names: &BTreeSet<String>,
) -> bool {
    let mut wrote_any = false;
    for (key, spec) in mutable_manifest_dep_entries(manifest) {
        let real_name = specifier::real_name(&key, spec).to_string();
        if !updated_names.contains(&real_name) {
            continue;
        }
        let (Some(old), Some(new)) = (before.get(&key), after.get(&key)) else {
            continue;
        };
        if old == new {
            continue;
        }
        // A tag, `catalog:` or `workspace:` names no version to raise.
        let range = specifier::range_of(spec);
        if aube_semver::parse_range(range).is_err() || specifier::admits(range, new) {
            continue;
        }
        let next = rewrite_specifier(spec, &real_name, new, None);
        if next != *spec {
            *spec = next;
            wrote_any = true;
        }
    }
    wrote_any
}

/// Record the specifiers of a project's `manifest` for the dependencies that were
/// resolved from `resolved`. They are looked up by the specifier: Bun can take it
/// from another section than the dependency's, and one that neither manifest has is
/// that of an override, which is what the lockfile records.
fn sync_dep_specifiers(
    graph: &mut aube_lockfile::LockfileGraph,
    importer: &str,
    resolved: &aube_manifest::PackageJson,
    manifest: &aube_manifest::PackageJson,
) {
    let sections = |manifest: &aube_manifest::PackageJson, name: &str| {
        [
            &manifest.dependencies,
            &manifest.dev_dependencies,
            &manifest.optional_dependencies,
        ]
        .map(|section| section.get(name).cloned())
    };
    for dep in graph.importers.get_mut(importer).into_iter().flatten() {
        let written = sections(manifest, &dep.name);
        let declared = sections(resolved, &dep.name).into_iter().zip(written);
        for (from, to) in declared {
            if from.is_some() && from == dep.specifier {
                dep.specifier = to;
                break;
            }
        }
    }
}

/// The version of each direct dependency of a project, by its key in `package.json`:
/// an alias and the package it names can both be one, at two versions.
fn direct_versions(
    graph: &aube_lockfile::LockfileGraph,
    importer: &str,
) -> BTreeMap<String, String> {
    graph
        .importers
        .get(importer)
        .into_iter()
        .flatten()
        .filter_map(|dep| {
            graph
                .get_package(&dep.dep_path)
                .map(|pkg| (dep.name.clone(), pkg.version.clone()))
        })
        .collect()
}

fn mutable_manifest_dep_entries(
    manifest: &mut aube_manifest::PackageJson,
) -> impl Iterator<Item = (String, &mut String)> {
    manifest
        .dependencies
        .iter_mut()
        .chain(manifest.dev_dependencies.iter_mut())
        .chain(manifest.optional_dependencies.iter_mut())
        .map(|(key, spec)| (key.clone(), spec))
}

fn rewrite_specifier(
    original: &str,
    real_name: &str,
    resolved_version: &str,
    force_prefix: Option<&str>,
) -> String {
    // A range that names no one version (`<7`, `^1 || ^2`) becomes a floor.
    let prefix = force_prefix
        .or_else(|| specifier::operator(specifier::range_of(original)))
        .unwrap_or(">=");
    specifier::with_range(original, real_name, &format!("{prefix}{resolved_version}"))
}

fn looks_like_exact_version(spec: &str) -> bool {
    let mut chars = spec.trim_start().chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_digit() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

fn resolved_versions_by_name(
    graph: &aube_lockfile::LockfileGraph,
    filter: DepFilter,
    no_optional: bool,
    names: &BTreeSet<String>,
) -> BTreeMap<String, BTreeSet<String>> {
    let closure = audited_closure(graph, filter, no_optional);
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pkg in closure.values() {
        let name = pkg.registry_name();
        if names.contains(name) {
            out.entry(name.to_string())
                .or_default()
                .insert(pkg.version.clone());
        }
    }
    out
}

fn version_is_vulnerable(version: &str, vulnerable_versions: &[String]) -> bool {
    let Ok(version) = Version::parse(version) else {
        return false;
    };
    vulnerable_versions
        .iter()
        .filter_map(|range| aube_semver::parse_range(range).ok())
        .any(|range| range.satisfies_node(&version))
}

/// The newest stable release outside every vulnerable range.
fn best_non_vulnerable(packument: &Packument, vulnerable_versions: &[String]) -> Option<String> {
    let vulnerable = parse_ranges(vulnerable_versions);
    let newest = non_vulnerable(packument, &vulnerable).pop();
    newest.map(|version| version.to_string())
}

fn parse_ranges(ranges: &[String]) -> Vec<aube_semver::Range> {
    let parsed = ranges.iter().map(|range| aube_semver::parse_range(range));
    parsed.filter_map(Result::ok).collect()
}

/// The stable releases outside every `vulnerable` range, oldest first.
fn non_vulnerable(packument: &Packument, vulnerable: &[aube_semver::Range]) -> Vec<Version> {
    let mut safe: Vec<Version> = packument
        .versions
        .keys()
        .filter_map(|version| Version::parse(version).ok())
        .filter(|version| version.pre_release.is_empty())
        .filter(|version| !vulnerable.iter().any(|range| range.satisfies_node(version)))
        .collect();
    safe.sort();
    safe
}

/// The overrides that take `name` out of the `vulnerable` ranges, as selector
/// and version.
///
/// A fix stays in the line of the `installed` version it replaces, the one
/// `^1.2.3` allows, and moves to the next line above only when this one has no
/// patched release: whoever asked for 1.x can break on the newest major. With
/// several lines installed each gets its own fix, where `by_line` says that the
/// package manager can select one. The highest line comes first: of two selectors
/// that claim one request (`>=5 <8`), the first decides, and it must not lower it.
fn fixes_by_selector(
    name: &str,
    packument: &Packument,
    vulnerable: &[String],
    installed: &[Version],
    by_line: bool,
) -> OverrideMap {
    let vulnerable = parse_ranges(vulnerable);
    let safe = non_vulnerable(packument, &vulnerable);
    let lines: BTreeSet<String> = installed.iter().map(line).collect();
    let mut fixes: BTreeMap<String, &Version> = BTreeMap::new();
    for version in installed {
        if !vulnerable.iter().any(|range| range.satisfies_node(version)) {
            continue;
        }
        let above = || safe.iter().filter(|candidate| *candidate > version);
        let newest_in = |wanted: String| above().rfind(|candidate| line(candidate) == wanted);
        let Some(fix) = newest_in(line(version))
            .or_else(|| newest_in(line(above().next()?)))
            .or(safe.last())
        else {
            continue;
        };
        let selector = if by_line && lines.len() > 1 {
            format!("{name}@{}", line(version))
        } else {
            name.to_string()
        };
        let chosen = fixes.entry(selector).or_insert(fix);
        *chosen = (*chosen).max(fix);
    }
    let mut fixes: Vec<_> = fixes.into_iter().collect();
    fixes.sort_by(|(_, a), (_, b)| b.cmp(a));
    fixes
        .into_iter()
        .map(|(selector, version)| (selector, version.to_string()))
        .collect()
}

/// The versions `^version` allows, as a range: `1`, `0.4` or `0.0.3`.
fn line(version: &Version) -> String {
    match (version.major, version.minor, version.patch) {
        (0, 0, patch) => format!("0.0.{patch}"),
        (0, minor, _) => format!("0.{minor}"),
        (major, ..) => major.to_string(),
    }
}

/// Reachable packages from the filtered roots, keyed by `dep_path`.

#[derive(Debug, Clone)]
struct Row {
    name: String,
    severity: Severity,
    title: String,
    vulnerable_versions: String,
    url: String,
}

fn flatten_advisories(v: &serde_json::Value, threshold: Severity) -> Vec<Row> {
    let Some(obj) = v.as_object() else {
        return Vec::new();
    };
    let mut rows: Vec<Row> = Vec::new();
    for (name, advisories) in obj {
        let Some(arr) = advisories.as_array() else {
            continue;
        };
        for adv in arr {
            let sev_str = adv
                .get("severity")
                .and_then(|s| s.as_str())
                .unwrap_or("low");
            let Ok(sev) = sev_str.parse::<Severity>() else {
                continue;
            };
            if sev < threshold {
                continue;
            }
            rows.push(Row {
                name: name.clone(),
                severity: sev,
                title: adv
                    .get("title")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                vulnerable_versions: adv
                    .get("vulnerable_versions")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                url: adv
                    .get("url")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
    rows.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.title.cmp(&b.title))
    });
    rows
}

/// pnpm's `metadata.dependencies`, `devDependencies`, `optionalDependencies` and
/// `totalDependencies`.
struct DependencyCounts {
    dependencies: usize,
    dev_dependencies: usize,
    optional_dependencies: usize,
    total: usize,
}

/// Count the audited versions as pnpm does: one that only development or only optional
/// dependencies lead to is one of those, and any other is a dependency.
fn count_dependencies(
    graph: &aube_lockfile::LockfileGraph,
    filter: DepFilter,
    closure: &BTreeMap<String, &aube_lockfile::LockedPackage>,
) -> DependencyCounts {
    let shipped = super::collect_dep_closure(graph, DepFilter::ProdOnly, false);
    let required = super::collect_dep_closure(graph, filter, true);
    // Peer contexts give one version several entries, and any of them speaks for it.
    let mut versions: BTreeMap<(&str, &str), (bool, bool)> = BTreeMap::new();
    for (dep_path, pkg) in closure {
        let version = (pkg.registry_name(), pkg.version.as_str());
        let (is_shipped, is_required) = versions.entry(version).or_default();
        *is_shipped |= shipped.contains_key(dep_path);
        *is_required |= required.contains_key(dep_path);
    }
    let count = |keep: fn(bool, bool) -> bool| {
        versions
            .values()
            .filter(|(is_shipped, is_required)| keep(*is_shipped, *is_required))
            .count()
    };
    DependencyCounts {
        dependencies: count(|is_shipped, is_required| is_shipped && is_required),
        dev_dependencies: count(|is_shipped, _| !is_shipped),
        optional_dependencies: count(|_, is_required| !is_required),
        total: versions.len(),
    }
}

/// Build pnpm's `audit --json` report (`{ advisories, metadata }`) from
/// the post-ignore bulk response `raw` (`{ "<pkg>": [advisory, …] }`).
///
/// * `metadata.vulnerabilities` counts ONE per unique advisory `id`,
///   bucketed by severity into the five always-present, zero-filled
///   keys. Unknown severities are skipped (matching pnpm's
///   `isKnownSeverity`). Counted over ALL post-ignore advisories, BEFORE
///   the audit-level filter.
/// * `advisories` is keyed by `String(id)` (dedup: same id across
///   packages collapses to one entry, last write wins) and is
///   additionally filtered to advisories at or above `threshold`.
fn build_audit_report(
    raw: &serde_json::Value,
    threshold: Severity,
    deps: DependencyCounts,
) -> serde_json::Value {
    use serde_json::{Map, Value};

    let mut vulns: BTreeMap<&str, u64> = BTreeMap::from([
        ("info", 0),
        ("low", 0),
        ("moderate", 0),
        ("high", 0),
        ("critical", 0),
    ]);
    // De-dup the metadata count by advisory id so an advisory hitting
    // several packages is counted once, matching the `advisories` map.
    let mut counted_ids: BTreeSet<String> = BTreeSet::new();
    let mut advisories: Map<String, Value> = Map::new();

    if let Some(obj) = raw.as_object() {
        for advisory_list in obj.values() {
            let Some(arr) = advisory_list.as_array() else {
                continue;
            };
            for adv in arr {
                let Some(id) = advisory_id(adv) else {
                    continue;
                };
                let severity = adv.get("severity").and_then(|s| s.as_str());

                // metadata.vulnerabilities: one per unique id, known
                // severities only, BEFORE the level filter.
                if counted_ids.insert(id.clone())
                    && let Some(sev) = severity
                    && let Some(bucket) = vulns.get_mut(sev)
                {
                    *bucket += 1;
                }

                // advisories map: re-keyed by id, level-filtered.
                if severity
                    .and_then(|s| s.parse::<Severity>().ok())
                    .is_some_and(|s| s >= threshold)
                {
                    advisories.insert(id, adv.clone());
                }
            }
        }
    }

    serde_json::json!({
        "advisories": Value::Object(advisories),
        "metadata": {
            "vulnerabilities": {
                "info": vulns["info"],
                "low": vulns["low"],
                "moderate": vulns["moderate"],
                "high": vulns["high"],
                "critical": vulns["critical"],
            },
            "dependencies": deps.dependencies,
            "devDependencies": deps.dev_dependencies,
            "optionalDependencies": deps.optional_dependencies,
            "totalDependencies": deps.total,
        },
    })
}

/// Extract an advisory's npm `id` as a string. Numbers stringify; an
/// already-string id passes through. Missing/other → `None` (the
/// advisory is skipped, since pnpm keys solely on `id`).
fn advisory_id(adv: &serde_json::Value) -> Option<String> {
    match adv.get("id") {
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn render_table(rows: &[Row]) {
    if rows.is_empty() {
        println!("No known vulnerabilities found");
        return;
    }

    let name_w = rows.iter().map(|r| r.name.len()).max().unwrap_or(7).max(7);
    let sev_w = 8; // "critical"
    let vul_w = rows
        .iter()
        .map(|r| r.vulnerable_versions.len())
        .max()
        .unwrap_or(10)
        .max(10);

    println!(
        "{:<sev_w$}  {:<name_w$}  {:<vul_w$}  Title",
        "Severity", "Package", "Vulnerable",
    );
    for row in rows {
        println!(
            "{:<sev_w$}  {:<name_w$}  {:<vul_w$}  {}",
            row.severity, row.name, row.vulnerable_versions, row.title,
        );
        if !row.url.is_empty() {
            println!("{:<sev_w$}  {:<name_w$}  {}", "", "", row.url);
        }
    }
    println!();
    println!(
        "{} found",
        pluralizer::pluralize("vulnerability", rows.len() as isize, true)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packument_with_versions(versions: &[&str]) -> Packument {
        let mut packument = Packument {
            name: "demo".to_string(),
            modified: None,
            versions: BTreeMap::new(),
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(),
        };
        for version in versions {
            packument.versions.insert(
                (*version).to_string(),
                aube_registry::VersionMetadata {
                    name: "demo".to_string(),
                    version: (*version).to_string(),
                    dependencies: BTreeMap::new(),
                    dev_dependencies: BTreeMap::new(),
                    peer_dependencies: BTreeMap::new(),
                    peer_dependencies_meta: BTreeMap::new(),
                    optional_dependencies: BTreeMap::new(),
                    bundled_dependencies: None,
                    dist: None,
                    os: Default::default(),
                    cpu: Default::default(),
                    libc: Default::default(),
                    engines: Default::default(),
                    license: Default::default(),
                    funding: Default::default(),
                    npm_only: Default::default(),
                    bin: Default::default(),
                    bin_dir: None,
                    has_install_script: false,
                    has_prepare_script: false,
                    version_missing: false,
                    deprecated: None,
                    approver: None,
                    npm_user: None,
                },
            );
        }
        packument
    }

    #[test]
    fn audit_fix_does_not_select_prerelease_versions() {
        let packument = packument_with_versions(&["1.0.0", "1.5.0", "2.0.0-beta.1"]);

        assert_eq!(
            best_non_vulnerable(&packument, &["<1.5.0".to_string()]),
            Some("1.5.0".to_string())
        );
    }

    #[test]
    fn audit_picker_preselects_every_advisory() {
        let rows = vec![
            Row {
                name: "is-number".to_string(),
                severity: Severity::High,
                title: "number advisory".to_string(),
                vulnerable_versions: "<7.0.0".to_string(),
                url: "https://example.test/number".to_string(),
            },
            Row {
                name: "is-odd".to_string(),
                severity: Severity::Moderate,
                title: "odd advisory".to_string(),
                vulnerable_versions: "<3.0.0".to_string(),
                url: String::new(),
            },
        ];

        let picker = advisory_picker(&rows);

        assert_eq!(picker.min, 1);
        assert!(picker.filterable);
        assert_eq!(picker.options.len(), 2);
        assert!(picker.options.iter().all(|option| option.selected));
        assert_eq!(picker.options[0].item, 0);
        assert_eq!(
            picker.options[0].label,
            "high is-number <7.0.0 number advisory"
        );
        assert_eq!(
            picker.options[0].description.as_deref(),
            Some("https://example.test/number")
        );
        assert_eq!(picker.options[1].item, 1);
    }

    #[test]
    fn audit_update_keeps_manifest_range_when_new_version_satisfies_it() {
        let admits = |spec, version| specifier::admits(specifier::range_of(spec), version);
        assert!(admits(">=0.1.0", "7.0.0"));
        assert!(admits("npm:is-number@>=0.1.0", "7.0.0"));
        assert!(!admits("3.0.0", "7.0.0"));
    }

    #[test]
    fn audit_update_rewrites_bounds_and_compound_ranges_to_a_safe_floor() {
        for (declared, saved) in [
            ("<7.0.0", ">=7.0.1"),
            ("<=6.0.0", ">=7.0.1"),
            ("^1.0.0 || ^2.0.0", ">=7.0.1"),
            (">=1.0.0 <7.0.0", ">=7.0.1"),
            ("npm:is-number@^1.0.0 || ^2.0.0", "npm:is-number@>=7.0.1"),
            ("^6.0.0", "^7.0.1"),
            ("6.0.0", "7.0.1"),
        ] {
            assert_eq!(
                rewrite_specifier(declared, "is-number", "7.0.1", None),
                saved
            );
        }
    }

    #[test]
    fn audit_update_tells_an_alias_from_the_package_it_names() {
        let versions = |entries: [(&str, &str); 2]| {
            let mut graph = aube_lockfile::LockfileGraph::default();
            for (name, version) in entries {
                let dep_path = format!("{name}@{version}");
                let package = aube_lockfile::LockedPackage {
                    name: name.to_string(),
                    version: version.to_string(),
                    dep_path: dep_path.clone(),
                    alias_of: (name != "semver").then(|| "semver".to_string()),
                    ..Default::default()
                };
                graph.packages.insert(dep_path.clone(), package);
                let deps = graph.importers.entry(".".to_string()).or_default();
                deps.push(aube_lockfile::DirectDep {
                    name: name.to_string(),
                    dep_path,
                    dep_type: aube_lockfile::DepType::Production,
                    specifier: None,
                });
            }
            direct_versions(&graph, ".")
        };
        let manifest = |semver: &str| aube_manifest::PackageJson {
            dependencies: BTreeMap::from([
                ("semver".to_string(), semver.to_string()),
                ("semver6".to_string(), "npm:semver@6.3.1".to_string()),
            ]),
            ..Default::default()
        };
        let before = versions([("semver", "7.5.0"), ("semver6", "6.3.1")]);
        let vulnerable = [("semver".to_string(), vec![">=7.0.0 <7.5.2".to_string()])];

        let mut widened = manifest("7.5.0");
        widen_vulnerable_direct_pins(&mut widened, &before, &BTreeMap::from(vulnerable));
        assert_eq!(widened.dependencies, manifest(">=7.5.0").dependencies);

        let after = versions([("semver", "7.5.2"), ("semver6", "6.3.1")]);
        let mut saved = manifest("7.5.0");
        let updated = BTreeSet::from(["semver".to_string()]);
        assert!(update_direct_manifest_specs(
            &mut saved, &before, &after, &updated
        ));
        assert_eq!(saved.dependencies, manifest("7.5.2").dependencies);
    }

    #[test]
    fn audit_counts_a_version_by_what_leads_to_it() {
        use aube_lockfile::DepType::{Dev, Optional, Production};
        let mut graph = aube_lockfile::LockfileGraph::default();
        // `inner` is one package for `app` and `tool`, `dual` a copy per peer for
        // `app` and `lint`, and `web` a project.
        for (key, children, dep_type) in [
            (
                "app@1.0.0",
                vec![("inner", "1.0.0"), ("dual", "1.0.0(host@1.0.0)")],
                Some(Production),
            ),
            ("tool@1.0.0", vec![("inner", "1.0.0")], Some(Dev)),
            ("lint@1.0.0", vec![("dual", "1.0.0(host@2.0.0)")], Some(Dev)),
            (
                "maybe@1.0.0",
                vec![("maybe-inner", "1.0.0")],
                Some(Optional),
            ),
            ("web@1.0.0", vec![], Some(Production)),
            ("inner@1.0.0", vec![], None),
            ("dual@1.0.0(host@1.0.0)", vec![], None),
            ("dual@1.0.0(host@2.0.0)", vec![], None),
            ("maybe-inner@1.0.0", vec![], None),
        ] {
            let name = key.split('@').next().unwrap().to_string();
            let package = aube_lockfile::LockedPackage {
                name: name.clone(),
                version: "1.0.0".to_string(),
                dep_path: key.to_string(),
                dependencies: children
                    .into_iter()
                    .map(|(name, tail)| (name.to_string(), tail.to_string()))
                    .collect(),
                local_source: (name == "web")
                    .then(|| aube_lockfile::LocalSource::Link("packages/web".into())),
                ..Default::default()
            };
            graph.packages.insert(key.to_string(), package);
            let deps = graph.importers.entry(".".to_string()).or_default();
            deps.extend(dep_type.map(|dep_type| aube_lockfile::DirectDep {
                name,
                dep_path: key.to_string(),
                dep_type,
                specifier: None,
            }));
        }
        let counts = |filter, no_optional| {
            let closure = audited_closure(&graph, filter, no_optional);
            let counts = count_dependencies(&graph, filter, &closure);
            [
                counts.dependencies,
                counts.dev_dependencies,
                counts.optional_dependencies,
                counts.total,
            ]
        };
        assert_eq!(counts(DepFilter::All, false), [3, 2, 2, 7]);
        assert_eq!(counts(DepFilter::All, true), [3, 2, 0, 5]);
        assert_eq!(counts(DepFilter::ProdOnly, false), [3, 0, 2, 5]);
        assert_eq!(counts(DepFilter::DevOnly, false), [1, 3, 0, 4]);

        // What an update left vulnerable is asked of the same packages.
        let names = BTreeSet::from(["inner".to_string(), "web".to_string()]);
        let versions = resolved_versions_by_name(&graph, DepFilter::All, false, &names);
        assert_eq!(versions.keys().collect::<Vec<_>>(), ["inner"]);
    }

    #[test]
    fn audit_update_tracks_partially_fixed_package_updates() {
        let rows = vec![Row {
            name: "is-number".to_string(),
            severity: Severity::High,
            title: "number advisory".to_string(),
            vulnerable_versions: "<7.0.0".to_string(),
            url: String::new(),
        }];
        let before = BTreeMap::from([(
            "is-number".to_string(),
            BTreeSet::from(["3.0.0".to_string()]),
        )]);
        let after = BTreeMap::from([(
            "is-number".to_string(),
            BTreeSet::from(["7.0.0".to_string()]),
        )]);

        assert_eq!(
            updated_package_names(&rows, &before, &after),
            BTreeSet::from(["is-number".to_string()])
        );
    }

    #[test]
    fn filter_ignored_drops_matching_ghsa_and_cve_and_numeric_id() {
        let raw = serde_json::json!({
            "pkg-a": [
                {
                    "id": 1404,
                    "severity": "high",
                    "github_advisory_id": "GHSA-xxxx-aaaa-bbbb",
                    "cves": ["CVE-2022-1111"],
                    "title": "a",
                    "vulnerable_versions": "<1.0.0",
                    "url": "https://example.test/a"
                },
                {
                    "id": 1405,
                    "severity": "low",
                    "title": "b",
                    "vulnerable_versions": "<2.0.0",
                    "url": "https://github.com/advisories/GHSA-yyyy-cccc-dddd"
                }
            ],
            "pkg-b": [{
                "id": 1406,
                "severity": "critical",
                "github_advisory_id": "GHSA-zzzz-eeee-ffff",
                "cves": [],
                "title": "c",
                "vulnerable_versions": "<3.0.0",
                "url": "https://example.test/c"
            }]
        });

        // Match by GHSA (case-insensitive) drops the high advisory on pkg-a
        // but leaves its low advisory and all of pkg-b intact.
        let out = filter_ignored_ids(&raw, &["ghsa-xxxx-aaaa-bbbb".to_string()]);
        let pkg_a = out.get("pkg-a").and_then(|v| v.as_array()).unwrap();
        assert_eq!(pkg_a.len(), 1);
        assert_eq!(pkg_a[0].get("title").unwrap(), "b");
        assert!(out.get("pkg-b").is_some());

        // Match by CVE also drops just the high advisory.
        let out = filter_ignored_ids(&raw, &["CVE-2022-1111".to_string()]);
        let pkg_a = out.get("pkg-a").and_then(|v| v.as_array()).unwrap();
        assert_eq!(pkg_a.len(), 1);
        assert_eq!(pkg_a[0].get("title").unwrap(), "b");

        // Match by numeric id as string works too.
        let out = filter_ignored_ids(&raw, &["1406".to_string()]);
        assert!(out.get("pkg-b").is_none());
        assert!(out.get("pkg-a").is_some());

        // Dropping every advisory on a package removes the package entry.
        let out = filter_ignored_ids(
            &raw,
            &["1404".to_string(), "GHSA-yyyy-cccc-dddd".to_string()],
        );
        assert!(out.get("pkg-a").is_none());
        assert!(out.get("pkg-b").is_some());
    }

    #[test]
    fn configured_audit_ignores_reads_ghsa_and_legacy_cve_keys() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = aube_manifest::PackageJson::parse(
            &dir.path().join("package.json"),
            r#"{
              "name": "demo",
              "version": "1.0.0",
              "auditConfig": {
                "ignoreGhsas": ["GHSA-aaaa-bbbb-cccc"],
                "ignoreCves": ["CVE-2099-0001"]
              }
            }"#
            .to_string(),
        )
        .unwrap();
        let ignores = configured_audit_ignores(dir.path(), &manifest, &["1404".to_string()]);
        assert_eq!(
            ignores,
            vec![
                "1404".to_string(),
                "GHSA-aaaa-bbbb-cccc".to_string(),
                "CVE-2099-0001".to_string()
            ]
        );
    }

    #[test]
    fn malformed_workspace_yaml_does_not_block_legacy_audit_ignores() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pnpm-workspace.yaml"), "packages: [\n").unwrap();
        let manifest = aube_manifest::PackageJson::parse(
            &dir.path().join("package.json"),
            r#"{"auditConfig":{"ignoreGhsas":["GHSA-legacy"]}}"#.to_string(),
        )
        .unwrap();

        assert_eq!(
            configured_audit_ignores(dir.path(), &manifest, &[]),
            vec!["GHSA-legacy".to_string()]
        );
    }

    #[test]
    fn reads_canonical_audit_workspace_settings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\naudit:\n  level: critical\n  ignore:\n    - GHSA-aaaa-bbbb-cccc\n",
        )
        .unwrap();
        let manifest = aube_manifest::PackageJson::default();

        assert_eq!(
            resolve_audit_level(dir.path(), None).unwrap(),
            Severity::Critical
        );
        assert_eq!(
            configured_audit_ignores(dir.path(), &manifest, &[]),
            vec!["GHSA-aaaa-bbbb-cccc".to_string()]
        );
    }

    #[test]
    fn canonical_audit_ignore_replaces_package_json_legacy_values() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\naudit:\n  ignore:\n    - GHSA-canonical\n",
        )
        .unwrap();
        let manifest = aube_manifest::PackageJson::parse(
            &dir.path().join("package.json"),
            r#"{"auditConfig":{"ignoreGhsas":["GHSA-legacy"]}}"#.to_string(),
        )
        .unwrap();

        assert_eq!(
            configured_audit_ignores(dir.path(), &manifest, &["CLI-IGNORE".to_string()]),
            vec!["CLI-IGNORE".to_string(), "GHSA-canonical".to_string()]
        );
    }

    #[test]
    fn audit_cli_level_overrides_workspace_setting() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\naudit:\n  level: critical\n",
        )
        .unwrap();

        assert_eq!(
            resolve_audit_level(dir.path(), Some(Severity::Low)).unwrap(),
            Severity::Low
        );
    }

    #[test]
    fn reads_legacy_top_level_audit_level() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nauditLevel: high\n",
        )
        .unwrap();

        assert_eq!(
            resolve_audit_level(dir.path(), None).unwrap(),
            Severity::High
        );
    }

    #[test]
    fn invalid_legacy_audit_level_names_key_and_expected_values() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nauditLevel: severe\n",
        )
        .unwrap();

        let error = resolve_audit_level(dir.path(), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid auditLevel \"severe\""));
        assert!(error.contains("info, low, moderate, high, critical"));
    }

    #[test]
    fn unfixable_filter_threshold_uses_all_severities_for_json_metadata() {
        assert_eq!(
            unfixable_filter_threshold(true, Severity::High),
            Severity::Info
        );
        assert_eq!(
            unfixable_filter_threshold(false, Severity::High),
            Severity::High
        );
    }

    #[test]
    fn build_audit_report_keys_by_id_dedups_and_level_filters() {
        // `dep-a` and `dep-b` share advisory 100 (a high CVE): the
        // `advisories` map must collapse it to one entry keyed by the
        // id string, and the metadata must count it once. Advisory 200
        // is low; with a `high` threshold it falls out of the
        // `advisories` map but still counts in the metadata.
        let raw = serde_json::json!({
            "dep-a": [
                { "id": 100, "severity": "high", "title": "shared high" },
                { "id": 200, "severity": "low", "title": "a-only low" }
            ],
            "dep-b": [
                { "id": 100, "severity": "high", "title": "shared high" }
            ]
        });
        let deps = DependencyCounts {
            dependencies: 2,
            dev_dependencies: 0,
            optional_dependencies: 0,
            total: 2,
        };

        let report = build_audit_report(&raw, Severity::High, deps);

        // (a) advisories keyed by id STRING, not package name.
        let advisories = report["advisories"].as_object().unwrap();
        assert!(advisories.contains_key("100"));
        assert!(!advisories.contains_key("dep-a"));
        // (c) same id under two packages collapses to one entry.
        // (d) the below-threshold low advisory is dropped from the map.
        assert_eq!(advisories.len(), 1);
        assert!(!advisories.contains_key("200"));

        // (b) metadata.vulnerabilities carries all five severity keys.
        let vulns = report["metadata"]["vulnerabilities"].as_object().unwrap();
        for key in ["info", "low", "moderate", "high", "critical"] {
            assert!(vulns.contains_key(key), "missing severity bucket {key}");
        }
        // (c) dedup: advisory 100 counted once despite two occurrences.
        assert_eq!(vulns["high"], 1);
        // (d) the low advisory still counts in metadata even though the
        // level filter dropped it from the advisories map.
        assert_eq!(vulns["low"], 1);
        assert_eq!(vulns["info"], 0);

        assert_eq!(report["metadata"]["totalDependencies"], 2);
        assert_eq!(report["metadata"]["dependencies"], 2);
    }

    #[test]
    fn build_audit_report_handles_info_severity_consistently() {
        // npm's bulk endpoint can return `severity: "info"` advisories.
        // They must (a) count in `metadata.vulnerabilities.info`, (b) be
        // excluded from the `advisories` map at the default `low`
        // threshold, and (c) ENTER the map under `--audit-level info` —
        // i.e. behave like every other severity. (Before `Severity::Info`
        // existed, info advisories counted in metadata but could never
        // appear in `advisories`, regardless of threshold.)
        let raw = serde_json::json!({
            "dep-a": [{ "id": 300, "severity": "info", "title": "info note" }]
        });
        let deps = || DependencyCounts {
            dependencies: 1,
            dev_dependencies: 0,
            optional_dependencies: 0,
            total: 1,
        };

        let at_low = build_audit_report(&raw, Severity::Low, deps());
        assert_eq!(at_low["metadata"]["vulnerabilities"]["info"], 1);
        assert!(
            at_low["advisories"].as_object().unwrap().is_empty(),
            "info advisory must be filtered out at the default `low` threshold"
        );

        let at_info = build_audit_report(&raw, Severity::Info, deps());
        assert_eq!(at_info["metadata"]["vulnerabilities"]["info"], 1);
        assert!(
            at_info["advisories"]
                .as_object()
                .unwrap()
                .contains_key("300"),
            "info advisory must appear in the map under `--audit-level info`"
        );
    }

    #[test]
    fn build_audit_report_empty_input_is_well_formed() {
        // An empty audit (no advisories) still emits the full pnpm shape:
        // a present-but-empty `advisories` map and zero-filled severity
        // buckets — never a bare `{}`. This is the user-visible format
        // contract consumers parse.
        let deps = DependencyCounts {
            dependencies: 3,
            dev_dependencies: 1,
            optional_dependencies: 0,
            total: 12,
        };
        let report = build_audit_report(&serde_json::json!({}), Severity::Low, deps);

        assert!(report["advisories"].as_object().unwrap().is_empty());
        let vulns = report["metadata"]["vulnerabilities"].as_object().unwrap();
        for key in ["info", "low", "moderate", "high", "critical"] {
            assert_eq!(vulns[key], 0, "severity bucket {key} must be zero-filled");
        }
        assert_eq!(report["metadata"]["dependencies"], 3);
        assert_eq!(report["metadata"]["devDependencies"], 1);
        assert_eq!(report["metadata"]["totalDependencies"], 12);
    }

    #[test]
    fn filter_ignored_with_empty_list_is_a_noop() {
        let raw = serde_json::json!({
            "pkg-a": [{
                "id": 1,
                "severity": "high",
                "github_advisory_id": "GHSA-a",
                "cves": [],
                "title": "t",
                "vulnerable_versions": "<1.0.0",
                "url": ""
            }]
        });
        let out = filter_ignored_ids(&raw, &[]);
        assert_eq!(out, raw);
    }
}
