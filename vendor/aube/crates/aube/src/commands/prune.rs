//! `aube prune` — remove extraneous packages from `node_modules/`.
//!
//! Matches pnpm's semantics:
//! - `aube prune` removes orphaned entries (anything in `node_modules/` or
//!   `node_modules/.aube/` that isn't reachable from the lockfile).
//! - `aube prune --prod` additionally drops `devDependencies`.
//! - `aube prune --no-optional` additionally drops `optionalDependencies`.
//! - `--filter` trims the selected workspace projects alone. A package leaves
//!   the store only when no other project depends on it.
//!
//! [`run`] goes by the lockfile and doesn't change it. It removes files from
//! `node_modules/`, and under `catalogPrune` the workspace yaml's unused catalog
//! entries. So an install has to come before it where the projects have changed since
//! the last one, and [`outdated`] says which. pnpm's and npm's `prune` are installs.
//!
//! The heavy lifting is done by `LockfileGraph::filter_deps`, which runs the
//! BFS across all workspace importers and returns a reachable-set
//! `LockfileGraph` given a predicate. We then walk `node_modules/` and delete
//! anything outside that set.

use crate::diagnostic::IntoDiagnostic;
use crate::state::{Change, LastInstall};
use aube_lockfile::dep_path_filename::dep_path_to_filename;
use aube_lockfile::{DirectDep, DriftStatus, LockedPackage};
use aube_util::overrides::Section::{Dev, Optional, Peer, Prod};
use aube_workspace::selector::EffectiveFilter;
use miette::Context;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

pub const AFTER_LONG_HELP: &str = "\
Global store cleanup: use `aube store prune` to clean unreferenced files from the global
content-addressable store.";

#[derive(Debug, usage_rs::Args)]
pub struct PruneArgs {
    /// Also remove `devDependencies`.
    #[usage(long, long = "production", short = 'P')]
    pub prod: bool,

    /// Skip lifecycle scripts if changes have to be installed first.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_scripts: Option<bool>,

    /// Also remove `optionalDependencies`.
    #[usage(long)]
    pub no_optional: bool,

    #[usage(flatten)]
    pub cache: crate::cli_args::OfflineArgs,

    /// An install has just run, so its report has said already what's gone.
    #[usage(skip)]
    pub installed: bool,
}

/// The directory with the install, and the importer paths of the projects that `filter`
/// picks, `None` for every project.
fn scope(filter: &EffectiveFilter) -> miette::Result<(PathBuf, Option<BTreeSet<String>>)> {
    if filter.is_empty() {
        // In a project of a shared lockfile, every project, as pnpm does.
        let project_dir = crate::dirs::project_or_workspace_root()?;
        return Ok((super::lockfile_project_dir(&project_dir), None));
    }
    let cwd = crate::dirs::cwd()?;
    // `-r` alone names every project, which the root's lockfile holds.
    if filter.recursive {
        let root = crate::dirs::find_workspace_root(&cwd);
        return Ok((root.map_or_else(crate::dirs::project_root, Ok)?, None));
    }
    let (root, matched) = super::select_workspace_packages(&cwd, filter, "prune")?;
    let selected = matched
        .iter()
        .map(|pkg| super::workspace_importer_path(&root, &pkg.dir))
        .collect::<miette::Result<_>>()?;
    Ok((root, Some(selected)))
}

/// The install that has to come before a [`run`].
pub struct Outdated {
    /// What has changed since the last one.
    pub reason: String,
    /// Without what the last one left out and what `prune` takes out.
    pub dep_selection: super::install::DepSelection,
    /// Filters for the projects to install, if the last one had some.
    pub projects: Option<Vec<String>>,
}

