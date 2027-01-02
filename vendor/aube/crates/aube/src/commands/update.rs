use super::catalog_saving::{CatalogSaving, ToSave};
use super::install;
use super::locked_versions::{LockedGate, LockedPolicy};
use super::member_versions::{MemberVersions, ensure_workspace};
use super::specifier;
use super::update_picker;
use crate::diagnostic::IntoDiagnostic;
use aube_linker::PackageNameMatcher;
use aube_lockfile::{DepType, LocalSource, LockedPackage, LockfileGraph, LockfileKind};
use aube_manifest::PackageJson;
use aube_registry::RegistryPackage;
use aube_resolver::{Pick, Picks};
use aube_settings::resolved::CatalogMode;
use aube_util::name_match::pattern_matches;
use aube_util::pkg::catalog_name;
use aube_workspace::Members;
use miette::{Context, miette};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct CatalogUpdateTarget {
    manifest_key: String,
    catalog: String,
    original_range: String,
    /// The range the command names, where it names one.
    wanted: Option<String>,
    source: super::CatalogSource,
}

type RecursiveCatalogChoices = BTreeMap<(String, String), bool>;

struct InteractiveSelection {
    selected: BTreeSet<String>,
    shown: BTreeSet<String>,
}

#[derive(Debug, Clone, usage_rs::Args)]
pub struct UpdateArgs {
    /// Packages to update. Defaults to all of them.
    #[usage(arg, name = "PACKAGE")]
    pub packages: Vec<String>,
    /// Update only `devDependencies`.
    #[usage(short = 'D', long, conflicts = "--prod")]
    pub dev: bool,
    /// Save exact versions, with no `^`.
    ///
    /// Pair with `--latest`: when the rewritten specifier replaces the
    /// caret/tilde original, drop the prefix so the manifest carries an
    /// exact pin (`"1.2.3"`) instead of `"^1.2.3"`. Mirrors
    /// `pnpm update --save-exact`.
    #[usage(short = 'E', long, long = "save-exact")]
    pub exact: bool,
    /// Update globally installed packages.
    #[usage(short = 'g', long)]
    pub global: bool,
    /// Choose which packages to update from a list.
    #[usage(short = 'i', long)]
    pub interactive: bool,
    /// Update to the newest release, past the `package.json` range.
    ///
    /// Rewrites `package.json` specifiers to match the newly resolved
    /// versions (the registry's `latest` dist-tag, clamped by
    /// `minimumReleaseAge` / `resolution-mode` as usual). With
    /// `--no-save`, leaves the manifest range unchanged and resolves
    /// only to the newest version that range allows.
    #[usage(short = 'L', long)]
    pub latest: bool,
    /// Skip `devDependencies`.
    #[usage(short = 'P', long, long = "production", conflicts = "--dev")]
    pub prod: bool,
    /// Update the workspace root package.
    #[usage(short = 'w', long)]
    pub workspace_root: bool,
    /// Levels of the dependency tree to update. Defaults to all of them.
    ///
    /// `0` updates direct dependencies alone, `1` theirs as well, and so
    /// on. `Infinity` is the whole tree.
    #[usage(long)]
    pub depth: Option<String>,
    /// Use this pnpmfile before the project's.
    ///
    /// Mirrors pnpm's `--global-pnpmfile <path>`. The global hook runs
    /// first and the local hook (if any) runs second.
    #[usage(long, value_name = "PATH")]
    pub global_pnpmfile: Option<std::path::PathBuf>,
    /// Use no pnpmfile.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_pnpmfile: Option<bool>,
    /// Skip lifecycle scripts, the project's own included.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_scripts: Option<bool>,
    /// Internal recursive-update marker: the workspace root hook already ran.
    #[usage(skip)]
    dev_preinstall_already_run: bool,
    /// Update the lockfile and leave `node_modules` alone.
    ///
    /// Re-resolves the full graph (direct + transitive) and writes
    /// `aube-lock.yaml`, then skips the linker so `node_modules` is
    /// left untouched. Mirrors `npm update --package-lock-only`.
    #[usage(long)]
    pub lockfile_only: bool,
    /// Skip `optionalDependencies`.
    #[usage(long)]
    pub no_optional: bool,
    /// Update the lockfile and leave `package.json` alone.
    ///
    /// Pair with `--latest` to refresh the lockfile to the newest
    /// version allowed by the unchanged manifest range. Without
    /// `--latest`, it still suppresses manifest range rewrites enabled
    /// by `updateRewritesSpecifier`. Mirrors `pnpm update --no-save`.
    #[usage(long)]
    pub no_save: bool,
    /// Use this pnpmfile instead of the project's.
    ///
    /// Mirrors pnpm's `--pnpmfile <path>`. Relative paths resolve
    /// against the project root; absolute paths are used as-is. Wins
    /// over the `pnpmfile` setting.
    #[usage(long, value_name = "PATH")]
    pub pnpmfile: Option<std::path::PathBuf>,
    /// Take the packages from the workspace.
    ///
    /// Links each one to the project of that name and saves it as
    /// `workspace:*`, or with the operator that its range has. A name that
    /// no project of the workspace has is an error. If you name none, it
    /// takes all dependencies that are projects of the workspace, and
    /// leaves the others alone. In a project that uses pnpm 11 or older,
    /// it needs a name.
    #[usage(long, conflicts("--global", "--latest", "--no-save"))]
    pub workspace: bool,
    #[usage(flatten)]
    pub cache: crate::cli_args::OfflineArgs,
    #[usage(flatten)]
    pub lockfile: crate::cli_args::HiddenLockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

impl UpdateArgs {
    fn pnpmfile_flags(&self) -> crate::pnpmfile::PnpmfileFlags {
        crate::pnpmfile::PnpmfileFlags {
            ignore: self.ignore_pnpmfile,
            local: self.pnpmfile.clone(),
            global: self.global_pnpmfile.clone(),
        }
    }
}

/// Whether an update must KEEP the version already pinned, rather than move to
/// `candidate`.
///
/// Both `--latest` downgrade guards reduce to this one comparison; only the
/// candidate differs. Against the registry's `latest` dist-tag it preserves a
/// prerelease pin the publisher has moved below. Against the release-age
/// window's own `latest` pick it preserves an installed version the window
/// would otherwise walk backwards from (#722) — that pick is an older version
/// standing for the tag, so it can land below what is installed.
///
/// Either pin outranking the candidate is enough: the manifest may carry an
/// exact pin, the lockfile a resolved version, and neither is authoritative
/// over the other for this purpose.
fn pin_outranks(
    manifest_pin: Option<&node_semver::Version>,
    locked_pin: Option<&node_semver::Version>,
    candidate: &node_semver::Version,
) -> bool {
    manifest_pin.is_some_and(|v| v > candidate) || locked_pin.is_some_and(|v| v > candidate)
}

pub async fn run(
    args: UpdateArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<Option<i32>> {
    run_inner(args, filter, None).await
}

async fn run_inner(
    args: UpdateArgs,
    mut filter: aube_workspace::selector::EffectiveFilter,
    recursive: Option<&mut RecursiveCatalogChoices>,
) -> miette::Result<Option<i32>> {
    if args.lockfile_only && args.lockfile.frozen_lockfile {
        return Err(miette::miette!(
            "--lockfile-only cannot be combined with --frozen-lockfile"
        ));
    }
    args.cache.install_overrides();
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    let depth = parse_depth(args.depth.as_deref())?;
    if args.global {
        return run_global(args).await;
    }
    if args.workspace {
        ensure_workspace(&crate::dirs::cwd()?)?;
    }
    if !filter.is_empty() {
        // Discussion #602: `aube update -r` is expected to bump the
        // workspace root's deps too — pnpm leaves that off by default
        // (`include-workspace-root: false`), but for `update`/`outdated`
        // omitting the root makes the recursive run feel broken when
        // the project keeps shared dev tooling at the root.
        filter.include_workspace_root = true;
        return run_filtered(args, &filter).await;
    }
    // `--workspace` takes the name alone, as pnpm does.
    if !args.workspace {
        reject_unsupported_pkg_specs(&args.packages)?;
    }
    let mut cwd = crate::dirs::project_root()?;
    // `-w/--workspace-root`: act on the workspace root manifest
    // regardless of which sub-package the user ran from. Mirrors
    // `pnpm -w update`. Falls back to the original project root when
    // there's no workspace above (single-project install) so the
    // flag stays safe in shell aliases. Must run before the project
    // lock is acquired so we lock the right directory.
    if args.workspace_root
        && let Some(root) = crate::dirs::find_workspace_root(&cwd)
    {
        cwd = root;
    }
    let lock = super::take_install_project_lock(&cwd)?;
    if !args.dev_preinstall_already_run {
        let scripts = super::LifecycleScripts::for_cwd(&cwd, args.ignore_scripts);
        install::run_dev_preinstall(scripts, &cwd, false, args.lockfile_only, Some("update"))
            .await?;
        if runs_project_lifecycle(&args) {
            install::run_root_preinstall(scripts, &cwd, args.lockfile_only, "update").await?;
        }
    }
    let manifest = aube_manifest::PackageJson::from_path(&cwd.join("package.json"))
        .map_err(miette::Report::new)
        .wrap_err("failed to read package.json")?;
    let root = match crate::dirs::find_workspace_root(&cwd) {
        Some(ws) if ws != cwd && resolve_shared_workspace_lockfile(&ws) => ws,
        _ => cwd.clone(),
    };
    let update = Update::at(root, &args, depth).await?;
    match update.plan(&cwd, manifest, recursive).await? {
        Planned::Update(project) => update.apply(vec![*project]).await?,
        Planned::Nothing => return Ok(None),
        Planned::Cancelled => return Ok(Some(130)),
    }

    // Propagate `--ignore-pnpmfile` / `--pnpmfile` / `--global-pnpmfile`
    // into the chained install. Frozen-prefer normally short-circuits to
    // a no-op fetch/link, but if the lockfile we just wrote falls out of
    // sync (drift, manual edits, future chained calls) the install would
    // re-resolve and re-attach the pnpmfile hook — silently overriding
    // the flags the user passed to `aube update`.
    let mut chained = chained_install_options(&args);
    // `preResolution` already ran above, before this command's own
    // resolve. pnpm fires it once per install operation, so letting the
    // chained install fire it again would run the user's hook twice for
    // one `aube update`.
    chained.pre_resolution_hook_already_ran = true;
    if runs_project_lifecycle(&args) {
        // The updated project plus the workspace root, whose hooks
        // pnpm runs for any install in the workspace.
        let workspace_root = crate::dirs::find_workspace_root(&cwd).unwrap_or_else(|| cwd.clone());
        let project = super::workspace_importer_path(&workspace_root, &cwd)?;
        chained.skip_root_lifecycle = false;
        chained.root_preinstall_already_ran = true;
        chained.lifecycle_importers = Some(BTreeSet::from([".".to_string(), project]));
    }
    install::run_with_project_lock(chained, &lock).await?;

    Ok(None)
}

/// One run of the command. The projects it updates share a lockfile, so they
/// resolve together, by the settings, overrides, catalogs and hooks of the
/// directory that lockfile is in.
struct Update<'a> {
    args: &'a UpdateArgs,
    depth: usize,
    /// The workspace root, or a project with a lockfile of its own.
    root: PathBuf,
    /// The manifest at `root`.
    manifest: PackageJson,
    lockfile: Option<LockfileGraph>,
    catalogs: super::CatalogMap,
    ignored_optional: BTreeSet<String>,
    /// The format of the lockfile this run writes.
    lockfile_kind: aube_lockfile::LockfileKind,
    /// For `--latest`, the projects of the workspace and how an install links them.
    workspace: Option<(Vec<(PathBuf, PackageJson)>, aube_workspace::graph::Linking)>,
    /// For `--workspace`, the projects that packages are taken from.
    members: Option<MemberVersions>,
}

enum Planned {
    Update(Box<ProjectUpdate>),
    /// Nothing here to update. Said already, unless the names are another
    /// project's.
    Nothing,
    /// The picker was cancelled (Ctrl-C / Esc), which is exit code 130.
    Cancelled,
}

/// What one project updates.
struct ProjectUpdate {
    dir: PathBuf,
    /// Its key in the lockfile: its path from [`Update::root`].
    importer: String,
    manifest: PackageJson,
    /// `manifest` with the ranges the command names. The real one is written
    /// once everything resolved.
    asks: PackageJson,
    /// Those that `asks` has a tag from the command for.
    picks: BTreeMap<String, Pick>,
    /// Each direct dependency's range and the section it is read from.
    declarations: Declarations,
    /// The direct dependencies the flags include, with what each asks for.
    specifiers: BTreeMap<String, String>,
    /// The package each of those installs, by its own spec or its catalog entry's.
    real_names: BTreeMap<String, String>,
    /// The direct dependencies to update, and the indirect ones, by name.
    keys: Vec<String>,
    indirect: BTreeSet<String>,
    /// The project's own peers to update, which keep the ranges it gives them.
    peers: BTreeSet<String>,
    /// What the command asks for by `<name>@<spec>`, or a picker's choice.
    explicit_specs: BTreeMap<String, String>,
    /// What is saved for those that `--workspace` takes from the workspace.
    from_workspace: BTreeMap<String, String>,
    latest: bool,
    /// Whether a `^` or `~` range follows the version it resolved to.
    follows: bool,
    catalog_targets: Vec<CatalogUpdateTarget>,
    unlocked: aube_resolver::Unlocked,
}

type Declarations = BTreeMap<String, (String, DepType)>;

impl ProjectUpdate {
    /// Whether the command names a new range for `key`.
    fn renames_range(&self, key: &str) -> bool {
        self.latest || self.explicit_specs.contains_key(key)
    }

    /// Writes `ranges` to the `package.json`. Returns whether it changed.
    fn write_ranges(&mut self, ranges: BTreeMap<String, String>) -> miette::Result<bool> {
        if ranges.is_empty() {
            return Ok(false);
        }
        for (key, range) in ranges {
            let section = self.declarations[&key].1;
            section_mut(&mut self.manifest, section).insert(key, range);
        }
        super::write_manifest_dep_sections(&self.dir.join("package.json"), &self.manifest)?;
        Ok(true)
    }
}

impl<'a> Update<'a> {
    async fn at(root: PathBuf, args: &'a UpdateArgs, depth: usize) -> miette::Result<Self> {
        let manifest = super::load_manifest_or_default(&root)?;
        let (workspace, _) = aube_manifest::workspace::load_both(&root).unwrap_or_default();
        let lockfile_kind = super::lockfile_kind_for_write(&root)?;
        let read = install::lockfile_to_update(&root, ".", &manifest)?;
        let lockfile = match read.warn().parsed {
            Some((mut graph, _)) => {
                super::ignored_builds::complete_approved_commits(&root, &mut graph)?;
                if matches!(
                    lockfile_kind,
                    LockfileKind::Npm | LockfileKind::NpmShrinkwrap
                ) {
                    drop_deleted_members(&mut graph, &root);
                }
                let client = super::make_client(&root);
                let completed = install::with_later_npm_fields(Some(&graph), &client, &root);
                Some(completed.await?.unwrap_or(graph))
            }
            None => None,
        };
        let links_by_range =
            aube_util::engine_context().member_pick == aube_util::pkg::MemberPick::Member;
        Ok(Update {
            args,
            depth,
            lockfile,
            catalogs: super::load_workspace_catalogs(&root)?,
            ignored_optional: aube_manifest::effective_ignored_optional_dependencies(
                &manifest, &workspace,
            ),
            lockfile_kind,
            workspace: match crate::dirs::find_workspace_root(&root) {
                Some(workspace) if args.latest && links_by_range => {
                    let mut dirs = aube_workspace::find_workspace_packages(&workspace)
                        .map_err(miette::Report::new)
                        .wrap_err("failed to discover workspace packages")?;
                    dirs.push(workspace.clone());
                    let projects = dirs.into_iter().filter_map(|dir| {
                        let manifest = PackageJson::from_path(&dir.join("package.json")).ok()?;
                        Some((dir, manifest))
                    });
                    let linking = super::workspace_linking(&workspace, &workspace)?;
                    Some((projects.collect(), linking))
                }
                _ => None,
            },
            members: args.workspace.then(|| MemberVersions::of(&root)),
            manifest,
            root,
        })
    }

    /// A name in several sections counts once, as the declaration whose range the
    /// resolver goes by: that one is read and rewritten.
    fn declared(&self, importer: &str, manifest: &PackageJson) -> Declarations {
        let precedence =
            aube_lockfile::SectionPrecedence::of(self.lockfile_kind).for_importer(importer);
        aube_lockfile::declared_dependencies(manifest, &self.ignored_optional, precedence, |_| {
            false
        })
        .map(|dep| {
            let section = aube_lockfile::range_section(manifest, precedence, dep.name, dep.section);
            (dep.name.clone(), (dep.range.clone(), section))
        })
        .collect()
    }

