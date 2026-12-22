//! The `nub node` version-management command group — `install` / `ls` /
//! `uninstall` / `pin`. Spec: `internal/commands/node-versions.md`.
//!
//! Every operation is a thin wrapper over machinery that already ships: the
//! resolver (`node_index::resolve_spec` / `resolve_range`), the cache layout
//! (`discovery::node_store_dir`), the downloader (`provision_node`), and the
//! pin-source chain (`discovery::resolve_pin_chain`). No new runtime capability —
//! this is the *explicit* surface over the implicit auto-provision path.
//!
//! Each op takes the store dir / cwd as a parameter (mirroring
//! `discovery::nub_store_node_in`) so the behaviors unit-test against temp dirs
//! without mutating the process environment. The thin `*_default` wrappers bind
//! the real `~/.cache/nub/node` store + the process cwd for the CLI.
//!
//! Output discipline: install *progress* lands on STDERR (stdout stays clean),
//! per the uv-style silent-install convention the engine already follows.
//! Queryable *results* — `ls` rows and the `pin` path — go to STDOUT, so
//! `nub node ls | …` and `$(nub node pin …)` pipe cleanly.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::node_index;
use super::{
    HostTarget, node_binary_path, provision_node, resolve_mirror_base, version_dir_has_node,
};
use crate::node::version::{NodeVersion, VersionPin};
use crate::node::{discovery, startup};

/// The concrete versions currently in `store` (`<store>/<version>/`), each dir
/// name parsed as a version and confirmed to carry a Node binary. Newest first.
fn cached_versions(store: &Path) -> Vec<NodeVersion> {
    let mut versions: Vec<NodeVersion> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let version = entry.file_name().to_str()?.parse::<NodeVersion>().ok()?;
            version_dir_has_node(&entry.path()).then_some(version)
        })
        .collect();
    versions.sort_by(|a, b| b.cmp(a)); // newest first
    versions
}

/// The Node the `cwd` currently resolves to, if any — used to mark `ls` and
/// to guard `uninstall`. `None` when discovery can't resolve (no Node anywhere),
/// which is not an error for these read/remove ops.
///
/// It also covers a `nub.jsonc#nodeExecutable` command that exited non-zero, and
/// swallowing that one is deliberate: the field's fail-closed contract is about
/// which binary RUNS the user's code, and these verbs run none. A broken
/// toolchain leaves the active mark and the active guard unset rather than
/// blocking the store commands reached for to repair it.
///
/// This is the production resolver, hardwired to [`discovery::discover_node`].
/// The `ls` / `uninstall` *cores* take the resolver as a parameter so the
/// active-mark and active-guard paths are testable hermetically (a fake
/// resolver), without mutating the process env to redirect `discover_node`'s
/// real store — in-process `XDG_CACHE_HOME` mutation is an `unsafe` data race
/// here (see `cli.rs`'s note), so we inject instead.
fn resolved_node(cwd: &Path) -> Option<discovery::ResolvedNode> {
    discovery::discover_node(cwd).ok()
}

// ── install ──────────────────────────────────────────────────────────────

/// What `install` did for one spec — surfaced so the CLI can print a tailored
/// line and tests can assert without scraping stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// Already present in nub's cache — no-op.
    AlreadyCached(NodeVersion),
    /// Present on PATH (system / nvm / fnm) but not in nub's cache — reported and
    /// skipped, no download (locked decision #2; `--force` deferred).
    AlreadyOnPath(NodeVersion),
    /// Downloaded + extracted into the cache.
    Installed(NodeVersion),
}

/// Resolve a spec (`22`, `lts`, `22.13.0`, `latest`, …) to a concrete published
/// version against the dist index. An exact `X.Y.Z` is still routed through the
/// index so a typo'd nonexistent version fails fast rather than 404ing mid-download.
fn resolve_to_concrete(spec: &str, store: &Path, host: &HostTarget) -> Result<NodeVersion> {
    let mirror = resolve_mirror_base(host);
    // The index cache lives at the cache root, beside `node/`: the on-demand
    // provisioning path and the alias resolution in discovery read the same file.
    let index = node_index::load_index(store_root_of(store), &mirror)
        .with_context(|| "fetching the Node release index")?;
    node_index::resolve_spec(spec, &index)
        .ok_or_else(|| anyhow::anyhow!("no published Node version matches \"{spec}\""))
}

/// Install one spec into `store`. Decision #2: a version already on PATH but not
/// in nub's cache is reported + skipped (no download). Progress lands on STDERR
/// via `provision_node`.
pub fn install_one(spec: &str, store: &Path, cwd: &Path) -> Result<InstallOutcome> {
    // Fast offline path: an exact `X.Y.Z` that's already cached is a no-op — don't
    // touch the network just to confirm a version we already hold.
    if let Ok(exact) = spec.trim().parse::<NodeVersion>()
        && version_dir_has_node(&store.join(exact.to_string()))
    {
        return in_store(InstallOutcome::AlreadyCached(exact), store);
    }

    let host = HostTarget::detect()
        .ok_or_else(|| anyhow::anyhow!("this host is not a platform nodejs.org publishes"))?;

    let concrete = resolve_to_concrete(spec, store, &host)?;
    install_concrete(concrete, &host, store, cwd, None)
}