/// Whether the projects have changed since the last install.
pub fn outdated(args: &PruneArgs, filter: &EffectiveFilter) -> miette::Result<Option<Outdated>> {
    let (cwd, selected) = scope(filter)?;
    if selected.as_ref().is_some_and(BTreeSet::is_empty) {
        return Ok(None);
    }
    let mut reason = change_since_install(&cwd)?;
    let mut projects = None;
    if let Some(last) = LastInstall::read(&cwd)
        && let Some(selection) = &last.selection
    {
        let (linked, are_all) = linked_projects(&cwd, &last, selection)?;
        // The links of the projects it left out are from an earlier install, and nothing says
        // whether they are what the lockfile has by now.
        let is_pruned = |it: &&String| selected.as_ref().is_none_or(|all| all.contains(*it));
        let left_out = linked.difference(selection).find(is_pruned);
        reason = reason.or(left_out.map(|it| format!("the last install left out {it}")));
        if filter.is_empty() && !are_all {
            projects = Some(linked.iter().map(|it| format!("./{it}")).collect());
        }
    }
    let Some(reason) = reason else {
        return Ok(None);
    };
    let last = crate::state::read_dep_selection(&cwd);
    Ok(Some(Outdated {
        reason,
        dep_selection: super::install::DepSelection::from_flags(
            args.prod || last.prod_only(),
            last.dev_only(),
            args.no_optional || last.skip_optional(),
        ),
        projects,
    }))
}

/// The projects that the `last` install linked, the ones with packages from an earlier one,
/// and new ones, and whether that's every project.
fn linked_projects(
    cwd: &Path,
    last: &LastInstall,
    selection: &BTreeSet<String>,
) -> miette::Result<(BTreeSet<String>, bool)> {
    let modules_dir_name = super::resolve_modules_dir_name_for_cwd(cwd);
    let members = aube_workspace::find_workspace_packages(cwd)
        .map_err(miette::Report::new)
        .wrap_err("failed to discover workspace packages")?;
    let (mut linked, mut are_all) = (selection.clone(), true);
    for dir in members {
        let importer = super::workspace_importer_path(cwd, &dir)?;
        let is_empty = || super::install::packages_in(&dir.join(&modules_dir_name)).is_empty();
        if last.left_out(&importer) && is_empty() {
            are_all = false;
        } else {
            linked.insert(importer);
        }
    }
    Ok((linked, are_all))
}

/// What has changed since the last install in what the projects ask for.
fn change_since_install(cwd: &Path) -> miette::Result<Option<String>> {
    let manifest = super::load_manifest_or_default(cwd)?;
    let edit = match crate::state::changed_since_install(cwd) {
        Some(Change::Tree(reason)) => return Ok(Some(reason)),
        Some(Change::Lockfile(reason)) if !is_installed(cwd, &manifest) => {
            return Ok(Some(reason));
        }
        Some(Change::Lockfile(reason) | Change::Manifest(reason)) => Some(reason),
        None => None,
    };
    // The record of an install has no catalogs and overrides of the workspace's own file. But
    // an install always leaves the lockfile with the same ones.
    if crate::state::last_linked_importers(cwd).is_none() {
        return Ok(None);
    }
    let workspace = aube_manifest::WorkspaceConfig::load(cwd)
        .map_err(miette::Report::new)
        .wrap_err("failed to load workspace config")?;
    let catalogs = super::load_workspace_catalogs(cwd)?;
    // An image often gets its projects in two steps, with the install in between. What the
    // second one brings is in the lockfile, and there may be no network any more. The install
    // can also have written a lockfile without them, in place of the one that is back now.
    if edit.is_some() {
        let lacks = super::install::lockfile_lacks_an_edit(cwd, &manifest, &workspace, &catalogs)?;
        return Ok(edit.filter(|_| lacks));
    }
    let Some(kind) = aube_lockfile::detect_existing_lockfile_kind(cwd) else {
        return Ok(None);
    };
    let Ok(graph) = super::install::parse_installed_graph(cwd, &manifest, true) else {
        return Ok(None);
    };
    let drift = match graph.check_catalogs_drift(&catalogs) {
        DriftStatus::Fresh => graph.check_resolution_metadata_drift(
            &manifest,
            &workspace.overrides,
            &workspace.ignored_optional_dependencies,
            &catalogs,
            kind,
        ),
        stale => stale,
    };
    Ok(match drift {
        DriftStatus::Stale { reason } => Some(reason),
        DriftStatus::Fresh => None,
    })
}