    /// Which of `specifiers`, the dependencies of the project in `dir`, are linked to a
    /// project of the workspace by the range they have. `--latest` has nothing newer for
    /// those: a tag would swap the local package for the registry's. Bun leaves them alone,
    /// and pnpm weighs the two versions in the resolve. In an npm project, a range can lead to
    /// what the root has from a folder or an archive as well.
    fn linked_members(
        &self,
        importer: &str,
        dir: &Path,
        manifest: &PackageJson,
        specifiers: &BTreeMap<String, String>,
    ) -> BTreeSet<String> {
        let Some((projects, linking)) = &self.workspace else {
            return BTreeSet::new();
        };
        let projects: Vec<_> = projects.iter().map(|(dir, it)| (&**dir, it)).collect();
        let siblings = aube_workspace::graph::Siblings::new(&projects, linking);
        let is_npm = super::install::settings::links_file_directories(Some(self.lockfile_kind));
        let locked = self.lockfile.as_ref().filter(|_| is_npm);
        let is_local = |name: &str, spec: &str| {
            let found = locked.and_then(|locked| lookup_pkg(locked, importer, name));
            found.is_some_and(|package| {
                package.local_source.is_some() && aube_semver::satisfies(&package.version, spec)
            })
        };
        let linked = specifiers.iter().filter(|(name, spec)| {
            is_local(name, spec) || siblings.resolve(dir, manifest, name, spec).is_some()
        });
        linked.map(|(name, _)| name.clone()).collect()
    }

    /// What `--workspace` saves for those of `keys` that it takes from the workspace.
    fn workspace_specs(
        &self,
        keys: &[String],
        specifiers: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let Some(members) = &self.members else {
            return BTreeMap::new();
        };
        let protocol = super::with_settings_ctx(&self.root, |ctx| {
            aube_settings::resolved::save_workspace_protocol(ctx)
        });
        let saved = keys.iter().filter_map(|key| {
            let version = members.version_of(key).ok()?;
            let range = specifier::member_range(&specifiers[key]);
            let prefix = specifier::operator(range).unwrap_or("^");
            let convention = aube_util::engine_context().add_convention;
            let saved =
                specifier::from_workspace(convention, protocol, None, range, prefix, version);
            Some((key.clone(), saved))
        });
        saved.collect()
    }

    /// Works out what the project in `dir` updates. In a `recursive` run each
    /// project takes the names it has and leaves the rest to the others.
    async fn plan(
        &self,
        dir: &Path,
        manifest: PackageJson,
        mut recursive: Option<&mut RecursiveCatalogChoices>,
    ) -> miette::Result<Planned> {
        let args = self.args;
        let existing = self.lockfile.as_ref();
        let importer = super::workspace_importer_path(&self.root, dir)?;
        let UpdateSettings {
            ignored: ignored_updates,
            rewrites_specifier,
        } = resolve_update_settings(dir, &manifest);
        // The rich tri-state picker (embedder-gated) replaces both the
        // pre-selected multiselect and the `--latest` flag's global reach in
        // interactive mode; see `pick_update_rich`.
        let rich_picker = args.interactive && aube_util::embedder().rich_update_picker;
        let declarations = self.declared(&importer, &manifest);
        // `--prod`, `--dev` and `--no-optional` say which names to update, by any
        // section that lists them, as in pnpm.
        let included = |name: &String| {
            [
                (!args.dev, &manifest.dependencies),
                (!args.prod, &manifest.dev_dependencies),
                (
                    !args.dev && !args.no_optional,
                    &manifest.optional_dependencies,
                ),
            ]
            .iter()
            .any(|(included, section)| *included && section.contains_key(name))
        };
        let all_specifiers: BTreeMap<String, String> = declarations
            .iter()
            .filter(|(name, _)| included(name))
            .map(|(name, (range, _))| (name.clone(), range.clone()))
            .collect();
        // Set of every direct manifest key, ignoring `--prod`/`--dev`/
        // `--no-optional` filters. Used below to distinguish "flag-excluded
        // direct dep" from "truly indirect dep" — without this, a devDep
        // named under `--prod` would miss `all_specifiers`, fall through to
        // the indirect-dep branch, pass `in_graph` (the lockfile carries
        // every dep regardless of bucket), and get silently re-resolved.
        let all_direct_keys: BTreeSet<&str> = manifest
            .dependencies
            .keys()
            .chain(manifest.dev_dependencies.keys())
            .chain(manifest.optional_dependencies.keys())
            .map(String::as_str)
            .collect();

        // The peers this project declares in no other section and had installed for
        // it. An update moves them too, and leaves their ranges alone.
        let installed = existing.and_then(|graph| graph.importers.get(&importer));
        let own_peers: BTreeSet<&str> = installed
            .into_iter()
            .flatten()
            .map(|dep| dep.name.as_str())
            .filter(|name| {
                manifest.peer_dependencies.contains_key(*name) && !all_direct_keys.contains(name)
            })
            .collect();

        // What this project's own part of the lockfile holds. A shared workspace
        // lockfile also carries every other member's tree; a name found only there
        // is not a dependency of this project (nubjs/nub#1001).
        let own_names = match existing {
            Some(graph) if !args.packages.is_empty() => importer_package_names(graph, &importer),
            _ => BTreeSet::new(),
        };
        let names: Vec<String> = args
            .packages
            .iter()
            .filter(|raw| {
                let name = split_pkg_arg(raw).0;
                recursive.is_none()
                    || is_pattern(name)
                    || all_specifiers.contains_key(name)
                    || ((self.depth > 0 || own_peers.contains(name))
                        && own_names.contains(name)
                        && !all_direct_keys.contains(name))
            })
            .cloned()
            .collect();

        // Parse `<pkg>@<spec>` arg syntax into a per-key target spec. A
        // concrete version or range (`foo@3.0.1`, `foo@~2`) pins the named
        // entry to that spec (`pnpm update foo@3.0.1`); a dist-tag
        // (`foo@latest`, `foo@beta`) is the bump-past-range case. Both are
        // honored by injecting the spec as the resolver range for that key
        // below. Version/range args and `@latest` then glue the manifest's
        // existing operator back onto the resolved version — `^3.0.0` +
        // `foo@3.0.1` yields `^3.0.1`, matching pnpm (the arg's own operator,
        // if any, is discarded) — while a non-`latest` dist-tag writes an
        // exact pin (see the rewrite loop). The `latest` dist-tag is just one
        // possible spec value; the separate `--latest` FLAG (`args.latest`,
        // whole-project scope) keeps its own `preserve_pin` downgrade guard
        // below.
        let mut explicit_specs: BTreeMap<String, String> = BTreeMap::new();
        let requested = expand_patterns(
            &names,
            &all_specifiers.keys().map(String::as_str).collect(),
            &own_names
                .iter()
                .map(String::as_str)
                .filter(|name| self.members.is_none() && !all_direct_keys.contains(name))
                .collect(),
            &ignored_updates,
        );
        if requested.is_empty() && !args.packages.is_empty() {
            if recursive.is_some() {
                return Ok(Planned::Nothing);
            }
            return Err(miette!(
                "no dependency matches {}",
                args.packages.join(", ")
            ));
        }
        let mut packages: Vec<String> = requested
            .iter()
            .map(|raw| {
                let (name, spec) = split_pkg_arg(raw);
                // A concrete `<spec>` pins the entry; an empty spec (`foo@`)
                // is pnpm's bare in-range update, so leave it unmapped and it
                // flows the same path as bare `foo`.
                if let Some(s) = spec
                    && !s.is_empty()
                    && self.members.is_none()
                {
                    explicit_specs.insert(name.to_string(), s.to_string());
                }
                name.to_string()
            })
            .collect();
        if let Some(members) = &self.members {
            for name in &packages {
                members.version_of(name)?;
            }
            // Alone, the option names what the project has from the workspace, since pnpm 12.
            // Where that's nothing, and in older releases, it's a plain update.
            let names_none = packages.is_empty() && !args.interactive;
            if names_none && aube_util::engine_context().pnpm_reaches((12, 0, 0)) {
                let held = all_specifiers.keys().filter(|name| members.has(name));
                packages.extend(held.filter(|name| !ignored_updates.matches(name)).cloned());
            }
        }
        let packages = &packages[..];

        // The package each one installs and in what range, by its own spec or its catalog
        // entry's.
        let (real_names, ranges): (BTreeMap<String, String>, BTreeMap<String, String>) =
            all_specifiers
                .iter()
                .map(|(key, spec)| {
                    let entry =
                        catalog_name(spec).and_then(|catalog| self.catalogs.get(catalog)?.get(key));
                    let spec = entry.unwrap_or(spec);
                    let real_name = specifier::real_name(key, spec).to_string();
                    let range = specifier::range_of(spec).to_string();
                    ((key.clone(), real_name), (key.clone(), range))
                })
                .unzip();

        // Determine which packages to update.
        //
        // Args split into direct (in package.json) vs indirect (only in the
        // lockfile). pnpm allows `pnpm update <indirect-pkg>` to refresh a
        // transitive dep without touching package.json — match that. Direct
        // args land in `manifest_keys_to_update` and drive the rewrite path;
        // indirect args go into `indirect_arg_names`.
        let update_all = packages.is_empty();
        let mut indirect_arg_names: BTreeSet<String> = BTreeSet::new();
        if !update_all {
            for name in packages {
                if all_specifiers.contains_key(name.as_str()) {
                    if ignored_updates.matches(name) {
                        return Err(miette!(
                            "package '{name}' is ignored by update.ignoreDeps \
                             (or legacy updateConfig.ignoreDependencies)"
                        ));
                    }
                    continue;
                }
                // Direct dep excluded by `--prod`/`--dev`/`--no-optional`.
                // Match the pre-indirect-support behavior so the flag
                // mismatch is visible — otherwise the dep would slip into
                // the indirect path below and silently re-resolve.
                if all_direct_keys.contains(name.as_str()) {
                    if !declarations.contains_key(name) {
                        continue; // only declared as an ignored optional dependency
                    }
                    return Err(miette!("package '{name}' is not a dependency"));
                }
                // Indirect dep: in this project's lockfile, by its own name or as
                // the real name of an aliased entry.
                if (self.depth == 0 && !own_peers.contains(name.as_str()))
                    || !own_names.contains(name.as_str())
                {
                    let declared_by = existing
                        .map(|g| importers_declaring(g, name, &importer, &self.root))
                        .unwrap_or_default();
                    if let Some(member) = declared_by.first() {
                        return Err(miette!(
                            help = format!(
                                "run `{prog} --filter {member} update {name}`, or `{prog} update -r {name}` to update it in every project that declares it",
                                prog = aube_util::prog()
                            ),
                            "package '{name}' is not a dependency of this project (declared by {})",
                            declared_by.join(", ")
                        ));
                    }
                    return Err(miette!("package '{name}' is not a dependency"));
                }
                if ignored_updates.matches(name) {
                    return Err(miette!(
                        "package '{name}' is ignored by update.ignoreDeps \
                         (or legacy updateConfig.ignoreDependencies)"
                    ));
                }
                indirect_arg_names.insert(name.clone());
            }
        }
        let mut manifest_keys_to_update: Vec<String> = if update_all {
            all_specifiers
                .keys()
                .filter(|name| !ignored_updates.matches(name))
                .cloned()
                .collect()
        } else {
            packages
                .iter()
                .filter(|p| all_specifiers.contains_key(p.as_str()))
                .filter(|p| {
                    if ignored_updates.matches(p) {
                        tracing::info!(
                            "skipping {p} (update.ignoreDeps or legacy updateConfig.ignoreDependencies)"
                        );
                        false
                    } else {
                        true
                    }
                })
                .cloned()
                .collect()
        };
        let linked = match args.latest && !rich_picker {
            true => self.linked_members(&importer, dir, &manifest, &all_specifiers),
            false => BTreeSet::new(),
        };
        // `--latest`: pre-compute the set of direct deps that should NOT be
        // rewritten because the user is already on a version newer than the
        // registry's `latest` dist-tag. Mirrors pnpm's regression guard from
        // #7436 — a user pinned at `"3.0.0-rc.0"` while latest=`2.0.0`
        // shouldn't be silently downgraded by `update --latest`.
        //
        // Two version sources feed this check:
        //   - The manifest spec (`exact_pin_version`) — picks up exact
        //     prerelease pins even when no lockfile exists yet.
        //   - The LOCKED version from `existing` — picks up caret/tilde
        //     prerelease ranges (e.g. `"^3.0.0-rc.1"`) and dist-tag
        //     specifiers (`"next"`) that resolved to a version above the
        //     registry's current `latest`. Discussion #623: caret-prefix
        //     prereleases were getting downgraded because `exact_pin_version`
        //     only recognized bare exact pins.
        //
        // Only applied to bulk updates (no positional args). When the user
        // explicitly names a package — `aube update --latest <pkg>` or
        // `aube update <pkg>@latest` — they're opting in to whatever the
        // registry's `latest` says, even when that downgrades a prerelease
        // (matching pnpm's behavior for `pnpm update <pkg>@latest`).
        //
        // Computed BEFORE the interactive picker so preserve-pin entries are
        // hidden from the picker — otherwise the picker would surface a
        // phantom downgrade row that the post-picker rewrite path then
        // ignores.
        //
        // Skipped in rich-picker mode: the tri-state picker applies the same
        // downgrade guard per-cell (`update_picker::build_row` drops a `latest`
        // cell at-or-below `current`), so a "latest" pick can never name a
        // preserve-pin key and the pre-fetch here would be a redundant network
        // round.
        //
        // NOT gated on `update_all`: `update <pkg> --latest` and `update
        // <pkg>@latest` make the same pick and downgrade identically, so
        // scoping the guard to whole-project `--latest` left two of the three
        // latest-targeting paths unprotected.
        let preserve_pin: BTreeSet<String> = if (args.latest || !explicit_specs.is_empty())
            && !rich_picker
        {
            let client = std::sync::Arc::new(super::make_client(&self.root));
            let named = super::NamedRequests::new(&self.root, &client);
            // The release-age window is checked against per-version publish times,
            // which the abbreviated packument does not carry — so a project with a
            // window in effect needs the full document here, exactly as `outdated`
            // does. `None` means no window and the age arm below is skipped.
            let age_gate = super::outdated::age_gate_for(&self.root)?;
            let full_cache_dir = super::packument_full_cache_dir_for_cwd(&self.root);
            let mut handles = Vec::new();
            for key in &manifest_keys_to_update {
                let original = all_specifiers.get(key).map(String::as_str).unwrap_or("");
                if keeps_source(original, explicit_specs.contains_key(key)) {
                    continue;
                }
                let real_name = real_names[key].clone();
                let package = asked_package(&named, key, original, &real_name);
                // Candidate "current" versions to compare against the registry
                // `latest`: the manifest pin (if exact) and the locked version
                // (if any). Either tipping above latest is enough to preserve.
                let manifest_pin =
                    exact_pin_version(original).and_then(|p| node_semver::Version::parse(p).ok());
                let locked_pin = existing
                    .and_then(|g| lookup_pkg(g, &importer, key))
                    .and_then(|p| node_semver::Version::parse(&p.version).ok());
                if manifest_pin.is_none() && locked_pin.is_none() {
                    continue;
                }
                // Only a `latest`-derived target belongs in this guard at all. An
                // explicit `<pkg>@<version>` is a deliberate pin the user typed —
                // downgrade included — and must resolve as typed.
                //
                // This SKIPS the key rather than just gating the age arm: both
                // guards here are latest-derived, so letting an explicit target
                // reach the prerelease arm would preserve the pin and silently
                // ignore the version asked for. Broadening the outer condition to
                // cover `<pkg>@latest` is what first exposed a key with an
                // explicit spec to this block.
                let targets_latest = explicit_specs
                    .get(key)
                    .map_or(args.latest && !linked.contains(key), |spec| {
                        spec == "latest"
                    });
                if !targets_latest {
                    continue;
                }
                let key_owned = key.clone();
                let client = client.clone();
                let age_gate = age_gate.clone();
                let cache_dir = super::packument_cache_dir_for_cwd(&self.root);
                let full_cache_dir = full_cache_dir.clone();
                client.ask_for_newest(&package);
                handles.push(tokio::spawn(async move {
                    // A fetch failure here would silently fall through to the
                    // rewrite path and downgrade the prerelease pin — exactly
                    // what this guard is supposed to prevent. Surface the
                    // underlying error via tracing so the user can spot a
                    // transient registry failure that broke the guard, then
                    // continue with the resolver path (which has its own
                    // retry/cache semantics and may still succeed).
                    let want_time = age_gate.is_some();
                    let fetched = if want_time {
                        client
                            .fetch_packument_with_time_cached(&package, &full_cache_dir)
                            .await
                    } else {
                        client.fetch_packument_cached(&package, &cache_dir).await
                    };
                    let packument = match fetched {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!(
                                code = aube_codes::warnings::WARN_AUBE_PRERELEASE_CHECK_SKIPPED,
                                "skipping prerelease-preservation check for {real_name}: {e}"
                            );
                            return None;
                        }
                    };
                    let latest_v = packument.dist_tags.get("latest")?;
                    let Ok(parsed_latest) = node_semver::Version::parse(latest_v) else {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PRERELEASE_CHECK_SKIPPED,
                            "skipping prerelease-preservation check for {real_name}: \
                             registry returned non-semver latest dist-tag {latest_v:?}"
                        );
                        return None;
                    };
                    let above_latest =
                        pin_outranks(manifest_pin.as_ref(), locked_pin.as_ref(), &parsed_latest);

                    // An older version stands for a blocked `latest` (#681). With a
                    // window wider than the installed version's own age that
                    // lands BELOW it, and the rewrite path would then install the
                    // downgrade — silently, and rewriting package.json with it.
                    // Preserve the pin instead, matching what the interactive picker
                    // already does per-cell (`update_picker::build_row` drops a
                    // `latest` cell at-or-below `current`) and what the report now
                    // shows (`outdated::latest_pick`).
                    let gated_below = want_time
                        && age_gate.as_ref().is_some_and(|g| {
                            match aube_resolver::pick_version_for_add(
                                &packument,
                                &real_name,
                                "latest",
                                Some(g),
                            ) {
                                aube_resolver::PickResult::Found(m) => {
                                    node_semver::Version::parse(&m.version).is_ok_and(|picked| {
                                        pin_outranks(
                                            manifest_pin.as_ref(),
                                            locked_pin.as_ref(),
                                            &picked,
                                        )
                                    })
                                }
                                // A refusal installs nothing, so there is no
                                // downgrade to guard against here.
                                _ => false,
                            }
                        });

                    (above_latest || gated_below).then_some(key_owned)
                }));
            }
            let mut set = BTreeSet::new();
            for h in handles {
                if let Ok(Some(key)) = h.await {
                    set.insert(key);
                }
            }
            set
        } else {
            BTreeSet::new()
        };

