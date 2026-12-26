//! `aube dedupe` — collapse redundant lockfile versions by re-resolving fresh.
//!
//! The resolver's `resolve(&manifest, existing)` reuses versions from `existing`
//! when they satisfy a range, along with the edges each locked package records.
//! Passing `existing = None` re-reads every package's own ranges, and each range
//! prefers the versions the lockfile holds, so a duplicate left over from past
//! adds, removes and updates collapses while a release published since does not
//! move anything. In a yarn.lock each range takes the highest of them that
//! satisfies it, as Yarn's dedupe does. In a pnpm-lock.yaml and in Nub's own
//! lockfile it goes by pnpm's weights ([`aube_util::VersionWeights`]). In npm's
//! and Bun's it prefers a version that some project manifest names.

use super::{install, member_manifests};
use aube_lockfile::{LocalSource, LockfileKind};
use miette::{Context, miette};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Debug, usage_rs::Args)]
pub struct DedupeArgs {
    /// Fail if there are duplicates to remove, and change nothing.
    ///
    /// Exits non-zero when dedupe would make changes — useful in CI.
    #[usage(long)]
    pub check: bool,
    /// Use no pnpmfile.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_pnpmfile: Option<bool>,
    /// Skip lifecycle scripts, the project's own included.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_scripts: Option<bool>,
    /// Update the lockfile and leave `node_modules` alone.
    #[usage(long)]
    pub lockfile_only: bool,
    #[usage(flatten)]
    pub cache: crate::cli_args::OfflineArgs,
    #[usage(flatten)]
    pub lockfile: crate::cli_args::HiddenLockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

pub async fn run(args: DedupeArgs) -> miette::Result<()> {
    args.cache.install_overrides();
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    let cwd = crate::dirs::workspace_or_project_root()?;
    let lock = super::take_project_lock(&cwd)?;

    // To pnpm this is an install of every project, own hooks included, and what runs
    // before the resolution can stop it. npm runs the scripts of dependencies alone.
    let goes_as_pnpm = matches!(
        super::lockfile_kind_for_write(&cwd)?,
        LockfileKind::Pnpm | LockfileKind::Aube
    );
    if goes_as_pnpm && !args.check {
        let scripts = super::LifecycleScripts::for_cwd(&cwd, args.ignore_scripts);
        let lockfile_only = args.lockfile_only;
        install::run_dev_preinstall(scripts, &cwd, false, lockfile_only, Some("dedupe")).await?;
        install::run_root_preinstall(scripts, &cwd, lockfile_only, "dedupe").await?;
    }

    let manifest = super::load_manifest_or_default(&cwd)?;

    // Discover workspace packages so we resolve every importer, not just
    // the root package.json. Without this, dedupe would produce a graph
    // missing workspace importers, diff would be wrong, and the subsequent
    // `install::run` would see drift and silently re-resolve on top.
    let workspace_packages = aube_workspace::find_workspace_packages(&cwd)
        .map_err(miette::Report::new)
        .wrap_err("failed to discover workspace packages")?;

    let mut manifests: Vec<(String, aube_manifest::PackageJson)> =
        vec![(".".to_string(), manifest.clone())];
    manifests.extend(member_manifests(&cwd, &workspace_packages)?);
    let members = aube_workspace::Members::new(&manifests, ".");

    // With a lockfile per project, each is deduped on its own versions and its own
    // project's ranges, as pnpm does: one project's version moves no other's.
    let per_project = install::per_project_lockfile_root(&cwd).is_some();
    let lockfiles: Vec<&[(String, aube_manifest::PackageJson)]> = if per_project {
        let is_project = |importer: &str| importer != "." || cwd.join("package.json").exists();
        let projects = manifests.chunks(1);
        projects.filter(|it| is_project(&it[0].0)).collect()
    } else {
        vec![&manifests]
    };

    let workspace_catalogs = super::load_workspace_catalogs(&cwd)?;
    let pnpmfile_flags = crate::pnpmfile::PnpmfileFlags {
        ignore: args.ignore_pnpmfile,
        ..Default::default()
    };
    let mut total = 0;
    let mut changed = Vec::new();
    let mut unmet_peers = Ok(());
    for projects in lockfiles {
        let (importer, project) = &projects[0];
        // Read the existing lockfile for the diff and the versions it holds. We do
        // NOT pass it to the resolver as existing — that is what makes this
        // "dedupe" instead of "install": the resolver won't reuse stale pins.
        let read = install::lockfile_to_update(&cwd, importer, project)?.warn();
        let conflicted = read.conflicted;
        let mut existing = read.parsed;
        if let Some((locked, _)) = &mut existing {
            if per_project {
                let deps = locked.importers.remove(".").unwrap_or_default();
                locked.importers.insert(importer.clone(), deps);
            }
            super::ignored_builds::complete_approved_commits(&cwd, locked)?;
        }
        let existing = existing.map(|(locked, kind)| (Arc::new(locked), kind));

        let dir = match per_project {
            true => install::importer_project_dir(&cwd, importer),
            false => cwd.clone(),
        };
        let kind = super::lockfile_kind_for_write(&dir)?;
        let mut resolver = super::build_resolver(
            &cwd,
            &manifest,
            workspace_catalogs.clone(),
            args.ignore_scripts,
            kind,
        )?;
        if let Some((locked, kind)) = &existing {
            resolver = resolver
                .with_preferred_versions(locked)
                .with_highest_preferred_version(kind.dedupes_to_highest_version())
                .with_recorded_lockfile(locked.clone());
            // pnpm's dedupe resolves git dependencies again. npm's leaves them alone,
            // and Bun has none.
            if matches!(
                kind,
                LockfileKind::Npm | LockfileKind::NpmShrinkwrap | LockfileKind::Bun
            ) {
                resolver = resolver.with_locked_commits(locked);
            }
            if aube_util::engine_context().npm_release_age {
                resolver = resolver.with_kept_versions(locked);
            }
            if matches!(kind, LockfileKind::Pnpm | LockfileKind::Aube) {
                let weights = aube_util::engine_context().version_weights(true);
                resolver = resolver.with_version_weights(Some(weights));
            } else if !kind.dedupes_to_highest_version() {
                resolver = resolver.with_manifest_preferences(projects.iter().map(|(_, m)| m));
            }
        }
        let locked = existing.as_ref().map(|(graph, _)| &**graph);
        let (mut resolver, hooks) =
            super::ResolveHooks::attach(resolver, &cwd, &pnpmfile_flags, locked, project).await?;
        let mut graph = resolver
            .resolve_workspace(projects, None, &members)
            .await
            .map_err(miette::Report::new)
            .wrap_err("failed to resolve dependencies")?;
        super::member_links::assert_members_linked(
            &cwd,
            kind,
            projects,
            &graph,
            locked,
            &Default::default(),
        );
        hooks.finish(resolver, &cwd, project, &mut graph).await?;
        let checked = super::with_settings_ctx(&cwd, |ctx| {
            install::check_resolved_peers(ctx, &manifest, &graph, install::PeerCheck::Every)
        })?;
        unmet_peers = unmet_peers.and(checked);

        total += graph.packages.len();
        let existing_graph = existing.as_ref().map(|(graph, kind)| (&**graph, *kind));
        if report_changes(per_project.then_some(importer), existing_graph, &graph) || conflicted {
            changed.push((importer, project, graph));
        }
    }

    if changed.is_empty() {
        eprintln!("Lockfile is already deduped ({total} packages)");
    }
    if args.check {
        unmet_peers?;
        return match changed.is_empty() {
            true => Ok(()),
            false => Err(miette!("dedupe --check: lockfile is not deduped")),
        };
    }

    // The install below checks them too, but by then the lockfile is written.
    for (_, _, graph) in &changed {
        super::locked_versions::check_locked_versions(&cwd, graph).await?;
    }
    for (importer, project, mut graph) in changed {
        install::finalize_lockfile_graph(&cwd, &mut graph, &manifest, &pnpmfile_flags).await?;
        if !per_project {
            super::write_and_log_lockfile(&cwd, &graph, &manifest)?;
        } else if let Some(graph) =
            install::project_lockfile_graph(&cwd, &graph, importer, &manifests)
        {
            let dir = install::importer_project_dir(&cwd, importer);
            super::write_and_log_lockfile(&dir, &graph, project)?;
        }
    }
    unmet_peers?;
    if args.lockfile_only {
        return Ok(());
    }
    resync(&lock, &args, goes_as_pnpm).await
}

/// Print what dedupe changes in one lockfile, under the project's path when each
/// project has its own, and say whether it changes anything.
fn report_changes(
    project: Option<&String>,
    existing: Option<(&aube_lockfile::LockfileGraph, aube_lockfile::LockfileKind)>,
    graph: &aube_lockfile::LockfileGraph,
) -> bool {
    let (removed, added) = diff_graphs(existing, graph);
    let moved = moved_bindings(existing, graph);
    if removed.is_empty() && added.is_empty() && moved.is_empty() {
        return false;
    }
    if let Some(project) = project {
        eprintln!("{project}:");
    }
    for dep_path in &removed {
        eprintln!("  - {dep_path}");
    }
    for dep_path in &added {
        eprintln!("  + {dep_path}");
    }
    for binding in &moved {
        eprintln!("  ~ {binding}");
    }
    let moved_note = match moved.len() {
        0 => String::new(),
        1 => ", 1 dependency changed".to_string(),
        n => format!(", {n} dependencies changed"),
    };
    eprintln!(
        "Dedupe: {} removed, {} added (net {} packages){moved_note}",
        removed.len(),
        added.len(),
        added.len() as i64 - removed.len() as i64,
    );
    true
}

/// Relink node_modules from the lockfile. pnpm does it even when the lockfile was
/// already deduped, so a deduped project without node_modules gets one.
async fn resync(
    lock: &super::project_lock::ProjectLock,
    args: &DedupeArgs,
    runs_project_hooks: bool,
) -> miette::Result<()> {
    let mode = super::chained_frozen_mode(install::FrozenMode::Prefer);
    let mut opts = install::InstallOptions::with_mode(mode);
    opts.set_ignore_scripts(args.ignore_scripts);
    opts.ignore_pnpmfile = args.ignore_pnpmfile;
    opts.script_command = "dedupe";
    opts.skip_root_lifecycle = !runs_project_hooks;
    opts.root_preinstall_already_ran = runs_project_hooks;
    install::run_with_project_lock(opts, lock).await
}

/// Diff two lockfile graphs by dep_path. Returns `(removed, added)` — packages
/// present in `old` but not `new`, and vice versa. Versions that are in both
/// are omitted (they're untouched).
///
/// Only packages the lockfile writer actually serializes participate
/// ([`is_written`]), so a key that can never reach the lockfile can never be
/// reported as a change. The case that made this bite is workspace-member links, where
/// the two graphs are also asymmetric: the parser synthesizes a
/// `<name>@link+<hash>` package for every workspace link it reads back,
/// while a fresh resolve binds members by version and records no package
/// entry at all — so dedupe reported them as "removed" on every run
/// while the lockfile stayed byte-identical, and `--check` failed
/// forever. (`exec:` and non-member `link:` deps resolve symmetrically;
/// they are excluded on the writer-parity ground alone.)
///
/// A format that records no peer contexts is compared by
/// [`key_without_peers`]; otherwise every package with a peer read as changed.
fn diff_graphs(
    existing: Option<(&aube_lockfile::LockfileGraph, aube_lockfile::LockfileKind)>,
    new: &aube_lockfile::LockfileGraph,
) -> (Vec<String>, Vec<String>) {
    let peer_contexts = existing.is_none_or(|(_, kind)| kind.records_peer_contexts());
    let locked = existing.map(|(graph, _)| graph.packages.values());
    let locked: Vec<_> = locked
        .into_iter()
        .flatten()
        .filter_map(git_source)
        .collect();
    let serialized_keys = |pkgs: &BTreeMap<String, aube_lockfile::LockedPackage>| {
        pkgs.iter()
            .filter(|(_, pkg)| is_written(pkg))
            .map(|(key, pkg)| {
                if peer_contexts {
                    key.clone()
                } else {
                    key_without_peers(key, pkg, &locked)
                }
            })
            .collect::<BTreeSet<String>>()
    };

    let empty: BTreeMap<String, aube_lockfile::LockedPackage> = BTreeMap::new();
    let old_keys = serialized_keys(existing.map(|(g, _)| &g.packages).unwrap_or(&empty));
    let new_keys = serialized_keys(&new.packages);

    let removed: Vec<String> = old_keys.difference(&new_keys).cloned().collect();
    let added: Vec<String> = new_keys.difference(&old_keys).cloned().collect();
    (removed, added)
}

/// Whether the `packages:` and `snapshots:` sections have the package, as the writer
/// decides it (`pnpm/write.rs`).
fn is_written(pkg: &aube_lockfile::LockedPackage) -> bool {
    !matches!(
        pkg.local_source,
        Some(LocalSource::Link(_) | LocalSource::Exec(_))
    )
}

/// What a package is to a format that records no peer contexts: its key without
/// that suffix, and a git package its repository and commit. The keys of the two
/// graphs differ there, since the resolver fetches a hosted repository as an
/// archive. The commit is spelled as in `locked`, since bun.lock cuts it to
/// seven digits.
fn key_without_peers(
    key: &str,
    pkg: &aube_lockfile::LockedPackage,
    locked: &[aube_lockfile::GitSource],
) -> String {
    let Some(git) = git_source(pkg) else {
        return key.split('(').next().unwrap_or(key).to_string();
    };
    let commit = locked
        .iter()
        .find(|locked| {
            locked.url == git.url
                && locked.subpath == git.subpath
                && aube_lockfile::git_commits_match(&locked.resolved, &git.resolved)
        })
        .map_or(&git.resolved, |locked| &locked.resolved);
    let path = git.subpath.as_deref().unwrap_or_default();
    format!("{}@{}#{commit}{path}", pkg.name, git.url)
}

/// The repository a git package comes from, under one spelling of its URL.
fn git_source(pkg: &aube_lockfile::LockedPackage) -> Option<aube_lockfile::GitSource> {
    let mut git = pkg
        .local_source
        .as_ref()?
        .git_prepared_source()?
        .into_owned();
    if let Some(hosted) = aube_lockfile::parse_hosted_git(&git.url) {
        git.url = hosted.https_url();
    }
    Some(git)
}

/// The dependency edges a fresh resolve binds to another version than the
/// lockfile does, in a format whose own dedupe moves them: an importer's direct
/// dependency as `<importer>: <name> <old> → <new>`, a package's as
/// `<package>: <name> <old> → <new>`. A range can move to a version the graph
/// keeps elsewhere, which adds and removes no package; pnpm's check diffs every
/// importer's and every snapshot's dependencies, and Yarn's every descriptor, so
/// both report it. Only registry targets count, and of a package's edges only those that
/// both graphs hold. A direct dependency can also come, go, or move between a workspace
/// project, shown as `link`, and a published copy the graph has for another package.
fn moved_bindings(
    existing: Option<(&aube_lockfile::LockfileGraph, aube_lockfile::LockfileKind)>,
    new: &aube_lockfile::LockfileGraph,
) -> Vec<String> {
    let Some((old, kind)) = existing.filter(|(_, kind)| kind.dedupe_reports_moved_dependencies())
    else {
        return Vec::new();
    };
    let peer_contexts = kind.records_peer_contexts();
    let bindings = |graph: &aube_lockfile::LockfileGraph| {
        let version_of = |dep_path: &str| {
            graph
                .packages
                .get(dep_path)
                .filter(|pkg| pkg.local_source.is_none())
                .map(|pkg| pkg.version.clone())
        };
        // A project has no package, or a `link:` one.
        let is_link = |dep_path: &str| {
            let package = graph.packages.get(dep_path);
            package.is_none_or(|pkg| matches!(pkg.local_source, Some(LocalSource::Link(_))))
        };
        let mut bindings: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        for (importer, deps) in &graph.importers {
            for dep in deps {
                let link = || is_link(&dep.dep_path).then(|| "link".to_string());
                if let Some(version) = version_of(&dep.dep_path).or_else(link) {
                    bindings
                        .entry((importer.clone(), dep.name.clone()))
                        .or_default()
                        .insert(version);
                }
            }
        }
        for (key, pkg) in graph.packages.iter().filter(|(_, pkg)| is_written(pkg)) {
            let owner = if peer_contexts {
                key.as_str()
            } else {
                key.split('(').next().unwrap_or(key)
            };
            for (name, tail) in &pkg.dependencies {
                if let Some(version) = graph
                    .edge_target(name, tail)
                    .and_then(|key| version_of(&key))
                {
                    bindings
                        .entry((owner.to_string(), name.clone()))
                        .or_default()
                        .insert(version);
                }
            }
        }
        bindings
    };
    let projects: BTreeSet<_> = old.importers.keys().chain(new.importers.keys()).collect();
    let (old, new) = (bindings(old), bindings(new));
    let list = |versions: Option<&BTreeSet<String>>| match versions {
        Some(versions) => versions.iter().cloned().collect::<Vec<_>>().join(", "),
        None => "none".to_string(),
    };
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    keys.into_iter()
        .filter_map(|key @ (owner, name)| {
            let (was, now) = (old.get(key), new.get(key));
            let counts = was.is_some() && now.is_some() || projects.contains(owner);
            (was != now && counts).then(|| format!("{owner}: {name} {} → {}", list(was), list(now)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph, LockfileKind};

    /// A member's importer key is the lockfile's `/`-separated form on every
    /// platform; a native Windows key (`packages\\m`) matched no importer, so a
    /// member's move dropped out of the report. A backslash is an ordinary file name
    /// character on Unix, which lets this stand in for the Windows path.
    #[test]
    fn a_member_is_keyed_as_the_lockfile_keys_it() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("packages\\m");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            member.join("package.json"),
            r#"{"name":"m","version":"1.0.0"}"#,
        )
        .unwrap();
        let manifests = member_manifests(dir.path(), &[member]).unwrap();
        assert_eq!(manifests[0].0, "packages/m");
    }

    fn pkg(dep_path: &str, name: &str, version: &str, alias_of: Option<&str>) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: dep_path.to_string(),
            alias_of: alias_of.map(str::to_string),
            ..Default::default()
        }
    }

