//! `aube ignored-builds` — print packages whose lifecycle scripts were
//! skipped by the `pnpm.allowBuilds` allowlist.
//!
//! Walks the lockfile and reports any package that declares a
//! `preinstall` / `install` / `postinstall` script but isn't explicitly
//! allowed by the current `BuildPolicy`. Registry packages are classified
//! from their stored `package.json` in the global store; source-backed
//! (`file:`/tarball/git/…) packages, which have no store index, are taken
//! from the install-recorded unreviewed set instead (see [`collect_ignored`]).
//! Shared with `approve-builds`, which re-uses `collect_ignored` to drive
//! its interactive picker.
//!
//! A pure read of project state — no network, no project-file writes, no
//! project lock (the install-state read may lazily migrate its own
//! on-disk format, an internal, idempotent housekeeping write).

use miette::{Context, IntoDiagnostic};
use std::collections::{BTreeMap, BTreeSet};

pub const AFTER_LONG_HELP: &str = "\
Examples:

  $ aube ignored-builds
  The following builds were ignored during install:
    esbuild@0.20.2
    puppeteer@22.8.0

  # When nothing was skipped
  $ aube ignored-builds
  No ignored builds.

  # Approve them for this project
  $ aube approve-builds
";

#[derive(Debug, usage_rs::Args)]
pub struct IgnoredBuildsArgs {
    /// Operate on globally-installed packages instead of the current project.
    #[usage(short = 'g', long)]
    pub global: bool,
}

pub async fn run(args: IgnoredBuildsArgs) -> miette::Result<()> {
    if args.global {
        return run_global();
    }

    let cwd = super::lockfile_project_dir(&crate::dirs::project_or_workspace_root()?);
    let ignored = collect_ignored(&cwd)?;

    if ignored.is_empty() {
        println!("No ignored builds.");
        return Ok(());
    }

    println!("The following builds were ignored during install:");
    for entry in &ignored {
        print_entry_line("  ", entry);
    }
    Ok(())
}

/// Render one `IgnoredEntry` to stdout: `<indent><name>@<version>`,
/// followed by `<indent>  ⚠ <hook>: <description>` lines for each
/// content-sniff match against the package's lifecycle scripts.
fn print_entry_line(indent: &str, entry: &IgnoredEntry) {
    println!("{indent}{}", entry.display_spec());
    for sus in &entry.suspicions {
        println!("{indent}  ⚠ {} — {}", sus.hook, sus.kind.description());
    }
}

fn run_global() -> miette::Result<()> {
    let layout = super::global::GlobalLayout::resolve()?;
    let mut installs = super::global::scan_packages(&layout.pkg_dir);
    installs.sort_by(|a, b| a.install_dir.cmp(&b.install_dir));

    let mut printed = false;
    let mut seen = std::collections::BTreeSet::new();
    for info in installs {
        if !seen.insert(info.install_dir.clone()) {
            continue;
        }
        let ignored = collect_ignored(&info.install_dir)?;
        if ignored.is_empty() {
            continue;
        }
        if !printed {
            println!("The following global builds were ignored during install:");
            printed = true;
        }
        println!(
            "  {} ({})",
            info.aliases.join(", "),
            info.install_dir.display()
        );
        for entry in &ignored {
            print_entry_line("    ", entry);
        }
    }

    if !printed {
        println!("No ignored builds.");
    }
    Ok(())
}