        if args.interactive && !manifest_keys_to_update.is_empty() {
            if rich_picker {
                match pick_update_rich(
                    &manifest_keys_to_update,
                    &manifest,
                    &all_specifiers,
                    &real_names,
                    &ranges,
                    &explicit_specs,
                    existing,
                    &importer,
                    &self.root,
                    args.no_save,
                )
                .await?
                {
                    RichPick::Cancelled => return Ok(Planned::Cancelled),
                    RichPick::NotLocked(names) if indirect_arg_names.is_empty() => {
                        eprintln!(
                            "Not in the lockfile yet: {}. Run `{}` first.",
                            names.join(", "),
                            aube_util::cmd("install")
                        );
                        return Ok(Planned::Nothing);
                    }
                    RichPick::NothingOutdated | RichPick::NotLocked(_) => {
                        if indirect_arg_names.is_empty() {
                            eprintln!("All dependencies up to date.");
                            return Ok(Planned::Nothing);
                        }
                        // Named indirect deps still update even when no direct dep
                        // has an offerable row: fall through with an empty direct
                        // selection, matching the demand path's empty-set return.
                        manifest_keys_to_update.clear();
                    }
                    RichPick::Selected(sel) => {
                        if sel.is_empty() && indirect_arg_names.is_empty() {
                            eprintln!("No packages selected.");
                            return Ok(Planned::Nothing);
                        }
                        apply_rich_selection(
                            &sel,
                            &mut manifest_keys_to_update,
                            &mut explicit_specs,
                        );
                    }
                }
            } else {
                let mut picker_keys = manifest_keys_to_update.clone();
                let previously_selected = recursive
                    .as_deref()
                    .map(|choices| {
                        apply_previous_catalog_choices(&mut picker_keys, &all_specifiers, choices)
                    })
                    .unwrap_or_default();
                let selection = if picker_keys.is_empty() {
                    InteractiveSelection {
                        selected: BTreeSet::new(),
                        shown: BTreeSet::new(),
                    }
                } else {
                    match pick_update_interactively(
                        &picker_keys,
                        &manifest,
                        &all_specifiers,
                        &real_names,
                        &ranges,
                        existing,
                        &importer,
                        &preserve_pin,
                        &self.root,
                        args.latest,
                    )
                    .await?
                    {
                        Some(sel) => sel,
                        None => return Ok(Planned::Cancelled),
                    }
                };
                if let Some(choices) = recursive.as_mut() {
                    record_recursive_catalog_choices(
                        choices,
                        &all_specifiers,
                        &selection.shown,
                        &selection.selected,
                    );
                }
                let selected: BTreeSet<String> = selection
                    .selected
                    .into_iter()
                    .chain(previously_selected)
                    .collect();
                if selected.is_empty() && indirect_arg_names.is_empty() {
                    eprintln!("No packages selected.");
                    return Ok(Planned::Nothing);
                }
                manifest_keys_to_update.retain(|key| selected.contains(key));
            }
        }

        let from_workspace = match update_all && !args.interactive {
            true => BTreeMap::new(),
            false => self.workspace_specs(&manifest_keys_to_update, &all_specifiers),
        };
        explicit_specs.retain(|key, _| !from_workspace.contains_key(key));

        // Derived after the picker, whose choices count as named specs. In the rich
        // one they are all that counts: `-i` and `-i --latest` are the same picker,
        // and the flag must not drag an in-range pick past its range.
        let latest = args.latest && !rich_picker;
        let names_ranges = latest || !explicit_specs.is_empty();
        let renames_range =
            |key: &str| explicit_specs.contains_key(key) || (latest && !linked.contains(key));
        // Outside `--latest` and `--no-save`, a `^` or `~` range also follows the
        // version it resolved to. Per key: a bare one does beside `<pkg>@latest`.
        let follows = !latest && rewrites_specifier && !args.no_save;

        // Another dependency on the package an alias names keeps its version.
        let real_names_to_update: BTreeSet<&str> = manifest_keys_to_update
            .iter()
            .map(|key| (key, real_names[key].as_str()))
            .filter(|(key, name)| key == name || !all_direct_keys.contains(name))
            .map(|(_, name)| name)
            .collect();

        let mut catalog_targets = Vec::new();
        // A `catalog:` dep gets the same two rewrites as a plain range, applied
        // to the catalog entry: `--latest` / `<pkg>@latest` re-resolve it at
        // `latest`, and the cosmetic floor-bump tracks the resolved in-range
        // version for a `^` / `~` entry (pnpm 10 and 11 both bump it).
        if (names_ranges || follows) && !args.no_save {
            for key in &manifest_keys_to_update {
                let explicit = renames_range(key);
                if (!explicit && !follows) || preserve_pin.contains(key) {
                    continue;
                }
                let original = all_specifiers.get(key).map(String::as_str).unwrap_or("");
                let Some(catalog) = catalog_name(original) else {
                    continue;
                };
                let Some(original_range) = self
                    .catalogs
                    .get(catalog)
                    .and_then(|entries| entries.get(key))
                    .cloned()
                else {
                    continue;
                };
                if !explicit && !specifier::follows_updates(&original_range) {
                    continue;
                }
                let Some(source) = super::catalog_entry_source(&self.root, catalog, key) else {
                    continue;
                };
                let wanted = explicit.then(|| {
                    let target = explicit_specs.get(key).map_or("latest", String::as_str);
                    specifier::with_range(&original_range, &real_names[key], target)
                });
                catalog_targets.push(CatalogUpdateTarget {
                    manifest_key: key.clone(),
                    catalog: catalog.to_string(),
                    original_range,
                    wanted,
                    source,
                });
            }
        }

        // The manifest the resolver gets. `workspace:` specs are skipped: they
        // refer to local packages, not registry versions. `preserve_pin` entries
        // (a manifest pin newer than the dist-tag latest) stay too, so the
        // resolver comes back to the original version and the pin is left alone.
        let mut asks = manifest.clone();
        let mut picks = BTreeMap::new();
        if names_ranges && !args.no_save {
            for key in &manifest_keys_to_update {
                if !renames_range(key) {
                    continue;
                }
                let real_name = &real_names[key];
                let original = all_specifiers.get(key).map(String::as_str).unwrap_or("");
                if keeps_source(original, explicit_specs.contains_key(key))
                    || aube_util::pkg::is_catalog_spec(original)
                    || preserve_pin.contains(key)
                {
                    continue;
                }
                // Concrete `<pkg>@<spec>` args inject their own spec as the
                // resolver range; the `--latest` flag (no per-key spec) and
                // `<pkg>@latest` inject the `latest` dist-tag.
                let target = explicit_specs
                    .get(key)
                    .map(String::as_str)
                    .unwrap_or("latest");
                if is_tag(target) {
                    picks.insert(key.clone(), Pick::Tagged);
                }
                let new_spec = specifier::with_range(original, real_name, target);
                section_mut(&mut asks, declarations[key].1).insert(key.clone(), new_spec);
            }
        }

        for (key, saved) in &from_workspace {
            section_mut(&mut asks, declarations[key].1).insert(key.clone(), saved.clone());
        }