    fn graph(pkgs: Vec<LockedPackage>) -> LockfileGraph {
        let mut g = LockfileGraph::default();
        for p in pkgs {
            g.packages.insert(p.dep_path.clone(), p);
        }
        g
    }

    /// Parse `yaml` as a pnpm lockfile, so the fixture below exercises the
    /// real reader rather than a hand-built stand-in — `diff_graphs` never
    /// reads `alias_of`, so only the reader's own output can demonstrate
    /// that the orphan sweep happened.
    fn parse_pnpm(yaml: &str) -> LockfileGraph {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(&path, yaml).unwrap();
        aube_lockfile::pnpm::parse(&path).unwrap()
    }

    /// The #578 contract, end to end from the reader: an `npm:` alias whose
    /// target nothing else reaches must parse to the same key set a fresh
    /// resolve emits, so `dedupe` sees no change. The reader used to leave
    /// the canonical `is-number@7.0.0` beside the alias clone, which made
    /// this diff report a removal on every run and `--check` fail forever
    /// on a byte-identical lockfile. Fails if that sweep regresses.
    #[test]
    fn an_orphan_alias_target_is_swept_so_dedupe_sees_no_change() {
        let parsed = parse_pnpm(
            r#"
lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      number-alias:
        specifier: npm:is-number@7.0.0
        version: is-number@7.0.0

packages:

  is-number@7.0.0:
    resolution: {integrity: sha512-fake}

snapshots:

  is-number@7.0.0: {}
"#,
        );
        // What the resolver emits for this manifest: the alias key only.
        let fresh = graph(vec![pkg(
            "number-alias@7.0.0",
            "number-alias",
            "7.0.0",
            Some("is-number"),
        )]);
        assert_eq!(
            diff_graphs(Some((&parsed, LockfileKind::Pnpm)), &fresh),
            (Vec::new(), Vec::new()),
            "parsed keys {:?} must match a fresh resolve",
            parsed.packages.keys().collect::<Vec<_>>()
        );
    }