/// One package whose lifecycle scripts were skipped because it was not
/// allowed by the current `BuildPolicy`. `name` is the pnpm package name,
/// `version` is the resolved version from the lockfile. `approval_key` is
/// the `allowBuilds` entry that authorizes the build: the bare package
/// name for registry packages, but the source key (`name@file:…`,
/// `name@<git-url>#<sha>`, …) for source-backed packages, which a bare
/// name must never approve. `suspicions` is the result of running the
/// content-sniff against the stored manifest's lifecycle script bodies —
/// empty when the scripts look clean, populated when one or more
/// dangerous-shape heuristics fired. Used by the `approve-builds` picker
/// to flag suspicious entries so the user has more than `name@version` to
/// judge by.
///
/// Field order matters: derived `Ord` compares by declaration
/// order, so `(name, version)` orders identically to the prior
/// manual impl. `collect_ignored` already deduplicates on
/// `(name, version)`, so the tiebreak fields are unreachable
/// in practice — keeping the derived shape avoids the
/// `Eq`/`Ord` inconsistency that an explicit Ord-on-prefix impl
/// would introduce.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct IgnoredEntry {
    pub name: String,
    pub version: String,
    pub approval_key: String,
    pub suspicions: Vec<aube_scripts::Suspicion>,
    /// The graph `LockedPackage.name`s behind this build — the spelling
    /// `rebuild` matches on, which is the ALIAS for an `npm:`-aliased dep
    /// and so diverges from `name`/`approval_key`. Plural because one
    /// build can back several graph nodes (two aliases of one package, or
    /// an alias alongside the real dep), which the dedup collapses.
    /// Declared last so the derived `Ord`'s `(name, version)` primary
    /// ordering documented above is unchanged.
    pub graph_names: Vec<String>,
}

impl IgnoredEntry {
    /// Whether this entry must be approved by its source key rather than
    /// its bare name — true for `file:`/tarball/git/… packages, where
    /// `approval_key` carries the source identity instead of the name.
    pub(super) fn is_source_backed(&self) -> bool {
        self.approval_key != self.name
    }

    /// The `name@…` spec to show the user. Registry packages read as
    /// `name@version`; source-backed packages read as their source key
    /// (`name@file:./dep`), matching the install-time warning and pnpm's
    /// `ignored-builds` output so the displayed identity is exactly what
    /// gets written to `allowBuilds`.
    pub(super) fn display_spec(&self) -> String {
        if self.is_source_backed() {
            self.approval_key.clone()
        } else {
            format!("{}@{}", self.name, self.version)
        }
    }
}

/// The folder whose settings approve the builds of the project at `project_dir`.
pub(super) fn approvals_dir(project_dir: &std::path::Path) -> std::path::PathBuf {
    super::install::unshared_lockfile_workspace_root(project_dir)
        .unwrap_or_else(|| project_dir.to_path_buf())
}

/// What the settings in `approvals_dir` say about builds. These are the install's own
/// policy inputs, member manifests and the allow-all setting included.
fn build_policy(approvals_dir: &std::path::Path) -> miette::Result<aube_scripts::BuildPolicy> {
    let manifest = super::load_manifest_or_default(approvals_dir)?;
    let workspace = aube_manifest::WorkspaceConfig::load(approvals_dir)
        .into_diagnostic()
        .wrap_err("failed to load workspace config")?;
    let (manifests, allow_all) = super::with_settings_ctx(approvals_dir, |ctx| {
        Ok::<_, miette::Report>((
            super::install::build_policy_manifests(approvals_dir, &manifest, ctx)?,
            aube_settings::resolved::dangerously_allow_all_builds(ctx),
        ))
    })?;
    let (policy, _warnings) =
        super::install::build_policy_from_manifest_sources(manifests.iter(), &workspace, allow_all);
    Ok(policy)
}

/// [`super::install::complete_commits`] of the lockfile that a command outside an install
/// resolves `project_dir` from.
pub(super) fn complete_approved_commits(
    project_dir: &std::path::Path,
    graph: &mut aube_lockfile::LockfileGraph,
) -> miette::Result<()> {
    let cut_short = |pkg: &aube_lockfile::LockedPackage| {
        matches!(&pkg.local_source, Some(aube_lockfile::LocalSource::Git(git))
            if git.resolved.len() < 40)
    };
    if graph.packages.values().any(cut_short) {
        let policy = build_policy(&approvals_dir(project_dir))?;
        super::install::complete_commits(&policy, graph);
    }
    Ok(())
}