/// Whether the last install has everything that the lockfile has by now for the projects it
/// linked.
fn is_installed(cwd: &Path, manifest: &aube_manifest::PackageJson) -> bool {
    let Some(last) = LastInstall::read(cwd) else {
        return false;
    };
    let parse =
        |text: &String| aube_lockfile::parse_earlier_lockfile(cwd, manifest, text.clone()).ok();
    let Some(installed) = last.lockfile.as_ref().and_then(parse) else {
        return false;
    };
    let Ok(locked) = aube_lockfile::parse_lockfile(cwd, manifest) else {
        return false;
    };
    // npm's root also has a link to every project, and so to those that aren't installed.
    let declares = |name: &str| {
        manifest
            .first_with(name, [Prod, Dev, Optional, Peer])
            .is_some()
    };
    let locked = locked.filter_importers(|importer, dep| {
        last.linked(importer) && (importer != "." || declares(&dep.name))
    });
    let mut packages = locked.packages.iter();
    locked.importers.iter().all(|(importer, deps)| {
        let had = |dep: &DirectDep| {
            installed.importers.get(importer).is_some_and(|deps| {
                deps.iter().any(|it| {
                    (&it.name, &it.dep_path, it.dep_type)
                        == (&dep.name, &dep.dep_path, dep.dep_type)
                })
            })
        };
        deps.iter().all(had)
    }) && packages.all(|(key, package)| {
        let installed = installed.packages.get(key);
        installed.is_some_and(|it| it.dependencies == package.dependencies)
    })
}

pub async fn run(args: PruneArgs, filter: EffectiveFilter) -> miette::Result<()> {
    let (root, selected) = scope(&filter)?;
    if selected.as_ref().is_some_and(BTreeSet::is_empty) {
        return super::no_projects_matched(&root, &filter, super::NoMatchReport::Scope);
    }
    prune(&root, &args, selected.as_ref())
}