    /// A yarn.lock or package-lock.json names a package with a peer by its
    /// version alone, where a fresh resolve appends the peer it bound; pnpm's
    /// format records the peer too, so there the suffix is a change.
    #[test]
    fn a_peer_suffix_counts_only_in_a_format_that_records_it() {
        let parsed = graph(vec![pkg("consumer@1.0.0", "consumer", "1.0.0", None)]);
        let fresh = graph(vec![pkg(
            "consumer@1.0.0(provider@1.0.0)",
            "consumer",
            "1.0.0",
            None,
        )]);
        let none = (Vec::new(), Vec::new());
        for kind in [
            LockfileKind::YarnBerry,
            LockfileKind::Npm,
            LockfileKind::Bun,
        ] {
            assert_eq!(diff_graphs(Some((&parsed, kind)), &fresh), none, "{kind:?}");
        }
        assert_ne!(
            diff_graphs(Some((&parsed, LockfileKind::Pnpm)), &fresh),
            none
        );
    }

    /// bun.lock holds seven digits of a git package's commit, and the resolver
    /// fetches a hosted repository as an archive: one package, two keys.
    #[test]
    fn a_git_package_is_compared_by_its_repository_and_commit() {
        use aube_lockfile::{GitSource, LocalSource, RemoteTarballSource};
        let git = |source: LocalSource| {
            let mut dep = pkg(&source.dep_path("dep"), "dep", "1.0.0", None);
            dep.local_source = Some(source);
            graph(vec![dep])
        };
        let locked = |commit: &str| {
            git(LocalSource::Git(GitSource {
                url: "https://github.com/acme/dep.git".to_string(),
                committish: None,
                resolved: commit.to_string(),
                integrity: None,
                subpath: None,
            }))
        };
        let fresh = |commit: &str| {
            git(LocalSource::RemoteTarball(RemoteTarballSource {
                url: format!("https://codeload.github.com/acme/dep/tar.gz/{commit}"),
                integrity: String::new(),
                git_hosted: true,
            }))
        };
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let alike = "0123456fedcba9876543210fedcba9876543210f";
        let (short, full) = (locked("0123456"), locked(commit));
        for (lockfile, resolved, changed) in [
            ((&short, LockfileKind::Bun), commit, false),
            ((&short, LockfileKind::Bun), &alike.replace('0', "9"), true),
            ((&full, LockfileKind::Npm), commit, false),
            ((&full, LockfileKind::Npm), alike, true),
        ] {
            let diff = diff_graphs(Some(lockfile), &fresh(resolved));
            assert_eq!(diff != (Vec::new(), Vec::new()), changed, "{diff:?}");
        }
    }