/// An install is done once the version starts here. When it can't, the download stays,
/// so that installing what it needs is all that is left to do.
fn in_store(outcome: InstallOutcome, store: &Path) -> Result<InstallOutcome> {
    if let InstallOutcome::AlreadyCached(version) | InstallOutcome::Installed(version) = &outcome
        && let Some(host) = HostTarget::detect()
    {
        let bin = node_binary_path(&store.join(version.to_string()), &host);
        discovery::check_starts(version, &bin, None)?;
    }
    Ok(outcome)
}

/// The install body once a CONCRETE version is known: cache no-op → PATH skip →
/// download. Shared by [`install_one`] (spec → concrete via `resolve_spec`) and
/// [`install_from_pin`]'s range leg (range → concrete via `resolve_range`).
fn install_concrete(
    concrete: NodeVersion,
    host: &HostTarget,
    store: &Path,
    cwd: &Path,
    resolved_from: Option<&str>,
) -> Result<InstallOutcome> {
    // Already in nub's cache → no-op.
    if version_dir_has_node(&store.join(concrete.to_string())) {
        return in_store(InstallOutcome::AlreadyCached(concrete), store);
    }

    // Already available on PATH (system / nvm) at the exact version → skip + report.
    // An Err — including a `nodeExecutable` command that failed — costs only this
    // shortcut. `nub node install <v>` explicitly asks for <v> in the store, and
    // is the command that repairs an unbootstrapped machine, so a toolchain that
    // cannot answer must not block it; installing changes nothing about which
    // binary runs the user's code, which is what the field governs.
    if let Ok(node) = discovery::discover_node(cwd)
        && node.version == concrete
    {
        return Ok(InstallOutcome::AlreadyOnPath(concrete));
    }
    // Also catch the case where the resolver wouldn't pick it (no pin) but some
    // PATH node happens to be exactly this version — a direct shell probe.
    if let Some(v) = path_node_version()
        && v == concrete
    {
        return Ok(InstallOutcome::AlreadyOnPath(concrete));
    }

    provision_node(&concrete, host, store_root_of(store), resolved_from)
        .with_context(|| format!("installing Node {concrete}"))?;
    in_store(InstallOutcome::Installed(concrete), store)
}

/// `provision_node` takes the cache *root* (it appends `node/` itself), whereas
/// the command group threads the `node/` store dir directly. Recover the root.
fn store_root_of(store: &Path) -> &Path {
    store.parent().unwrap_or(store)
}

/// The version of the `node` on PATH, with nub's own shims stepped over. A shim
/// answers `--version` with the working directory's pin, and downloads that
/// version first when it is not installed. `None` if no node is found or it
/// doesn't report a version.
fn path_node_version() -> Option<NodeVersion> {
    discovery::discover_shell_node()
        .ok()
        .map(|node| node.version)
}

/// Bare `nub node install`: resolve the project pin through the FULL chain —
/// `devEngines.runtime` (#1) → `.node-version` (#2) → `.nvmrc` (#3) →
/// `.tool-versions` (#4) → `engines.node` (#5), the same `resolve_pin_chain` the
/// run path uses, so the version installed is the version a run would resolve
/// (never the pin-file version when `devEngines.runtime` outranks it). Errors
/// clearly when there's no pin to install; chain warnings (onFail:warn, unusable
/// specs) land on stderr here since this entry point resolves the chain itself.
pub fn install_from_pin(store: &Path, cwd: &Path) -> Result<InstallOutcome> {
    let chain = discovery::resolve_pin_chain(cwd)?;
    for warning in &chain.warnings {
        eprintln!("{warning}");
    }
    let Some((raw, pin, source)) = chain.pin else {
        bail!(
            "nub node install: no version given and no Node pin (devEngines.runtime, \
             .node-version, .nvmrc, .tool-versions, or engines.node) found in this project"
        );
    };
    match &pin {
        // A range pin (devEngines.runtime / engines.node) resolves to the newest
        // published version satisfying it that starts here, as it does on a run —
        // resolve_spec only knows the nvm grammar.
        VersionPin::Range(alternatives) => {
            let host = HostTarget::detect().ok_or_else(|| {
                anyhow::anyhow!("this host is not a platform nodejs.org publishes")
            })?;
            let mirror = resolve_mirror_base(&host);
            let index = node_index::load_index(store_root_of(store), &mirror)
                .with_context(|| "fetching the Node release index")?;
            let resolve = |index: &[_]| node_index::resolve_range(alternatives, index);
            let choice = node_index::newest_that_starts(&index, startup::lacked_library, resolve)
                .ok_or_else(|| {
                anyhow::anyhow!("no published Node version satisfies \"{raw}\" (from {source})")
            })?;
            let resolved_from = format!("{source}{}", choice.note());
            install_concrete(choice.version, &host, store, cwd, Some(&resolved_from))
        }
        _ => install_one(&raw, store, cwd),
    }
}

// ── ls ───────────────────────────────────────────────────────────────────

/// One `ls` row: a cached version + whether the cwd currently resolves to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsEntry {
    pub version: NodeVersion,
    pub active: bool,
}

