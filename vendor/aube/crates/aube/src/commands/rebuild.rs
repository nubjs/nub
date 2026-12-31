use super::LifecycleScripts;
use super::inject::ProjectCopies;
use super::install::{
    ManagedBinLinks, PreservedBinLinks, ProjectHooks, ProjectStages, WorkspaceInstallPlan,
};
use aube_lockfile::LockfileGraph;
use aube_manifest::PackageJson;
use aube_util::RebuildHooks;
use miette::{Context, miette};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

/// `aube rebuild [<pkg>...]` — without args, re-run install / postinstall
/// work for dependency packages allowed by the active `allowBuilds` /
/// `onlyBuiltDependencies` policy, and then the projects' own scripts where
/// the project's package manager does ([`RebuildHooks`]).
///
/// With one or more package names, run lifecycle scripts only for the
/// named deps. Match is by graph `name`, which is the in-tree alias when
/// one is configured (so `aube rebuild my-alias` works for a manifest
/// entry like `"my-alias": "npm:real-pkg@1.0"`, matching pnpm). Naming a
/// package does not approve it: as in pnpm 12, an unapproved package is
/// reported as an ignored build — `ERR_AUBE_IGNORED_BUILDS` under the
/// default `strictDepBuilds`, a warning otherwise.
///
/// Unlike the other lifecycle shortcuts, `rebuild` intentionally does not
/// auto-install: `aube install` already runs these same scripts after
/// linking, so triggering an install here would double-run every script
/// on a stale tree. Users who actually want a fresh install should run
/// `aube install`. The one tree it links again, with scripts off, is one in
/// the global virtual store whose build policy changed ([`relink_to_build`]).
#[derive(Debug, usage_rs::Args)]
pub struct RebuildArgs {
    /// Packages to rebuild. Defaults to every approved one.
    ///
    /// Names match the package, whatever its version. A package whose build
    /// scripts aren't approved is skipped.
    #[usage(arg, name = "PACKAGE")]
    pub packages: Vec<String>,
    /// Build only what hasn't been built yet, and run your project's own scripts that `--ignore-scripts` left out.
    ///
    /// If you name packages, those are built in any case, and your project's scripts don't run.
    #[usage(long)]
    pub pending: bool,
}

/// Which of the packages that a rebuild covers it builds.
#[derive(Clone, Copy)]
pub(super) enum Rebuild<'a> {
    All,
    Pending,
    Named(&'a [String]),
}

impl RebuildArgs {
    fn wanted(&self) -> Rebuild<'_> {
        match &*self.packages {
            [] if self.pending => Rebuild::Pending,
            [] => Rebuild::All,
            names => Rebuild::Named(names),
        }
    }
}

pub async fn run(
    args: RebuildArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    if !filter.is_empty() {
        return run_filtered(&args, &filter).await;
    }
    let project_dir = crate::dirs::project_or_workspace_root()?;
    let root = super::lockfile_project_dir(&project_dir);
    // To pnpm 12 and npm the projects of a shared lockfile are one, wherever it runs.
    if root == project_dir || own_scripts_rule() != RebuildHooks::Covered {
        return rebuild_project(&root, args.wanted(), None).await;
    }
    // One was installed from the root: rebuild its own dependencies there.
    let importer = super::workspace_importer_path(&root, &project_dir)?;
    rebuild_project(&root, args.wanted(), Some(&[importer])).await
}

/// Rebuild the project at `project_dir`. `importers` narrows the
/// rebuild to those workspace projects' dependencies, as a filtered
/// `pnpm rebuild` does; `None` takes every dependency in the lockfile.
pub(super) async fn rebuild_project(
    project_dir: &Path,
    wanted: Rebuild<'_>,
    importers: Option<&[String]>,
) -> miette::Result<()> {
    rebuild_with(project_dir, wanted, importers, &BTreeSet::new()).await
}

fn own_scripts_rule() -> RebuildHooks {
    aube_util::engine_context().rebuild_hooks
}

/// The projects whose own scripts a rebuild runs, and the stages they go through.
struct OwnScripts {
    stages: ProjectStages,
    projects: Vec<(String, PackageJson)>,
}