        let peers: BTreeSet<String> = own_peers
            .into_iter()
            .filter(|name| {
                if update_all {
                    !args.interactive && !args.dev && !ignored_updates.matches(name)
                } else {
                    indirect_arg_names.contains(*name) && !explicit_specs.contains_key(*name)
                }
            })
            .map(str::to_string)
            .collect();
        // Which part of the project's tree may leave its locked versions, by
        // pnpm's rule. A dependency being updated moves wherever the tree has it.
        // With `--latest`, or when nothing is named, so does everything below it,
        // as far down as `--depth` says. The rest keeps what the lockfile holds,
        // the other projects of a workspace included.
        let direct: BTreeSet<String> = manifest_keys_to_update
            .iter()
            .chain(&peers)
            .cloned()
            .collect();
        let unlocked: aube_resolver::Unlocked = {
            let frame = |pkg: &LockedPackage| (pkg.name.clone(), pkg.version.clone());
            let locked = existing
                .into_iter()
                .flat_map(|graph| graph.packages.values());
            let named: BTreeSet<String> = locked
                .clone()
                .filter(|pkg| {
                    let name = pkg.registry_name();
                    real_names_to_update.contains(name)
                        || indirect_arg_names.contains(name)
                        || indirect_arg_names.contains(&pkg.name)
                })
                .map(|pkg| pkg.name.clone())
                .collect();
            // `apply` settles `<indirect>@<spec>` in the lockfile it resolves from.
            let settled: BTreeSet<String> = explicit_specs
                .keys()
                .filter(|name| indirect_arg_names.contains(*name))
                .cloned()
                .collect();
            // The locked packages whose dependencies stay: all but the updated
            // trees. A package an updated tree newly moves to can be one of these,
            // when another project has it locked, so the way down counts as well.
            let whole_trees = latest || (update_all && !args.interactive);
            let mut kept: BTreeSet<(String, String)> = locked.map(frame).collect();
            if whole_trees {
                for pkg in existing.into_iter().flat_map(|graph| {
                    importer_packages(graph, &importer, |dep| direct.contains(dep))
                }) {
                    kept.remove(&frame(pkg));
                }
            }
            // A peer that the project misses has nothing above it. pnpm raises the ones that
            // are named, and since 12 all if nothing is, however deep an update goes.
            let engine = aube_util::engine_context();
            let raises_named = engine.pnpm_has_change((28, 0), (0, 0));
            let raises_all = update_all && !args.interactive && !args.dev;
            let raises_all = raises_all && engine.pnpm_reaches((12, 0, 0));
            let mut missing = indirect_arg_names.clone();
            missing.retain(|name| raises_named && !settled.contains(name));
            let declared: BTreeSet<String> = (all_direct_keys.iter().copied())
                .chain(manifest.peer_dependencies.keys().map(String::as_str))
                .map(str::to_string)
                .collect();
            let (depth, ignored) = (self.depth, ignored_updates);
            std::sync::Arc::new(move |name, above| match above.last() {
                None if declared.contains(name) => direct.contains(name),
                None => raises_all && !ignored.matches(name) || missing.contains(name),
                Some(_) if ignored.matches(name) || settled.contains(name) => false,
                Some(parent) => {
                    named.contains(name)
                        || (whole_trees
                            && above.len() <= depth
                            && (direct.contains(&above[0].0) || !kept.contains(parent)))
                }
            })
        };
        Ok(Planned::Update(Box::new(ProjectUpdate {
            dir: dir.to_path_buf(),
            importer,
            manifest,
            asks,
            picks,
            declarations,
            specifiers: all_specifiers,
            real_names,
            keys: manifest_keys_to_update,
            indirect: indirect_arg_names,
            peers,
            explicit_specs,
            from_workspace,
            latest,
            follows,
            catalog_targets,
            unlocked,
        })))
    }

    /// Resolves the projects and writes what came out: each `package.json`, the
    /// catalogs and the lockfile. The caller installs it.
    async fn apply(&self, mut projects: Vec<ProjectUpdate>) -> miette::Result<()> {
        let args = self.args;
        let mut names: Vec<&str> = args.packages.iter().map(|it| split_pkg_arg(it).0).collect();
        if names.is_empty() && projects.iter().all(|it| !it.from_workspace.is_empty()) {
            let linked = projects.iter().flat_map(|it| it.from_workspace.keys());
            let linked: BTreeSet<&str> = linked.map(String::as_str).collect();
            names.extend(linked);
        }
        match names.is_empty() {
            true => eprintln!("Updating all dependencies..."),
            false => eprintln!("Updating: {}", names.join(", ")),
        }

        let mut catalogs = self.catalogs.clone();
        let mut picks = Picks::default();
        for project in &projects {
            let of_project = project.picks.clone();
            picks.projects.insert(project.importer.clone(), of_project);
        }
        for target in projects.iter().flat_map(|project| &project.catalog_targets) {
            if let Some(wanted) = &target.wanted
                && let Some(entries) = catalogs.get_mut(&target.catalog)
            {
                entries.insert(target.manifest_key.clone(), wanted.clone());
            }
        }

        // `<indirect>@<spec>` gives the edges to that package its spec, and leaves
        // its locked copies out of the lockfile the resolver reuses.
        let mut reused = self.lockfile.clone();
        for (name, target) in projects.iter().flat_map(|project| {
            let specs = project.explicit_specs.iter();
            specs.filter(|(name, _)| project.indirect.contains(*name))
        }) {
            let Some(reused) = &mut reused else { break };
            picks.packages.insert(name.clone(), target.clone());
            reused
                .packages
                .retain(|_, pkg| pkg.name != *name && pkg.alias_of.as_ref() != Some(name));
            for parent in reused.packages.values_mut() {
                if let Some(edge) = parent.dependencies.get_mut(name) {
                    edge.clone_from(target);
                }
            }
        }

        let mut locked_gate = super::with_settings_ctx(&self.root, |ctx| {
            let policy = LockedPolicy::resolve(ctx)?;
            let mode = super::global_network_mode();
            let locked = self.lockfile.as_ref();
            Ok::<_, miette::Report>(LockedGate::start(
                &policy,
                &self.root,
                ctx,
                mode,
                locked,
                |_| None,
            ))
        })?;
        let resolver = super::build_resolver(
            &self.root,
            &self.manifest,
            catalogs,
            args.ignore_scripts,
            self.lockfile_kind,
        )?;
        let (mut resolver, hooks) = super::ResolveHooks::attach(
            resolver,
            &self.root,
            &args.pnpmfile_flags(),
            self.lockfile.as_ref(),
            &self.manifest,
        )
        .await?;
        // npm forgets the lockfile where nothing is named, and otherwise moves a
        // package up or not at all.
        if aube_util::engine_context().npm_release_age
            && !args.packages.is_empty()
            && let Some(locked) = &self.lockfile
        {
            resolver = resolver.with_kept_versions(locked);
        }
        // A project with a lockfile of its own needs the members too: a
        // `workspace:<name>@<range>` alias is rewritten to its target's directory
        // (nubjs/nub#721).
        let members = workspace_members(&self.root)?;
        resolver = resolver
            .with_project_root(self.root.clone())
            .with_picks(picks);

        let mut manifests: Vec<(String, PackageJson)> = Vec::new();
        for project in &projects {
            resolver = resolver.with_unlocked(project.importer.clone(), project.unlocked.clone());
            for name in &project.indirect {
                resolver.ask_for_newest(name);
            }
            manifests.push((project.importer.clone(), project.asks.clone()));
        }
        // Every other importer is carried over as locked (see
        // `carry_over_other_importers`), but for four kinds, which resolve here
        // with the rest of their trees still locked.
        //
        // One has a package whose dependency the lockfile lacks: a copy of it can't be
        // written, and a resolve adds the entry. One has a registry's package in the
        // place of a workspace member, which resolves too, since an npm lockfile can
        // lack it. One binds a peer to a dependency of the root that moves: that was
        // decided against the old version.
        // `<indirect>@<spec>` is out of `reused` graph-wide, so a direct dependency such
        // a project has on it is pinned to its locked version for this resolve, and its
        // range restored afterwards.
        let mut member_pins: Vec<(String, Vec<(String, String)>)> = Vec::new();
        let replaced = match &self.lockfile {
            Some(locked) => install::read_replaced_members(&self.root, locked, self.lockfile_kind)?,
            None => Default::default(),
        };
        let root_project = projects.iter().find(|project| project.importer == ".");
        if let (Some(locked), Some(reused)) = (&self.lockfile, &mut reused) {
            let mut again = importers_lacking_an_entry(locked);
            for (member, projects) in &replaced {
                again.extend(projects.iter().chain([&member.dir]).cloned());
            }
            if let Some(root) = root_project {
                let moving: BTreeSet<&str> = locked
                    .importers
                    .get(".")
                    .into_iter()
                    .flatten()
                    .filter(|dep| (root.unlocked)(&dep.name, &[]))
                    .map(|dep| dep.dep_path.as_str())
                    .collect();
                again.extend(unbind_peers_on_unlocked(locked, reused, &moving));
            }
            for importer in again {
                if manifests.iter().any(|(updated, _)| *updated == importer) {
                    continue;
                }
                let mut manifest = self.manifest_of(&importer)?;
                let unpinned = manifest.clone();
                let pins = pin_unlocked_direct_deps(
                    locked,
                    reused,
                    &importer,
                    &mut manifest,
                    &self.declared(&importer, &unpinned),
                    |name, spec| {
                        resolver.override_decides(&members, &importer, &unpinned, name, spec)
                    },
                );
                member_pins.push((importer.clone(), pins));
                manifests.push((importer, manifest));
            }
        }
        // The fourth asks for a catalog entry that changes, and moves with it.
        let changing: BTreeSet<(&str, &str)> = projects
            .iter()
            .flat_map(|project| &project.catalog_targets)
            .map(|target| (target.catalog.as_str(), target.manifest_key.as_str()))
            .collect();
        for (importer, deps) in self.lockfile.iter().flat_map(|locked| &locked.importers) {
            let moving: BTreeSet<String> = deps
                .iter()
                .filter(|dep| {
                    let spec = dep.specifier.as_deref();
                    spec.and_then(catalog_name)
                        .is_some_and(|catalog| changing.contains(&(catalog, dep.name.as_str())))
                })
                .map(|dep| dep.name.clone())
                .collect();
            if moving.is_empty() || projects.iter().any(|project| project.importer == *importer) {
                continue;
            }
            if !manifests.iter().any(|(known, _)| known == importer) {
                manifests.push((importer.clone(), self.manifest_of(importer)?));
            }
            let direct = move |name: &str, above: &[_]| above.is_empty() && moving.contains(name);
            resolver = resolver.with_unlocked(importer.clone(), std::sync::Arc::new(direct));
        }

        // What an override gives a dependency says nothing about the range its
        // project declares: written there, it could meet another override on the
        // next install. So the range stays, or becomes the one the command names,
        // as in pnpm 12.
        let overridden: Vec<BTreeSet<String>> = projects
            .iter()
            .map(|project| {
                let asks = self.declared(&project.importer, &project.asks);
                let decided = |key: &&String| {
                    asks.get(*key).is_some_and(|(spec, _)| {
                        let (path, manifest) = (&project.importer, &project.asks);
                        resolver.override_decides(&members, path, manifest, key, spec)
                    })
                };
                project.keys.iter().filter(decided).cloned().collect()
            })
            .collect();
        let mut graph = resolver
            .resolve_workspace(&manifests, reused.as_ref(), &members)
            .await
            .map_err(miette::Report::new)
            .wrap_err("failed to resolve dependencies")?;
        install::warn_replaced_members(self.lockfile_kind, &replaced);
        if cfg!(debug_assertions) {
            super::member_links::assert_members_linked(
                &self.root,
                self.lockfile_kind,
                &self.asks_before(&manifests, &projects),
                &graph,
                self.lockfile.as_ref(),
                &Default::default(),
            );
        }
        for (importer, pins) in &member_pins {
            for dep in graph.importers.get_mut(importer).into_iter().flatten() {
                if let Some((_, spec)) = pins.iter().find(|(name, _)| *name == dep.name) {
                    dep.specifier = Some(spec.clone());
                }
            }
        }
        if !args.interactive {
            let targeted: BTreeSet<&String> =
                projects.iter().flat_map(|project| &project.keys).collect();
            let blocked_updates = resolver
                .age_gated_updates(&graph)
                .into_iter()
                .filter(|update| targeted.contains(&update.name))
                .map(|update| (update.name, update.version))
                .collect();
            super::warn_age_gated_updates(&blocked_updates);
        }
        hooks
            .finish(resolver, &self.root, &self.manifest, &mut graph)
            .await?;
        if is_workspace_root(&self.root) {
            install::link_projects_of_update(&self.root, &mut graph)?;
            if let Some(locked) = self.lockfile.clone() {
                graph = carry_over_other_importers(graph, locked, self.lockfile_kind);
            }
        }
        // The last things that can refuse the result, so nothing is written yet.
        locked_gate.pass(Some(&graph)).await?;
        let unmet_peers = super::with_settings_ctx(&self.root, |ctx| {
            install::check_resolved_peers(ctx, &self.manifest, &graph, install::PeerCheck::Since12)
        })?;
        crate::patches::record_patches_on_graph(&self.root, &mut graph, self.lockfile_kind)?;

        // A `strict` catalog can still refuse one.
        let mut saving = CatalogSaving::load(
            &self.root,
            None,
            &[],
            aube_util::engine_context().add_convention,
        )?;
        let mut ranges = Vec::new();
        for (project, overridden) in projects.iter().zip(&overridden) {
            if !args.no_save {
                ranges.push(self.new_ranges(project, overridden, &mut graph, &mut saving)?);
            }
        }

        self.write_catalogs(&projects, &overridden, &mut graph)?;
        for project in &projects {
            if projects.len() > 1 {
                eprintln!(
                    "{}:",
                    project.manifest.name.as_ref().unwrap_or(&project.importer)
                );
            }
            self.report(project, &graph);
        }
        eprintln!("Resolved {} packages", graph.packages.len());
        if args.no_save {
            // The resolver kept the declared ranges, so the refreshed lockfile
            // agrees with the unchanged manifests.
            eprintln!("Skipping package.json update (--no-save)");
        } else {
            let several = projects.len() > 1;
            saving.write(&self.root, || {
                for (project, ranges) in projects.iter_mut().zip(ranges) {
                    if !project.write_ranges(ranges)? {
                        continue;
                    }
                    match project.importer.as_str() {
                        importer if several && importer != "." => {
                            eprintln!("Updated {importer}/package.json");
                        }
                        _ => eprintln!("Updated package.json"),
                    }
                }
                Ok(())
            })?;
        }

        let manifest = projects
            .iter()
            .find(|project| project.importer == ".")
            .map_or(&self.manifest, |project| &project.manifest);
        let pnpmfile = args.pnpmfile_flags();
        install::finalize_lockfile_graph(&self.root, &mut graph, manifest, &pnpmfile).await?;
        super::write_and_log_lockfile(&self.root, &graph, manifest)?;
        unmet_peers
    }

    /// The projects of `manifests` with their ranges from before the command, but without
    /// those that it names.
    fn asks_before(
        &self,
        manifests: &[(String, PackageJson)],
        projects: &[ProjectUpdate],
    ) -> Vec<(String, PackageJson)> {
        let asks = manifests.iter().filter_map(|(importer, _)| {
            let mut manifest = self.manifest_of(importer).ok()?;
            let of_it = projects.iter().filter(|it| it.importer == *importer);
            for name in of_it.flat_map(|project| project.explicit_specs.keys()) {
                manifest.dependencies.remove(name);
                manifest.dev_dependencies.remove(name);
                manifest.optional_dependencies.remove(name);
                manifest.peer_dependencies.remove(name);
            }
            Some((importer.clone(), manifest))
        });
        asks.collect()
    }

    fn manifest_of(&self, importer: &str) -> miette::Result<PackageJson> {
        PackageJson::from_path(&self.root.join(importer).join("package.json"))
            .map_err(miette::Report::new)
            .wrap_err_with(|| format!("failed to read {importer}/package.json"))
    }

    /// Gives each catalog entry that was updated its new range, in its file and in
    /// `graph`.
    fn write_catalogs(
        &self,
        projects: &[ProjectUpdate],
        overridden: &[BTreeSet<String>],
        graph: &mut LockfileGraph,
    ) -> miette::Result<()> {
        let mut updates: BTreeMap<super::CatalogSource, Vec<super::catalogs::CatalogUpdate>> =
            BTreeMap::new();
        let mut done = BTreeSet::new();
        for (project, overridden) in projects.iter().zip(overridden) {
            for target in &project.catalog_targets {
                let key = &target.manifest_key;
                if overridden.contains(key) || done.contains(&(&target.catalog, key)) {
                    continue;
                }
                let Some(resolved) = installed_version(graph, &project.importer, key) else {
                    continue;
                };
                let range = rewrite_specifier(
                    &target.original_range,
                    &project.real_names[key],
                    resolved,
                    self.args.exact,
                    project.explicit_specs.get(key),
                );
                done.insert((&target.catalog, key));
                if let Some(entry) = graph
                    .catalogs
                    .get_mut(&target.catalog)
                    .and_then(|entries| entries.get_mut(key))
                {
                    entry.specifier = range.clone();
                }
                if range != target.original_range {
                    let of_source = updates.entry(target.source.clone()).or_default();
                    of_source.push(super::catalogs::CatalogUpdate {
                        catalog: target.catalog.clone(),
                        package: key.clone(),
                        range,
                    });
                }
            }
        }
        for (source, updates) in &updates {
            super::catalogs::update_catalog_entries(source, updates)?;
            let path = match source {
                super::CatalogSource::WorkspaceYaml(path)
                | super::CatalogSource::PackageJson { path, .. } => path,
            };
            eprintln!("Updated {}", path.display());
        }
        Ok(())
    }

    /// Prints what the update did to each dependency of `project`.
    fn report(&self, project: &ProjectUpdate, graph: &LockfileGraph) {
        let importer = &project.importer;
        // A concrete `<pkg>@<version>` that resolved to the version already
        // installed isn't "already latest".
        let named = |name: &str| {
            let spec = project.explicit_specs.get(name);
            spec.is_some_and(|spec| spec != "latest")
        };
        let version = |graph, name| installed_version(graph, importer, name);
        let peers = project.peers.difference(&project.indirect);
        for name in project.keys.iter().chain(peers) {
            if let Some(saved) = project.from_workspace.get(name) {
                eprintln!("  {name}: {saved}");
                continue;
            }
            let old = self.lockfile.as_ref().and_then(|g| version(g, name));
            match (old, version(graph, name)) {
                (Some(old), Some(new)) if old != new => eprintln!("  {name}: {old} -> {new}"),
                (Some(ver), Some(_)) if named(name) => {
                    eprintln!("  {name}: {ver} (already at target)");
                }
                (Some(ver), Some(_)) => eprintln!("  {name}: {ver} (already latest)"),
                (None, Some(new)) => eprintln!("  {name}: (new) {new}"),
                (Some(old), None) => eprintln!("  {name}: {old} -> (removed from graph)"),
                (None, None) => {}
            }
        }
        if project.indirect.is_empty() {
            return;
        }
        let old = importer_versions(self.lockfile.as_ref().unwrap_or(graph), importer);
        let new = importer_versions(graph, importer);
        let all = |versions: &BTreeMap<&str, BTreeSet<&str>>, name: &str| {
            let of_name = versions.get(name).into_iter().flatten().copied();
            of_name.collect::<Vec<_>>().join(", ")
        };
        for name in &project.indirect {
            let (old, new) = (all(&old, name), all(&new, name));
            if new.is_empty() {
                eprintln!("  {name}: {old} -> (removed from graph)");
            } else if old != new {
                eprintln!("  {name}: {old} -> {new}");
            } else if named(name) {
                eprintln!("  {name}: {new} (already at target)");
            } else if self.args.packages.contains(name) {
                eprintln!("  {name}: {new} (already latest)");
            }
        }
    }

    /// The specifiers that `project` saves for what it updated, by name: ranges with
    /// the operator (`^`, `~`, none) and any `npm:` alias they had, or a catalog's
    /// reference. `graph` gets them too.
    fn new_ranges(
        &self,
        project: &ProjectUpdate,
        overridden: &BTreeSet<String>,
        graph: &mut LockfileGraph,
        saving: &mut CatalogSaving,
    ) -> miette::Result<BTreeMap<String, String>> {
        let asks = self.declared(&project.importer, &project.asks);
        let mut ranges = BTreeMap::new();
        for key in &project.keys {
            let original = &project.specifiers[key];
            if let Some(saved) = project.from_workspace.get(key) {
                if saved != original {
                    ranges.insert(key.clone(), saved.clone());
                }
                continue;
            }
            // The operator is what a range follows by. Dist-tags, exact pins and
            // raw ranges (`>=1.0`) stay as they are.
            if !project.renames_range(key)
                && !(project.follows && specifier::follows_updates(original))
            {
                continue;
            }
            let named = project.explicit_specs.get(key);
            if keeps_source(original, named.is_some()) || aube_util::pkg::is_catalog_spec(original)
            {
                continue;
            }
            let mut exact_pin = self.args.exact;
            let resolved = if overridden.contains(key) {
                let named = named.filter(|spec| aube_semver::parse_range(spec).is_ok());
                // A range is written as the command gives it.
                exact_pin |= named.is_some_and(|spec| node_semver::Version::parse(spec).is_err());
                named.cloned()
            } else {
                // The registry can lack the version of a local package.
                let found = lookup_pkg(graph, &project.importer, key);
                let found = found.filter(|package| package.local_source.is_none());
                found.map(|package| package.version.clone())
            };
            let Some(resolved) = resolved else {
                continue;
            };
            let real_name = &project.real_names[key];
            let mut new_spec = rewrite_specifier(original, real_name, &resolved, exact_pin, named);
            // As in pnpm, a new range moves a dependency into a catalog where
            // `catalogMode` asks for that. A target alone doesn't, unlike in `add`.
            if project.renames_range(key)
                && !overridden.contains(key)
                && !matches!(saving.mode, CatalogMode::Manual)
            {
                let dependency = ToSave {
                    name: key,
                    asked: Some(named.map_or("latest", String::as_str)),
                    declared: Some(original),
                };
                let catalog = saving.catalog(&dependency).to_string();
                let locked = graph.catalogs.get(&catalog).and_then(|of| of.get(key));
                // Its other projects would have to move, and have resolved already.
                let has_another = locked.is_some_and(|entry| entry.version != resolved);
                new_spec = if has_another {
                    saving.mismatch(&catalog, key, new_spec)?
                } else {
                    saving.save(&dependency, new_spec)?
                };
                if aube_util::pkg::is_catalog_spec(&new_spec)
                    && let Some(range) = saving.entry(&catalog, key)
                {
                    let entry = aube_lockfile::CatalogEntry {
                        specifier: range.clone(),
                        version: resolved.clone(),
                    };
                    let entries = graph.catalogs.entry(catalog).or_default();
                    entries.insert(key.clone(), entry);
                }
            }
            // Record the saved range on the importer too, so the lockfile agrees
            // with the manifest it is written beside. Left stale, the install that
            // follows reads it as drift and re-resolves the whole workspace, which
            // can move another importer's copy of the same package
            // (nubjs/nub#1001).
            for dep in graph
                .importers
                .get_mut(&project.importer)
                .into_iter()
                .flatten()
                .filter(|dep| {
                    dep.name == *key
                        && !overridden.contains(key)
                        && dep.specifier.as_ref() == asks.get(key).map(|(spec, _)| spec)
                })
            {
                dep.specifier = Some(new_spec.clone());
            }
            if new_spec != *original {
                ranges.insert(key.clone(), new_spec);
            }
        }
        Ok(ranges)
    }
}

async fn run_global(args: UpdateArgs) -> miette::Result<Option<i32>> {
    reject_unsupported_pkg_specs(&args.packages)?;

    let layout = super::global::GlobalLayout::resolve_for_write()?;
    let packages = super::global::scan_packages(&layout.pkg_dir);
    if packages.is_empty() {
        return Err(miette!("no global packages installed"));
    }

    let selected = select_global_updates(&args.packages, packages)?;
    let original_cwd = crate::dirs::cwd()?;
    let result = async {
        for (info, package_args) in selected {
            // Captured before the re-install: a stale bin is gone from the
            // manifest by the time we unlink it, so its target can only be
            // resolved now.
            let old_bins = super::global::owned_bins(&info.install_dir, &info.aliases);
            super::retarget_cwd(&info.install_dir)?;

            let mut inner = args.clone();
            inner.global = false;
            inner.packages = package_args;
            inner.depth = None;
            inner.latest = true;
            inner.exact = true;
            inner.no_save = false;
            inner.workspace = false;
            inner.workspace_root = false;

            Box::pin(run(
                inner,
                aube_workspace::selector::EffectiveFilter::default(),
            ))
            .await?;

            let shim_opts = crate::commands::with_settings_ctx(&info.install_dir, |ctx| {
                aube_linker::BinShimOptions {
                    extend_node_path: aube_settings::resolved::extend_node_path(ctx),
                    prefer_symlinked_executables:
                        aube_settings::resolved::prefer_symlinked_executables(ctx),
                    hidden_modules_dir: None,
                }
            });
            // Nothing to put back on failure: the install dir stays, so a
            // command already linked into it still runs.
            let linked = super::global::link_bins(
                &info.install_dir,
                &layout.bin_dir,
                &layout.pkg_dir,
                &info.aliases,
                shim_opts,
                &old_bins,
                &mut Vec::new(),
            )?;
            let linked_set: std::collections::BTreeSet<&str> =
                linked.iter().map(String::as_str).collect();
            let stale_bins: Vec<super::global::OwnedBin> = old_bins
                .into_iter()
                .filter(|bin| !linked_set.contains(bin.name.as_str()))
                .collect();
            super::global::unlink_bins(&info.install_dir, &layout.bin_dir, &stale_bins);
            if !linked.is_empty() {
                eprintln!(
                    "Linked {} into {}",
                    pluralizer::pluralize("bin", linked.len() as isize, true),
                    layout.bin_dir.display()
                );
            }
        }
        Ok(())
    }
    .await;
    super::finish_filtered_workspace(&original_cwd, result)?;
    Ok(None)
}