/// List the versions in nub's cache, newest first, marking the cwd-resolved one
/// — but ONLY when that version is itself cached (the `→` means "this cached one
/// is what would run here", not "something on PATH would run"). Cache-only:
/// never scans nvm / system.
pub fn ls(store: &Path, cwd: &Path) -> Vec<LsEntry> {
    ls_with(store, resolved_node(cwd).map(|node| node.version))
}

/// `ls` core, parameterized over the resolved version so the active-marking
/// contract is testable without touching `discover_node`'s real store.
fn ls_with(store: &Path, active: Option<NodeVersion>) -> Vec<LsEntry> {
    cached_versions(store)
        .into_iter()
        .map(|version| {
            let active = active.as_ref() == Some(&version);
            LsEntry { version, active }
        })
        .collect()
}

// ── uninstall ────────────────────────────────────────────────────────────

/// Remove `version` from nub's cache. `version` is the literal spec the user
/// typed; it must name a concrete cached version (`X.Y.Z`). Errors when the
/// version isn't cached, or when the binary the cwd runs lives in it: a pinned
/// store hit, or a cached version whose `bin` is on PATH (`setup-node` puts one
/// there). The test is the binary's location, not its version, so a same-version
/// Node elsewhere on PATH does not protect a copy nothing runs.
///
/// The unpinned fallback to the newest cached version is not guarded. Every
/// unpinned directory resolves to it, so the guard's remedy could not be
/// followed; removing it moves the next unpinned run to the next cached version,
/// or to a download of the latest.
pub fn uninstall(version_spec: &str, store: &Path, cwd: &Path) -> Result<NodeVersion> {
    let live = resolved_node(cwd).filter(|node| !node.cache_fallback);
    uninstall_with(
        version_spec,
        store,
        live.as_ref().map(|node| node.path.as_std_path()),
    )
}

/// `uninstall` core, parameterized over the live binary so the guard is
/// testable without touching `discover_node`'s real store.
fn uninstall_with(version_spec: &str, store: &Path, live: Option<&Path>) -> Result<NodeVersion> {
    let version: NodeVersion = version_spec.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "nub node uninstall takes a concrete version (e.g. 22.13.0), got \"{version_spec}\""
        )
    })?;

    let dir = store.join(version.to_string());
    if !version_dir_has_node(&dir) {
        bail!("Node {version} is not in nub's cache (nothing to uninstall)");
    }

    if let Some(live) = live
        && let (Ok(live_real), Ok(dir_real)) = (live.canonicalize(), dir.canonicalize())
        && live_real.starts_with(&dir_real)
    {
        bail!(
            "Node {version} is the version this directory currently resolves to ({}) — \
             change the pin, take it off PATH, or cd elsewhere before uninstalling it",
            live.display()
        );
    }

    std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    Ok(version)
}

// ── pin ──────────────────────────────────────────────────────────────────

/// Where a `pin` landed: the absolute file written + the literal spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinResult {
    pub path: PathBuf,
    pub spec: String,
}

/// Resolve the directory `pin` writes into:
///   1. workspace root (a `package.json#workspaces` / `pnpm-workspace.yaml` root
///      above the cwd) — Node version is repo-wide;
///   2. else the nearest `package.json` dir (the project boundary);
///   3. else the cwd (loose scripts).
fn pin_target_dir(cwd: &Path) -> PathBuf {
    match crate::workspace::detect::detect_project(cwd) {
        Some(project) => project.workspace_root.unwrap_or(project.root),
        None => cwd.to_path_buf(),
    }
}

/// Decision #1: edit the pin file that already exists. If the target dir has a
/// `.nvmrc` but NO `.node-version`, update the `.nvmrc` in place (don't drop a
/// `.node-version` that would silently shadow it). Otherwise write/update
/// `.node-version` (the tool-agnostic standard).
fn pin_target_file(dir: &Path) -> PathBuf {
    let node_version = dir.join(".node-version");
    let nvmrc = dir.join(".nvmrc");
    if !node_version.exists() && nvmrc.exists() {
        nvmrc
    } else {
        node_version
    }
}

/// Write `spec` as the project's pin. Decision #3: blind/offline — no network
/// validation; only obviously-malformed input is rejected. Returns the absolute
/// path written (the CLI prints it).
pub fn pin(spec: &str, cwd: &Path) -> Result<PinResult> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("nub node pin requires a version (e.g. 22, lts, 22.13.0)");
    }

    let dir = pin_target_dir(cwd);
    // `devEngines.runtime` outranks every pin file, so writing `.node-version`
    // beside a node entry there would change nothing the next run resolves.
    // Edit the entry the chain actually reads instead.
    if dev_engines_node_entry(&dir.join("package.json")) {
        return pin_dev_engines(spec, cwd);
    }

    // Reject only obvious garbage — a pin legitimately holds aliases (`lts`, `22`),
    // so anything that parses as a VersionPin is accepted without a network check.
    if spec.parse::<VersionPin>().is_err() {
        bail!("nub node pin: \"{spec}\" is not a valid Node version or alias");
    }

    let file = pin_target_file(&dir);
    std::fs::write(&file, format!("{spec}\n"))
        .with_context(|| format!("writing {}", file.display()))?;

    let path = std::fs::canonicalize(&file).unwrap_or(file);
    Ok(PinResult {
        path,
        spec: spec.to_string(),
    })
}