impl OwnScripts {
    /// `None` when it only builds packages. `importers` is as in [`rebuild_project`].
    fn find(
        cwd: &Path,
        project_dir: &Path,
        wanted: Rebuild<'_>,
        importers: Option<&[String]>,
        plan: &WorkspaceInstallPlan,
    ) -> miette::Result<Option<Self>> {
        let rule = own_scripts_rule();
        let stages = match (wanted, rule) {
            (Rebuild::Named(_), _) | (Rebuild::All, RebuildHooks::LeftOut) => return Ok(None),
            (_, RebuildHooks::Covered) => ProjectStages::PnpmRebuild,
            // What an install left out is the install's.
            (Rebuild::Pending, _) => ProjectStages::Install,
            (Rebuild::All, RebuildHooks::Npm { .. }) => ProjectStages::NpmRebuild,
        };
        let mut projects = super::install::in_script_order(cwd, &plan.manifests)?;
        if let Some(importers) = importers {
            projects.retain(|(importer, _)| importers.contains(importer));
        } else if rule == RebuildHooks::Covered
            || super::install::per_project_lockfile_root(project_dir).is_some()
        {
            let own = super::workspace_importer_path(cwd, project_dir)?;
            projects.retain(|(importer, _)| *importer == own);
        }
        match stages {
            ProjectStages::Install => {
                let left_out = crate::state::read_skipped_hooks(cwd);
                projects.retain(|(importer, _)| left_out.contains(importer));
            }
            ProjectStages::NpmRebuild if rule == (RebuildHooks::Npm { with_root: false }) => {
                projects.retain(|(importer, _)| importer != ".");
            }
            _ => {}
        }
        Ok(Some(Self { stages, projects }))
    }

    /// Run them in the linked tree of `copies`.
    async fn run(
        self,
        copies: ProjectCopies<'_>,
        has_workspace: bool,
        modules_dir_name: &str,
        settings_ctx: &aube_settings::ResolveCtx<'_>,
        relink_bins: impl Fn() -> miette::Result<()>,
    ) -> miette::Result<()> {
        // pnpm's `rebuild` doesn't read the setting up to 11.
        let scripts = match own_scripts_rule() {
            RebuildHooks::Covered => LifecycleScripts::REQUESTED,
            RebuildHooks::LeftOut | RebuildHooks::Npm { .. } => {
                LifecycleScripts::resolve(settings_ctx)
            }
        };
        let cwd = copies.root_dir;
        let mut hooks = ProjectHooks {
            scripts,
            stages: self.stages,
            include_dev: !crate::state::read_dep_selection(cwd).prod_only(),
            root_preinstall_ran_early: false,
            has_workspace,
            modules_dir_name,
            copies,
        };
        if scripts.ignored() || hooks.with_hooks(&self.projects).next().is_none() {
            return Ok(());
        }
        // A script that runs `rebuild` or `install` itself finds the project held, and does
        // not start the scripts over.
        let lock = super::take_install_project_lock(cwd)?;
        hooks.scripts = scripts.inside_project_script(lock.is_nested());
        hooks.run(&self.projects, relink_bins).await
    }
}

