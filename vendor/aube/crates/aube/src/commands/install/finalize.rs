use super::bin_linking::{
    LinkAllBinsInput, ManagedBinLinks, bin_links_changed_by_scripts, is_built, link_all_bins,
    materialized_pkg_dir, packages_in, remove_undeclared_bin_links, unbuilt_links,
};
use super::dep_selection::DepSelection;
use super::lifecycle::{
    BuildCandidates, JailBuildPolicy, run_dep_lifecycle_scripts, run_importer_lifecycle,
    run_link_lifecycle_scripts, trash_failed_optional_links, unreviewed_dep_builds,
};
use super::side_effects_cache::{
    SideEffectsCacheConfig, SideEffectsCacheLocation, forget_unbuilt, side_effects_cache_root,
};
use super::summary::{print_direct_dependency_summary, should_print_human_install_summary};
use super::sweep::{linked_entries, sweep_orphaned_aube_entries};
use super::workspace::importer_project_dir;
use super::{InstallPhaseTimings, delta, gvs, unreviewed_builds};
use crate::commands::inject;
use crate::diagnostic::IntoDiagnostic;
use crate::state;
use miette::{Context, miette};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct FinalizePhaseInput<'a> {
    pub(super) cwd: &'a std::path::Path,
    pub(super) tree_change: state::TreeChange,
    /// This run is inside one of the scripts of another install of the project.
    pub(super) nested: bool,
    pub(super) settings_ctx: &'a aube_settings::ResolveCtx<'a>,
    pub(super) store: &'a aube_store::Store,
    pub(super) graph: &'a aube_lockfile::LockfileGraph,
    pub(super) graph_for_link: &'a aube_lockfile::LockfileGraph,
    pub(super) ws_dirs: &'a BTreeMap<String, std::path::PathBuf>,
    pub(super) has_workspace: bool,
    pub(super) manifests: &'a [(String, aube_manifest::PackageJson)],
    /// What the install read from each `package.json`, by importer path.
    pub(super) manifest_reads: &'a BTreeMap<String, state::ManifestRead>,
    /// See [`super::workspace::WorkspaceInstallPlan::left_out`].
    pub(super) left_out: &'a [String],
    pub(super) manifest: &'a aube_manifest::PackageJson,
    pub(super) lifecycle_manifests: &'a [(String, aube_manifest::PackageJson)],
    /// The importers that run their own lifecycle hooks
    /// ([`super::workspace::project_hook_importers`]).
    pub(super) project_hook_importers: &'a [(String, aube_manifest::PackageJson)],
    /// The root's `preinstall` already ran before resolution (install
    /// step 1b), so step 7b must not run it a second time.
    pub(super) root_preinstall_ran_early: bool,
    pub(super) project_stages: super::ProjectStages,
    pub(super) direct_dep_info: &'a std::collections::HashMap<String, aube_resolver::DirectDepInfo>,
    pub(super) deprecations:
        &'a std::sync::Arc<std::sync::Mutex<Vec<crate::deprecations::DeprecationRecord>>>,
    pub(super) build_policy: &'a aube_scripts::BuildPolicy,
    pub(super) default_trust_floor: &'a super::default_trust::DefaultTrustFloor,
    pub(super) jail_policy: &'a JailBuildPolicy,
    pub(super) stats: &'a aube_linker::LinkStats,
    /// See [`crate::patch_package::patched_packages`].
    pub(super) patched: &'a BTreeSet<String>,
    pub(super) managed_bin_links: &'a ManagedBinLinks,
    pub(super) node_linker: aube_linker::NodeLinker,
    /// Whether the linker put the packages in the shared store: what it did,
    /// not what was requested. `.modules.yaml` records it, and the next
    /// install's mode-change check reads it back, so recording the request
    /// made every install after the first wipe a hoisted project's tree.
    pub(super) shared_store: bool,
    pub(super) virtual_store_only: bool,
    pub(super) current_leaf_hashes: Option<BTreeMap<String, String>>,
    pub(super) current_subtree_hashes: Option<BTreeMap<String, String>>,
    pub(super) patch_hashes: BTreeMap<String, String>,
    pub(super) modules_dir_name: &'a str,
    pub(super) aube_dir: &'a std::path::Path,
    pub(super) virtual_store_dir_max_length: usize,
    pub(super) child_concurrency: usize,
    /// Node the dep lifecycle scripts will run under, keying the
    /// side-effects cache so post-build artifacts never cross an ABI.
    /// `None` when discovery failed.
    pub(super) node_version: Option<&'a str>,
    pub(super) side_effects_cache_setting: bool,
    pub(super) side_effects_cache_readonly_setting: bool,
    pub(super) strict_dep_builds_setting: bool,
    pub(super) scripts: crate::commands::LifecycleScripts,
    pub(super) source_scripts: bool,
    pub(super) links_to_build: bool,
    pub(super) skip_root_lifecycle: bool,
    /// The lockfile read was npm's, so a `file:` directory link carries
    /// npm's link build pass ([`run_link_lifecycle_scripts`]).
    pub(super) npm_link_lifecycle: bool,
    /// The importers a `--filter` install linked, `None` for the whole
    /// workspace ([`super::workspace::linked_workspace_selection`]).
    pub(super) workspace_selection: Option<std::collections::BTreeSet<String>>,
    /// See [`crate::state::InstallState::lockfile_behind`].
    pub(super) lockfile_behind: bool,
    /// See [`crate::state::InstallState::locked_versions_checked`].
    pub(super) locked_versions_checked: bool,
    /// See [`crate::state::InstallState::injected_copies`].
    pub(super) injected_copies: inject::Copies,
    /// See [`crate::state::InstallState::optional_engines`].
    pub(super) optional_engines: Option<BTreeMap<String, bool>>,
    /// See [`crate::state::InstallState::advisory_vetting_owed`].
    pub(super) advisory_vetting_owed: bool,
    pub(super) dep_selection: DepSelection,
    pub(super) cli_flags: &'a [(String, String)],
    pub(super) cached_count: usize,
    pub(super) fetch_count: usize,
    pub(super) start: std::time::Instant,
    pub(super) prog_ref: Option<&'a crate::progress::InstallProgress>,
    pub(super) phase_timings: &'a mut InstallPhaseTimings,
}