fn select_global_updates(
    requested: &[String],
    packages: Vec<super::global::GlobalPackageInfo>,
) -> miette::Result<Vec<(super::global::GlobalPackageInfo, Vec<String>)>> {
    if requested.is_empty() {
        return Ok(packages
            .into_iter()
            .map(|info| (info, Vec::new()))
            .collect());
    }

    let mut by_hash: BTreeMap<String, (super::global::GlobalPackageInfo, Vec<String>)> =
        BTreeMap::new();
    let mut missing = Vec::new();
    for raw in requested {
        let (name, _) = split_pkg_arg(raw);
        let Some(info) = packages
            .iter()
            .find(|info| info.aliases.iter().any(|alias| alias == name))
            .cloned()
        else {
            missing.push(name.to_string());
            continue;
        };
        by_hash
            .entry(info.hash.clone())
            .or_insert_with(|| (info, Vec::new()))
            .1
            .push(raw.clone());
    }

    if !missing.is_empty() {
        let joined = missing.join(", ");
        return Err(miette!("not globally installed: {joined}"));
    }
    if by_hash.is_empty() {
        return Err(miette!("no matching global packages were updated"));
    }
    Ok(by_hash.into_values().collect())
}

/// The projects of the workspace that `cwd` is in, with their paths from there: a project
/// with a lockfile of its own resolves in its own folder.
pub(super) fn workspace_members(cwd: &std::path::Path) -> miette::Result<Members> {
    let workspace_root = crate::dirs::find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let workspace_packages = aube_workspace::find_workspace_packages(&workspace_root)
        .map_err(miette::Report::new)
        .wrap_err("failed to discover workspace packages")?;
    let root_importer = super::workspace_importer_path(cwd, &workspace_root)?;
    let mut projects = Vec::new();
    // Include the root package itself as a workspace target so
    // sub-packages can use `workspace:*` to depend on it.
    match aube_manifest::PackageJson::from_path(&workspace_root.join("package.json")) {
        Ok(root) => projects.push((root_importer.clone(), root)),
        // Yaml-only workspaces may not have a root package.json;
        // Io errors are expected and silently skipped.
        Err(aube_manifest::Error::Io(..)) => {}
        Err(e) => tracing::warn!(
            "root package.json parse error: {e}; workspace name/version registration skipped"
        ),
    }
    for pkg_dir in workspace_packages {
        let pkg_manifest = aube_manifest::PackageJson::from_path(&pkg_dir.join("package.json"))
            .map_err(miette::Report::new)
            .wrap_err_with(|| format!("failed to read {}/package.json", pkg_dir.display()))?;
        let Some(pkg_manifest) = super::named_member(&pkg_dir, pkg_manifest) else {
            continue;
        };
        if pkg_manifest.name.is_none() {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_WORKSPACE_PACKAGE_MISSING_NAME,
                "workspace package at {} has no 'name' field; skipping workspace version registration",
                pkg_dir.display()
            );
        }
        projects.push((super::workspace_importer_path(cwd, &pkg_dir)?, pkg_manifest));
    }
    Ok(Members::new(&projects, &root_importer))
}

#[allow(clippy::too_many_arguments)]
/// Interactively pick which dependencies to update. The successful result
/// carries both the selected keys and the keys actually shown to the user;
/// recursive mode uses the latter to distinguish a rejection from an entry
/// hidden because it had no drift or its packument could not be fetched.
/// `Ok(None)` means the user cancelled the picker (Ctrl-C / Esc), which the
/// caller maps to exit code 130.
async fn pick_update_interactively(
    keys: &[String],
    manifest: &aube_manifest::PackageJson,
    specifiers: &BTreeMap<String, String>,
    real_names: &BTreeMap<String, String>,
    ranges: &BTreeMap<String, String>,
    existing: Option<&aube_lockfile::LockfileGraph>,
    importer: &str,
    preserve_pin: &BTreeSet<String>,
    cwd: &std::path::Path,
    latest: bool,
) -> miette::Result<Option<InteractiveSelection>> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(miette!(
            "`{} --interactive` requires stdin and stderr to be TTYs; pass package names explicitly to update non-interactively",
            aube_util::cmd("update")
        ));
    }

    // Discussion #602: filter the picker to deps that have actual
    // drift, drop sibling-workspace and local-link entries (no
    // registry version to bump them to), and show `current → target`
    // so the user can tell at a glance what each toggle would change.
    // Workspace-protocol specs land in the manifest as `workspace:*`
    // / `workspace:^` / `workspace:~`, and `link:` / `file:` deps
    // carry a path; none of them are registry-resolvable. The
    // pre-fetch is the same packument round-trip `aube outdated`
    // makes, just gated on the `-i` path.
    //
    // Discussion #623: also drop `preserve_pin` entries — direct deps
    // whose locked version sits above the registry's `latest` dist-tag.
    // The post-picker rewrite path skips these so showing them as
    // toggleable in the picker would be a lie.
    let registry_keys: Vec<&String> = keys
        .iter()
        .filter(|key| {
            let spec = specifiers.get(*key).map(String::as_str).unwrap_or("");
            !aube_util::pkg::is_workspace_spec(spec)
                && !aube_resolver::is_non_registry_specifier(spec)
                && !preserve_pin.contains(key.as_str())
        })
        .collect();
    if registry_keys.is_empty() {
        return Ok(Some(InteractiveSelection {
            selected: BTreeSet::new(),
            shown: BTreeSet::new(),
        }));
    }

    let client = std::sync::Arc::new(super::make_client(cwd));
    let named = super::NamedRequests::new(cwd, &client);
    let (minimum_release_age, registry_supports_time) = super::with_settings_ctx(cwd, |ctx| {
        (
            super::release_age::resolve(ctx, None),
            aube_settings::resolved::registry_supports_time_field(ctx),
        )
    });
    let minimum_release_age = minimum_release_age?;
    let needs_time = minimum_release_age.is_some() && !registry_supports_time;
    let cache_dir = if needs_time {
        super::packument_full_cache_dir_for_cwd(cwd)
    } else {
        super::packument_cache_dir_for_cwd(cwd)
    };
    let mut set = tokio::task::JoinSet::new();
    for key in &registry_keys {
        let spec = specifiers.get(*key).map(String::as_str).unwrap_or("");
        let package = asked_package(&named, key, spec, &real_names[*key]);
        let key_owned = (*key).clone();
        let client = client.clone();
        let cache_dir = cache_dir.clone();
        client.ask_for_newest(&package);
        set.spawn(async move {
            let result = if needs_time {
                client
                    .fetch_packument_with_time_cached(&package, &cache_dir)
                    .await
            } else {
                client.fetch_packument_cached(&package, &cache_dir).await
            };
            (key_owned, result)
        });
    }
    let mut packuments: HashMap<String, aube_registry::Packument> =
        HashMap::with_capacity(registry_keys.len());
    while let Some(joined) = set.join_next().await {
        let (key, result) = joined
            .into_diagnostic()
            .wrap_err("packument fetch panicked")?;
        match result {
            Ok(p) => {
                packuments.insert(key, p);
            }
            Err(e) => {
                tracing::warn!("failed to fetch packument for {key}: {e}");
            }
        }
    }

    let mut picker = demand::MultiSelect::new("Choose which dependencies to update")
        .description("Space to toggle, Enter to confirm")
        .filterable(true);
    let mut shown = BTreeSet::new();
    let mut blocked_updates = BTreeMap::new();
    let mut warned = std::collections::HashSet::new();
    for key in &registry_keys {
        let spec = ranges[*key].as_str();
        let real_name = &real_names[*key];
        let Some(packument) = packuments.get(key.as_str()) else {
            continue;
        };
        let current = existing
            .and_then(|g| lookup_pkg(g, importer, key))
            .map(|p| p.version.as_str());
        let wanted_info = super::policy_version_info(
            packument,
            real_name,
            spec,
            minimum_release_age.as_ref(),
            current,
        );
        // A registry that served no publish times admits no version at all,
        // so the row is gone and `install`/`update` will hard-error for it.
        // Say so rather than let the package drop out looking current — same
        // warning, same reason, as the report. Only the manifest range is
        // warned on, since only that one predicts plain `update`.
        let (_, wanted_undated) = super::outdated::gated_pick(
            packument,
            real_name,
            spec,
            minimum_release_age.as_ref(),
            None,
        );
        if wanted_undated && warned.insert(real_name.clone()) {
            super::outdated::warn_undatable(real_name);
        }
        // `--latest` rewrites past the manifest range, so the picker
        // shows the newest policy-eligible release. Without `--latest`
        // we only refresh inside the range, so target = wanted.
        let target_info = if latest {
            super::policy_version_info(
                packument,
                real_name,
                "latest",
                minimum_release_age.as_ref(),
                current,
            )
        } else {
            wanted_info.clone()
        };
        if let Some(blocked) = target_info.blocked {
            blocked_updates.insert((*key).clone(), blocked);
        }
        let target = target_info
            .selected
            .or(wanted_info.selected)
            .or_else(|| current.map(str::to_owned));
        let (Some(current), Some(target)) = (current, target.as_deref()) else {
            continue;
        };
        if current == target {
            continue;
        }
        let label = format!("{} {key} {current} → {target}", dep_bucket(manifest, key),);
        let label = aube_util::terminal::sanitize_inline(&label);
        picker = picker.option(
            demand::DemandOption::new((*key).clone())
                .label(label.as_ref())
                .selected(true),
        );
        shown.insert((*key).clone());
    }
    super::warn_age_gated_updates(&blocked_updates);
    if shown.is_empty() {
        return Ok(Some(InteractiveSelection {
            selected: BTreeSet::new(),
            shown,
        }));
    }

    let picked: Vec<String> = match picker.run() {
        Ok(picked) => picked,
        // Cancelled (Ctrl-C / Esc): signal to the caller, which returns exit
        // code 130 via the return path rather than hard-exiting in place,
        // keeping the command embed-safe.
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
        Err(e) => {
            return Err(e)
                .into_diagnostic()
                .wrap_err("failed to read update selection");
        }
    };
    Ok(Some(InteractiveSelection {
        selected: picked.into_iter().collect(),
        shown,
    }))
}

/// The package `key: spec` asks for: in the registry that it names, or `real_name`.
fn asked_package(
    named: &super::NamedRequests,
    key: &str,
    spec: &str,
    real_name: &str,
) -> RegistryPackage {
    let asked = named.get(key, spec);
    asked.unwrap_or_else(|| RegistryPackage::configured(real_name))
}

/// Concurrently fetch (cache-aware) packuments for the picker rows. A
/// per-package fetch failure drops that package from the picker with a
/// warning rather than failing the whole command.
async fn fetch_packuments(
    registry_keys: &[&String],
    specifiers: &BTreeMap<String, String>,
    real_names: &BTreeMap<String, String>,
    cwd: &std::path::Path,
) -> miette::Result<HashMap<String, aube_registry::Packument>> {
    let client = std::sync::Arc::new(super::make_client(cwd));
    let named = super::NamedRequests::new(cwd, &client);
    let cache_dir = super::packument_cache_dir();
    // A release-age window is checked against per-version publish times, which
    // the abbreviated packument does not carry. Callers that gate a pick off
    // these documents need the full one, same as `outdated`; without it a
    // gated pick here silently degrades to the ungated answer.
    let needs_time = super::outdated::age_gate_for(cwd)?.is_some();
    let full_cache_dir = super::packument_full_cache_dir_for_cwd(cwd);
    let mut set = tokio::task::JoinSet::new();
    for key in registry_keys {
        let spec = specifiers.get(*key).map(String::as_str).unwrap_or("");
        let package = asked_package(&named, key, spec, &real_names[*key]);
        let key_owned = (*key).clone();
        let client = client.clone();
        let cache_dir = cache_dir.clone();
        let full_cache_dir = full_cache_dir.clone();
        client.ask_for_newest(&package);
        set.spawn(async move {
            let result = if needs_time {
                client
                    .fetch_packument_with_time_cached(&package, &full_cache_dir)
                    .await
            } else {
                client.fetch_packument_cached(&package, &cache_dir).await
            };
            (key_owned, result)
        });
    }
    let mut packuments: HashMap<String, aube_registry::Packument> =
        HashMap::with_capacity(registry_keys.len());
    while let Some(joined) = set.join_next().await {
        let (key, result) = joined
            .into_diagnostic()
            .wrap_err("packument fetch panicked")?;
        match result {
            Ok(p) => {
                packuments.insert(key, p);
            }
            Err(e) => {
                tracing::warn!("failed to fetch packument for {key}: {e}");
            }
        }
    }
    Ok(packuments)
}

/// Fold a confirmed picker selection into the update's working sets: only
/// picked keys stay in scope, and every pick that names a target becomes the
/// per-key explicit spec the CLI form would have produced — a "latest" pick
/// is exactly `<pkg>@latest`, a range pick on an exact pin is exactly
/// `<pkg>@<version>` — so the resolver and both rewrite loops treat a pick
/// and its typed equivalent identically. In-range picks carry no spec.
fn apply_rich_selection(
    sel: &update_picker::PickerSelection,
    manifest_keys_to_update: &mut Vec<String>,
    explicit_specs: &mut BTreeMap<String, String>,
) {
    manifest_keys_to_update.retain(|key| {
        sel.in_range.contains(key)
            || sel.to_latest.contains(key)
            || sel.to_version.contains_key(key)
    });
    for key in &sel.to_latest {
        explicit_specs.insert(key.clone(), "latest".to_string());
    }
    for (key, version) in &sel.to_version {
        explicit_specs.insert(key.clone(), version.clone());
    }
}

/// Outcome of the rich tri-state picker (`Embedder::rich_update_picker`).
enum RichPick {
    /// Ctrl-C / Esc — the caller maps this to exit code 130.
    Cancelled,
    /// Every eligible dep is already at both its in-range max and the
    /// registry `latest` — there was nothing to render.
    NothingOutdated,
    /// Nothing to render either, but the lockfile lacks these dependencies.
    NotLocked(Vec<String>),
    Selected(update_picker::PickerSelection),
}