    /// A range moved onto a version another importer keeps adds and removes no
    /// package. pnpm's and Yarn's checks report it; npm's dedupe moves a direct
    /// dependency only to drop a copy.
    #[test]
    fn a_moved_range_counts_where_the_formats_dedupe_moves_it() {
        let bound = |root: &str| {
            let mut project = pkg("picocolors@link+0", "picocolors", "1.2.0", None);
            project.local_source = Some(LocalSource::Link("packages/picocolors".into()));
            let mut g = graph(vec![
                pkg("picocolors@1.0.0", "picocolors", "1.0.0", None),
                pkg("picocolors@1.1.1", "picocolors", "1.1.1", None),
                project,
            ]);
            for (importer, dep_path) in [
                (".", root),
                ("packages/a", "picocolors@1.0.0"),
                ("packages/b", "picocolors@1.1.1"),
            ] {
                g.importers
                    .entry(importer.to_string())
                    .or_default()
                    .push(DirectDep {
                        name: "picocolors".to_string(),
                        dep_path: dep_path.to_string(),
                        dep_type: DepType::Production,
                        specifier: None,
                    });
            }
            g
        };
        let (parsed, fresh) = (bound("picocolors@1.0.0"), bound("picocolors@1.1.1"));
        for kind in [LockfileKind::Pnpm, LockfileKind::YarnBerry] {
            let existing = Some((&parsed, kind));
            assert_eq!(diff_graphs(existing, &fresh), (Vec::new(), Vec::new()));
            assert_eq!(
                moved_bindings(existing, &fresh),
                vec![".: picocolors 1.0.0 → 1.1.1".to_string()],
                "{kind:?}"
            );
        }
        assert!(moved_bindings(Some((&parsed, LockfileKind::Npm)), &fresh).is_empty());

        // A package from a folder has dependencies in the lockfile, too.
        let [locked, deduped] = ["1.0.0", "1.1.1"].map(|version| {
            let mut folder = pkg("kit@file:kit", "kit", "1.0.0", None);
            folder.local_source = Some(LocalSource::Directory("kit".into()));
            let edge = ("picocolors".to_string(), version.to_string());
            folder.dependencies.extend([edge]);
            let mut g = bound("picocolors@1.0.0");
            g.packages.insert(folder.dep_path.clone(), folder);
            g
        });
        assert_eq!(
            moved_bindings(Some((&locked, LockfileKind::Pnpm)), &deduped),
            ["kit@file:kit: picocolors 1.0.0 → 1.1.1"]
        );

        // The project as a lockfile's reader and as a fresh resolve have it.
        let (linked, project) = (bound("picocolors@link+0"), bound("picocolors@1.2.0"));
        for (old, new, moved) in [
            (&linked, &project, None),
            (&linked, &fresh, Some("link → 1.1.1")),
            (&fresh, &project, Some("1.1.1 → link")),
        ] {
            let moved = moved.map(|moved| format!(".: picocolors {moved}"));
            assert_eq!(
                moved_bindings(Some((old, LockfileKind::Pnpm)), new),
                Vec::from_iter(moved)
            );
        }

        // A project's dependency that only one of them has, as after an edit of its
        // package.json. A package's own come and go with what an extension adds to it.
        let mut without = bound("picocolors@1.0.0");
        without.importers.remove("packages/b");
        let with = &parsed;
        for (old, new, moved) in [
            (&without, with, "none → 1.1.1"),
            (with, &without, "1.1.1 → none"),
        ] {
            assert_eq!(
                moved_bindings(Some((old, LockfileKind::Pnpm)), new),
                [format!("packages/b: picocolors {moved}")]
            );
        }
        let mut bare = locked.clone();
        bare.packages
            .get_mut("kit@file:kit")
            .unwrap()
            .dependencies
            .clear();
        assert!(moved_bindings(Some((&bare, LockfileKind::Pnpm)), &locked).is_empty());
    }