/// Load the lockfile and build policy for `project_dir`, then return the
/// sorted, deduplicated list of `(name, version)` pairs that declare a
/// dep-lifecycle hook and are not allowed by the policy.
///
/// Returns an empty list (not an error) if there is no lockfile yet —
/// callers print their own "nothing to do" message.
pub(super) fn collect_ignored(project_dir: &std::path::Path) -> miette::Result<Vec<IgnoredEntry>> {
    let manifest = super::load_manifest_or_default(project_dir)?;

    let mut graph = match super::install::parse_project_lockfile(project_dir, &manifest) {
        Ok(g) => g,
        Err(aube_lockfile::Error::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile"),
    };

    // A project with its own lockfile in a workspace was installed from the root,
    // which has the settings, the approvals and the install state.
    let root = approvals_dir(project_dir);
    let project_dir = root.as_path();
    let policy = build_policy(project_dir)?;

    let store = super::open_store(project_dir)?;
    // Resolve a no-integrity package's index by its URL-keyed
    // computed-sha512 binding (matching the install warm read), so a
    // v1/legacy-lock package with a suspicious lifecycle script still
    // surfaces here — keying by `None` would miss now that the
    // content-free root index is no longer written.
    let no_integrity_index =
        crate::state::read_no_integrity_index_for(project_dir, graph.packages.values());

    // Source-backed (`file:`/tarball/git/…) packages have no
    // `(name, version)`-keyed store index — their content is imported by
    // dep_path, not a registry integrity — so the store read below always
    // misses for them and they'd be silently dropped (the `approve-builds`
    // dead-end this closes). The install already decided which have
    // unreviewed builds and recorded their source approval keys in install
    // state; this is the same set the `WARN_..._IGNORED_BUILD_SCRIPTS`
    // warning enumerates via `unreviewed_dep_builds`, so keying off it here
    // makes the warning and this command agree by construction.
    let unreviewed = crate::state::read_state_unreviewed_builds(project_dir);
    let recorded_source_builds: BTreeSet<String> = unreviewed
        .iter()
        .map(|key| aube_scripts::normalize_source_key(key).into_owned())
        .collect();
    // They name the whole commit where `bun.lock` has seven digits of it, and that is
    // what gets approved.
    let (installed, _) =
        aube_scripts::BuildPolicy::from_config(&BTreeMap::new(), &unreviewed, &[], false);
    for named in [&installed, &policy] {
        super::install::complete_commits(named, &mut graph);
    }

    // `registry_name@version`, or a source-backed package's approval key →
    // the `out` index that reported it, or `None` when it was examined and
    // deliberately skipped. Both states must be remembered: a later package
    // sharing the key has already been decided for, and a collapsed one still
    // contributes its own graph node to `graph_names`.
    let mut seen: BTreeMap<String, Option<usize>> = BTreeMap::new();
    let mut out: Vec<IgnoredEntry> = Vec::new();

    for pkg in graph.packages.values() {
        // Match on registry_name, not pkg.name. Allowlist pins the
        // real pkg name. npm: alias would sneak past otherwise. Same
        // fix as every other policy.decide callsite.
        if super::install::package_build_is_allowed(&policy, pkg) {
            continue;
        }
        // Identify the entry by `registry_name()` throughout, not `pkg.name`.
        // The policy above, the store index, and the `allowBuilds` allowlist
        // all key on the real package name, so an `npm:` alias reported under
        // its alias would display a spec that can never authorize the build.
        // `name` and `approval_key` must move together: `is_source_backed()`
        // reads their inequality as "source-backed", so changing only the key
        // would misclassify every aliased registry package. Deduping here also
        // collapses an alias and the real package into the one build they are.
        let report_name = pkg.registry_name();
        let source_key = pkg.source_approval_key();
        let key = source_key
            .clone()
            .unwrap_or_else(|| format!("{report_name}@{}", pkg.version));
        if let Some(slot) = seen.get(&key) {
            // Already decided. If it produced an entry, this package is a
            // second graph node behind the same build (two aliases of one
            // package, or an alias plus the real dep) and the follow-up
            // rebuild has to name it too.
            if let Some(idx) = *slot {
                let names = &mut out[idx].graph_names;
                if !names.contains(&pkg.name) {
                    names.push(pkg.name.clone());
                }
            }
            continue;
        }
        // A source-backed dep is authorized by its source key, not its bare
        // name, so surface it under that key. Suspicions stay empty: the
        // content-sniff ran at install time and the warning already
        // surfaced any findings; re-deriving them would mean re-reading each
        // dep's materialized manifest, which this pure lockfile read avoids.
        // A stale recorded set is self-correcting — the policy check above
        // drops an already-approved dep before it reaches here.
        // Compared as the policy compares: state an earlier release saved names a
        // git clone without pnpm's `git+`.
        let recorded =
            |key: &str| recorded_source_builds.contains(&*aube_scripts::normalize_source_key(key));
        let (approval_key, suspicions) = match source_key {
            Some(source_key) if recorded(&source_key) => (source_key, Vec::new()),
            Some(_) => {
                seen.insert(key, None);
                continue;
            }
            None => {
                let read_key = pkg.integrity.as_deref().or_else(|| {
                    no_integrity_index
                        .get(&format!("{}@{}", pkg.registry_name(), pkg.version))
                        .map(String::as_str)
                });
                let Some(suspicions) =
                    lifecycle_scripts_with_suspicions(&store, report_name, &pkg.version, read_key)
                else {
                    seen.insert(key, None);
                    continue;
                };
                (report_name.to_string(), suspicions)
            }
        };
        seen.insert(key, Some(out.len()));
        out.push(IgnoredEntry {
            name: report_name.to_string(),
            version: pkg.version.clone(),
            approval_key,
            suspicions,
            graph_names: vec![pkg.name.clone()],
        });
    }

    out.sort();
    Ok(out)
}

/// Read `<name>@<version>`'s stored `package.json` from the global store
/// and decide whether the install pipeline would have run dep
/// lifecycle scripts for it. Returns `Some(suspicions)` when scripts
/// (or the implicit `node-gyp rebuild` fallback) would have fired;
/// `None` when nothing to do. Suspicions are the content-sniff
/// matches against the declared script bodies — empty in the common
/// case, populated when one or more dangerous-shape heuristics fired.
///
/// Missing / unreadable manifests conservatively return `None` — the
/// package might have scripts we can't see, but reporting them as
/// "ignored" would be noise since the install pipeline also skipped
/// them for the same reason.
fn lifecycle_scripts_with_suspicions(
    store: &aube_store::Store,
    name: &str,
    version: &str,
    integrity: Option<&str>,
) -> Option<Vec<aube_scripts::Suspicion>> {
    // `integrity` is the read key the caller resolved: the lockfile SRI,
    // or — for a no-integrity package — the per-project computed-sha512
    // binding, so a v1/legacy-lock package stays classifiable now that
    // the content-free root index is no longer written. A package with
    // no binding yet simply isn't classified (conservative miss).
    let index = store.load_index(name, version, integrity)?;
    let stored = index.get("package.json")?;
    let manifest = aube_manifest::PackageJson::from_path(&stored.store_path).ok()?;
    let has_declared = aube_scripts::DEP_LIFECYCLE_HOOKS
        .iter()
        .any(|h| manifest.scripts.contains_key(h.script_name()));
    // Delegate the implicit-rebuild gate to `aube-scripts` so this
    // stays in lockstep with what the install pipeline actually runs.
    // Presence comes from the store index here (the package isn't
    // materialized yet at this point in the command), but the
    // condition itself lives in exactly one place.
    let has_implicit =
        aube_scripts::implicit_install_script(&manifest, index.contains_key("binding.gyp"))
            .is_some();
    if !has_declared && !has_implicit {
        return None;
    }
    Some(aube_scripts::sniff_lifecycle(&manifest))
}