/// [`rebuild_project`], and what is at the dep paths `moved` as well.
async fn rebuild_with(
    project_dir: &Path,
    wanted: Rebuild<'_>,
    importers: Option<&[String]>,
    moved: &BTreeSet<String>,
) -> miette::Result<()> {
    let selected = match wanted {
        Rebuild::Named(names) => Some(names.iter().cloned().collect::<HashSet<String>>()),
        Rebuild::All | Rebuild::Pending => None,
    };

    // A root holding only `pnpm-workspace.yaml` is valid, as install accepts.
    let project_manifest = super::load_manifest_or_default(project_dir)?;
    // Under `sharedWorkspaceLockfile=false` a member keeps its own lockfile,
    // but install still links every member into the workspace root's virtual
    // store and takes build approvals from the root. So a member's graph comes
    // from its own lockfile and everything else — store, settings, policy,
    // the project the scripts run for — from the root, as install did.
    let cwd = super::install::unshared_lockfile_workspace_root(project_dir)
        .unwrap_or_else(|| project_dir.to_path_buf());
    let manifest = if cwd == project_dir {
        project_manifest.clone()
    } else {
        super::load_manifest_or_default(&cwd)?
    };
    let files = crate::commands::FileSources::load(&cwd);
    let (workspace, raw_workspace) = aube_manifest::workspace::load_both(&cwd)
        .map_err(miette::Report::new)
        .wrap_err("failed to load workspace config")?;
    let env_snapshot = aube_settings::values::capture_env();
    let settings_ctx = files.ctx(&raw_workspace, &env_snapshot, &[]);
    super::configure_script_settings(&cwd, &settings_ctx, Some("rebuild"));

    let graph = match super::install::parse_installed_graph(project_dir, &project_manifest, true) {
        Ok(graph) => Some(graph),
        Err(aube_lockfile::Error::NotFound(_)) => None,
        Err(e) => return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile"),
    };

    // Selective rebuild needs a graph to match names against. Without
    // the lockfile the unmatched-name check below never runs, and the
    // command would exit Ok with no scripts run and no diagnostic —
    // invisible in CI.
    if selected.is_some() && graph.is_none() {
        return Err(miette!(
            "no lockfile found at {} — run `{}` before targeting specific packages",
            project_dir.display(),
            aube_util::cmd("install")
        ));
    }

    let modules_dir_name = aube_settings::resolved::modules_dir(&settings_ctx);
    let aube_dir = super::resolve_virtual_store_dir(&settings_ctx, &cwd);
    let max_length = super::resolve_virtual_store_dir_max_length(&settings_ctx);
    let every = aube_workspace::selector::EffectiveFilter::default();
    let plan = super::install::discover_workspace_plan(&cwd, &manifest, &settings_ctx, &every)?;
    let own_scripts = OwnScripts::find(&cwd, project_dir, wanted, importers, &plan)?;
    if let Some(graph) = graph {
        if let Some(selected) = selected.as_ref() {
            let known: HashSet<&str> = graph.packages.values().map(|p| p.name.as_str()).collect();
            let unmatched: Vec<&str> = selected
                .iter()
                .filter(|n| !known.contains(n.as_str()))
                .map(String::as_str)
                .collect();
            if !unmatched.is_empty() {
                let mut sorted = unmatched;
                sorted.sort_unstable();
                return Err(miette!(
                    "no installed dependency matches: {}",
                    sorted.join(", ")
                ));
            }
        }

        // The tree the last install linked: its `--prod` / `--dev` /
        // `--no-optional` selection drops the same edges here, so a package
        // installed only for an unselected project stays out.
        let closure = importers.map(|importers| {
            let selection = crate::state::read_dep_selection(&cwd);
            let installed = selection.select(&graph);
            importers_dep_closure(&installed, importers)
        });
        // What to build, by dep path. A name is the in-tree one (the alias when
        // one is configured), as in pnpm's `rebuild <name>`, and is no
        // approval: the policy still decides.
        let mut targets: BTreeSet<String> = graph
            .packages
            .iter()
            .filter(|(dep_path, pkg)| {
                moved.contains(*dep_path)
                    || selected
                        .as_ref()
                        .is_none_or(|names| names.contains(&pkg.name))
                        && closure.as_ref().is_none_or(|only| only.contains(*dep_path))
            })
            .map(|(dep_path, _)| dep_path.clone())
            .collect();

        let policy_manifests =
            super::install::build_policy_manifests(&cwd, &manifest, &settings_ctx)?;
        let (policy, warnings) = super::install::build_policy_from_manifest_sources(
            policy_manifests.iter(),
            &workspace,
            aube_settings::resolved::dangerously_allow_all_builds(&settings_ctx),
        );
        for warning in warnings {
            eprintln!("warn: {warning}");
        }
        for warning in aube_manifest::workspace::unenforced_settings(settings_ctx.workspace_yaml) {
            eprintln!("warn: {warning}");
        }

        if aube_settings::resolved::node_linker(&settings_ctx)
            == aube_settings::resolved::NodeLinker::Pnp
        {
            return Err(miette!(
                "node-linker=pnp is not supported by aube; use `isolated` (default) or `hoisted`"
            ));
        }
        let hoisting_limits = crate::commands::settings_hoisting_limits_to_linker(
            aube_settings::resolved::hoisting_limits(&settings_ctx),
        );
        let placements = crate::state::read_hoisted_placements(&cwd, &modules_dir_name);
        let hoisted = super::tree_is_hoisted(&cwd, placements.as_ref());
        let hoisted_placements = match placements {
            _ if !hoisted => None,
            Some(placements) => Some(placements),
            None => Some(aube_linker::HoistedPlacements::from_graph(
                &cwd,
                &graph,
                &modules_dir_name,
                hoisting_limits,
            )?),
        };

        let dir_of = |dep_path: &str, pkg: &aube_lockfile::LockedPackage| {
            let placements = hoisted_placements.as_ref();
            super::install::materialized_pkg_dir(
                &aube_dir, dep_path, &pkg.name, max_length, placements,
            )
        };
        if matches!(wanted, Rebuild::Pending) {
            targets.retain(|dep_path| {
                let pkg = &graph.packages[dep_path];
                !super::install::build_ended(&dir_of(dep_path, pkg), &pkg.name)
            });
        }
        let default_trust_enabled = aube_settings::resolved::default_trust(&settings_ctx);
        let default_trust_floor = if default_trust_enabled {
            let last_install = crate::state::read_build_keys(&cwd).unwrap_or_default();
            super::install::DefaultTrustFloor::rebuilding(last_install.trusted)
        } else {
            super::install::DefaultTrustFloor::disabled()
        };
        let is_allowed = |pkg: &aube_lockfile::LockedPackage| {
            super::install::decide_with_floor(&policy, &default_trust_floor, pkg, &graph.times)
                == aube_scripts::AllowDecision::Allow
        };
        // The packages this project builds, by whether they are built.
        let builds = |graph: &aube_lockfile::LockfileGraph,
                      built: bool|
         -> miette::Result<BTreeSet<String>> {
            let mut found = BTreeSet::new();
            for (dep_path, pkg) in &graph.packages {
                let dir = dir_of(dep_path, pkg);
                if is_allowed(pkg)
                    && dir.exists()
                    && super::install::build_ended(&dir, &pkg.name) == built
                {
                    found.insert(dep_path.clone());
                }
            }
            Ok(found)
        };
        let built_before = builds(&graph, true)?;

        // The programs are linked for every installed project: a package that is built
        // here can be another one's as well, or share a `.bin` with its packages.
        let mut linked = if cwd == project_dir {
            graph.clone()
        } else {
            super::install::parse_installed_graph(&cwd, &manifest, true)
                .unwrap_or_else(|_| graph.clone())
        };
        linked.importers = crate::state::read_dep_selection(&cwd)
            .select(&linked)
            .importers;
        linked.importers.retain(|importer, _| {
            let dir = super::install::importer_project_dir(&cwd, importer);
            dir.join(&modules_dir_name).is_dir()
        });
        let ws_dirs = plan.project_dirs(&cwd);
        let link_bins = |preserved: Option<&PreservedBinLinks>| {
            super::install::link_all_bins(super::install::LinkAllBinsInput {
                project_dir: &cwd,
                settings_ctx: &settings_ctx,
                modules_dir_name: &modules_dir_name,
                aube_dir: &aube_dir,
                graph: &linked,
                virtual_store_dir_max_length: max_length,
                placements: hoisted_placements.as_ref(),
                ws_dirs: &ws_dirs,
                manifests: &plan.manifests,
                manifest: &manifest,
                node_linker: if hoisted {
                    aube_linker::NodeLinker::Hoisted
                } else {
                    aube_linker::NodeLinker::Isolated
                },
                has_workspace: plan.has_workspace,
                virtual_store_only: false,
                ignore_scripts: false,
                has_any_allow_rule: policy.has_any_allow_rule(),
                floor_may_allow_any: default_trust_floor.may_allow_any(),
                preserved,
            })
        };
        let link_bins_again = |managed: &ManagedBinLinks| {
            let preserved = super::install::bin_links_changed_by_scripts(managed)?;
            let relinked = link_bins(Some(&preserved))?;
            super::install::remove_undeclared_bin_links(managed, &relinked)
        };
        let mut managed_bin_links = ManagedBinLinks::default();

        if policy.has_any_allow_rule() || default_trust_floor.may_allow_any() {
            let child_concurrency =
                aube_settings::resolved::child_concurrency(&settings_ctx) as usize;
            let (jail_policy, jail_policy_warnings) =
                super::install::JailBuildPolicy::from_settings(&settings_ctx, &workspace);
            for warning in jail_policy_warnings {
                eprintln!("warn: {warning}");
            }
            let side_effects_cache_root =
                if aube_settings::resolved::side_effects_cache(&settings_ctx) {
                    let store = super::open_store(&cwd)?;
                    Some(super::install::side_effects_cache_root(&store))
                } else {
                    None
                };
            let node_version = crate::engines::build_node_version();
            let shared_store = !hoisted
                && super::install::detect_existing_global_virtual_store(
                    &cwd,
                    &aube_dir,
                    &modules_dir_name,
                    &super::global_virtual_store_dir(&cwd),
                )
                .unwrap_or(false);
            let canonicalize_package_dir = cfg!(windows) && shared_store;
            if shared_store {
                // A target that would build on the path of a project that does not.
                let misplaced = |targets: &BTreeSet<String>| {
                    let keys = crate::state::read_build_keys(&cwd).unwrap_or_default();
                    targets.iter().find_map(|dep_path| {
                        let pkg = &graph.packages[dep_path];
                        (is_allowed(pkg)
                            && !keys.covers(dep_path, node_version.as_deref())
                            && dir_of(dep_path, pkg).exists())
                        .then_some(pkg)
                    })
                };
                if misplaced(&targets).is_some() {
                    let scripts = LifecycleScripts::resolve(&settings_ctx);
                    relink_to_build(&cwd, &manifest, &modules_dir_name, scripts).await?;
                    // The install before this one can have linked a git package under
                    // another key than its lockfile gives it, and the build runs where
                    // the package is now.
                    let relinked =
                        super::install::parse_installed_graph(project_dir, &project_manifest, true)
                            .map_err(miette::Report::new)
                            .wrap_err("failed to parse lockfile")?;
                    if !relinked.packages.keys().eq(graph.packages.keys()) {
                        // As below, what was built and moved along with a target.
                        let was_built: HashSet<&str> = built_before
                            .iter()
                            .map(|dep_path| graph.packages[dep_path].name.as_str())
                            .collect();
                        let mut moved = builds(&relinked, false)?;
                        moved.retain(|dep_path| {
                            was_built.contains(relinked.packages[dep_path].name.as_str())
                        });
                        return Box::pin(rebuild_with(project_dir, wanted, importers, &moved))
                            .await;
                    }
                    if let Some(pkg) = misplaced(&targets) {
                        return Err(miette!(
                            code = aube_codes::errors::ERR_AUBE_REBUILD_NEEDS_INSTALL,
                            "cannot build {}: the last install left out the project it is installed for; \
                             run `{}`, which also runs the approved scripts",
                            pkg.spec_key(),
                            aube_util::cmd("install")
                        ));
                    }
                    // The path of a package names what it depends on, so one
                    // that was built can have moved along with a target, and
                    // left its build behind.
                    targets.extend(&builds(&graph, false)? & &built_before);
                }
            }
            let runs_any = targets.iter().any(|dep_path| {
                let pkg = &graph.packages[dep_path];
                is_allowed(pkg) && dir_of(dep_path, pkg).exists()
            });
            // As in an install, once before the builds, whose scripts call the programs
            // of their packages' dependencies, and again after them: a build can replace
            // a program.
            if runs_any {
                managed_bin_links = link_bins(None)?;
            }
            let (_, patch_hashes) = crate::patches::load_patches_for_linker(&cwd, &graph)?;
            let hashing = super::install::GraphHashing {
                project_dir: &cwd,
                build_policy: &policy,
                default_trust_enabled,
                node_version: node_version.as_deref(),
                patch_hashes: &patch_hashes,
            };
            // Each build goes where the next install looks for it. An install links more
            // than the lockfile says, so what it recorded counts.
            let mut graph_hashes = hashing.hash(&graph, &Default::default()).node_hash;
            let recorded = crate::state::read_build_keys(&cwd).unwrap_or_default();
            graph_hashes.extend(recorded.hashes_on(node_version.as_deref()));
            super::install::run_dep_lifecycle_scripts(
                LifecycleScripts::REQUESTED,
                &cwd,
                &modules_dir_name,
                &aube_dir,
                &graph,
                &policy,
                &graph_hashes,
                &default_trust_floor,
                max_length,
                canonicalize_package_dir,
                child_concurrency,
                hoisted_placements.as_ref(),
                side_effects_cache_root
                    .as_deref()
                    .map(|root| {
                        // `rebuild` means "run scripts again"; readonly
                        // cache may not write, but it must not restore and
                        // skip the script work either.
                        if super::install::settings::resolve_side_effects_cache_readonly(
                            &settings_ctx,
                        ) {
                            super::install::SideEffectsCacheConfig::RunAgain {
                                node_version: node_version.as_deref(),
                            }
                        } else {
                            super::install::SideEffectsCacheConfig::SaveOnlyOverwrite(
                                super::install::SideEffectsCacheLocation {
                                    root,
                                    node_version: node_version.as_deref(),
                                },
                            )
                        }
                    })
                    .unwrap_or(super::install::SideEffectsCacheConfig::RunAgain {
                        node_version: node_version.as_deref(),
                    }),
                &jail_policy,
                super::install::BuildCandidates::Only(&targets),
                None,
            )
            .await?;
            if runs_any {
                link_bins_again(&managed_bin_links)?;
            }
        }
        if let Some(own_scripts) = own_scripts {
            let copies = ProjectCopies {
                root_dir: &cwd,
                graph: &linked,
                aube_dir: &aube_dir,
                virtual_store_dir_max_length: max_length,
                placements: hoisted_placements.as_ref(),
            };
            let relink_bins = || link_bins_again(&managed_bin_links);
            own_scripts
                .run(
                    copies,
                    plan.has_workspace,
                    &modules_dir_name,
                    &settings_ctx,
                    relink_bins,
                )
                .await?;
        }
        return super::install::report_unreviewed_rebuilds(
            &cwd,
            &aube_dir,
            &graph,
            &policy,
            max_length,
            hoisted_placements.as_ref(),
            &default_trust_floor,
            &targets,
            aube_settings::resolved::strict_dep_builds(&settings_ctx)
                || aube_settings::resolved::paranoid(&settings_ctx),
        );
    }

    let Some(own_scripts) = own_scripts else {
        return Ok(());
    };
    let copies = ProjectCopies {
        root_dir: &cwd,
        graph: &LockfileGraph::default(),
        aube_dir: &aube_dir,
        virtual_store_dir_max_length: max_length,
        placements: None,
    };
    own_scripts
        .run(
            copies,
            plan.has_workspace,
            &modules_dir_name,
            &settings_ctx,
            || Ok(()),
        )
        .await
}