    /// The shape the reader must never hand back: a lingering canonical
    /// entry the fresh resolve has no counterpart for is exactly what
    /// reopens #578, so pin that this diff would in fact report it.
    #[test]
    fn a_lingering_alias_target_would_report_a_phantom_removal() {
        let parsed = graph(vec![
            pkg("is-number@7.0.0", "is-number", "7.0.0", None),
            pkg(
                "number-alias@7.0.0",
                "number-alias",
                "7.0.0",
                Some("is-number"),
            ),
        ]);
        let fresh = graph(vec![pkg(
            "number-alias@7.0.0",
            "number-alias",
            "7.0.0",
            Some("is-number"),
        )]);
        let (removed, added) = diff_graphs(Some((&parsed, LockfileKind::Pnpm)), &fresh);
        assert_eq!(removed, vec!["is-number@7.0.0".to_string()]);
        assert!(added.is_empty());
    }

    /// The counterpart the sweep must NOT touch: `wrap-ansi` depends on
    /// `string-width@4.2.3` directly, so the canonical entry is live even
    /// though `string-width-cjs` also aliases it (the real `@isaacs/cliui`
    /// shape). An over-eager sweep drops it here and the diff reports an
    /// addition the lockfile never makes.
    #[test]
    fn an_alias_target_a_second_consumer_needs_survives_the_sweep() {
        let parsed = parse_pnpm(
            r#"
lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      string-width-cjs:
        specifier: npm:string-width@^4.2.0
        version: string-width@4.2.3
      wrap-ansi:
        specifier: ^7.0.0
        version: wrap-ansi@7.0.0

packages:

  string-width@4.2.3:
    resolution: {integrity: sha512-fake1}

  wrap-ansi@7.0.0:
    resolution: {integrity: sha512-fake2}

snapshots:

  string-width@4.2.3: {}

  wrap-ansi@7.0.0:
    dependencies:
      string-width: 4.2.3
"#,
        );
        let fresh = graph(vec![
            pkg("string-width@4.2.3", "string-width", "4.2.3", None),
            pkg(
                "string-width-cjs@4.2.3",
                "string-width-cjs",
                "4.2.3",
                Some("string-width"),
            ),
            pkg("wrap-ansi@7.0.0", "wrap-ansi", "7.0.0", None),
        ]);
        assert_eq!(
            diff_graphs(Some((&parsed, LockfileKind::Pnpm)), &fresh),
            (Vec::new(), Vec::new()),
            "parsed keys {:?} must match a fresh resolve",
            parsed.packages.keys().collect::<Vec<_>>()
        );
    }
}