/// Rich-picker front half: same TTY gate and row eligibility as the demand
/// picker, but every row carries BOTH targets (in-range max and dist-tag
/// latest) so one invocation subsumes `-i` and `-i --latest`. Preserve-pin
/// screening happens per-cell in `update_picker::build_row` (a `latest` at
/// or below `current` is never offered), not by hiding whole rows.
#[allow(clippy::too_many_arguments)]
async fn pick_update_rich(
    keys: &[String],
    manifest: &aube_manifest::PackageJson,
    specifiers: &BTreeMap<String, String>,
    real_names: &BTreeMap<String, String>,
    ranges: &BTreeMap<String, String>,
    explicit_specs: &BTreeMap<String, String>,
    existing: Option<&aube_lockfile::LockfileGraph>,
    importer: &str,
    cwd: &std::path::Path,
    no_save: bool,
) -> miette::Result<RichPick> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(miette!(
            "`{} --interactive` requires stdin and stderr to be TTYs; pass package names explicitly to update non-interactively",
            aube_util::cmd("update")
        ));
    }

    let registry_keys: Vec<&String> = keys
        .iter()
        .filter(|key| {
            let spec = specifiers.get(*key).map(String::as_str).unwrap_or("");
            !aube_util::pkg::is_workspace_spec(spec)
                && !aube_resolver::is_non_registry_specifier(spec)
        })
        .collect();
    if registry_keys.is_empty() {
        return Ok(RichPick::NothingOutdated);
    }
    let Some(existing) = existing else {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_NO_LOCKFILE,
            "No lockfile found. Run `{}` first.",
            aube_util::cmd("install")
        ));
    };

    // A row starts from the locked version, so the registry is asked only where there is one.
    let (registry_keys, not_locked): (Vec<&String>, Vec<&String>) = registry_keys
        .into_iter()
        .partition(|key| lookup_pkg(existing, importer, key).is_some());
    let packuments = fetch_packuments(&registry_keys, specifiers, real_names, cwd).await?;
    let gate = super::outdated::age_gate_for(cwd)?;
    let mut rows = Vec::new();
    let mut not_fetched = Vec::new();
    let mut warned = std::collections::HashSet::new();
    for key in &registry_keys {
        let Some(packument) = packuments.get(key.as_str()) else {
            not_fetched.push(key.as_str());
            continue;
        };
        let real_name = &real_names[*key];
        let Some(locked) = lookup_pkg(existing, importer, key) else {
            continue;
        };
        let current = locked.version.clone();
        // An explicit `<pkg>@<spec>` arg overrides the manifest range as the
        // basis for the in-range cell, same as it overrides the resolver.
        // A dist-tag spec (`update -i typescript@beta`, or a manifest
        // `"typescript": "beta"`) doesn't parse as a range, so it resolves
        // through the packument's dist-tags — without this, a tag-spec key
        // would render no in-range cell and the tag could never apply from
        // the picker.
        //
        // An exact pin is widened to `^<pin>` — the yarn `upgrade-interactive`
        // rule — so a fully-pinned project gets a compatible-bump cell rather
        // than a dead duplicate of `current`. An explicit CLI spec is never
        // widened: the user typed that range.
        //
        // `--no-save` keeps the literal manifest range authoritative for the
        // resolver (explicit targets never reach `resolver_manifest`), so a
        // cell may only show what that range reaches: no widening, no CLI
        // spec, and no `latest` cell below. Anything else would display a
        // version the run then declines to install.
        let manifest_spec = specifiers
            .get(key.as_str())
            .map(String::as_str)
            .unwrap_or("");
        let (basis, pinned) = match explicit_specs.get(key.as_str()) {
            Some(explicit) if !no_save => (specifier::range_of(explicit).to_string(), false),
            _ => picker_range_basis(&ranges[*key], !no_save),
        };
        let spec = basis.as_str();
        // The in-range cell is gated for the same reason the `latest` cell is,
        // and skipping it leaves a bypass rather than a cosmetic gap: when the
        // gated `latest` is filtered out, `build_row` falls back to THIS value
        // for the latest cell, and selecting a latest cell that duplicates the
        // range cell is classified `in_range` — which resolves the raw manifest
        // range and can land below `current`.
        //
        // The dist-tag fallback for a tag spec is the `ungated` argument, not
        // an `or_else` on the result. Outside, it would hand back the RAW tag
        // the window had just declined — the one input `build_row` cannot
        // screen, since it screens against `current` rather than against the
        // policy.
        let (wanted, wanted_undated) = super::outdated::gated_pick(
            packument,
            real_name,
            spec,
            gate.as_ref(),
            super::wanted_version(packument, spec)
                .or_else(|| packument.dist_tags.get(spec).cloned()),
        );
        // No version of this package is installable at all, so both cells go
        // and the row disappears. The report warns rather than print `All
        // dependencies up to date.` over a project every install refuses; the
        // picker owes the same, for the same reason.
        if wanted_undated && warned.insert(real_name.clone()) {
            super::outdated::warn_undatable(real_name);
        }
        // The `latest` cell offers what an install would actually land on, not
        // the raw dist-tag. `build_row` drops a cell at-or-below `current`, but
        // it can only do that against the version it is GIVEN — handed the raw
        // tag it screens a version the resolver will never pick, and a window
        // whose gated pick sits below `current` then installs a downgrade once
        // the cell is selected. Same floor as the report's column and the
        // non-interactive guard above.
        let gated_latest =
            super::outdated::latest_pick(packument, real_name, gate.as_ref(), &current);
        let registry_latest = gated_latest.as_deref().filter(|_| !no_save);
        // The displayed spec is always the MANIFEST's (the dim annotation
        // answers "what does package.json say today"), even when an
        // explicit CLI spec drives the targets.
        if let Some(row) = update_picker::build_row(
            key,
            dep_bucket(manifest, key),
            manifest_spec,
            &current,
            wanted.as_deref(),
            registry_latest,
            pinned,
        ) {
            rows.push(row);
        }
    }
    if rows.is_empty() && !not_fetched.is_empty() {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_REGISTRY_ERROR,
            "Nothing to pick from: couldn't fetch {} from the registry.",
            not_fetched.join(", ")
        ));
    }
    if rows.is_empty() && !not_locked.is_empty() {
        let names = not_locked.into_iter().cloned().collect();
        return Ok(RichPick::NotLocked(names));
    }
    if rows.is_empty() {
        return Ok(RichPick::NothingOutdated);
    }

    match update_picker::run(rows) {
        Ok(Some(selection)) => Ok(RichPick::Selected(selection)),
        Ok(None) => Ok(RichPick::Cancelled),
        Err(e) => Err(e)
            .into_diagnostic()
            .wrap_err("failed to read update selection"),
    }
}

fn section_mut(
    manifest: &mut aube_manifest::PackageJson,
    section: aube_lockfile::DepType,
) -> &mut BTreeMap<String, String> {
    match section {
        aube_lockfile::DepType::Production => &mut manifest.dependencies,
        aube_lockfile::DepType::Dev => &mut manifest.dev_dependencies,
        aube_lockfile::DepType::Optional => &mut manifest.optional_dependencies,
    }
}

fn dep_bucket(manifest: &aube_manifest::PackageJson, key: &str) -> &'static str {
    if manifest.dependencies.contains_key(key) {
        "dependencies"
    } else if manifest.dev_dependencies.contains_key(key) {
        "devDependencies"
    } else {
        "optionalDependencies"
    }
}

/// The locked package behind a direct dependency of `importer`, by its own edge.
/// The name alone doesn't tell: a lockfile can hold several versions of it, one an
/// importer's `catalog:` entry and another some package's (discussion #623).
fn lookup_pkg<'a>(
    g: &'a LockfileGraph,
    importer: &str,
    manifest_key: &str,
) -> Option<&'a LockedPackage> {
    let deps = g.importers.get(importer)?;
    let dep = deps.iter().find(|dep| dep.name == manifest_key)?;
    g.get_package(&dep.dep_path)
}

/// The version of a direct dependency that an update can move, which a project of
/// the workspace doesn't have.
fn installed_version<'a>(graph: &'a LockfileGraph, importer: &str, name: &str) -> Option<&'a str> {
    let pkg = lookup_pkg(graph, importer, name)?;
    let linked = matches!(pkg.local_source, Some(LocalSource::Link(_)));
    (!linked).then_some(&pkg.version)
}

/// The versions of each name (and aliased real name) `importer` reaches.
fn importer_versions<'a>(
    graph: &'a LockfileGraph,
    importer: &str,
) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let mut versions: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for pkg in importer_packages(graph, importer, |_| true) {
        for name in std::iter::once(&pkg.name).chain(&pkg.alias_of) {
            let of_name = versions.entry(name.as_str()).or_default();
            of_name.insert(pkg.version.as_str());
        }
    }
    versions
}

fn is_workspace_root(dir: &Path) -> bool {
    crate::dirs::find_workspace_root(dir).is_some_and(|root| root == dir)
}

struct UpdateSettings {
    ignored: PackageNameMatcher,
    rewrites_specifier: bool,
}

fn resolve_update_settings(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
) -> UpdateSettings {
    super::with_settings_ctx(cwd, |ctx| UpdateSettings {
        ignored: PackageNameMatcher::new(ignored_update_dependencies_from_ctx(ctx, manifest)),
        rewrites_specifier: aube_settings::resolved::update_rewrites_specifier(ctx),
    })
}

pub(super) fn ignored_update_dependencies_from_ctx(
    ctx: &aube_settings::ResolveCtx<'_>,
    manifest: &aube_manifest::PackageJson,
) -> BTreeSet<String> {
    let configured = aube_settings::resolved::update_ignore_deps(ctx)
        .map(|canonical| (true, canonical))
        .or_else(|| {
            aube_settings::resolved::update_config_ignore_dependencies(ctx)
                .map(|legacy| (false, legacy))
        });
    if let Some((true, canonical)) = configured {
        return canonical.into_iter().collect();
    }
    let mut ignored: BTreeSet<String> = manifest.update_ignore_dependencies().into_iter().collect();
    if let Some((false, legacy)) = configured {
        ignored.extend(legacy);
    }
    ignored
}

/// How many levels below the project an update reaches.
fn parse_depth(depth: Option<&str>) -> miette::Result<usize> {
    match depth {
        None => Ok(usize::MAX),
        Some(depth) if depth.eq_ignore_ascii_case("infinity") => Ok(usize::MAX),
        Some(depth) => depth
            .parse()
            .map_err(|_| miette!("--depth takes a number or `Infinity`, not `{depth}`")),
    }
}

async fn run_filtered(
    mut args: UpdateArgs,
    filter: &aube_workspace::selector::EffectiveFilter,
) -> miette::Result<Option<i32>> {
    if !args.workspace {
        reject_unsupported_pkg_specs(&args.packages)?;
    }
    let depth = parse_depth(args.depth.as_deref())?;
    let cwd = crate::dirs::cwd()?;
    let (root, matched) = super::select_workspace_packages(&cwd, filter, "update")?;
    if matched.is_empty() {
        super::no_projects_matched(&root, filter, super::NoMatchReport::Scope)?;
        return Ok(None);
    }
    let scripts = super::LifecycleScripts::for_cwd(&root, args.ignore_scripts);
    install::run_dev_preinstall(scripts, &root, false, args.lockfile_only, Some("update")).await?;
    if runs_project_lifecycle(&args) {
        install::run_root_preinstall(scripts, &root, args.lockfile_only, "update").await?;
    }
    args.dev_preinstall_already_run = true;
    let mut lifecycle_importers = BTreeSet::from([".".to_string()]);
    for pkg in &matched {
        lifecycle_importers.insert(super::workspace_importer_path(&root, &pkg.dir)?);
    }
    let mut exit_code = None;
    let result = async {
        let mut choices = RecursiveCatalogChoices::new();
        if !resolve_shared_workspace_lockfile(&root) {
            // Each project has a lockfile, and so an install, of its own.
            let mut args = args.clone();
            args.workspace_root = false;
            let mut ignored_builds = None;
            for pkg in matched {
                super::retarget_cwd(&pkg.dir)?;
                let filter = aube_workspace::selector::EffectiveFilter::default();
                exit_code = install::defer_ignored_builds(
                    Box::pin(run_inner(args.clone(), filter, Some(&mut choices))).await,
                    &mut ignored_builds,
                )?
                .flatten();
                if exit_code.is_some() {
                    break;
                }
            }
            return ignored_builds.map_or(Ok(()), Err);
        }

        super::retarget_cwd(&root)?;
        let lock = super::take_install_project_lock(&root)?;
        let update = Update::at(root, &args, depth).await?;
        let mut projects = Vec::new();
        for pkg in matched {
            match update
                .plan(&pkg.dir, pkg.manifest, Some(&mut choices))
                .await?
            {
                Planned::Update(project) => projects.push(*project),
                Planned::Nothing => {}
                // What was picked for the projects before this one still counts.
                Planned::Cancelled => {
                    exit_code = Some(130);
                    break;
                }
            }
        }
        if projects.is_empty() {
            return Ok(());
        }
        update.apply(projects).await?;

        let mut chained = chained_install_options(&args);
        // `apply` ran it: once per update, as in pnpm.
        chained.pre_resolution_hook_already_ran = true;
        if runs_project_lifecycle(&args) {
            chained.skip_root_lifecycle = false;
            chained.root_preinstall_already_ran = true;
            chained.lifecycle_importers = Some(lifecycle_importers);
        }
        match install::run_with_project_lock(chained, &lock).await {
            // Cancelling stays the command's exit code.
            Err(error) if exit_code == Some(130) => {
                tracing::error!(
                    code = aube_codes::errors::ERR_AUBE_INSTALL_CANCELLED,
                    %error,
                    "install failed while finalizing updates before cancellation"
                );
                Ok(())
            }
            installed => installed,
        }
    }
    .await;
    super::finish_filtered_workspace(&cwd, result)?;
    Ok(exit_code)
}

/// pnpm runs the updated projects' own lifecycle hooks only for an
/// update of everything: an argumentless `update` is an install
/// (`mutation: 'install'`), while named packages, `--latest` and an
/// interactive pick each update a chosen set, which runs none of them.
fn runs_project_lifecycle(args: &UpdateArgs) -> bool {
    args.packages.is_empty() && !args.latest && !args.interactive
}

fn chained_install_options(args: &UpdateArgs) -> install::InstallOptions {
    let mut chained =
        install::InstallOptions::with_mode(super::chained_frozen_mode(install::FrozenMode::Prefer));
    chained.ignore_pnpmfile = args.ignore_pnpmfile;
    chained.pnpmfile = args.pnpmfile.clone();
    chained.global_pnpmfile = args.global_pnpmfile.clone();
    chained.set_ignore_scripts(args.ignore_scripts);
    chained.script_command = "update";
    chained.peer_check = install::PeerCheck::Since12;
    // Fresh update resolutions should receive the same live OSV check
    // whether the install is per-project or deferred to the workspace root.
    chained.osv_transitive_check = true;
    // `--lockfile-only` keeps the post-update install from linking modules.
    chained.lockfile_only = args.lockfile_only;
    chained
}

fn apply_previous_catalog_choices(
    picker_keys: &mut Vec<String>,
    specifiers: &BTreeMap<String, String>,
    choices: &RecursiveCatalogChoices,
) -> BTreeSet<String> {
    let mut selected = BTreeSet::new();
    picker_keys.retain(|key| {
        let original = specifiers.get(key).map(String::as_str).unwrap_or("");
        let Some(catalog) = catalog_name(original) else {
            return true;
        };
        match choices.get(&(catalog.to_string(), key.clone())) {
            Some(true) => {
                selected.insert(key.clone());
                false
            }
            Some(false) => false,
            None => true,
        }
    });
    selected
}

fn record_recursive_catalog_choices(
    choices: &mut RecursiveCatalogChoices,
    specifiers: &BTreeMap<String, String>,
    shown: &BTreeSet<String>,
    selected: &BTreeSet<String>,
) {
    for key in shown {
        let original = specifiers.get(key).map(String::as_str).unwrap_or("");
        let Some(catalog) = catalog_name(original) else {
            continue;
        };
        choices.insert((catalog.to_string(), key.clone()), selected.contains(key));
    }
}

fn resolve_shared_workspace_lockfile(cwd: &std::path::Path) -> bool {
    super::with_settings_ctx(cwd, super::install::shares_lockfile)
}

/// `updated` (the resolve of the projects an update covers, with its own top-level
/// metadata) plus every other importer of `previous` with the packages it locks. A
/// package the update re-resolved wins over the previous entry at the same
/// key; whatever no importer reaches or asks for any more is dropped.
fn carry_over_other_importers(
    mut updated: aube_lockfile::LockfileGraph,
    mut previous: aube_lockfile::LockfileGraph,
    kind: aube_lockfile::LockfileKind,
) -> aube_lockfile::LockfileGraph {
    updated.tell_aliases_apart_beside(Some(&previous));
    // npm lists what a project depends on for the root's link to it too. The project's own
    // rows are the ones that the update moved.
    for package in previous.packages.values_mut() {
        if updated.linked_importer(package).is_some() {
            package.dependencies.clear();
            package.optional_dependencies.clear();
        }
    }
    let resolved = |key: &str| updated.importers.contains_key(key);
    previous.importers.retain(|key, _| !resolved(key));
    previous
        .skipped_optional_dependencies
        .retain(|key, _| !resolved(key));
    previous.drop_unasked_catalog_entries(kind);
    let aube_lockfile::LockfileGraph {
        importers,
        packages,
        skipped_optional_dependencies,
        workspace_extra_fields,
        times,
        catalogs,
        ..
    } = previous;
    for (key, deps) in importers {
        if let Some(skipped) = skipped_optional_dependencies.get(&key) {
            updated
                .skipped_optional_dependencies
                .insert(key.clone(), skipped.clone());
        }
        if let Some(extra) = workspace_extra_fields.get(&key) {
            updated
                .workspace_extra_fields
                .insert(key.clone(), extra.clone());
        }
        updated.importers.insert(key, deps);
    }
    for (dep_path, pkg) in packages {
        updated.packages.entry(dep_path).or_insert(pkg);
    }
    for (spec, time) in times {
        updated.times.entry(spec).or_insert(time);
    }
    for (catalog, entries) in catalogs {
        let target = updated.catalogs.entry(catalog).or_default();
        for (name, entry) in entries {
            target.entry(name).or_insert(entry);
        }
    }
    let mut merged = updated.filter_deps(|_| true);
    merged.tell_aliases_apart();
    retain_package_times(&mut merged);
    merged
}

fn retain_package_times(graph: &mut aube_lockfile::LockfileGraph) {
    let live_specs: BTreeSet<String> = graph
        .packages
        .values()
        .flat_map(|pkg| [pkg.source_key(), pkg.registry_key()])
        .collect();
    graph.times.retain(|spec, _| live_specs.contains(spec));
}

/// Names (and aliased real names) of the [`importer_packages`].
fn importer_package_names(graph: &LockfileGraph, importer: &str) -> BTreeSet<String> {
    importer_packages(graph, importer, |_| true)
        .flat_map(|p| std::iter::once(&p.name).chain(&p.alias_of).cloned())
        .collect()
}

/// Every package reachable from the dependencies of `importer` that `direct`
/// takes.
fn importer_packages<'a>(
    graph: &'a LockfileGraph,
    importer: &str,
    direct: impl Fn(&str) -> bool,
) -> impl Iterator<Item = &'a LockedPackage> {
    let deps = graph.importers.get(importer).into_iter().flatten();
    let roots: Vec<&str> = deps
        .filter(|dep| direct(&dep.name))
        .map(|dep| dep.dep_path.as_str())
        .collect();
    graph.reached_from(roots)
}

/// Whether an argument names packages by pattern, as pnpm reads one.
fn is_pattern(name: &str) -> bool {
    name.starts_with('!') || name.contains(['*', '?'])
}