/// Link the installed tree again under the current build policy, as pnpm's
/// `rebuild` does under its global virtual store. A package that was not
/// allowed to build when it was linked shares its directory with every other
/// project that does not build it, and scripts run there would put their
/// output in all of them.
async fn relink_to_build(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    modules_dir_name: &str,
    scripts: LifecycleScripts,
) -> miette::Result<()> {
    let mut opts = super::install::InstallOptions::with_mode(super::install::FrozenMode::Frozen);
    opts.project_dir = Some(cwd.to_path_buf());
    opts.dep_selection = crate::state::read_dep_selection(cwd);
    // `rebuild` runs the scripts itself, for the packages it was asked for. The
    // ones that make a dependency's files are no part of that: they run if they
    // did for the files the last install linked.
    opts.set_ignore_scripts(Some(true));
    opts.source_scripts = Some(
        crate::state::read_build_keys(cwd).map_or(!scripts.ignored(), |keys| keys.source_scripts),
    );
    opts.control = super::install::InstallControl::silent();
    // What a `--filter` install left out stays out, unless an earlier install
    // linked all of it. A project with some of its dependencies missing was
    // linked under `--prod` or the like, which nothing records per project.
    if let Some(mut linked) = crate::state::known_linked_importers(cwd) {
        let importers = super::install::parse_installed_graph(cwd, manifest, true)
            .map(|graph| graph.importers)
            .unwrap_or_default();
        if opts.dep_selection == super::install::DepSelection::All {
            let still_linked = importers.iter().filter(|(importer, deps)| {
                let modules_dir = cwd.join(importer).join(modules_dir_name);
                !deps.is_empty()
                    && deps
                        .iter()
                        .all(|dep| modules_dir.join(&dep.name).symlink_metadata().is_ok())
            });
            linked.extend(still_linked.map(|(importer, _)| importer.clone()));
        }
        if importers.is_empty() || !importers.keys().all(|key| linked.contains(key)) {
            opts.workspace_filter = aube_workspace::selector::EffectiveFilter::from_filters(
                linked.iter().map(|importer| format!("./{importer}")),
            );
        }
    }
    Box::pin(super::install::run(opts)).await.wrap_err_with(|| {
        format!(
            "cannot link the packages to build; run `{}`, which also runs their approved scripts",
            aube_util::cmd("install")
        )
    })
}