/// Whether `manifest`'s `devEngines.runtime` (object or array form) carries an
/// entry named `node`. An unreadable or non-JSON manifest counts as no entry, so
/// `pin` falls back to the pin file rather than failing on someone else's syntax.
fn dev_engines_node_entry(manifest: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(manifest) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(crate::strip_utf8_bom(&raw)) else {
        return false;
    };
    match json.get("devEngines").and_then(|d| d.get("runtime")) {
        Some(serde_json::Value::Array(items)) => items.iter().any(is_node_entry),
        Some(entry) => is_node_entry(entry),
        None => false,
    }
}

fn is_node_entry(entry: &serde_json::Value) -> bool {
    entry.get("name").and_then(|n| n.as_str()) == Some("node")
}

/// Set the `version` of the `node` entry in `devEngines.runtime`, through the
/// same format-preserving, atomic manifest writer `nub pm` pins use. The field
/// takes the `engines.node` grammar, so a range is accepted; an nvm alias is not
/// (npm rejects `devEngines.runtime` versions like `lts`).
fn pin_dev_engines(spec: &str, cwd: &Path) -> Result<PinResult> {
    match VersionPin::parse_allowing_ranges(spec) {
        Ok(VersionPin::Alias(_)) => bail!(
            "nub node pin: \"{spec}\" is an alias, and this project pins Node in \
             package.json#devEngines.runtime, which takes a version or range (e.g. 24, ^24, 24.11.0)"
        ),
        Ok(_) => {}
        Err(_) => bail!("nub node pin: \"{spec}\" is not a valid Node version or range"),
    }
    let Some(spec) = node_semver_range(spec) else {
        bail!("nub node pin: {}", untranslatable(spec));
    };
    let spec = spec.as_str();
    let path = crate::pm::resolve::edit_root_manifest(cwd, |obj| {
        let Some(runtime) = obj.get_mut("devEngines").and_then(|d| d.get_mut("runtime")) else {
            return;
        };
        let entry = match runtime {
            serde_json::Value::Array(items) => items.iter_mut().find(|e| is_node_entry(e)),
            entry => Some(entry).filter(|e| is_node_entry(e)),
        };
        if let Some(serde_json::Value::Object(entry)) = entry {
            entry.insert(
                "version".to_string(),
                serde_json::Value::String(spec.to_string()),
            );
        }
    })?;
    Ok(PinResult {
        path,
        spec: spec.to_string(),
    })
}

/// Spell a range the way node-semver does, which is what npm checks
/// `devEngines` with. The parser behind [`VersionPin::parse_allowing_ranges`]
/// also takes Cargo's form, comparators joined by commas (`>=22, <25`), which
/// node-semver rejects outright (npm then fails every command with
/// `EBADDEVENGINES`). Each comma-joined alternative is rewritten comparator by
/// comparator: the comma becomes a space, and an operator-less version gains the
/// caret Cargo gives it (node-semver would read `24.0.0` as exactly 24.0.0).
/// Alternatives without a comma, and specs without one, are kept as typed.
///
/// `None` for a comparator with a prerelease or build part, and when the rewrite
/// would not admit the same versions, so the caller refuses rather than write a
/// pin that means something else.
fn node_semver_range(spec: &str) -> Option<String> {
    if !spec.contains(',') {
        return Some(spec.to_string());
    }
    // Prerelease and build parts don't carry over safely (`rc.x` isn't a
    // wildcard, and the check below samples releases only): refuse them.
    let (rewritten, suffixed) = comma_to_spaces(spec)?;
    if suffixed {
        return None;
    }
    let original = VersionPin::parse_allowing_ranges(spec).ok()?;
    let reread = VersionPin::parse_allowing_ranges(&rewritten).ok()?;
    same_matches(&original, &reread, spec).then_some(rewritten)
}

/// The comparator-by-comparator rewrite behind [`node_semver_range`], with no
/// safety checks, and whether any rewritten comparator had a prerelease or
/// build part. `None` only for a comparator it can't take apart.
fn comma_to_spaces(spec: &str) -> Option<(String, bool)> {
    let mut suffixed = false;
    let mut alternatives = Vec::new();
    for alt in spec.split("||") {
        if !alt.contains(',') {
            alternatives.push(alt.split_whitespace().collect::<Vec<_>>().join(" "));
            continue;
        }
        let mut comparators = Vec::new();
        for comparator in alt.split(',') {
            let comparator: String = comparator.split_whitespace().collect();
            let op_len = comparator
                .find(|c: char| !matches!(c, '>' | '<' | '=' | '^' | '~'))
                .unwrap_or(comparator.len());
            let (op, version) = comparator.split_at(op_len);
            if version.is_empty() {
                return None;
            }
            let numbers = version.split(['-', '+']).next().unwrap_or(version);
            suffixed |= numbers.len() != version.len();
            // A wildcard (`24.22.x`, `*`) means the same bare in both grammars.
            let wildcard = numbers
                .split('.')
                .any(|part| matches!(part, "*" | "x" | "X"));
            let op = match op {
                "" if wildcard => "",
                "" => "^",
                ">" | ">=" | "<" | "<=" | "=" | "^" | "~" => op,
                _ => return None,
            };
            comparators.push(format!("{op}{version}"));
        }
        alternatives.push(comparators.join(" "));
    }
    Some((alternatives.join(" || "), suffixed))
}