/// Gates whether the next install may narrow its lifecycle phase to changed
/// packages. The engine belongs in it because build scripts compile against a
/// specific Node ABI: without it, switching Node majors leaves the prior
/// install's state looking current, the delta filter selects nothing, and a
/// native addon built for the old major survives untouched — the cache layers
/// downstream never get consulted. Engine-name granularity (major, os, arch)
/// rather than the raw version keeps a patch bump from forcing a full scan.
fn dep_build_policy_hash(
    build_policy: &aube_scripts::BuildPolicy,
    default_trust_floor: &super::default_trust::DefaultTrustFloor,
    node_version: Option<&str>,
    shell_id: &str,
) -> String {
    let policy = build_policy.fingerprint();
    let floor = default_trust_floor.fingerprint();
    let engine = aube_lockfile::graph_hash::engine_name(node_version).0;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"dep-build-policy-v2");
    hasher.update(&(policy.len() as u64).to_le_bytes());
    hasher.update(policy.as_bytes());
    hasher.update(&(floor.len() as u64).to_le_bytes());
    hasher.update(floor.as_bytes());
    hasher.update(&(engine.len() as u64).to_le_bytes());
    hasher.update(engine.as_bytes());
    // The shell the builds run under, for the engine's reason: output from
    // another shell can be wrong (`cmd.exe` exits 0 having written `${VAR}`
    // literally), so a shell change must widen the scan. `sh` adds nothing on
    // macOS and Linux, so a hash written before this existed still matches and
    // an upgrade does not force a full rescan everywhere.
    if shell_id != aube_scripts::UNKEYED_SHELL_ID {
        hasher.update(&(shell_id.len() as u64).to_le_bytes());
        hasher.update(shell_id.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

#[allow(clippy::too_many_arguments)]
fn lifecycle_delta_filter(
    cwd: &std::path::Path,
    graph_for_link: &aube_lockfile::LockfileGraph,
    patch_hashes: &BTreeMap<String, String>,
    build_policy: &aube_scripts::BuildPolicy,
    default_trust_floor: &super::default_trust::DefaultTrustFloor,
    dep_build_policy_hash: &str,
    virtual_store_only: bool,
    refilled: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    if virtual_store_only {
        return None;
    }
    // The filter's premise is "content hash unchanged ⇒ this package still has
    // whatever its build left behind". For a package directory that is put in
    // place whole, the build's marker goes with the directory, and the runner
    // looks for it (`BuildCandidates::Changed`). The hoisted pass refills a
    // directory under a marker that stays, so it reports what it refilled,
    // which is `refilled` here and is rebuilt. Loosening that silently deletes
    // build output (nubjs/nub#610).
    let prior_policy_hash = state::read_state_dep_build_policy_hash(cwd)?;
    if prior_policy_hash != dep_build_policy_hash {
        tracing::debug!("delta: dep build policy changed; running full eligible build scan");
        return None;
    }
    // A build the last install could not run is owed one, and the delta
    // is the wrong instrument for finding it: the package's bytes did
    // not change, so it is not `touched`, and it was policy-ALLOWED, so
    // `select_previously_unreviewed_now_allowed` does not reach it
    // either. It would be dropped at the `selected_dep_paths` guard
    // before the runner could retry it, and the state write would then
    // clear the marker and re-seal the tree. Busting freshness only
    // gets the pipeline running again; this is what makes the retry
    // actually happen (nubjs/nub#764).
    //
    // A full scan rather than adding these to `selected`: the state
    // records spec keys and the filter is keyed by dep_path, and a
    // deferral is rare enough that widening the scan costs nothing
    // worth the mapping.
    match state::read_state_deferred_dep_builds(cwd) {
        Some(owed) if owed.is_empty() => {}
        Some(_) => {
            tracing::debug!("delta: a dependency build is owed; running full eligible build scan");
            return None;
        }
        // State predating the field cannot say what it deferred, so the
        // migration has to assume the worst here as well as in the
        // freshness check. Narrowing on an unknown would drop a build
        // stranded by the old behavior and then write `Some([])` over
        // it, sealing the tree on the one install that could heal it.
        None => {
            tracing::debug!(
                "delta: install state predates build-completion tracking; running full eligible build scan"
            );
            return None;
        }
    }
    let prior_leaf_hashes = state::read_state_package_content_hashes(cwd)?;
    let prior_subtree_hashes = state::read_state_subtree_hashes(cwd)?;
    let (current_leaf_hashes, current_subtree_hashes) =
        delta::compute_leaf_and_subtree_hashes(graph_for_link, patch_hashes, cwd);
    let plan = delta::diff(&prior_leaf_hashes, &current_leaf_hashes);
    let mut selected = plan.touched_set().clone();
    selected.extend(refilled.iter().cloned());
    selected.extend(delta::changed_subtree_roots(
        &prior_subtree_hashes,
        &current_subtree_hashes,
    ));
    let prior_unreviewed: BTreeSet<String> = state::read_state_unreviewed_builds(cwd)
        .into_iter()
        .collect();
    select_previously_unreviewed_now_allowed(
        &mut selected,
        graph_for_link,
        build_policy,
        default_trust_floor,
        &prior_unreviewed,
    );
    tracing::debug!(
        "delta: dep lifecycle selected {} package(s) (leaf touched {}, graph total {})",
        selected.len(),
        plan.touched(),
        current_leaf_hashes.len(),
    );
    Some(selected)
}

fn select_previously_unreviewed_now_allowed(
    selected: &mut BTreeSet<String>,
    graph_for_link: &aube_lockfile::LockfileGraph,
    build_policy: &aube_scripts::BuildPolicy,
    default_trust_floor: &super::default_trust::DefaultTrustFloor,
    prior_unreviewed: &BTreeSet<String>,
) {
    if prior_unreviewed.is_empty() {
        return;
    }
    for (dep_path, pkg) in &graph_for_link.packages {
        if !prior_unreviewed.contains(&pkg.build_key()) {
            continue;
        }
        if matches!(
            super::default_trust::decide_with_floor(
                build_policy,
                default_trust_floor,
                pkg,
                &graph_for_link.times,
            ),
            aube_scripts::AllowDecision::Allow
        ) {
            selected.insert(dep_path.clone());
        }
    }
}

pub(super) async fn run_finalize_phase(input: FinalizePhaseInput<'_>) -> miette::Result<()> {
    let FinalizePhaseInput {
        cwd,
        tree_change,
        nested,
        settings_ctx,
        store,
        graph,
        graph_for_link,
        ws_dirs,
        has_workspace,
        manifests,
        manifest_reads,
        left_out,
        manifest,
        lifecycle_manifests,
        project_hook_importers,
        root_preinstall_ran_early,
        project_stages,
        direct_dep_info,
        deprecations,
        build_policy,
        default_trust_floor,
        jail_policy,
        stats,
        patched,
        managed_bin_links,
        node_linker,
        shared_store,
        virtual_store_only,
        current_leaf_hashes,
        current_subtree_hashes,
        patch_hashes,
        modules_dir_name,
        aube_dir,
        virtual_store_dir_max_length,
        child_concurrency,
        node_version,
        side_effects_cache_setting,
        side_effects_cache_readonly_setting,
        strict_dep_builds_setting,
        scripts,
        source_scripts,
        links_to_build,
        skip_root_lifecycle,
        npm_link_lifecycle,
        workspace_selection,
        lockfile_behind,
        locked_versions_checked,
        injected_copies,
        optional_engines,
        advisory_vetting_owed,
        dep_selection,
        cli_flags,
        cached_count,
        fetch_count,
        start,
        prog_ref,
        phase_timings,
    } = input;

    let placements_ref = stats.hoisted_placements.as_ref();

    // Regenerate every `.bin/` shim against post-build targets. A build can
    // replace a bin — a JS launcher becomes a native binary (esbuild, #394)
    // — and the link phase shimmed it as `node <target>` before any script
    // ran, so the shim now wraps a native binary and fails; and a bin a
    // link's `prepare` generates did not exist to shim at all.
    // `create_bin_shim` re-classifies each target and emits a direct-exec
    // symlink/wrapper for the ones that turned native. Shared by the
    // dependency build pass and npm's link build pass below.
    let relink_bins = |graph: &aube_lockfile::LockfileGraph| -> miette::Result<()> {
        let preserved = bin_links_changed_by_scripts(managed_bin_links)?;
        let relinked = link_all_bins(LinkAllBinsInput {
            project_dir: cwd,
            settings_ctx,
            modules_dir_name,
            aube_dir,
            graph,
            virtual_store_dir_max_length,
            placements: placements_ref,
            ws_dirs,
            manifests,
            manifest,
            node_linker,
            has_workspace,
            virtual_store_only,
            ignore_scripts: scripts.ignored(),
            has_any_allow_rule: build_policy.has_any_allow_rule(),
            floor_may_allow_any: default_trust_floor.may_allow_any(),
            preserved: Some(&preserved),
        })?;
        remove_undeclared_bin_links(managed_bin_links, &relinked)?;
        Ok(())
    };

    // Tear down the progress display before running post-link lifecycle
    // scripts or printing the final summary — scripts write directly to
    // stdout/stderr and would collide with an active progress bar.
    //
    // Skip the CI-mode framed summary on a no-op install: `print_install_summary`
    // below will print the "Already up to date" branded line, and we don't
    // want CI users to see both the framed `[ ✓ … resolved N · reused N ]`
    // block and the branded line as redundant twins.
    let install_is_noop = stats.packages_linked == 0 && stats.top_level_linked == 0;
    if let Some(p) = prog_ref {
        let tty_behavior = if install_is_noop {
            crate::progress::TtyFinishBehavior::Clear
        } else {
            crate::progress::TtyFinishBehavior::Preserve
        };
        p.finish(!install_is_noop, tty_behavior);
    }

    if !virtual_store_only {
        let virtual_store_dir = if shared_store {
            store.virtual_store_dir()
        } else {
            aube_dir.to_path_buf()
        };
        gvs::write_modules_metadata(cwd, graph_for_link, modules_dir_name, &virtual_store_dir)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to write {modules_dir_name}/.modules.yaml"))?;
        if shared_store {
            gvs::patch_legacy_vite_copies(
                aube_dir,
                graph_for_link,
                virtual_store_dir_max_length,
                &store.virtual_store_dir(),
                modules_dir_name,
            )
            .into_diagnostic()
            .wrap_err("failed to backport Vite global virtual store support")?;
        }
    }

    for dep_path in &stats.hoisted_refilled {
        if let Some(pkg) = graph_for_link.packages.get(dep_path)
            && let Some(package_dir) = placements_ref.and_then(|p| p.package_dir(dep_path))
        {
            forget_unbuilt(package_dir, &pkg.name);
        }
    }

    let dep_build_policy_hash = dep_build_policy_hash(
        build_policy,
        default_trust_floor,
        node_version,
        &aube_scripts::resolved_shell_id(),
    );
    let lifecycle_delta_filter = if scripts.ignored() {
        None
    } else {
        lifecycle_delta_filter(
            cwd,
            graph_for_link,
            &patch_hashes,
            build_policy,
            default_trust_floor,
            &dep_build_policy_hash,
            virtual_store_only,
            &stats.hoisted_refilled,
        )
    };

    let hashing = super::GraphHashing {
        project_dir: cwd,
        build_policy,
        default_trust_enabled: aube_settings::resolved::default_trust(settings_ctx),
        node_version,
        patch_hashes: &patch_hashes,
    };
    let mut build_keys = super::BuildKeys::new(
        graph_for_link,
        &hashing,
        default_trust_floor,
        source_scripts,
    );
    // Recorded once the tree is linked and before any script can fail,
    // so a failed hook never leaves the previous install's groups behind.
    if !virtual_store_only {
        state::write_dep_selection(cwd, dep_selection)
            .into_diagnostic()
            .wrap_err("failed to record the installed dependency groups")?;
        state::write_linked_importers(cwd, &graph_for_link.importers.keys().cloned().collect())
            .into_diagnostic()
            .wrap_err("failed to record the linked importers")?;
        let earlier = state::read_build_keys(cwd);
        // `rebuild` goes by the install before it, not by this relink. One by an
        // older version recorded no trust, so none is assumed.
        if links_to_build {
            let trusted = earlier.as_ref().map(|keys| keys.trusted.clone());
            build_keys.trusted = trusted.unwrap_or_default();
        }
        if let Some(earlier) = earlier {
            build_keys = build_keys.keeping(earlier, graph_for_link);
        }
        state::write_build_keys(cwd, &build_keys)
            .into_diagnostic()
            .wrap_err("failed to record the packages linked to be built")?;
    }

    // 7a. Dependency lifecycle scripts (allowBuilds).
    //     Every dep that the `BuildPolicy` explicitly allows runs its
    //     `preinstall` / `install` / `postinstall` scripts from inside
    //     its linked directory under `node_modules/.aube`. Reuses the
    //     already-constructed `build_policy` from above. Skipped
    //     entirely under `--ignore-scripts` (pnpm parity) and when the
    //     policy has no allow rules at all (fast path: no config, no
    //     cost). A failing dep script fails the whole install —
    //     matching pnpm's fail-fast default. No cross-project
    //     collision warning here: step 6a content-addresses the
    //     global store so two projects resolving the same
    //     `(dep-graph, engine)` share a safe directory and divergent
    //     resolutions land at distinct paths.
    // The `defaultTrust` floor can allow builds even when the policy
    // itself has no allow rules, so it keeps the phase alive too.
    let mut builds_not_attempted: Vec<String> = Vec::new();
    if super::default_trust::dep_build_scripts_may_run(
        scripts.ignored(),
        build_policy.has_any_allow_rule(),
        default_trust_floor.may_allow_any(),
    ) && !virtual_store_only
    {
        let phase_start = std::time::Instant::now();
        let side_effects_cache_root =
            side_effects_cache_setting.then(|| side_effects_cache_root(store));
        let side_effects_cache = side_effects_cache_root
            .as_deref()
            .map(|root| {
                let location = SideEffectsCacheLocation { root, node_version };
                if side_effects_cache_readonly_setting {
                    SideEffectsCacheConfig::RestoreOnly(location)
                } else {
                    SideEffectsCacheConfig::RestoreAndSave(location)
                }
            })
            .unwrap_or(SideEffectsCacheConfig::Disabled { node_version });
        let lifecycle_outcome = run_dep_lifecycle_scripts(
            scripts,
            cwd,
            modules_dir_name,
            aube_dir,
            graph_for_link,
            build_policy,
            &build_keys.hashes,
            default_trust_floor,
            virtual_store_dir_max_length,
            cfg!(windows) && shared_store,
            child_concurrency,
            placements_ref,
            side_effects_cache,
            jail_policy,
            lifecycle_delta_filter
                .as_ref()
                .map_or(BuildCandidates::All, BuildCandidates::Changed),
            Some(tree_change.began()),
        )
        .await?;
        // An allowed build the phase could not attempt leaves the tree
        // incomplete. Carried to the state write so the next install
        // retries it rather than short-circuiting on a sealed tree.
        builds_not_attempted = lifecycle_outcome.unbuilt.clone();
        if lifecycle_outcome.ran > 0 {
            tracing::debug!(
                "allowBuilds: ran {} dep lifecycle script(s)",
                lifecycle_outcome.ran
            );
        }
        phase_timings.record("dep_lifecycle", phase_start.elapsed());

        // Gated on `package_contents_changed`, NOT on the script count: a
        // `sideEffectsCache` restore (default on) recreates the package dir
        // with the already-native bin and returns a zero script count, yet
        // still needs the shim regenerated.
        if lifecycle_outcome.package_contents_changed {
            let phase_start = std::time::Instant::now();
            relink_bins(graph_for_link)?;
            tracing::debug!("phase:relink_bins {:.1?}", phase_start.elapsed());
            phase_timings.record("relink_bins", phase_start.elapsed());
        }
    }

    // 7a. npm's link build pass, between the dependency builds and the
    //     root's own hooks, where npm runs it. A link target is not the root,
    //     so the root-lifecycle skip does not apply, and a run inside one of
    //     the project's scripts is decided per directory, in the pass.
    if npm_link_lifecycle && !scripts.ignored() && !virtual_store_only {
        let phase_start = std::time::Instant::now();
        let outcome = run_link_lifecycle_scripts(
            scripts,
            cwd,
            modules_dir_name,
            graph_for_link,
            lifecycle_manifests,
        )
        .await?;
        phase_timings.record("link_lifecycle", phase_start.elapsed());
        if !outcome.failed_optional.is_empty() {
            // A failed optional link leaves the tree, its bins with it, and
            // the state write below carries it as not attempted so the next
            // install retries the build.
            let mut pruned = graph_for_link.clone();
            trash_failed_optional_links(
                cwd,
                modules_dir_name,
                &mut pruned,
                &outcome.failed_optional,
            )?;
            builds_not_attempted
                .extend(outcome.failed_optional.iter().map(|link| link.spec.clone()));
            let phase_start = std::time::Instant::now();
            relink_bins(&pruned)?;
            phase_timings.record("relink_bins", phase_start.elapsed());
        } else if outcome.ran {
            let phase_start = std::time::Instant::now();
            relink_bins(graph_for_link)?;
            phase_timings.record("relink_bins", phase_start.elapsed());
        }
    }

    // What the project patches gets files of its own, whether a hook below applies the
    // patches or somebody does it later. A restored build shares its files with the
    // side-effects cache, so this waits for the builds.
    for (dep_path, pkg) in &graph_for_link.packages {
        if !patched.contains(&pkg.name) {
            continue;
        }
        let entry = materialized_pkg_dir(
            aube_dir,
            dep_path,
            &pkg.name,
            virtual_store_dir_max_length,
            None,
        );
        let dirs = match placements_ref {
            Some(placements) => placements.all_package_dirs(dep_path),
            None => std::slice::from_ref(&entry),
        };
        for dir in dirs {
            aube_scripts::break_cas_hardlinks(dir)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!("failed to copy the files of {} before its patch", pkg.name)
                })?;
        }
    }

    // 7b. Each project's own lifecycle hooks, once its dependencies are
    //     linked so the scripts can use them: pnpm's
    //     `PROJECT_LIFECYCLE_STAGES`, or just the install stages when
    //     devDependencies were left out. Projects go one at a time in
    //     dependency order, a linearization of pnpm's topological
    //     scheduling. npm builds linked members before the root's
    //     scripts, so its stages take the root last. Skipped with
    //     --ignore-scripts and under
    //     `virtualStoreOnly` — scripts typically resolve binaries via
    //     `node_modules/.bin`, which doesn't exist in that mode.
    //     A hook that's not defined in package.json is a silent no-op.
    //     A hook that exits non-zero fails the install (fail-fast, matching pnpm).
    if scripts.project_hooks() && !virtual_store_only && !skip_root_lifecycle {
        let phase_start = std::time::Instant::now();
        let include_dev = !dep_selection.prod_only();
        let mut projects: Vec<_> = project_hook_importers.iter().collect();
        if project_stages == super::ProjectStages::Npm {
            projects.sort_by_key(|(importer_path, _)| importer_path == ".");
        }
        // A hook can build the directory that later projects link to, and with it
        // the bins that their own hooks run.
        let mut unbuilt = unbuilt_links(cwd, graph_for_link);
        let mut relink_built = || -> miette::Result<()> {
            if unbuilt.iter().any(|link| is_built(cwd, link)) {
                relink_bins(graph_for_link)?;
                unbuilt.retain(|link| !is_built(cwd, link));
            }
            Ok(())
        };
        let copies = inject::ProjectCopies {
            root_dir: cwd,
            graph: graph_for_link,
            aube_dir,
            virtual_store_dir_max_length,
            placements: placements_ref,
        };
        for (importer_path, importer_manifest) in projects {
            relink_built()?;
            let project_dir = importer_project_dir(cwd, importer_path);
            let hooks = project_stages.hooks(include_dev, importer_path == ".");
            // Other projects can have a copy of this one, which lacks what the
            // hooks build. Their own hooks come next and may load it.
            let runs = |hook: &aube_scripts::LifecycleHook| {
                importer_manifest.scripts.contains_key(hook.script_name())
            };
            let copied = (has_workspace && hooks.iter().any(runs))
                .then(|| copies.of(Some(importer_path)))
                .transpose()?;
            for &hook in hooks {
                if hook == aube_scripts::LifecycleHook::PreInstall
                    && importer_path == "."
                    && root_preinstall_ran_early
                {
                    continue;
                }
                run_importer_lifecycle(
                    scripts,
                    cwd,
                    &project_dir,
                    importer_path,
                    modules_dir_name,
                    importer_manifest,
                    hook,
                )
                .await?;
            }
            if let Some(copied) = copied {
                copies.fill_again(importer_path, &copied)?;
            }
        }
        relink_built()?;
        phase_timings.record("root_lifecycle", phase_start.elapsed());
    }

    // 8. Write state file for auto-install tracking.
    //    Record whether this was a --prod install so ensure_installed knows
    //    to re-install the full graph before running dev tooling.
    //    Skipped under `virtualStoreOnly` — the state sidecar is
    //    keyed off a materialized node_modules tree that doesn't
    //    exist, and writing it would lie on the next auto-install
    //    freshness check. Same skip when a workspace filter scoped the
    //    run to a subset of importers. State hash is derived from full
    //    manifest + lockfile inputs, so writing it after a partial
    //    materialize would let the next unfiltered `aube install` hit
    //    the warm path while unfiltered importers are still empty.
    //    Observed via `aube add <pkg> --filter <ws>` leaving the new
    //    dep unmaterialized.
    // Walk the linked graph once for the unreviewed-builds set; reused
    // by both the state writer (so warm-path repeats keep nudging) and
    // the post-install warning emission below. The walk does a stat per
    // package, so collapsing two callers into one cuts the linker-tail
    // cost on large graphs roughly in half.
    // The same walk also separates out the builds this run deferred for
    // a reason it invented rather than one the config decided — see
    // `UnreviewedScan::deferred`.
    let scan = if !scripts.ignored() && !virtual_store_only {
        unreviewed_dep_builds(
            aube_dir,
            graph_for_link,
            build_policy,
            default_trust_floor,
            virtual_store_dir_max_length,
            placements_ref,
            None,
        )?
    } else {
        super::lifecycle::UnreviewedScan::default()
    };
    let unreviewed_builds = scan.unreviewed;
    // Both halves say the same thing to the freshness predicate: a
    // build this tree is supposed to carry is not in it, for a reason
    // another install might not hit. `--ignore-scripts` contributes
    // nothing — it writes an empty `dep_build_policy_hash`, which busts
    // the warm path on its own.
    let mut deferred_dep_builds = scan.deferred;
    deferred_dep_builds.append(&mut builds_not_attempted);
    deferred_dep_builds.sort();
    deferred_dep_builds.dedup();

    // A script that ran another install in this project left that one's tree, and
    // that one's state with it.
    let describes_tree = tree_change.is_latest();
    if describes_tree && !virtual_store_only && workspace_selection.is_none() {
        state::write_linked_graph(cwd, graph_for_link)
            .into_diagnostic()
            .wrap_err("failed to record the linked graph")?;
    }

    // A `--prod`/`--dev`/`--no-optional` install writes a state that only `prune`
    // reads, so the next install rebuilds the full graph. A `--filter` install writes
    // one that records its selection (`workspace_selection`), which is
    // what lets a repeat of it take the warm path, and leaves out the
    // per-package hashes: they would describe the whole graph to the
    // next install's delta passes, which would then skip linking and
    // building what this one never touched.
    let records_inputs = describes_tree && !virtual_store_only;
    let records_tree = records_inputs && !dep_selection.is_filtered();
    let scoped = workspace_selection.is_some();
    let in_part = scoped || dep_selection.is_filtered();
    if records_inputs {
        let phase_start = std::time::Instant::now();
        // Fingerprint every package in the final graph so the next
        // install can diff and skip unchanged entries. Missing or
        // stale fingerprints fall back to a full install on the
        // read side. Safe for older readers that ignore the field.
        // When the early pass already produced the leaf map for
        // `graph_for_link`, reuse it here as long as it covers every
        // dep_path in the writeback `graph`. Any miss falls back to a
        // fresh compute over `graph`. Under npm's `legacy-peer-deps` only
        // the linked graph has the links to peers, so it always holds.
        let (package_content_hashes, package_subtree_hashes, graph_lthash) = if in_part {
            (BTreeMap::new(), BTreeMap::new(), String::new())
        } else {
            let package_content_hashes = current_leaf_hashes
                .filter(|leaf| {
                    aube_util::engine_context().legacy_peer_deps
                        || leaf.len() == graph.packages.len()
                            && graph.packages.keys().all(|k| leaf.contains_key(k))
                })
                .unwrap_or_else(|| delta::compute_package_hashes(graph, &patch_hashes, cwd));
            let package_subtree_hashes = current_subtree_hashes.unwrap_or_else(|| {
                delta::compute_subtree_hashes_from_leaf(graph, &package_content_hashes)
            });
            let graph_lthash = hex::encode(delta::lthash_of(&package_content_hashes).digest());
            (package_content_hashes, package_subtree_hashes, graph_lthash)
        };
        // What the install resolved from, not what the files hold now: an edit
        // made while it ran was not installed. An npm `file:` directory's
        // manifest feeds the lockfile as a member's does, so an edit to it
        // must miss the warm path too. A member that is left out was read as well, and the
        // next install would take it for a new one.
        let package_jsons = state::package_json_reads(
            cwd,
            manifests
                .iter()
                .map(|(rel, _)| rel.as_str())
                .chain(graph.file_link_importers())
                .chain(left_out.iter().map(String::as_str)),
            manifest_reads,
        );
        // One parse for every prior-install field this block consumes.
        // The per-field accessors each re-parse the full O(graph) state
        // file; on a large monorepo that was four parses of the same
        // bytes. The diagnostics below compare graphs, so an install of
        // a part, which records none, skips them.
        let prior_state = if in_part {
            None
        } else {
            state::read_state_delta_snapshot(cwd)
        };
        // Diff against the previous install. Logs delta counts at
        // debug so `-v` installs surface what actually moved. A
        // later pass feeds the plan into fetch and link as a
        // pre-filter.
        if let Some(prior) = prior_state
            .as_ref()
            .map(|s| &s.package_content_hashes)
            .filter(|prior| !prior.is_empty())
        {
            let plan = delta::diff(prior, &package_content_hashes);
            if !plan.is_empty() {
                // Touched set built once. Doubles as a membership
                // probe so future wiring exercises the same shape
                // of predicate shipped in production.
                let touched = plan.touched_set();
                tracing::debug!(
                    "delta: +{} ~{} -{} ({} touched vs {} total, should_touch(first-added)={})",
                    plan.added.len(),
                    plan.changed.len(),
                    plan.removed.len(),
                    touched.len(),
                    package_content_hashes.len(),
                    plan.added.first().is_some_and(|dp| plan.should_touch(dp)),
                );
            }
            // Incremental LtHash self-check. Start from the prior
            // accumulator, apply the observed delta, confirm the
            // result matches a from-scratch hash of the new graph.
            // Cheap sanity on the homomorphic add/remove ops. The
            // future causal scheduler needs these two to stay in
            // lockstep with the full recompute.
            if let Some(prior_lthash_hex) =
                prior_state.as_ref().and_then(|s| s.graph_lthash.as_deref())
                && let Ok(prior_bytes) = hex::decode(prior_lthash_hex)
                && prior_bytes.len() == 32
            {
                let mut incr = delta::lthash_of(prior);
                for dp in &plan.removed {
                    if let Some(fp) = prior.get(dp) {
                        incr.remove(fp);
                    }
                }
                for dp in &plan.added {
                    if let Some(fp) = package_content_hashes.get(dp) {
                        incr.add(fp);
                    }
                }
                for dp in &plan.changed {
                    if let Some(old_fp) = prior.get(dp) {
                        incr.remove(old_fp);
                    }
                    if let Some(new_fp) = package_content_hashes.get(dp) {
                        incr.add(new_fp);
                    }
                }
                if hex::encode(incr.digest()) != graph_lthash {
                    // Real bug signal, not routine noise. `debug`
                    // hides it behind `-v` so CI would silently
                    // ship broken homomorphic bookkeeping.
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_LTHASH_MISMATCH,
                        "lthash: incremental/full mismatch, homomorphic invariant broken"
                    );
                }
            }
        }
        // LtHash diagnostic. One 32-byte compare proves graph
        // equivalence with the last install. Beats the map diff
        // when both sides are known good.
        if let Some(prior_lthash) = prior_state.as_ref().and_then(|s| s.graph_lthash.as_deref())
            && prior_lthash != graph_lthash
        {
            tracing::debug!(
                "lthash: graph content digest changed ({}..{} -> {}..{})",
                &prior_lthash[..8.min(prior_lthash.len())],
                &prior_lthash[prior_lthash.len().saturating_sub(8)..],
                &graph_lthash[..8],
                &graph_lthash[graph_lthash.len() - 8..],
            );
        }
        // Merkle subtree diagnostic. How many subtree roots moved
        // vs how many leaves moved. Fewer roots means tighter
        // re-link scope once the delta linker lands.
        if let Some(prior_subtrees) = prior_state
            .as_ref()
            .map(|s| &s.package_subtree_hashes)
            .filter(|prior| !prior.is_empty())
        {
            let changed_subtrees = package_subtree_hashes
                .iter()
                .filter(|(k, v)| prior_subtrees.get(*k).is_none_or(|old| old != *v))
                .count();
            if changed_subtrees > 0 {
                tracing::debug!(
                    "merkle: {} subtree hashes changed of {}",
                    changed_subtrees,
                    package_subtree_hashes.len()
                );
            }
        }
        // Persist the unreviewed-builds set so the warm-path
        // short-circuit can re-emit the warning on repeat installs.
        // Computed once above and reused here. The state file
        // carries only spec_keys; per-package suspicion data is
        // re-derived from the live tree on each install rather
        // than persisted, since the regex set evolves with aube.
        let unreviewed_builds_for_state: Vec<String> = unreviewed_builds
            .iter()
            .map(|b| b.spec_key.clone())
            .collect();
        state::write_state(
            cwd,
            state::WriteStateInput {
                section_filtered: dep_selection.is_filtered(),
                package_jsons,
                cli_flags,
                package_content_hashes,
                graph_lthash,
                package_subtree_hashes,
                dep_build_policy_hash: if scripts.ignored() {
                    String::new()
                } else {
                    dep_build_policy_hash
                },
                layout: state::WriteStateLayout {
                    graph: graph_for_link,
                    node_linker,
                    hoisting_limits: crate::commands::settings_hoisting_limits_to_linker(
                        aube_settings::resolved::hoisting_limits(settings_ctx),
                    ),
                    modules_dir_name,
                    aube_dir,
                    virtual_store_dir_max_length,
                    placements: placements_ref,
                    use_global_virtual_store: shared_store,
                },
                unreviewed_builds: unreviewed_builds_for_state,
                deferred_dep_builds,
                advisory_vetting_owed,
                workspace_selection,
                lockfile_behind,
                locked_versions_checked,
                injected_copies,
                optional_engines,
                patch_folders: crate::patch_package::folders_in_scripts(manifests),
            },
        )
        .into_diagnostic()
        .wrap_err("failed to write install state")?;
        phase_timings.record("state", phase_start.elapsed());
    }

    // After the state write: if that failed we bailed above, and the tree
    // stays marked rather than trusted as one we cannot describe.
    tree_change.finish(nested, records_tree);

    // 8a. Sweep orphaned `.aube/<dep_path>` entries older than
    //     `modulesCacheMaxAge`. The "in use" set is built from the
    //     **unfiltered** `graph`, not `graph_for_link`, so that a
    //     `--prod` / `--dev` / `--no-optional` / `--filter` install
    //     doesn't treat the deps it skipped this run as orphans —
    //     a subsequent full install would otherwise have to re-fetch
    //     them. The links of a project that a `--filter` install left as
    //     it was count too. Runs best-effort: I/O errors are logged and swallowed
    //     so a partial sweep never fails an install that otherwise
    //     succeeded.
    let modules_cache_max_age_minutes =
        aube_settings::resolved::modules_cache_max_age(settings_ctx);
    if modules_cache_max_age_minutes > 0 && !virtual_store_only {
        let phase_start = std::time::Instant::now();
        let removed = sweep_orphaned_aube_entries(
            aube_dir,
            graph,
            virtual_store_dir_max_length,
            std::time::Duration::from_secs(modules_cache_max_age_minutes.saturating_mul(60)),
            || {
                // `graph` doesn't name the entries that `npm::link_peers` splits a version into.
                let split = aube_util::engine_context().legacy_peer_deps;
                let projects = graph.importers.keys().filter(|_| scoped || split);
                let links = projects.flat_map(|importer| {
                    let dir = importer_project_dir(cwd, importer).join(modules_dir_name);
                    packages_in(&dir).into_iter().map(|(_, link)| link)
                });
                linked_entries(aube_dir, links.collect())
            },
        );
        if removed > 0 {
            tracing::debug!("modulesCacheMaxAge: swept {removed} orphaned .aube entry/entries");
        }
        phase_timings.record("sweep", phase_start.elapsed());
    }
    crate::commands::cache::tidy_unpacked_metadata();

    let elapsed = start.elapsed();
    tracing::debug!(
        "Done in {:.0?}: {} packages ({} cached), {} files linked, {} top-level",
        elapsed,
        stats.packages_linked + stats.packages_cached,
        stats.packages_cached,
        stats.files_linked,
        stats.top_level_linked
    );
    phase_timings.write(
        cwd,
        elapsed,
        graph_for_link.packages.len(),
        cached_count,
        fetch_count,
    );

    if stats.packages_linked == 0
        && stats.packages_cached == 0
        && graph_for_link
            .packages
            .values()
            .any(|p| p.local_source.is_none())
    {
        return Err(miette!("no packages were linked — something went wrong"));
    }

    // Deprecation warnings, gated by the `deprecationWarnings` setting.
    // Prune to packages still in the finalized graph so we don't warn
    // on platform-mismatched optionals that `filter_graph` trimmed,
    // then dedupe across peer-context dep_path variants.
    {
        let mut records = std::mem::take(&mut *deprecations.lock().unwrap());
        crate::deprecations::retain_in_graph(&mut records, graph_for_link);
        let records = crate::deprecations::dedupe(records);
        if !records.is_empty() {
            let mode = aube_settings::resolved::deprecation_warnings(settings_ctx);
            crate::deprecations::render_install_warnings(&records, graph_for_link, mode);
        }
    }

    // Final user-facing output. When linking did real work, print the
    // direct deps that now exist at the top level before the green
    // `✓ installed N packages in Xs` line. Text modes such as `-v` and
    // `--reporter=append-only` skip the progress object but still get the
    // dependency summary; silent and ndjson stay machine-clean.
    if !install_is_noop && should_print_human_install_summary() {
        print_direct_dependency_summary(cwd, graph_for_link, graph, manifests, direct_dep_info);
    }
    // The embedder's report slot. Placed here so a host's own end-of-install
    // block lands above the success line rather than after it. Inert with no
    // hook registered, which is every standalone aube run.
    super::emit_pre_summary(cwd, shared_store, install_is_noop);
    if let Some(p) = prog_ref {
        p.print_install_summary(
            stats.packages_linked,
            stats.top_level_linked,
            graph_for_link.packages.len(),
            elapsed,
        );
    }

    // Packages whose build scripts were skipped because nothing approved
    // them. Without this, a fresh install of a project that depends on
    // native bindings (`better-sqlite3`, napi-rs packages, etc.) looks like
    // it succeeded but leaves those packages unbuilt. Under
    // `strictDepBuilds` (the default, as in pnpm 12) the install fails
    // here — after `node_modules`, the approved builds, the root hooks and
    // the state file are all in place, so the next step is approving, and
    // a repeat install fails the same way from the warm path. Skipped
    // under `--ignore-scripts` and `virtualStoreOnly`, which collect none.
    unreviewed_builds::report(&unreviewed_builds, strict_dep_builds_setting, cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{LockedPackage, LockfileGraph};

    fn policy() -> aube_scripts::BuildPolicy {
        let (policy, warnings) =
            aube_scripts::BuildPolicy::from_config(&BTreeMap::new(), &[], &[], false);
        assert!(
            warnings.is_empty(),
            "unexpected policy warnings: {warnings:?}"
        );
        policy
    }

    #[test]
    fn dep_build_policy_hash_tracks_the_node_major() {
        // The delta filter reuses the prior install's selection whenever this
        // hash is unchanged, so a Node major switch has to move it — otherwise
        // the lifecycle phase is skipped and a native addon built for the old
        // ABI is never rebuilt. A patch bump must NOT move it: the engine name
        // is major-granular, and rescanning every build on a 22.15.0 → 22.15.1
        // upgrade would be pure cost.
        let (policy, floor) = (
            policy(),
            super::super::default_trust::DefaultTrustFloor::disabled(),
        );
        let h = |v: Option<&str>| {
            dep_build_policy_hash(&policy, &floor, v, aube_scripts::UNKEYED_SHELL_ID)
        };

        assert_ne!(
            h(Some("22.15.0")),
            h(Some("26.5.0")),
            "a Node major switch must widen the lifecycle scan"
        );
        assert_eq!(
            h(Some("22.15.0")),
            h(Some("22.15.1")),
            "a patch bump shares the ABI and must stay a narrow scan"
        );
        assert_ne!(
            h(None),
            h(Some("22.15.0")),
            "an unresolved version must not collide with a resolved one"
        );
    }

    #[test]
    fn dep_build_policy_hash_tracks_a_non_default_lifecycle_shell() {
        // Output from another shell can be wrong rather than stale, so a shell
        // change has to widen the lifecycle scan the way a Node major switch does.
        let (policy, floor) = (
            policy(),
            super::super::default_trust::DefaultTrustFloor::disabled(),
        );
        let h = |shell: &str| dep_build_policy_hash(&policy, &floor, Some("26.5.0"), shell);
        let other = if cfg!(windows) { "sh" } else { "bash" };
        assert_ne!(
            h(aube_scripts::UNKEYED_SHELL_ID),
            h(other),
            "a lifecycle shell change must widen the lifecycle scan"
        );
    }

    #[test]
    fn lifecycle_delta_selects_prior_unreviewed_now_allowed_by_default_trust() {
        let mut graph = LockfileGraph::default();
        let pkg = LockedPackage {
            name: "esbuild".into(),
            version: "1.0.0".into(),
            dep_path: "esbuild@1.0.0".into(),
            integrity: Some("sha512-esbuild".into()),
            ..Default::default()
        };
        graph
            .times
            .insert("esbuild@1.0.0".into(), "2000-01-01T00:00:00.000Z".into());
        graph.packages.insert(pkg.dep_path.clone(), pkg);

        let mut selected = BTreeSet::new();
        let prior_unreviewed = BTreeSet::from(["esbuild@1.0.0".to_string()]);
        select_previously_unreviewed_now_allowed(
            &mut selected,
            &graph,
            &policy(),
            &super::super::default_trust::DefaultTrustFloor::test_enabled(
                "2100-01-01T00:00:00.000Z",
            ),
            &prior_unreviewed,
        );

        assert_eq!(selected, BTreeSet::from(["esbuild@1.0.0".to_string()]));
    }

    /// The SELECTION half of the nubjs/nub#764 fix, guarded directly — and it
    /// needs its own test because nothing else reaches it. Busting freshness
    /// only restarts the pipeline; this bail is what gets the owed package
    /// another attempt.
    ///
    /// That gap was measured, not assumed. Deleting the bail and re-running
    /// everything else left the two state-layer unit tests green AND the
    /// binary-level integration test green, because freshness still busts, the
    /// delta still narrows, the build is still dropped, and the tree still
    /// settles on the install after. A regression here would have shipped
    /// silently — which is the exact shape of the defect the bail fixes.
    #[test]
    fn lifecycle_delta_widens_when_a_dependency_build_is_owed() {
        const HASH: &str = "policy-hash-under-test";
        let dir = std::env::temp_dir().join(format!("aube-delta-owed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let aube_dir = dir.join("node_modules/.aube");
        std::fs::create_dir_all(&aube_dir).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"x"}"#).unwrap();

        // A real package, and NON-EMPTY hash maps: both
        // `read_state_package_content_hashes` and
        // `read_state_subtree_hashes` return `None` for an empty map, which
        // would make the filter bail through `?` before ever reaching the
        // branch under test — the control below is what caught that.
        let mut graph = LockfileGraph::default();
        let pkg = LockedPackage {
            name: "dep".into(),
            version: "1.0.0".into(),
            dep_path: "dep@1.0.0".into(),
            integrity: Some("sha512-dep".into()),
            ..Default::default()
        };
        graph.packages.insert(pkg.dep_path.clone(), pkg);
        let recorded =
            BTreeMap::from([("dep@1.0.0".to_string(), "recorded-content-hash".to_string())]);

        state::write_state(
            &dir,
            state::WriteStateInput {
                section_filtered: false,
                package_jsons: BTreeMap::new(),
                cli_flags: &[],
                package_content_hashes: recorded.clone(),
                graph_lthash: String::new(),
                package_subtree_hashes: recorded.clone(),
                dep_build_policy_hash: HASH.to_string(),
                layout: state::WriteStateLayout {
                    graph: &graph,
                    node_linker: aube_linker::NodeLinker::Isolated,
                    hoisting_limits: aube_linker::HoistingLimits::None,
                    modules_dir_name: "node_modules",
                    aube_dir: &aube_dir,
                    virtual_store_dir_max_length: 120,
                    placements: None,
                    use_global_virtual_store: false,
                },
                unreviewed_builds: Vec::new(),
                deferred_dep_builds: Vec::new(),
                advisory_vetting_owed: false,
                workspace_selection: None,
                lockfile_behind: false,
                locked_versions_checked: false,
                injected_copies: BTreeMap::new(),
                optional_engines: Some(BTreeMap::new()),
                patch_folders: BTreeSet::new(),
            },
        )
        .expect("state should write");

        // The state directory is named for the embedder, so find it rather
        // than hard-coding a spelling this test does not own.
        let state_dir = std::fs::read_dir(dir.join("node_modules"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-state"))
            })
            .expect("install state directory");

        // Rewrite the recorded deferral in place, as an install that could not
        // run a build does. `None` strips the field entirely: the shape of
        // state written before it existed.
        let set_deferred = |owed: Option<&str>| {
            let mut touched = 0;
            for name in ["state.json", "fresh.json"] {
                let path = state_dir.join(name);
                let Ok(raw) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let mut doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
                match owed {
                    Some(key) => doc["deferred_dep_builds"] = serde_json::json!([key]),
                    None => {
                        doc.as_object_mut()
                            .unwrap()
                            .shift_remove("deferred_dep_builds");
                    }
                }
                std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();
                touched += 1;
            }
            assert!(touched > 0, "no state files at {}", state_dir.display());
        };

        let run = || {
            lifecycle_delta_filter(
                &dir,
                &graph,
                &BTreeMap::new(),
                &policy(),
                &super::super::default_trust::DefaultTrustFloor::disabled(),
                HASH,
                false,
                &BTreeSet::new(),
            )
        };

        // CONTROL. A filter that returned `None` unconditionally would satisfy
        // both assertions below while narrowing nothing, ever.
        assert!(
            run().is_some(),
            "control: with nothing owed the delta may narrow to changed packages, or the \
             assertions below cannot tell widening from a filter that never narrows"
        );

        set_deferred(Some("dep@1.0.0"));
        assert!(
            run().is_none(),
            "an owed build must force the full eligible scan: its bytes are unchanged so it is \
             not `touched`, and it was policy-ALLOWED so the previously-unreviewed pass does not \
             reach it either — a narrowed delta drops it and the state write then re-seals the tree"
        );

        set_deferred(None);
        assert!(
            run().is_none(),
            "state predating the field cannot say what it deferred, so the migration must widen \
             here as well as at the freshness check — narrowing on an unknown drops a build \
             stranded by the old behavior and records the tree as clean"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