/// Prune the install at `cwd`: every project in it, or the ones whose importer
/// paths are `selected`.
fn prune(cwd: &Path, args: &PruneArgs, selected: Option<&BTreeSet<String>>) -> miette::Result<()> {
    let is_selected = |importer: &str| selected.is_none_or(|names| names.contains(importer));
    let _lock = super::take_project_lock(cwd)?;

    let manifest = super::load_manifest_or_default(cwd)?;

    let mut graph = super::install::parse_installed_graph(cwd, &manifest, true)
        .map_err(miette::Report::new)
        .wrap_err(format!(
            "failed to read lockfile — run `{}` first",
            aube_util::cmd("install")
        ))?;
    // A root that has no `package.json` may have no lockfile, but its
    // `node_modules` still holds what the projects hoist there.
    if !cwd.join("package.json").exists() {
        graph.importers.entry(".".to_string()).or_default();
    }

    // Build the filtered graph via the existing BFS helper. A project left out
    // of the selection keeps every dependency, so what it shares stays.
    let selection = super::install::DepSelection::from_flags(args.prod, false, args.no_optional);
    let filtered = graph.filter_importers(|importer, dep| {
        !is_selected(importer) || selection.keeps(&graph, importer, dep)
    });

    // Set of on-disk `.aube/` entry names that should stay. Built by
    // routing each reachable dep_path through the same filename
    // encoder the linker uses, so the directory names on disk match
    // what we're comparing against here.
    let max_length = super::resolve_virtual_store_dir_max_length_for_cwd(cwd);
    let mut allowed_dep_paths: HashSet<String> = filtered
        .packages
        .keys()
        .map(|dp| dep_path_to_filename(dp, max_length))
        .collect();

    // The hoisted linker puts the whole reachable closure in the top-level
    // `node_modules/`, so a direct-deps-only keep-set there deletes prod
    // transitives that live at top level (issue #241). The isolated linker
    // links direct deps alone, plus what it hoists into the root, so a package
    // that is both a direct devDep and a prod transitive loses its link on
    // `prune --prod`, as in pnpm.
    let modules_dir_name = super::resolve_modules_dir_name_for_cwd(cwd);
    let placements = crate::state::read_hoisted_placements(cwd, &modules_dir_name);
    let hoisted = super::tree_is_hoisted(cwd, placements.as_ref());

    // Per-importer set of top-level package names that should stay in
    // `<importer>/node_modules/`. Under the hoisted layout, union the full
    // reachable-closure NAME set (the same set the store sweep keeps) so
    // hoisted transitives survive. A name-keyed keep-set can still retain a
    // top-level symlink that points at a virtual-store *version* the store
    // sweep removed (a direct devDep and a prod transitive sharing a name
    // at different versions); the dangling-symlink sweep in
    // `prune_top_level` cleans that, so the keep-set never leaves a dangler.
    //
    // A project has its own copy of a package only where another version took the
    // place at the root, so what the other projects use doesn't count there.
    let mut used_by: BTreeMap<&str, BTreeMap<String, &LockedPackage>> = BTreeMap::new();
    if hoisted {
        let selected = filtered.importers.iter().filter(|(it, _)| is_selected(it));
        for (importer, deps) in selected {
            let roots = match importer.as_str() {
                "." => filtered.packages.keys().cloned().collect(),
                _ => deps.iter().map(|dep| dep.dep_path.clone()).collect(),
            };
            let used = super::dep_closure_from(&filtered, roots, false);
            used_by.insert(importer, used);
        }
    }
    // The isolated linker also links into the root what `shamefully-hoist` and
    // `public-hoist-pattern` hoist there, workspace members included, by the
    // same rules.
    let hoisted_to_root: Vec<String> = if hoisted {
        Vec::new()
    } else {
        let (shamefully_hoist, public_hoist) = super::root_hoist_rules(cwd);
        aube_linker::hoisted_to_root(&filtered, shamefully_hoist, &public_hoist)
            .into_iter()
            .map(str::to_string)
            .chain(super::hoisted_workspace_members(cwd))
            .collect()
    };
    let allowed_top_level: BTreeMap<String, HashSet<String>> = filtered
        .importers
        .iter()
        .map(|(path, deps)| {
            let mut names: HashSet<String> = deps.iter().map(|d| d.name.clone()).collect();
            if let Some(used) = used_by.get(path.as_str()) {
                names.extend(used.values().map(|package| package.name.clone()));
            }
            if path == "." {
                names.extend(hoisted_to_root.iter().cloned());
            }
            (path.clone(), names)
        })
        .collect();

    let mut stats = PruneStats::default();

    // Walk the resolved virtualStoreDir. Root importer's store is
    // shared by the whole workspace, so this only needs to happen once.
    // `resolve_virtual_store_dir_for_cwd` honors the setting (or falls
    // back to `<modulesDir>/.aube` when unset) so prune lands on the
    // same directory the linker wrote to.
    let aube_dir = super::resolve_virtual_store_dir_for_cwd(cwd);
    let modules_dir_of = |importer: &str| match importer {
        "." => cwd.join(&modules_dir_name),
        member => cwd.join(member).join(&modules_dir_name),
    };
    let dangling_in = |nm: &Path| -> Vec<(String, PathBuf)> {
        super::install::dangling_commands(nm, &modules_dir_of("."), &aube_dir)
    };
    // The root holds what other projects hoist there, so even outside the selection it
    // loses the links and commands this prune breaks. What was broken before stays.
    let broken_before: HashSet<PathBuf> = if is_selected(".") {
        HashSet::new()
    } else {
        let nm = modules_dir_of(".");
        let links = super::install::packages_in(&nm).into_iter();
        links
            .filter(|(_, link)| is_dangling_store_symlink(link, aube_dir.file_name()))
            .chain(dangling_in(&nm))
            .map(|(_, path)| path)
            .collect()
    };
    if aube_dir.is_dir() {
        // Where each project has a lockfile, what a package's entry is called depends on
        // them all, and a project that wasn't installed since another one's changed still
        // has the entries it had. So does one that isn't selected, whatever the lockfile
        // has for it by now.
        let per_project = super::install::per_project_lockfile_root(cwd).is_some();
        if per_project || selected.is_some() {
            let links = allowed_top_level.iter().flat_map(|(importer, allowed)| {
                let stays = move |name: &String| match is_selected(importer) {
                    true => per_project && allowed.contains(name),
                    // Every install links the root, which has what the others hoist.
                    false => per_project || importer != ".",
                };
                let links = super::install::packages_in(&modules_dir_of(importer));
                links
                    .into_iter()
                    .filter_map(move |(name, link)| stays(&name).then_some(link))
            });
            let linked = super::install::linked_entries(&aube_dir, links.collect());
            allowed_dep_paths.extend(linked);
        }
        prune_aube_store(&aube_dir, &allowed_dep_paths, &mut stats)?;
    }

    // A hoisted tree nests a package wherever its version conflicts with the
    // one above, so a keep-set of names can't find it. The install recorded
    // every place it put each package.
    if hoisted && let Some(placements) = &placements {
        let projects: Vec<(&str, PathBuf)> = filtered
            .importers
            .keys()
            .filter(|importer| *importer != ".")
            .map(|importer| (importer.as_str(), modules_dir_of(importer)))
            .collect();
        for (dep_path, dir) in placements.iter() {
            let project = projects.iter().find(|(_, nm)| dir.starts_with(nm));
            let is_stale = match project {
                Some((project, _)) => {
                    is_selected(project) && !used_by[project].contains_key(dep_path)
                }
                None => !filtered.packages.contains_key(dep_path),
            };
            if is_stale && dir.symlink_metadata().is_ok() {
                super::remove_existing(dir)?;
                stats.top_level += 1;
            }
        }
    }

    // Walk each importer's top-level node_modules/ and remove stale direct
    // entries. `filtered.importers` has `"."` for the root; workspace entries
    // are relative paths like `"packages/app"`.
    let managed = crate::state::managed_modules_dirs(cwd, &modules_dir_name);
    for (importer_path, allowed) in &allowed_top_level {
        let allowed = is_selected(importer_path).then_some(allowed);
        if allowed.is_none() && importer_path != "." {
            continue;
        }
        let nm = modules_dir_of(importer_path);
        if !nm.is_dir() || !nm.canonicalize().is_ok_and(|nm| managed.contains(&nm)) {
            continue;
        }
        // When `virtualStoreDir` lives directly under this importer's
        // `modulesDir` with a non-dotfile name (e.g. `vstore`), the
        // `starts_with('.')` short-circuit in `prune_top_level` won't
        // cover it and the sweep would delete the whole virtual store.
        // Mirror the `aube_dir_leaf` guard the linker already has for
        // the same scenario.
        let preserve_leaf: Option<std::ffi::OsString> = if aube_dir.parent() == Some(nm.as_path()) {
            aube_dir.file_name().map(|s| s.to_owned())
        } else {
            None
        };
        // The virtual-store leaf (e.g. `.store`) scopes the dangling-symlink
        // sweep to store-pointing symlinks, sparing `link:`/`portal:` deps.
        prune_top_level(
            &nm,
            allowed,
            preserve_leaf.as_deref(),
            aube_dir.file_name(),
            &broken_before,
            &mut stats,
        )?;

        let mut commands = dangling_in(&nm);
        commands.retain(|(_, path)| !broken_before.contains(path));
        stats.bins += super::install::remove_commands(&nm, &commands);
    }

    if super::with_settings_ctx(cwd, super::install::resolve_catalog_prune) {
        let members = aube_workspace::find_workspace_packages(cwd)
            .map_err(miette::Report::new)
            .wrap_err("failed to discover workspace packages")?;
        let mut manifests = vec![(".".to_string(), manifest)];
        manifests.extend(super::member_manifests(cwd, &members)?);
        let declared = super::load_workspace_catalogs(cwd)?;
        super::with_settings_ctx(cwd, |ctx| {
            super::install::maybe_cleanup_unused_catalogs(
                cwd,
                ctx,
                &manifests,
                &declared,
                &graph.catalogs,
            )
        })?;
    }

    // Summary
    if stats.is_empty() {
        if !args.installed {
            eprintln!("Nothing to prune");
        }
    } else {
        eprintln!(
            "Pruned {} entr{}: {} top-level, {} from the virtual store, {} dangling .bin",
            stats.total(),
            if stats.total() == 1 { "y" } else { "ies" },
            stats.top_level,
            stats.aube_store,
            stats.bins,
        );
    }

    Ok(())
}