/// The arguments with each pattern replaced by what it matches: of the `direct`
/// dependencies and, where it asks for no version, of the `indirect` ones. They
/// are read in order, as in pnpm: a `!` pattern takes back what an earlier one
/// matched, and with nothing to take back it leaves everything else.
fn expand_patterns(
    args: &[String],
    direct: &BTreeSet<&str>,
    indirect: &BTreeSet<&str>,
    ignored: &PackageNameMatcher,
) -> Vec<String> {
    let args: Vec<_> = args.iter().map(|arg| split_pkg_arg(arg)).collect();
    let named = |(name, spec): (&str, Option<&str>)| match spec {
        Some(spec) => format!("{name}@{spec}"),
        None => name.to_string(),
    };
    if !args.iter().any(|(name, _)| is_pattern(name)) {
        return args.into_iter().map(named).collect();
    }
    let all = args.iter().all(|(name, _)| name.starts_with('!'));
    let matched = |candidate: &str| {
        args.iter()
            .fold(all.then_some(None), |found, (name, spec)| {
                match name.strip_prefix('!') {
                    Some(name) if pattern_matches(name, candidate) => None,
                    None if found.is_none() && pattern_matches(name, candidate) => Some(*spec),
                    _ => found,
                }
            })
    };
    let mut expanded: Vec<String> = args
        .iter()
        .filter(|(name, _)| !is_pattern(name) && !direct.contains(name) && !indirect.contains(name))
        .copied()
        .map(named)
        .collect();
    for &name in direct.iter().chain(indirect) {
        if !ignored.matches(name)
            && let Some(spec) = matched(name)
            && (spec.is_none() || direct.contains(name))
        {
            expanded.push(named((name, spec)));
        }
    }
    expanded
}

/// Drop the members whose folder is gone, as npm's update does. The writer leaves out such
/// a member's own entry in any case, and what only it needed would stay.
fn drop_deleted_members(locked: &mut LockfileGraph, root: &Path) {
    let folders = locked.file_link_importers();
    let folders: BTreeSet<String> = folders.into_iter().map(str::to_string).collect();
    locked.importers.retain(|importer, _| {
        importer == "."
            || folders.contains(importer)
            || root.join(importer).join("package.json").is_file()
    });
}

/// The projects with a package whose required dependency `locked` has no entry for.
fn importers_lacking_an_entry(locked: &LockfileGraph) -> BTreeSet<String> {
    let holes = locked.required_edges_without_entry(false, |_, _| true);
    let holes: BTreeSet<&str> = holes.iter().map(|(owner, _, _)| owner.as_str()).collect();
    let importers = locked.importers.keys().filter(|importer| {
        !holes.is_empty()
            && importer_packages(locked, importer, |_| true)
                .any(|package| holes.contains(package.dep_path.as_str()))
    });
    importers.cloned().collect()
}

/// Drop, from `filtered`, every locked peer edge that points at a package the
/// update moves (in `moving`, or absent from `filtered`), so the
/// resolver binds that peer afresh instead of re-locking the old version
/// through the edge; the package holding the peer keeps its own version.
/// Returns the importers other than `.` whose tree held such an edge: they
/// must be resolved again, since carrying them over would keep the stale
/// binding.
fn unbind_peers_on_unlocked(
    existing: &aube_lockfile::LockfileGraph,
    filtered: &mut aube_lockfile::LockfileGraph,
    moving: &BTreeSet<&str>,
) -> Vec<String> {
    let unlocked: BTreeSet<String> = existing
        .packages
        .keys()
        .filter(|dep_path| {
            moving.contains(dep_path.as_str()) || !filtered.packages.contains_key(*dep_path)
        })
        .cloned()
        .collect();
    if unlocked.is_empty() {
        return Vec::new();
    }
    let stale_peers = |pkg: &aube_lockfile::LockedPackage| -> Vec<String> {
        pkg.peer_dependencies
            .keys()
            .filter(|peer| {
                pkg.dependencies.get(*peer).is_some_and(|version| {
                    unlocked.contains(&format!("{peer}@{version}")) || unlocked.contains(version)
                })
            })
            .cloned()
            .collect()
    };
    let mut stale_dep_paths = BTreeSet::new();
    for pkg in filtered.packages.values_mut() {
        let peers = stale_peers(pkg);
        if peers.is_empty() {
            continue;
        }
        stale_dep_paths.insert(pkg.dep_path.clone());
        for peer in peers {
            pkg.dependencies.remove(&peer);
        }
    }
    if stale_dep_paths.is_empty() {
        return Vec::new();
    }
    existing
        .importers
        .keys()
        .filter(|key| key.as_str() != ".")
        .filter(|key| {
            importer_packages(existing, key, |_| true)
                .any(|pkg| stale_dep_paths.contains(&pkg.dep_path))
        })
        .cloned()
        .collect()
}

/// Pin each direct dependency of `importer` whose locked snapshot `filtered`
/// dropped to that exact locked version in `manifest`, so re-resolving the
/// member cannot move it. Returns `(name, original spec)` for every pin. Only
/// plain semver ranges that still admit the locked version are pinned;
/// aliases, protocol specs and what an override decides are left alone.
fn pin_unlocked_direct_deps(
    existing: &aube_lockfile::LockfileGraph,
    filtered: &aube_lockfile::LockfileGraph,
    importer: &str,
    manifest: &mut aube_manifest::PackageJson,
    declarations: &Declarations,
    overridden: impl Fn(&str, &str) -> bool,
) -> Vec<(String, String)> {
    let mut pins = Vec::new();
    for dep in existing.importers.get(importer).into_iter().flatten() {
        if filtered.packages.contains_key(&dep.dep_path) {
            continue;
        }
        let Some(locked) = existing.packages.get(&dep.dep_path) else {
            continue;
        };
        let Some((_, section)) = declarations.get(&dep.name) else {
            continue;
        };
        let Some(spec) = section_mut(manifest, *section).get_mut(&dep.name) else {
            continue;
        };
        // A range edited since the last install to exclude the locked
        // version resolves normally; pinning it would record the new
        // range beside the old version.
        let still_in_range = aube_semver::parse_range(spec.as_str())
            .ok()
            .zip(node_semver::Version::parse(&locked.version).ok())
            .is_some_and(|(range, version)| range.satisfies_node(&version));
        if still_in_range && locked.alias_of.is_none() && !overridden(&dep.name, spec) {
            pins.push((
                dep.name.clone(),
                std::mem::replace(spec, locked.version.clone()),
            ));
        }
    }
    pins
}

/// Workspace members, other than `importer`, whose lockfile importer lists
/// `name` as a direct dependency — named by `package.json#name` when it has
/// one, else by importer path.
fn importers_declaring(
    graph: &aube_lockfile::LockfileGraph,
    name: &str,
    importer: &str,
    workspace_root: &std::path::Path,
) -> Vec<String> {
    graph
        .importers
        .iter()
        .filter(|(key, deps)| key.as_str() != importer && deps.iter().any(|d| d.name == name))
        .map(|(key, _)| {
            aube_manifest::PackageJson::from_path(&workspace_root.join(key).join("package.json"))
                .ok()
                .and_then(|m| m.name)
                .unwrap_or_else(|| key.clone())
        })
        .collect()
}

/// Split a `<pkg>@<spec>` arg into a bare name and an optional spec.
/// Scope-aware: `@scope/foo@latest` → (`@scope/foo`, `Some("latest")`).
/// Bare names (`foo`, `@scope/foo`) yield `None`.
fn split_pkg_arg(arg: &str) -> (&str, Option<&str>) {
    let scope = usize::from(arg.starts_with('!'));
    let search_start = scope + usize::from(arg[scope..].starts_with('@'));
    match arg[search_start..].find('@') {
        Some(rel) => {
            let at = search_start + rel;
            (&arg[..at], Some(&arg[at + 1..]))
        }
        None => (arg, None),
    }
}

/// Validate each `<pkg>@<spec>` arg against the specs the update-pin
/// path can actually resolve. This is a positive ALLOWLIST — a spec is
/// accepted iff nub can pin it to a registry version:
///   - a semver version or range (`foo@3.0.1`, `foo@~2`, `foo@^2.0.0`,
///     `foo@>=1`) — injected as the resolver range for that entry, then
///     glued back onto the manifest's existing operator (matching
///     `pnpm update foo@3.0.1`).
///   - a dist-tag (`foo@latest`, `foo@beta`, `foo@next`) — bump to
///     whatever the registry's tag currently names, past the range.
///   - an empty spec (`foo@`) — pnpm treats this as a bare in-range
///     update (`foo`); the parse loop leaves it unmapped so it flows
///     the bare path.
///
/// Everything else is REJECTED with a clean error rather than silently
/// injected into the pin path. This is the load-bearing safety net: the
/// alias/protocol/URL forms (`npm:is-even@1`, `link:../bar`, `file:./x`,
/// `portal:../x`, `workspace:*`, `catalog:`, `git+https://…`,
/// `github:u/r`, a tarball URL) carry no plain semver target, so pinning
/// one would corrupt the manifest/lockfile — wrong package (an `npm:`
/// alias loses its real-name intent) or a bogus `^0.0.0` — while exiting
/// 0. Non-`latest` dist-tags (`next`, `beta`) are ACCEPTED and resolve
/// through the registry's dist-tags, mirroring pnpm
/// (`pnpm update typescript@beta` works); a tag that doesn't exist fails
/// in the resolver with its no-matching-version diagnostic. The
/// protocol/alias/URL rejection keys on syntax a registry tag name can
/// never contain (`:`, `/`, `+`), so the allowlist still excludes every
/// form the resolver can't consume.
fn reject_unsupported_pkg_specs(packages: &[String]) -> miette::Result<()> {
    for raw in packages {
        let (name, spec) = split_pkg_arg(raw);
        let Some(s) = spec else { continue };
        let supported = s.is_empty()
            || s == "latest"
            || aube_semver::parse_range(s).is_ok()
            || aube_util::pkg::is_tag_name(s);
        if !supported {
            return Err(miette!(
                "package spec '{name}@{s}' is not supported by `update` — pass a version, range, or dist-tag (e.g. `{name}@3.0.1`, `{name}@^2`, `{name}@latest`, `{name}@beta`)",
            ));
        }
    }
    Ok(())
}

/// Whether an explicit `<pkg>@<spec>` arg writes an exact pin instead of
/// gluing the manifest's operator back on. A non-`latest` dist-tag does
/// (`pnpm update typescript@beta` from `~5.3.0` → `"6.0.0-beta"`, verified
/// against pnpm 10.15.1); `@latest` and concrete version/range args keep
/// the operator-gluing path (`chalk@latest` from `^4.1.0` → `^5.6.2`).
fn spec_pins_exact(s: &str) -> bool {
    s != "latest" && is_tag(s)
}

fn is_tag(range: &str) -> bool {
    aube_semver::parse_range(range).is_err()
}

/// The specifier saved for a direct dependency declared as `original` that
/// resolved to `version`: the range's own operator before the new version, or
/// the version alone when `exact` (`--save-exact` / `-E`) or when the spec the
/// command `named` is a tag. A range with no such operator (`>=7`, `<8`,
/// `^6 || ^7`) stays while it admits the version, and otherwise gives way to the
/// version the command named, or to a caret range, as in pnpm 12.
fn rewrite_specifier(
    original: &str,
    real_name: &str,
    version: &str,
    exact: bool,
    named: Option<&String>,
) -> String {
    let exact = exact || named.is_some_and(|spec| spec_pins_exact(spec));
    let names_version = named.is_some_and(|spec| node_semver::Version::parse(spec).is_ok());
    let range = specifier::range_of(original);
    let operator = match specifier::operator(range) {
        _ if exact => "",
        // A folder, a tarball or a repository has no operator to keep.
        _ if names_version && aube_resolver::is_non_registry_specifier(original) => "",
        Some(operator) => operator,
        None if specifier::admits(range, version) => return original.to_string(),
        None if names_version => "",
        None => "^",
    };
    specifier::with_range(original, real_name, &format!("{operator}{version}"))
}