/// Why [`node_semver_range`] refused `spec`. A concrete spelling is offered only
/// for build metadata, and only when the spec without it passes the same
/// translation and match check a pin would; every other refusal (prereleases
/// included) gets the rule alone, since an unchecked rewrite can read differently
/// in npm. Swapping commas for spaces alone isn't the rule: it drops the caret
/// an operator-less version has in the comma form.
fn untranslatable(spec: &str) -> String {
    let shown = spec.escape_debug();
    let mut without_build = String::new();
    let mut in_build = false;
    for c in spec.chars() {
        in_build = match c {
            '+' => true,
            ',' | '|' => false,
            c if c.is_whitespace() => false,
            _ => in_build,
        };
        if !in_build {
            without_build.push(c);
        }
    }
    if without_build != spec
        && let Some(rewritten) = node_semver_range(&without_build)
    {
        return format!(
            "\"{shown}\" has build metadata, which the range syntax npm reads devEngines \
             with can't carry; write it without the build part as `{rewritten}`"
        );
    }
    format!(
        "\"{shown}\" can't be rewritten for the range syntax npm reads devEngines with; \
         write each comparator with an explicit operator, separated by spaces"
    )
}

/// Whether two requirements admit the same release versions. Comparators only
/// change their answer at a number the spec names or the one after it, so every
/// combination of those numbers (each with its neighbours, plus 0 and a large
/// value) covers each region the two could disagree in. Structural equality
/// isn't enough: Cargo's `semver` keeps `24.22.x` and `=24.22.x` as different
/// shapes that match the same versions.
fn same_matches(a: &VersionPin, b: &VersionPin, spec: &str) -> bool {
    let mut points = std::collections::BTreeSet::from([0u64, 1, 9999]);
    for n in spec
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|t| t.parse::<u64>().ok())
    {
        points.extend([n.saturating_sub(1), n, n.saturating_add(1)]);
    }
    points.iter().all(|major| {
        points.iter().all(|minor| {
            points.iter().all(|patch| {
                let v = NodeVersion(semver::Version::new(*major, *minor, *patch));
                v.satisfies(a) == v.satisfies(b)
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique temp dir under the system temp root (NOT under $HOME, so the
    /// pin walk-up can't escape into a stray ancestor pin/package.json). Mirrors
    /// discovery.rs's `resolution_tmpdir`.
    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nub-manage-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Plant a fake installed Node at `<store>/<version>/bin/node` so the store
    /// ops see it as cached, without a download. Mirrors discovery.rs's pattern.
    fn plant(store: &Path, version: &str) {
        let bin = store.join(version).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("node"), "").unwrap();
    }

    #[test]
    fn ls_lists_newest_first_and_is_cache_only() {
        let store = tmpdir("ls-store");
        for v in ["20.11.0", "22.15.0", "22.13.0"] {
            plant(&store, v);
        }
        // A bare dir with no binary, and a non-version dir, are both ignored.
        std::fs::create_dir_all(store.join("18.19.0")).unwrap(); // no bin/node
        std::fs::create_dir_all(store.join("not-a-version")).unwrap();

        // cwd with no pin and no resolvable cached version → nothing marked active.
        let cwd = tmpdir("ls-cwd");
        let entries = ls(&store, &cwd);
        let versions: Vec<_> = entries.iter().map(|e| e.version.to_string()).collect();
        assert_eq!(
            versions,
            vec!["22.15.0", "22.13.0", "20.11.0"],
            "newest-first, binary-less + non-version dirs excluded"
        );
        assert!(
            entries.iter().all(|e| !e.active),
            "no version is marked active when nothing resolves to a cached one"
        );
    }

    #[test]
    fn ls_marks_active_only_when_the_resolved_version_is_cached() {
        // The active mark lands on exactly the resolved row when that version is
        // cached, and on nothing when the resolved version isn't in the store.
        // We exercise the real marking logic via `ls_with`, injecting the resolver
        // result directly — `discover_node`'s store can't be redirected without an
        // unsafe in-process XDG_CACHE_HOME mutation (a data race against parallel
        // tests), so the core is parameterized over the resolved version instead.
        let store = tmpdir("active-store");
        plant(&store, "22.13.0");
        plant(&store, "20.11.0");

        // Resolves to a cached version → exactly that row is active.
        let entries = ls_with(&store, Some(NodeVersion::new(22, 13, 0)));
        let active: Vec<_> = entries
            .iter()
            .filter(|e| e.active)
            .map(|e| e.version.to_string())
            .collect();
        assert_eq!(
            active,
            vec!["22.13.0"],
            "only the resolved cached row is active"
        );

        // Resolves to a version that is NOT cached → nothing is marked (cache-only).
        let off_cache = ls_with(&store, Some(NodeVersion::new(18, 19, 0)));
        assert!(
            off_cache.iter().all(|e| !e.active),
            "an off-cache resolved version marks no row (→ means a cached version runs here)"
        );

        // No resolution at all → nothing is marked.
        let none = ls_with(&store, None);
        assert!(none.iter().all(|e| !e.active), "no resolution marks no row");
    }

    #[test]
    fn uninstall_removes_a_cached_version() {
        let store = tmpdir("uninstall-store");
        plant(&store, "22.13.0");
        plant(&store, "20.11.0");
        // cwd has no pin → won't resolve to either of these specific versions in
        // a way that guards them (the guard is exact-version match).
        let cwd = tmpdir("uninstall-cwd");

        let removed = uninstall("22.13.0", &store, &cwd).expect("removes the cached version");
        assert_eq!(removed, NodeVersion::new(22, 13, 0));
        assert!(
            !store.join("22.13.0").exists(),
            "the version dir is gone after uninstall"
        );
        assert!(store.join("20.11.0").exists(), "siblings are untouched");
    }

    #[test]
    fn uninstall_errors_when_not_cached() {
        let store = tmpdir("uninstall-missing-store");
        let cwd = tmpdir("uninstall-missing-cwd");
        let err = uninstall("22.13.0", &store, &cwd).unwrap_err().to_string();
        assert!(
            err.contains("not in nub's cache"),
            "names the missing-from-cache reason: {err}"
        );
    }

    #[test]
    fn uninstall_guards_the_active_version() {
        // The cached version whose binary the cwd runs cannot be uninstalled.
        // Driven deterministically through `uninstall_with` with the live binary
        // injected — no dependency on an ambient PATH node, so the guard is
        // exercised on a no-node CI leg too (the old form silently passed there).
        let store = tmpdir("guard-store");
        let active = NodeVersion::new(22, 13, 0);
        plant(&store, &active.to_string());
        let cached = store.join(active.to_string()).join("bin").join("node");

        let err = uninstall_with(&active.to_string(), &store, Some(&cached))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("currently resolves to"),
            "the active-version guard fires with a clear message: {err}"
        );
        assert!(cached.is_file(), "the guarded version is NOT removed");

        // The same version running from outside the store leaves this copy unused.
        let elsewhere = tmpdir("guard-elsewhere");
        plant(&elsewhere, &active.to_string());
        let other = elsewhere.join(active.to_string()).join("bin").join("node");
        uninstall_with(&active.to_string(), &store, Some(&other)).expect("an unused copy goes");
        assert!(!cached.exists());
    }

    #[test]
    fn pin_writes_node_version_in_nearest_package_json_dir() {
        // A project (package.json, no workspaces) nested below cwd's actual dir:
        // pin from a subdir writes at the project root, not the subdir.
        let root = tmpdir("pin-proj");
        std::fs::write(root.join("package.json"), r#"{"name":"app"}"#).unwrap();
        let sub = root.join("src");
        std::fs::create_dir_all(&sub).unwrap();

        let result = pin("22", &sub).expect("pin writes");
        assert_eq!(result.spec, "22");
        assert_eq!(
            result.path.file_name().unwrap(),
            ".node-version",
            "writes the tool-agnostic .node-version by default"
        );
        let written = std::fs::read_to_string(root.join(".node-version")).unwrap();
        assert_eq!(written, "22\n", "writes the literal spec verbatim");
        assert!(
            !sub.join(".node-version").exists(),
            "does not drop an orphan pin in the cwd subdir"
        );
    }

    #[test]
    fn pin_writes_at_workspace_root_not_a_member() {
        // workspaces root above; pin from a member dir lands at the root.
        let root = tmpdir("pin-ws");
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"mono","workspaces":["packages/*"]}"#,
        )
        .unwrap();
        let member = root.join("packages").join("api");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("package.json"), r#"{"name":"api"}"#).unwrap();

        let result = pin("lts", &member).expect("pin writes");
        assert_eq!(
            std::fs::canonicalize(root.join(".node-version")).unwrap(),
            result.path,
            "the pin lands at the workspace root, governing all members"
        );
        assert!(
            !member.join(".node-version").exists(),
            "no per-member pin is written"
        );
    }

    #[test]
    fn pin_edits_an_existing_nvmrc_in_place() {
        // Decision #1: when only .nvmrc exists, update it in place rather than
        // dropping a shadowing .node-version.
        let root = tmpdir("pin-nvmrc");
        std::fs::write(root.join("package.json"), r#"{"name":"app"}"#).unwrap();
        std::fs::write(root.join(".nvmrc"), "18.19.0\n").unwrap();

        let result = pin("22.13.0", &root).expect("pin writes");
        assert_eq!(
            result.path.file_name().unwrap(),
            ".nvmrc",
            "updates the existing .nvmrc rather than shadowing it"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".nvmrc")).unwrap(),
            "22.13.0\n"
        );
        assert!(
            !root.join(".node-version").exists(),
            "no shadowing .node-version is created"
        );
    }

    #[test]
    fn pin_updates_the_dev_engines_node_entry_it_would_otherwise_lose_to() {
        // devEngines.runtime outranks every pin file, so pin edits its node entry
        // (object and array forms) instead of writing a .node-version that the
        // next run would ignore.
        let root = tmpdir("pin-devengines");
        std::fs::write(
            root.join("package.json"),
            "{\n\t\"devEngines\": {\n\t\t\"runtime\": {\"name\": \"node\", \"version\": \"22.14.0\"}\n\t}\n}\n",
        )
        .unwrap();
        let result = pin("^24", &root).expect("pin writes");
        assert_eq!(result.path.file_name().unwrap(), "package.json");
        let written = std::fs::read_to_string(root.join("package.json")).unwrap();
        assert!(
            written.contains("\t\"devEngines\""),
            "tab indent kept: {written}"
        );
        let json: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(json["devEngines"]["runtime"]["version"], "^24");
        assert!(!root.join(".node-version").exists());
        let (_, _, source) = discovery::resolve_pin_chain(&root).unwrap().pin.unwrap();
        assert_eq!(source, "package.json#devEngines.runtime");

        std::fs::write(
            root.join("package.json"),
            r#"{"devEngines":{"runtime":[{"name":"bun","version":"^1"},{"name":"node","version":"20.x"}]}}"#,
        )
        .unwrap();
        pin("24.11.0", &root).expect("pin writes the array form");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(
            json["devEngines"]["runtime"][0]["version"], "^1",
            "bun untouched"
        );
        assert_eq!(json["devEngines"]["runtime"][1]["version"], "24.11.0");

        // npm reads the field with node-semver, which has no comma between bounds.
        let result = pin(">=22, <25", &root).expect("pin writes");
        assert_eq!(result.spec, ">=22 <25");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(json["devEngines"]["runtime"][1]["version"], ">=22 <25");

        let before = std::fs::read_to_string(root.join("package.json")).unwrap();
        // A tab separates comparators too; dropping the build part keeps `<24`.
        let err = pin(">=22.0.0+local\t<24 || 26.0.0+local, <27", &root).expect_err("refused");
        assert!(
            err.to_string()
                .ends_with("as `>=22.0.0 <24 || ^26.0.0 <27`"),
            "{err}"
        );
        // A prerelease gets the rule, not a rewrite npm could read differently.
        let err = pin("<=27, >=27.0.0-rc.1", &root).expect_err("refused");
        assert!(
            err.to_string().contains("explicit operator") && !err.to_string().contains('`'),
            "{err}"
        );
        let err = pin("24.0.0+local, <25", &root).expect_err("build metadata is refused");
        assert!(
            err.to_string()
                .contains("write it without the build part as `^24.0.0 <25`"),
            "the message spells out the rewrite, caret included: {err}"
        );
        pin("27.0.0-rc.x, <27.0.0", &root).expect_err("a prerelease comma range is refused");
        assert_eq!(
            std::fs::read_to_string(root.join("package.json")).unwrap(),
            before,
            "a refused pin leaves the manifest alone"
        );

        let err = pin("lts", &root).expect_err("devEngines takes no aliases");
        assert!(err.to_string().contains("alias"), "{err}");
    }

    #[test]
    fn comma_ranges_are_rewritten_to_what_npm_reads_the_same_way() {
        // npm checks devEngines with its `semver` package. Each rewrite must keep
        // the exact set of versions Nub matched before, and npm must agree with it.
        let cases = [
            (">=22, <25", ">=22 <25"),
            ("24.0.0, <25", "^24.0.0 <25"),
            ("22.14, <23 || >=24, <25", "^22.14 <23 || >=24 <25"),
            ("~22.1, >22.1.3 || 26", "~22.1 >22.1.3 || 26"),
            ("24.22.x, <25", "24.22.x <25"),
            (">=22, <=24", ">=22 <=24"),
        ];
        let versions = [
            "20.19.0", "22.0.0", "22.1.2", "22.1.4", "22.14.0", "22.23.5", "24.0.0", "24.22.1",
            "24.23.0", "25.0.0", "26.13.1",
        ];
        for (comma, expected) in cases {
            let rewritten = node_semver_range(comma).expect("translatable");
            assert_eq!(rewritten, expected);
            let before = VersionPin::parse_allowing_ranges(comma).unwrap();
            let after = VersionPin::parse_allowing_ranges(&rewritten).unwrap();
            let npm = aube_semver::Range::parse(&rewritten).expect("npm reads it");
            for v in versions {
                let nub = v.parse::<NodeVersion>().unwrap();
                let matched = nub.satisfies(&before);
                assert_eq!(
                    nub.satisfies(&after),
                    matched,
                    "{comma} → {rewritten} at {v}"
                );
                assert_eq!(npm.satisfies_str(v), matched, "npm on {rewritten} at {v}");
            }
        }

        // Prerelease and build parts are refused rather than translated.
        assert_eq!(node_semver_range("27.0.0-rc.x, <27.0.0"), None);
        assert_eq!(
            node_semver_range(">=22.0.0+18446744073709551615, <25"),
            None
        );

        // A dotted wildcard stays one: a caret would widen it to 24.23.0.
        let wildcard = VersionPin::parse_allowing_ranges("24.22.x <25").unwrap();
        assert!(
            "24.22.1"
                .parse::<NodeVersion>()
                .unwrap()
                .satisfies(&wildcard)
        );
        assert!(
            !"24.23.0"
                .parse::<NodeVersion>()
                .unwrap()
                .satisfies(&wildcard)
        );
    }

    #[test]
    fn pin_prefers_node_version_when_both_files_exist() {
        // With both present, .node-version wins (precedence #1) — update it, leave
        // .nvmrc alone (don't touch the lower-precedence file).
        let root = tmpdir("pin-both");
        std::fs::write(root.join("package.json"), r#"{"name":"app"}"#).unwrap();
        std::fs::write(root.join(".node-version"), "18.19.0\n").unwrap();
        std::fs::write(root.join(".nvmrc"), "16.0.0\n").unwrap();

        let result = pin("22", &root).expect("pin writes");
        assert_eq!(result.path.file_name().unwrap(), ".node-version");
        assert_eq!(
            std::fs::read_to_string(root.join(".node-version")).unwrap(),
            "22\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".nvmrc")).unwrap(),
            "16.0.0\n",
            "the lower-precedence .nvmrc is left untouched"
        );
    }

    #[test]
    fn pin_rejects_obvious_garbage_but_accepts_aliases() {
        let root = tmpdir("pin-garbage");
        std::fs::write(root.join("package.json"), r#"{"name":"app"}"#).unwrap();
        assert!(
            pin("not a version!!", &root).is_err(),
            "garbage is rejected"
        );
        // Aliases + bare majors are valid pins (blind/offline — no network check).
        assert!(pin("lts", &root).is_ok());
        assert!(pin("22", &root).is_ok());
        assert!(pin("lts/iron", &root).is_ok());
    }

    #[test]
    fn install_of_a_cached_version_is_an_offline_no_op() {
        // The exact-spec fast path (install_one's first branch) short-circuits to
        // AlreadyCached *before* HostTarget::detect / any network — so reinstalling
        // an exact version already in the cache is an offline no-op. This is the
        // committed reinstall contract and the highest-value install coverage.
        let store = tmpdir("cached-noop-store");
        plant(&store, "22.13.0");
        let cwd = tmpdir("cached-noop-cwd");

        let outcome = install_one("22.13.0", &store, &cwd).expect("offline cache hit");
        assert_eq!(
            outcome,
            InstallOutcome::AlreadyCached(NodeVersion::new(22, 13, 0)),
            "an exact version already cached is a no-op, resolved without the network"
        );
        // NOTE: the AlreadyOnPath skip (a version on PATH but not cached) needs a
        // real `node --version` matching a planted spec, which isn't hermetic — it's
        // left to the #[ignore]d install_real_node_then_cache_hit integration test.
    }

    #[test]
    fn install_from_pin_errors_when_no_pin_present() {
        // Bare `nub node install` with no pin source up-tree errors before any
        // network — a pure walk-up. tmpdir() lives under the system temp root,
        // not $HOME, so the walk-up can't escape into a stray ancestor pin.
        let store = tmpdir("pinless-store");
        let cwd = tmpdir("pinless-cwd");

        let err = install_from_pin(&store, &cwd).unwrap_err().to_string();
        assert!(
            err.contains("devEngines.runtime") && err.contains(".node-version"),
            "names the pin sources it looked for, for bare `nub node install`: {err}"
        );
    }

    #[test]
    fn install_from_pin_honors_dev_engines_runtime_over_the_pin_file() {
        // Bare `nub node install` must install what a RUN would resolve: the
        // devEngines.runtime pin (#1), not the .node-version (#2) it outranks.
        // Hermetic: the devEngines version is already cached, so the exact-spec
        // fast path answers offline — were the pin file consulted instead, the
        // outcome would name 20.11.0 (also planted, to make the failure loud).
        let store = tmpdir("dev-pin-store");
        plant(&store, "22.13.0");
        plant(&store, "20.11.0");
        let cwd = tmpdir("dev-pin-cwd");
        std::fs::write(
            cwd.join("package.json"),
            r#"{"devEngines":{"runtime":{"name":"node","version":"22.13.0"}}}"#,
        )
        .unwrap();
        std::fs::write(cwd.join(".node-version"), "20.11.0\n").unwrap();

        let outcome = install_from_pin(&store, &cwd).expect("an offline cache hit");
        assert_eq!(
            outcome,
            InstallOutcome::AlreadyCached(NodeVersion::new(22, 13, 0)),
            "bare install must provision the devEngines.runtime version, not the pin file's"
        );
    }

    /// Real-network: bare-spec `install_one` downloads a real Node into a temp
    /// store, then a second call is a cache hit. `#[ignore]` — network + ~25MB.
    ///   cargo test -p nub-core --lib version_management::manage::tests::install_real -- --ignored
    #[test]
    #[ignore = "network: installs a real Node (~25MB) into a temp store"]
    fn install_real_node_then_cache_hit() {
        let store = tmpdir("install-real"); // the `node/` store dir
        let cwd = tmpdir("install-real-cwd");

        let first = install_one("22.13.0", &store, &cwd).expect("install");
        match first {
            InstallOutcome::Installed(v) | InstallOutcome::AlreadyOnPath(v) => {
                assert_eq!(v, NodeVersion::new(22, 13, 0));
            }
            other => panic!("expected an install or PATH-skip, got {other:?}"),
        }

        // If it actually downloaded, the dir is now present and the second call is
        // a cache hit. (If the host already had 22.13.0 on PATH it was skipped —
        // then plant it so the cache-hit assertion is still meaningful.)
        if !store.join("22.13.0").join("bin").join("node").is_file() {
            plant(&store, "22.13.0");
        }
        let second = install_one("22.13.0", &store, &cwd).expect("cache hit");
        assert_eq!(
            second,
            InstallOutcome::AlreadyCached(NodeVersion::new(22, 13, 0)),
            "a second install of a cached version is a no-op cache hit"
        );
        let _ = std::fs::remove_dir_all(&store);
    }
}