#[derive(Default, Debug)]
struct PruneStats {
    top_level: usize,
    aube_store: usize,
    bins: usize,
}

impl PruneStats {
    fn total(&self) -> usize {
        self.top_level + self.aube_store + self.bins
    }
    fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// Walk `node_modules/.aube/` and remove any entry whose name isn't in
/// `allowed`. All entries live as single flat directories under
/// `.aube/` — scoped packages are encoded as `@scope+name@version`
/// rather than nested under `@scope/`, matching `dep_path_to_filename`.
fn prune_aube_store(
    aube_dir: &Path,
    allowed: &HashSet<String>,
    stats: &mut PruneStats,
) -> miette::Result<()> {
    for entry in std::fs::read_dir(aube_dir).into_diagnostic()? {
        let entry = entry.into_diagnostic()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        // `.aube/node_modules/` is the hidden-hoist tree populated by
        // the linker's `hoist` + `hoistPattern` pass. It's rebuilt
        // from scratch on every install, so prune should leave it
        // alone — treating its root as a stale dep_path would delete
        // every hidden-hoist symlink for the current graph.
        if name == "node_modules" {
            continue;
        }
        if !allowed.contains(name.as_ref()) {
            let path = entry.path();
            aube_store::remove_entry(&path)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to remove {}", path.display()))?;
            stats.aube_store += 1;
        }
    }
    Ok(())
}

/// Walk a `node_modules/` directory and remove top-level entries that
/// aren't in `allowed`, or only the broken links into the store when that is
/// `None`, less those `broken_before`. Skips all dotfile/dotdir internals. When
/// `preserve_leaf` is `Some`, any entry whose name matches is also
/// preserved — this is how prune avoids deleting a non-dotfile
/// `virtualStoreDir` (e.g. `node_modules/vstore`) that sits directly
/// under the walked `nm`.
fn prune_top_level(
    nm: &Path,
    allowed: Option<&HashSet<String>>,
    preserve_leaf: Option<&std::ffi::OsStr>,
    store_leaf: Option<&std::ffi::OsStr>,
    broken_before: &HashSet<PathBuf>,
    stats: &mut PruneStats,
) -> miette::Result<()> {
    let is_stale = |name: &str, path: &Path| {
        allowed.is_some_and(|allowed| !allowed.contains(name))
            || is_dangling_store_symlink(path, store_leaf) && !broken_before.contains(path)
    };
    for entry in std::fs::read_dir(nm).into_diagnostic()? {
        let entry = entry.into_diagnostic()?;
        let name = entry.file_name();
        if Some(name.as_os_str()) == preserve_leaf {
            continue;
        }
        let name = name.to_string_lossy();

        // Skip aube/pnpm internals
        if name.starts_with('.') {
            continue;
        }

        let path = entry.path();

        if name.starts_with('@') && path.is_dir() && !path.is_symlink() {
            // Scoped: iterate one level deeper.
            for inner in std::fs::read_dir(&path).into_diagnostic()? {
                let inner = inner.into_diagnostic()?;
                let inner_name = inner.file_name();
                let full = format!("{name}/{}", inner_name.to_string_lossy());
                if is_stale(&full, &inner.path()) {
                    super::remove_existing(&inner.path())?;
                    stats.top_level += 1;
                }
            }
            if std::fs::read_dir(&path).into_diagnostic()?.next().is_none() {
                let _ = std::fs::remove_dir(&path);
            }
        } else if is_stale(&name, &path) {
            super::remove_existing(&path)?;
            stats.top_level += 1;
        }
    }
    Ok(())
}

/// A top-level entry that is a broken symlink INTO the virtual store.
/// The keep-set is name-keyed, so a name-matched top-level symlink can
/// still point at a virtual-store version the store sweep just removed
/// (a direct devDep and a prod transitive sharing a name at different
/// versions). Such an entry is swept regardless of the keep-set so prune
/// never leaves a dangler. The store-leaf check is load-bearing: a
/// `link:`/`portal:` dep is a bare symlink to an arbitrary external path
/// (often a sibling build output that may be absent) — it is a
/// legitimately installed direct dep and must survive even while
/// dangling, so only danglers pointing into the virtual store are swept.
/// Real directories (the hoisted layout) are not symlinks, so they are
/// unaffected.
fn is_dangling_store_symlink(path: &Path, store_leaf: Option<&std::ffi::OsStr>) -> bool {
    let Some(leaf) = store_leaf else { return false };
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.file_type().is_symlink() || path.exists() {
        return false;
    }
    matches!(std::fs::read_link(path), Ok(t) if t.components().any(|c| c.as_os_str() == leaf))
}