/// A rough "is this a concrete semver?" check: first char must be a
/// digit and every remaining char must be a member of the semver
/// grammar (digits, `.`, `-`, `+`, ASCII letters for prerelease/build
/// ids). Deliberately permissive — the goal is to tell `1.2.3` apart
/// from `latest`, not to fully validate semver.
fn looks_like_exact_version(spec: &str) -> bool {
    let mut chars = spec.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_digit() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// Whether an update leaves the source of a dependency declared as `spec` alone.
/// A workspace project, a folder, a tarball or a git repository has no `latest`;
/// only a version the command names (`explicit`) replaces one of the last three.
fn keeps_source(spec: &str, explicit: bool) -> bool {
    aube_util::pkg::is_workspace_spec(spec)
        || (!explicit && aube_resolver::is_non_registry_specifier(spec))
}

/// If `spec` is an exact-version pin (no caret, tilde, range
/// operator, or non-semver tag), return the version substring.
/// Handles bare `1.2.3` and `=1.2.3` plus the `npm:<real>@<version>`
/// alias form. Returns `None` for ranges, tags, or anything else
/// `looks_like_exact_version` rejects.
///
/// The returned slice is the bare version (already stripped of
/// `npm:`, the `<name>@` alias prefix, the optional `=` operator, and
/// any surrounding whitespace) — suitable for `Version::parse`. It is
/// NOT a valid round-trip back to the original specifier.
fn exact_pin_version(spec: &str) -> Option<&str> {
    let trimmed = specifier::range_of(spec).trim_start_matches('=').trim();
    looks_like_exact_version(trimmed).then_some(trimmed)
}

/// The range the interactive picker resolves a manifest spec's "latest in
/// range" cell against, plus whether it was widened from an exact pin.
///
/// A pin's literal range reaches only itself, so `"4.1.0"` (or `=4.1.0`,
/// or `npm:chalk@4.1.0`) is resolved as `^4.1.0` instead — the same rule
/// yarn's `upgrade-interactive` applies. The manifest keeps the pin: the
/// pick is applied as `<pkg>@<version>` and `rewrite_specifier` carries the
/// original's empty prefix onto the new version.
///
/// `widen == false` (`--no-save`) returns the literal range: that run can
/// apply nothing the manifest spec doesn't already reach.
fn picker_range_basis(spec: &str, widen: bool) -> (String, bool) {
    match exact_pin_version(spec) {
        Some(pin) if widen && node_semver::Version::parse(pin).is_ok() => (format!("^{pin}"), true),
        _ => (specifier::range_of(spec).to_string(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ignored_update_dependencies(
        cwd: &std::path::Path,
        manifest: &aube_manifest::PackageJson,
    ) -> BTreeSet<String> {
        crate::commands::with_settings_ctx(cwd, |ctx| {
            ignored_update_dependencies_from_ctx(ctx, manifest)
        })
    }

    #[test]
    fn picker_range_basis_widens_pins_and_strips_aliases() {
        let basis = |spec| picker_range_basis(spec, true);
        assert_eq!(basis("4.1.0"), ("^4.1.0".to_string(), true));
        assert_eq!(basis("=4.1.0"), ("^4.1.0".to_string(), true));
        assert_eq!(basis("npm:chalk@4.1.0"), ("^4.1.0".to_string(), true));
        // Ranges, tags and aliases-of-ranges pass through un-widened; the
        // alias contributes only its range half.
        assert_eq!(basis("^4.1.0"), ("^4.1.0".to_string(), false));
        assert_eq!(basis("~4.1.0"), ("~4.1.0".to_string(), false));
        assert_eq!(basis("beta"), ("beta".to_string(), false));
        assert_eq!(basis("npm:chalk@^4.1.0"), ("^4.1.0".to_string(), false));
        assert_eq!(basis("workspace:*"), ("workspace:*".to_string(), false));
        // `--no-save` can install nothing the literal pin doesn't reach, so
        // the pin is left un-widened and the row is not marked pinned.
        assert_eq!(
            picker_range_basis("4.1.0", false),
            ("4.1.0".to_string(), false)
        );
        assert_eq!(
            picker_range_basis("npm:chalk@4.1.0", false),
            ("4.1.0".to_string(), false)
        );
    }

    #[test]
    fn carry_over_keeps_the_catalog_entries_another_project_asks_for() {
        use aube_lockfile::{CatalogEntry, DepType, DirectDep, LockfileGraph, LockfileKind};
        let entry = CatalogEntry {
            specifier: "1.0.0".into(),
            version: "1.0.0".into(),
        };
        let asks = |name: &str| DirectDep {
            name: name.into(),
            dep_path: format!("{name}@1.0.0"),
            dep_type: DepType::Production,
            specifier: Some("catalog:".into()),
        };
        let graph = |importers: &[(&str, Vec<DirectDep>)], entries: &[&str]| {
            let entries = entries.iter().map(|name| (name.to_string(), entry.clone()));
            LockfileGraph {
                importers: importers
                    .iter()
                    .map(|(key, deps)| (key.to_string(), deps.clone()))
                    .collect(),
                catalogs: [("default".to_string(), entries.collect())].into(),
                ..Default::default()
            }
        };
        let kept = |kind| {
            let merged = carry_over_other_importers(
                graph(&[("a", vec![asks("new")])], &["new"]),
                graph(
                    &[("a", vec![asks("gone")]), ("b", vec![asks("shared")])],
                    &["gone", "shared"],
                ),
                kind,
            );
            Vec::from_iter(merged.catalogs["default"].keys().cloned())
        };
        assert_eq!(kept(LockfileKind::Pnpm), ["new", "shared"]);
        assert_eq!(kept(LockfileKind::Bun), ["gone", "new", "shared"]);
    }

    #[test]
    fn rich_selection_becomes_the_equivalent_explicit_specs() {
        let sel = update_picker::PickerSelection {
            in_range: BTreeSet::from(["semver".to_string()]),
            to_latest: BTreeSet::from(["chalk".to_string()]),
            to_version: BTreeMap::from([("ms".to_string(), "2.1.3".to_string())]),
        };
        let mut keys: Vec<String> = ["chalk", "kept", "ms", "semver"].map(String::from).to_vec();
        let mut explicit = BTreeMap::new();

        apply_rich_selection(&sel, &mut keys, &mut explicit);

        // The unpicked row leaves scope; the in-range pick stays bare, so the
        // resolver re-resolves its manifest range.
        assert_eq!(keys, vec!["chalk", "ms", "semver"]);
        assert_eq!(
            explicit,
            BTreeMap::from([
                ("chalk".to_string(), "latest".to_string()),
                ("ms".to_string(), "2.1.3".to_string()),
            ])
        );
    }

    #[test]
    fn recursive_catalog_choice_is_reused_without_reprompting() {
        let mut picker_keys = vec!["lighthouse".to_string(), "local-only".to_string()];
        let specifiers = BTreeMap::from([
            ("lighthouse".to_string(), "catalog:".to_string()),
            ("local-only".to_string(), "^1.0.0".to_string()),
        ]);
        let choices = RecursiveCatalogChoices::from([(
            ("default".to_string(), "lighthouse".to_string()),
            true,
        )]);

        let selected = apply_previous_catalog_choices(&mut picker_keys, &specifiers, &choices);

        assert_eq!(selected, BTreeSet::from(["lighthouse".to_string()]));
        assert_eq!(picker_keys, vec!["local-only"]);
    }

    #[test]
    fn rejected_recursive_catalog_choice_stays_rejected() {
        let mut picker_keys = vec!["lighthouse".to_string()];
        let specifiers = BTreeMap::from([("lighthouse".to_string(), "catalog:".to_string())]);
        let choices = RecursiveCatalogChoices::from([(
            ("default".to_string(), "lighthouse".to_string()),
            false,
        )]);

        let selected = apply_previous_catalog_choices(&mut picker_keys, &specifiers, &choices);

        assert!(selected.is_empty());
        assert!(picker_keys.is_empty());
    }

    #[test]
    fn recursive_catalog_choices_record_only_shown_options() {
        let specifiers = BTreeMap::from([
            ("shown".to_string(), "catalog:".to_string()),
            ("hidden".to_string(), "catalog:".to_string()),
        ]);
        let shown = BTreeSet::from(["shown".to_string()]);
        let selected = BTreeSet::new();
        let mut choices = RecursiveCatalogChoices::new();

        record_recursive_catalog_choices(&mut choices, &specifiers, &shown, &selected);

        assert_eq!(
            choices.get(&("default".to_string(), "shown".to_string())),
            Some(&false)
        );
        assert!(!choices.contains_key(&("default".to_string(), "hidden".to_string())));
    }

    #[test]
    fn canonical_update_ignores_replace_package_json_legacy_values() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nupdate:\n  ignoreDeps:\n    - canonical\n",
        )
        .unwrap();
        let manifest = aube_manifest::PackageJson::parse(
            &dir.path().join("package.json"),
            r#"{"updateConfig":{"ignoreDependencies":["legacy"]}}"#.to_string(),
        )
        .unwrap();

        assert_eq!(
            ignored_update_dependencies(dir.path(), &manifest),
            BTreeSet::from(["canonical".to_string()])
        );
    }

    #[test]
    fn malformed_workspace_yaml_does_not_block_package_json_update_ignores() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pnpm-workspace.yaml"), "packages: [\n").unwrap();
        let manifest = aube_manifest::PackageJson::parse(
            &dir.path().join("package.json"),
            r#"{"updateConfig":{"ignoreDependencies":["legacy"]}}"#.to_string(),
        )
        .unwrap();

        assert_eq!(
            ignored_update_dependencies(dir.path(), &manifest),
            BTreeSet::from(["legacy".to_string()])
        );
    }

    #[test]
    fn workspace_members_read_update_ignores_from_root_npmrc() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("packages/app");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".npmrc"),
            "update.ignoreDeps=[\"canonical\"]\n",
        )
        .unwrap();
        let manifest = aube_manifest::PackageJson::default();

        assert_eq!(
            ignored_update_dependencies(&member, &manifest),
            BTreeSet::from(["canonical".to_string()])
        );
    }

    #[test]
    fn workspace_member_update_ignores_override_root_project_config() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("packages/app");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::write(dir.path().join(".npmrc"), "update.ignoreDeps=[\"root\"]\n").unwrap();
        std::fs::write(member.join(".npmrc"), "update.ignoreDeps=[\"member\"]\n").unwrap();
        let manifest = aube_manifest::PackageJson::default();

        assert_eq!(
            ignored_update_dependencies(&member, &manifest),
            BTreeSet::from(["member".to_string()])
        );
    }

    fn locked(name: &str, version: &str) -> aube_lockfile::LockedPackage {
        aube_lockfile::LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            ..Default::default()
        }
    }

    #[test]
    fn retain_package_times_drops_versions_no_longer_in_graph() {
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert("foo@100.1.0".to_string(), locked("foo", "100.1.0"));
        graph.times.insert(
            "foo@100.0.0".to_string(),
            "2026-01-01T00:00:00.000Z".to_string(),
        );
        graph.times.insert(
            "foo@100.1.0".to_string(),
            "2026-01-02T00:00:00.000Z".to_string(),
        );

        retain_package_times(&mut graph);

        assert_eq!(
            graph.times.keys().cloned().collect::<Vec<_>>(),
            vec!["foo@100.1.0"]
        );
    }

    #[test]
    fn retain_package_times_accepts_alias_registry_key() {
        let mut pkg = locked("foo-alias", "1.0.0");
        pkg.alias_of = Some("foo".to_string());

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.packages.insert(pkg.dep_path.clone(), pkg);
        graph.times.insert(
            "foo@1.0.0".to_string(),
            "2026-01-01T00:00:00.000Z".to_string(),
        );

        retain_package_times(&mut graph);

        assert!(graph.times.contains_key("foo@1.0.0"));
    }

    #[test]
    fn lookup_pkg_uses_importer_edge_to_disambiguate_duplicate_names() {
        // Discussion #623: when the same package name lives at multiple
        // versions in `packages` (a `catalog:` direct dep at 6.2.3 plus a
        // transitive at 5.10.0 from another snapshot), `lookup_pkg` must
        // return the importer's actual resolved version — not whichever
        // dep_path comes first in BTreeMap iteration order ("jose@5.10.0"
        // < "jose@6.2.3" lex-wise).
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert("jose@5.10.0".to_string(), locked("jose", "5.10.0"));
        graph
            .packages
            .insert("jose@6.2.3".to_string(), locked("jose", "6.2.3"));
        graph.importers.insert(
            ".".to_string(),
            vec![aube_lockfile::DirectDep {
                name: "jose".to_string(),
                dep_path: "jose@6.2.3".to_string(),
                dep_type: aube_lockfile::DepType::Production,
                specifier: Some("catalog:".to_string()),
            }],
        );

        let pkg = lookup_pkg(&graph, ".", "jose")
            .expect("jose direct dep should resolve via importer edge");
        assert_eq!(pkg.version, "6.2.3");
    }

    #[test]
    fn lookup_pkg_returns_none_when_no_importer_carries_the_dep() {
        // A project added since the last install. A name scan across `packages`
        // would return another project's snapshot and trip the prerelease-pin
        // guard against the wrong "current" version.
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert("foo@3.0.0-rc.0".to_string(), locked("foo", "3.0.0-rc.0"));
        graph.importers.insert(
            "project-1".to_string(),
            vec![aube_lockfile::DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@3.0.0-rc.0".to_string(),
                dep_type: aube_lockfile::DepType::Production,
                specifier: Some("3.0.0-rc.0".to_string()),
            }],
        );

        assert!(lookup_pkg(&graph, "project-2", "foo").is_none());
    }

    #[test]
    fn workspace_package_versions_includes_root_and_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("package.json"),
            br#"{"name": "@my/root", "version": "2.0.0"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            b"packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("packages/lib")).unwrap();
        std::fs::write(
            root.join("packages/lib/package.json"),
            br#"{"name": "@my/lib", "version": "1.0.0"}"#,
        )
        .unwrap();

        let members = workspace_members(root).unwrap();
        assert_eq!(members.get("@my/root").unwrap().version, "2.0.0");
        assert_eq!(members.get("@my/lib").unwrap().version, "1.0.0");
        assert_eq!(members.iter().count(), 2);
    }

    /// The path of a project DIFFERS by the project that the resolve runs in: from the
    /// workspace root `@my/lib` is `packages/lib`, from a sibling member it is `../lib`.
    /// An update under `shared-workspace-lockfile=false` runs in a member
    /// (nubjs/nub#721).
    #[test]
    fn workspace_members_are_seen_from_the_project_that_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("package.json"),
            br#"{"name": "@my/root", "version": "2.0.0"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            b"packages:\n  - packages/*\n",
        )
        .unwrap();
        for member in ["lib", "app"] {
            std::fs::create_dir_all(root.join("packages").join(member)).unwrap();
            std::fs::write(
                root.join("packages").join(member).join("package.json"),
                format!(r#"{{"name": "@my/{member}", "version": "1.0.0"}}"#),
            )
            .unwrap();
        }

        for (from, expected) in [
            (".", [".", "packages/app", "packages/lib"]),
            ("packages/app", ["../..", ".", "../lib"]),
        ] {
            let members = workspace_members(&root.join(from)).unwrap();
            let paths = ["@my/root", "@my/app", "@my/lib"].map(|name| {
                let member = members.get(name).unwrap();
                assert_eq!(member.is_root, name == "@my/root", "{name} from {from}");
                member.importer.as_str()
            });
            assert_eq!(paths, expected, "from {from}");
        }
    }

    #[test]
    fn workspace_package_versions_defaults_version_for_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("package.json"), br#"{"name": "@my/root"}"#).unwrap();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            b"packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("packages/lib")).unwrap();
        std::fs::write(
            root.join("packages/lib/package.json"),
            br#"{"name": "@my/lib", "version": "1.0.0"}"#,
        )
        .unwrap();

        let members = workspace_members(root).unwrap();
        assert_eq!(members.get("@my/root").unwrap().version, "0.0.0");
        assert_eq!(members.get("@my/lib").unwrap().version, "1.0.0");
    }

    #[test]
    fn workspace_package_versions_skips_root_when_yaml_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // No root package.json — yaml-only workspace.
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            b"packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("packages/lib")).unwrap();
        std::fs::write(
            root.join("packages/lib/package.json"),
            br#"{"name": "@my/lib", "version": "1.0.0"}"#,
        )
        .unwrap();

        let members = workspace_members(root).unwrap();
        assert_eq!(members.iter().count(), 1);
        assert_eq!(members.get("@my/lib").unwrap().version, "1.0.0");
        assert!(members.get("@my/root").is_none());
    }

    #[test]
    fn workspace_package_versions_includes_root_when_subpackage_depends_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("package.json"),
            br#"{"name": "@my/root", "version": "3.0.0"}"#,
        )
        .unwrap();
        std::fs::write(root.join("pnpm-workspace.yaml"), b"packages:\n  - docs\n").unwrap();
        // Sub-package docs/ depends on root via workspace:*
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(
            root.join("docs/package.json"),
            br#"{"name": "@my/docs", "version": "1.0.0", "dependencies": {"@my/root": "workspace:*"}}"#,
        )
        .unwrap();

        let members = workspace_members(root).unwrap();
        assert_eq!(members.get("@my/root").unwrap().version, "3.0.0");
        assert_eq!(members.get("@my/docs").unwrap().version, "1.0.0");
    }

    #[test]
    fn update_saves_a_range_that_admits_the_version_it_resolved() {
        // (declared, resolved) -> saved for `--latest`, and for a named version,
        // as pnpm 12.30.1 saves them.
        for (declared, resolved, latest, named) in [
            ("^3.0.0", "3.0.1", "^3.0.1", "^3.0.1"),
            ("~3.0.0", "3.4.0", "~3.4.0", "~3.4.0"),
            ("3.0.0", "3.0.1", "3.0.1", "3.0.1"),
            ("^3.1.0", "3.0.0", "^3.0.0", "^3.0.0"),
            ("7.x", "7.8.6", "~7.8.6", "~7.8.6"),
            ("7", "7.8.6", "^7.8.6", "^7.8.6"),
            (">7.0.0", "7.8.6", ">7.0.0", ">7.0.0"),
            ("<7.8.0", "7.8.6", "^7.8.6", "7.8.6"),
            (">=6 <8", "7.8.6", ">=6 <8", ">=6 <8"),
            ("^6 || ^7", "7.8.6", "^6 || ^7", "^6 || ^7"),
            ("^5 || ^6", "7.8.6", "^7.8.6", "7.8.6"),
            (
                "npm:real@^1.0.0",
                "1.2.0",
                "npm:real@^1.2.0",
                "npm:real@^1.2.0",
            ),
            ("npm:real@<2", "2.1.0", "npm:real@^2.1.0", "npm:real@2.1.0"),
            ("npm:real", "2.1.0", "npm:real@^2.1.0", "npm:real@2.1.0"),
            ("npm:^1.0.0", "1.2.0", "^1.2.0", "^1.2.0"),
            ("file:./real", "2.1.0", "^2.1.0", "2.1.0"),
        ] {
            let save = |exact, named| rewrite_specifier(declared, "real", resolved, exact, named);
            assert_eq!(save(false, None), latest, "{declared} --latest");
            let version = resolved.to_string();
            assert_eq!(save(false, Some(&version)), named, "{declared} named");
            let exact = save(true, None);
            assert_eq!(exact.trim_start_matches("npm:real@"), resolved);
        }
    }

    #[test]
    fn reject_unsupported_pkg_specs_allowlists_semver_rejects_protocols() {
        // Registry versions, ranges, `latest`, bare names, and the empty
        // spec (pnpm's bare in-range update) are all honored.
        for ok in [
            "is-odd@3.0.1",
            "is-odd@^2",
            "is-odd@~3.0",
            "is-odd@>=1.0.0",
            "is-odd@1.2.3-rc.0",
            "is-odd@latest",
            "is-odd@",
            "is-odd",
        ] {
            assert!(
                reject_unsupported_pkg_specs(&[ok.to_string()]).is_ok(),
                "{ok} should be accepted"
            );
        }
        // Dist-tags resolve through the registry's tags, matching pnpm.
        for ok in [
            "is-odd@next",
            "is-odd@beta",
            "is-odd@nightly-2026",
            "is-odd@rc_1",
        ] {
            assert!(
                reject_unsupported_pkg_specs(&[ok.to_string()]).is_ok(),
                "{ok} should be accepted as a dist-tag"
            );
        }
        // The pin classification behind the rewrite: a non-`latest`
        // dist-tag writes an exact pin; `latest` and version/range args
        // glue the manifest's operator back on (pnpm 10.15.1 parity).
        for exact in ["beta", "next", "nightly-2026"] {
            assert!(spec_pins_exact(exact), "{exact} should pin exact");
        }
        for glued in ["latest", "3.0.1", "^2", "~3.0", ">=1.0.0", "1.2.3-rc.0"] {
            assert!(!spec_pins_exact(glued), "{glued} should keep the operator");
        }
        // Alias/protocol/URL forms carry no plain semver target and no
        // registry tag — pinning them would silently corrupt the
        // manifest, so they must hard-error (the pre-pin safety net).
        for bad in [
            "is-odd@npm:is-even@1.0.0",
            "is-odd@link:../bar",
            "is-odd@file:./bar",
            "is-odd@portal:../bar",
            "is-odd@workspace:*",
            "is-odd@catalog:",
            "is-odd@github:a/b",
            "is-odd@git+https://example.com/a/b.git",
            "is-odd@https://example.com/is-odd-3.0.1.tgz",
        ] {
            assert!(
                reject_unsupported_pkg_specs(&[bad.to_string()]).is_err(),
                "{bad} should be rejected"
            );
        }
    }
    /// The `--latest` downgrade guard (#722).
    ///
    /// A release-age window wider than the installed version's own age drives
    /// the gated `latest` pick BELOW what is installed, because an older
    /// version stands for the tag.
    /// Preserving the pin is what stops `update --latest` installing that.
    mod pin_outranks_tests {
        use super::super::pin_outranks;

        fn v(s: &str) -> node_semver::Version {
            node_semver::Version::parse(s).expect("test version parses")
        }

        #[test]
        fn a_candidate_below_either_pin_preserves_it() {
            // Manifest pin alone.
            assert!(pin_outranks(Some(&v("2.5.7")), None, &v("2.5.5")));
            // Locked version alone — the #722 shape, where the manifest holds a
            // range rather than an exact pin.
            assert!(pin_outranks(None, Some(&v("2.5.7")), &v("2.5.5")));
        }

        #[test]
        fn a_candidate_at_or_above_both_pins_is_taken() {
            assert!(
                !pin_outranks(Some(&v("2.5.7")), Some(&v("2.5.7")), &v("2.5.11")),
                "a genuine upgrade must not be preserved away"
            );
            assert!(
                !pin_outranks(Some(&v("2.5.7")), Some(&v("2.5.7")), &v("2.5.7")),
                "equal is not a downgrade, so there is nothing to guard"
            );
        }

        #[test]
        fn no_pin_at_all_never_preserves() {
            assert!(
                !pin_outranks(None, None, &v("0.0.1")),
                "nothing is installed to protect, so any candidate stands"
            );
        }
    }
}