async fn run_filtered(
    args: &RebuildArgs,
    filter: &aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    let cwd = crate::dirs::cwd()?;
    let (root, matched) = super::select_workspace_packages(&cwd, filter, "rebuild")?;
    if matched.is_empty() {
        return super::no_projects_matched(&root, filter, super::NoMatchReport::Quiet);
    }
    let result = async {
        // A shared workspace lockfile: the members have none of their own,
        // so rebuild the selected projects' dependencies from the root, in
        // one pass, as pnpm does.
        if let Some(importers) = root_lockfile_importers(&root, &matched)? {
            super::retarget_cwd(&root)?;
            return rebuild_project(&root, args.wanted(), Some(&importers)).await;
        }
        // A project's own scripts can use what those of its dependencies make.
        let mut projects = Vec::with_capacity(matched.len());
        for pkg in matched {
            projects.push((
                super::workspace_importer_path(&root, &pkg.dir)?,
                pkg.manifest,
            ));
        }
        let mut ignored_builds = None;
        for (importer, _) in super::install::in_script_order(&root, &projects)? {
            let dir = super::install::importer_project_dir(&root, &importer);
            super::retarget_cwd(&dir)?;
            super::install::defer_ignored_builds(
                Box::pin(rebuild_project(&dir, args.wanted(), None)).await,
                &mut ignored_builds,
            )?;
        }
        ignored_builds.map_or(Ok(()), Err)
    }
    .await;
    super::finish_filtered_workspace(&cwd, result)
}

/// The selected projects' importer keys, when the workspace root's
/// lockfile records every one of them.
fn root_lockfile_importers(
    root: &Path,
    matched: &[aube_workspace::selector::SelectedPackage],
) -> miette::Result<Option<Vec<String>>> {
    let manifest = super::load_manifest_or_default(root)?;
    let graph = match aube_lockfile::parse_lockfile(root, &manifest) {
        Ok(graph) => graph,
        Err(aube_lockfile::Error::NotFound(_)) => return Ok(None),
        Err(e) => return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile"),
    };
    let importers = matched
        .iter()
        .map(|pkg| super::workspace_importer_path(root, &pkg.dir))
        .collect::<miette::Result<Vec<_>>>()?;
    Ok(importers
        .iter()
        .all(|importer| graph.importers.contains_key(importer))
        .then_some(importers))
}

fn importers_dep_closure(
    graph: &aube_lockfile::LockfileGraph,
    importers: &[String],
) -> BTreeSet<String> {
    let direct = importers
        .iter()
        .filter_map(|importer| graph.importers.get(importer))
        .flatten()
        .map(|dep| dep.dep_path.clone())
        .collect();
    super::dep_closure_from(graph, direct, false)
        .into_keys()
        .collect()
}
