use super::bin_linking::{LinkAllBinsInput, ManagedBinLinks, link_all_bins};
use super::bin_sweep::PriorCommands;
use super::sweep::invalidate_changed_aube_entries;
use super::{InstallPhaseTimings, lifecycle::resolve_link_strategy};
use super::{delta, gvs};
use crate::commands::inject;
use crate::diagnostic::IntoDiagnostic;
use crate::state;
use miette::{Context, miette};
use std::collections::{BTreeMap, BTreeSet};

/// Resolve the layout mode. CLI override wins, then `.npmrc` /
/// `pnpm-workspace.yaml`, then default (Isolated). `pnp` is a hard error
/// regardless of source — we don't ship a PnP runtime, so accepting it
/// would silently mislead. The CLI path hard-errors on an unknown value
/// so typos surface immediately; settings-file values with an unknown
/// spelling fall through to the generated default today, so a `.npmrc`
/// typo degrades to `isolated` without a warning. Worth revisiting if
/// that ever bites.
///
/// Shared by the link phase and the pre-link GVS-mode-change check so
/// both predict the same layout (issue #71).
pub(super) fn resolve_node_linker(
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> miette::Result<aube_linker::NodeLinker> {
    let reject_pnp =
        miette!("node-linker=pnp is not supported by aube; use `isolated` (default) or `hoisted`");
    let node_linker_cli = aube_settings::values::string_from_cli("nodeLinker", settings_ctx.cli);
    if let Some(cli) = node_linker_cli.as_deref() {
        let trimmed = cli.trim();
        if trimmed.eq_ignore_ascii_case("pnp") {
            return Err(reject_pnp);
        }
        trimmed.parse::<aube_linker::NodeLinker>().map_err(|_| {
            miette!("unknown --node-linker value `{cli}`; expected `isolated` or `hoisted`")
        })
    } else {
        match aube_settings::resolved::node_linker(settings_ctx) {
            aube_settings::resolved::NodeLinker::Pnp => Err(reject_pnp),
            aube_settings::resolved::NodeLinker::Hoisted => Ok(aube_linker::NodeLinker::Hoisted),
            aube_settings::resolved::NodeLinker::Isolated => Ok(aube_linker::NodeLinker::Isolated),
        }
    }
}

/// Names the dependencies that a link has brought nothing for, each with its project.
fn unlinked_message(unlinked: &[(&str, &str)]) -> Option<String> {
    const SHOWN: usize = 3;
    let missing = match unlinked.len() {
        0 => return None,
        1 => "1 dependency is".to_string(),
        count => format!("{count} dependencies are"),
    };
    let shown = unlinked.iter().take(SHOWN).map(|(importer, name)| {
        let project = aube_lockfile::project_label(importer);
        format!("{name} of {project}")
    });
    let shown = shown.collect::<Vec<_>>().join(", ");
    let more = match unlinked.len().saturating_sub(SHOWN) {
        0 => String::new(),
        more => format!(", and {more} more"),
    };
    let prog = aube_util::prog();
    Some(format!(
        "{missing} missing from node_modules after this install: {shown}{more}. This looks like \
         a bug in {prog}. Please report it with the lockfile"
    ))
}

pub(super) struct LinkPhaseInput<'a> {
    pub(super) cwd: &'a std::path::Path,
    /// The tree holds what an install that never finished left of it.
    pub(super) after_unfinished: bool,
    /// Whether to record this project in the store registry once the link
    /// succeeds. False for the `dlx` scratch project, which is deleted on
    /// exit — see `InstallOptions::register_in_store`.
    pub(super) register_in_store: bool,
    pub(super) settings_ctx: &'a aube_settings::ResolveCtx<'a>,
    /// The layout that the project's drive can hold, which the setting may not be.
    pub(super) node_linker: aube_linker::NodeLinker,
    pub(super) store: &'a aube_store::Store,
    pub(super) graph_for_link: &'a aube_lockfile::LockfileGraph,
    pub(super) package_indices: &'a BTreeMap<String, aube_store::PackageIndex>,
    pub(super) ws_dirs: &'a BTreeMap<String, std::path::PathBuf>,
    pub(super) manifests: &'a [(String, aube_manifest::PackageJson)],
    pub(super) manifest: &'a aube_manifest::PackageJson,
    pub(super) build_policy: &'a aube_scripts::BuildPolicy,
    /// Mirrors the lifecycle phase's floor gate so the engine fold covers every
    /// package that can build. See [`super::build_may_key_engine`].
    pub(super) default_trust_enabled: bool,
    pub(super) node_version: Option<&'a str>,
    pub(super) prewarm_graph_hashes:
        Option<&'a std::sync::Arc<aube_lockfile::graph_hash::GraphHashes>>,
    pub(super) aube_dir: &'a std::path::Path,
    pub(super) modules_dir_name: &'a str,
    pub(super) virtual_store_dir_max_length: usize,
    pub(super) link_concurrency_setting: Option<usize>,
    /// The store mode and hidden-tree decision, made once in the command
    /// layer. The linker is handed both, so its own `use_global_virtual_store
    /// && hoist` fallback is never reached and what it reports having used is
    /// what every later record (registry, `.modules.yaml`, state) writes.
    pub(super) materialization: super::gvs::Materialization,
    pub(super) has_workspace: bool,
    /// See [`removes_outdated_entries`].
    pub(super) removes_outdated_entries: bool,
    pub(super) ignore_scripts: bool,
    /// Whether the `defaultTrust` floor could authorize *any* build
    /// script on this install. When true, dep lifecycle scripts may run
    /// even with no explicit allow rule, so their own deps' bins must be
    /// linked into each dep's `.bin` (see `link_dep_bins`). Mirrors the
    /// lifecycle-phase gate in `finalize.rs`.
    pub(super) floor_may_allow_any: bool,
    pub(super) prog_ref: Option<&'a crate::progress::InstallProgress>,
    pub(super) phase_timings: &'a mut InstallPhaseTimings,
}

pub(super) struct LinkPhaseOutput {
    pub(super) stats: aube_linker::LinkStats,
    pub(super) node_linker: aube_linker::NodeLinker,
    pub(super) virtual_store_only: bool,
    pub(super) current_leaf_hashes: Option<BTreeMap<String, String>>,
    pub(super) current_subtree_hashes: Option<BTreeMap<String, String>>,
    pub(super) patch_hashes: BTreeMap<String, String>,
    pub(super) managed_bin_links: ManagedBinLinks,
    pub(super) injected_copies: inject::Copies,
    /// See [`crate::patch_package::patched_packages`].
    pub(super) patched: BTreeSet<String>,
}

/// Whether the link phase removes the entries of the project's virtual store whose
/// package changed since the last install ([`delta::changed_subtree_roots`]). An install
/// of a part of the tree can't tell, as each hash has the package's dependencies in it.
pub(super) fn removes_outdated_entries(
    settings_ctx: &aube_settings::ResolveCtx<'_>,
    node_linker: aube_linker::NodeLinker,
    opts: &super::InstallOptions,
) -> bool {
    !aube_settings::resolved::virtual_store_only(settings_ctx)
        && matches!(node_linker, aube_linker::NodeLinker::Isolated)
        && !opts.dep_selection.is_filtered()
        && opts.workspace_filter.is_empty()
}

/// Hoisted placements that can be left as they are rather than wiped and
/// refilled. See the call site for why each condition is load-bearing.
///
/// Returns empty on any doubt — a missing state file, a layout switch, an
/// interrupted previous link — which degrades exactly to the unconditional
/// wipe this replaces.
fn reusable_hoisted_placements(
    cwd: &std::path::Path,
    after_unfinished: bool,
    graph: &aube_lockfile::LockfileGraph,
    patch_hashes: &BTreeMap<String, String>,
    modules_dir_name: &str,
) -> aube_linker::ReusableHoisted {
    use crate::state::InstallLayoutMode;

    if after_unfinished {
        tracing::debug!("hoisted: previous link did not complete; refusing to reuse placements");
        return Default::default();
    }
    if !matches!(
        crate::state::read_state_layout_linker(cwd),
        Some(InstallLayoutMode::Hoisted)
    ) {
        return Default::default();
    }
    let Some(prior) = crate::state::read_state_package_content_hashes(cwd) else {
        return Default::default();
    };
    let Some(placements) = crate::state::read_hoisted_placements(cwd, modules_dir_name) else {
        return Default::default();
    };
    let (current, _) = super::delta::compute_leaf_and_subtree_hashes(graph, patch_hashes, cwd);
    // See `LocalSource::git_prepared_source`.
    let is_git_prepared = |dep_path: &str| {
        graph.packages.get(dep_path).is_some_and(|pkg| {
            pkg.local_source
                .as_ref()
                .is_some_and(aube_lockfile::LocalSource::is_git_prepared)
        })
    };
    let mut unchanged: std::collections::HashSet<String> = current
        .into_iter()
        .filter(|(dep_path, hash)| prior.get(dep_path) == Some(hash) && !is_git_prepared(dep_path))
        .map(|(dep_path, _)| dep_path)
        .collect();
    for (dep_path, dir) in placements.iter() {
        if !aube_store::copy_stays(dir) {
            unchanged.remove(dep_path);
        }
    }
    tracing::debug!(
        "hoisted: {} of {} packages unchanged (rest wiped + refilled)",
        unchanged.len(),
        graph.packages.len()
    );
    aube_linker::ReusableHoisted::new(unchanged, &placements)
}

/// What npm and Yarn record in `node_modules` about the tree they made.
pub(super) const OTHER_RECORDS: [&str; 3] =
    [".package-lock.json", ".yarn-integrity", ".yarn-state.yml"];

/// What an install does with entries of `node_modules` it doesn't place. pnpm
/// takes out what its last install put there and leaves the rest, such as a
/// fixture the project has committed. npm and Yarn clear everything, and so does
/// Bun at times.
fn unlisted_entries(cwd: &std::path::Path, modules_dir_name: &str) -> aube_linker::Unlisted {
    let ctx = aube_util::engine_context();
    if !ctx.read_branded_pnpm_config && !ctx.read_manifest_root_config {
        return aube_linker::Unlisted::Sweep;
    }
    /// What pnpm records about the tree it made.
    #[derive(Default, serde::Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    struct ModulesRecord {
        node_linker: Option<String>,
        hoisted_locations: Option<std::collections::BTreeMap<String, Vec<std::path::PathBuf>>>,
    }
    let modules = cwd.join(modules_dir_name);
    let pnpm: ModulesRecord = std::fs::read_to_string(modules.join(".modules.yaml"))
        .ok()
        .and_then(|text| yaml_serde::from_str(&text).ok())
        .unwrap_or_default();
    let placements = crate::state::read_hoisted_placements(cwd, modules_dir_name);
    // Where a package that another tool hoisted, or Nub before it recorded
    // where, looks like a directory of the project's own.
    let hoisted_by_another = OTHER_RECORDS
        .iter()
        .any(|record| modules.join(record).exists());
    let hoisted = pnpm.node_linker.as_deref() == Some("hoisted")
        || matches!(
            crate::state::read_state_layout_linker(cwd),
            Some(crate::state::InstallLayoutMode::Hoisted)
        );
    let unrecorded = hoisted && placements.is_none() && pnpm.hoisted_locations.is_none();
    if hoisted_by_another || unrecorded {
        return aube_linker::Unlisted::Sweep;
    }
    let by_nub = placements.iter().flat_map(|placements| placements.iter());
    let by_pnpm = pnpm.hoisted_locations.iter().flatten();
    let placed = by_nub
        .map(|(_, dir)| dir.to_path_buf())
        .chain(by_pnpm.flat_map(|(_, dirs)| dirs.iter().map(|dir| cwd.join(dir))))
        .map(|dir| aube_util::path::normalize_lexical(&dir))
        .collect();
    aube_linker::Unlisted::KeepOwn { placed }
}

pub(super) fn run_link_phase(input: LinkPhaseInput<'_>) -> miette::Result<LinkPhaseOutput> {
    let LinkPhaseInput {
        cwd,
        after_unfinished,
        register_in_store,
        settings_ctx,
        node_linker,
        store,
        graph_for_link,
        package_indices,
        ws_dirs,
        manifests,
        manifest,
        build_policy,
        default_trust_enabled,
        node_version,
        prewarm_graph_hashes,
        aube_dir,
        modules_dir_name,
        virtual_store_dir_max_length,
        link_concurrency_setting,
        materialization,
        has_workspace,
        removes_outdated_entries,
        ignore_scripts,
        floor_may_allow_any,
        prog_ref,
        phase_timings,
    } = input;

    // 6. Link node_modules
    let phase_start = std::time::Instant::now();
    // Resolve `packageImportMethod`. CLI override wins, then
    // `.npmrc` / `pnpm-workspace.yaml`, then `auto` (detect). Unknown
    // CLI values hard-error (preserving the explicit `--package-import-method`
    // diagnostic). Settings-file values flow through the generated typed
    // accessor, which collapses unknown values to `None` so they behave
    // like an absent setting.
    super::control::check_cancelled()?;
    let shared_store = materialization.uses_shared_store();
    let strategy = resolve_link_strategy(cwd, settings_ctx, shared_store)?;
    if let Some(p) = prog_ref {
        p.set_phase("linking");
    }
    tracing::debug!("Link strategy: {strategy:?}");

    let shamefully_hoist = aube_settings::resolved::shamefully_hoist(settings_ctx);
    let public_hoist_pattern = aube_settings::resolved::public_hoist_pattern(settings_ctx);
    let hoist = materialization.build_hidden_tree();
    let hoist_pattern = aube_settings::resolved::hoist_pattern(settings_ctx);
    let hoist_workspace_packages = aube_settings::resolved::hoist_workspace_packages(settings_ctx);
    let hoisting_limits = crate::commands::settings_hoisting_limits_to_linker(
        aube_settings::resolved::hoisting_limits(settings_ctx),
    );
    let dedupe_direct_deps = aube_settings::resolved::dedupe_direct_deps(settings_ctx);
    let virtual_store_only = aube_settings::resolved::virtual_store_only(settings_ctx);
    tracing::debug!("node-linker: {:?}", node_linker);
    let prior_commands = (!virtual_store_only)
        .then(|| PriorCommands::read(cwd, modules_dir_name, aube_dir, graph_for_link));
    // Per-package disk-materialize: subpath adapters that must be real
    // project-local dirs even under GVS so their realpath stays inside the
    // project (see `Linker::with_disk_materialize`). Empty on standalone aube
    // (settings default `[]`); nub seeds the curated list as an embedder
    // default. Consulted by the linker only in the GVS pass.
    let disk_materialize_packages =
        aube_settings::resolved::disk_materialize_packages(settings_ctx);
    // Embedder-pluggable expansion (selective-subtree materialization): a host
    // (nub) installs a hook that expands the flat seed into a graph-aware plan,
    // growing each seed to its ancestor-closure so a transitively-consumed package
    // materializes with its importers (no store-resident-consumer split).
    // Undeclared imports an ejected package makes are then resolved by the linker's
    // collective project-local hidden hoist tree over the ejected set. Standalone
    // aube installs no hook, so the plan is the seed verbatim — byte-for-byte the
    // prior behavior.
    let patched = crate::patch_package::patched_packages(cwd, manifests);
    // Lets the plan and the linker's on-demand `load_index` fallback content-address
    // a no-integrity package's index (matching the warm classifier) instead of keying
    // by the bare `None` selector — see the field docs on `aube_linker::Linker`.
    // Projected from the global URL-keyed bindings here (the linker has no registry
    // client), so the linker crate keeps its existing `name@version` lookup untouched.
    let no_integrity_read_keys =
        crate::state::read_no_integrity_index_for(cwd, graph_for_link.packages.values());
    // Without the shared store every package is the project's already.
    let dm_plan = if shared_store {
        aube_linker::expand_disk_materialize(
            graph_for_link,
            package_indices,
            &no_integrity_read_keys,
            &disk_materialize_packages,
            &patched,
        )
    } else {
        aube_linker::DiskMaterializePlan::default()
    };

    let mut linker = aube_linker::Linker::new(store, strategy)
        .with_shamefully_hoist(shamefully_hoist)
        .with_public_hoist_pattern(&public_hoist_pattern)
        .with_hoist(hoist)
        .with_hoist_pattern(&hoist_pattern)
        .with_hoist_workspace_packages(hoist_workspace_packages)
        .with_hoisting_limits(hoisting_limits)
        .with_dedupe_direct_deps(dedupe_direct_deps)
        .with_virtual_store_dir_max_length(virtual_store_dir_max_length)
        .with_node_linker(node_linker)
        .with_link_concurrency(link_concurrency_setting)
        .with_virtual_store_only(virtual_store_only)
        .with_modules_dir_name(modules_dir_name.to_string())
        .with_aube_dir_override(aube_dir.to_path_buf())
        .with_no_integrity_read_keys(no_integrity_read_keys)
        .with_disk_materialize(&dm_plan.names)
        .with_unlisted(unlisted_entries(cwd, modules_dir_name));
    if shared_store {
        linker = linker
            .with_project_local_dep_paths(gvs::legacy_vite_project_local_closure(graph_for_link));
    }
    linker = linker.with_use_global_virtual_store(shared_store);
    // Feed the progress UI its live file-linking counter so the linking
    // phase surfaces a ticking file count. Gated on the embedder opting
    // into the redesigned progress UX (nub), OR on Events mode, whose
    // `InstallProgressSnapshot.files_linked` is otherwise pinned at zero for
    // a host that consumes events without the TTY UX. Standalone aube sets
    // neither on its default path, so its link pass never touches the
    // counter (byte-identical).
    if let Some(p) = prog_ref
        && (aube_util::embedder().tty_progress
            || super::control::current().output_mode() == super::control::InstallOutputMode::Events)
    {
        linker = linker.with_link_progress(p.link_progress_counter());
    }

    // Patches for delta-fingerprint folding and linker injection.
    // Hoisted ahead of subtree-hash so re-patched packages land in
    // the `changed` bucket and side-effects skip can't trust a stale
    // marker.
    let (patches_for_linker, patch_hashes) =
        crate::patches::load_patches_for_linker(cwd, graph_for_link)?;

    // Compute leaf + subtree hashes together when both are needed.
    // Linker invalidation reads `current_subtree_hashes`; the late
    // state writeback reads the leaf map. Sharing the BLAKE3 leaf
    // pass cuts a duplicate `compute_package_hashes` traversal.
    let (current_leaf_hashes, current_subtree_hashes) = if removes_outdated_entries {
        let (leaf, subtree) =
            delta::compute_leaf_and_subtree_hashes(graph_for_link, &patch_hashes, cwd);
        (Some(leaf), Some(subtree))
    } else {
        (None, None)
    };
    if let Some(current_subtree_hashes) = current_subtree_hashes.as_ref()
        && let Some(prior_subtrees) = state::read_state_subtree_hashes(cwd)
    {
        let touched = delta::changed_subtree_roots(&prior_subtrees, current_subtree_hashes);
        // Under the shared store a changed package moves to a new store path, and its
        // link is re-pointed. Only an entry materialized in the project (ejected, or
        // `file:`) keeps its path, and its dependency links with it.
        let invalidated = invalidate_changed_aube_entries(
            aube_dir,
            &touched,
            virtual_store_dir_max_length,
            linker.uses_global_virtual_store(),
        );
        if invalidated > 0 {
            tracing::debug!("delta: invalidated {invalidated} changed .aube entry/entries");
        }
    }

    // 6a. Pre-compute content-addressed virtual-store hashes.
    //     Only necessary when linking into the shared global virtual
    //     store — in per-project mode (`CI=1`) the `.aube/<dep_path>`
    //     directories are already isolated so there's nothing to
    //     address. Folding engine state into the subdir name for any
    //     build-allowed package (plus every ancestor in its dep
    //     graph) keeps two projects resolving the same `(integrity,
    //     deps)` under different node / arch combos from stomping on
    //     each other; pure-JS packages with no build-allowed
    //     descendants get engine-agnostic hashes and stay shared.
    if linker.uses_global_virtual_store() {
        // Source-backed deps that get shared globally (git / remote
        // tarball) carry no registry integrity, so their graph-hash
        // identity is just their `<url>#<commit>` coordinate. Two
        // installs of the same coordinate can still materialize
        // different bytes — most commonly a git dep whose `prepare`
        // built `dist/` versus the same commit installed under
        // `--ignore-scripts` (raw checkout). Fingerprint the actual
        // imported tree and fold it into the hash so those two land at
        // distinct GVS paths instead of the first writer's tree leaking
        // into the second project.
        let mut content_hashes: aube_util::collections::FxMap<String, String> =
            aube_util::collections::FxMap::default();
        for (dep_path, pkg) in &graph_for_link.packages {
            let is_shareable_source = pkg
                .local_source
                .as_ref()
                .is_some_and(|s| s.is_globally_shareable());
            if !is_shareable_source {
                continue;
            }
            // The fingerprint *defines* this dep's GVS path, and the
            // linker keys its dependents' sibling symlinks off the same
            // hash. Silently dropping a dep whose index is absent would
            // compute the parent's path with a fingerprint-less hash
            // while the dep itself was materialized at the
            // fingerprinted path — a dangling sibling and a runtime
            // `Cannot find module`. The fetch driver guarantees every
            // in-graph source dep is imported (and thus indexed), so a
            // miss is a contract violation, not a recoverable cache
            // gap: there is no `store.load_index` fallback because
            // git/tarball indices aren't persisted by coordinate (a
            // prepared tree and its raw `--ignore-scripts` checkout
            // would collide). Fail loudly to keep the invariant honest.
            let index = package_indices.get(dep_path).ok_or_else(|| {
                miette!(
                    code = aube_codes::errors::ERR_AUBE_MISSING_PACKAGE_INDEX,
                    "internal: globally-shared source dependency {dep_path} is in the link \
                     graph but missing from package_indices; cannot fingerprint its content \
                     for the global virtual store"
                )
            })?;
            content_hashes.insert(
                dep_path.clone(),
                aube_store::index_content_fingerprint(index),
            );
        }
        // Reuse the prewarm task's `compute_graph_hashes` output: it hashed
        // the graph that `filter_graph_for_install` gives this phase too.
        // What changes a package in between doesn't feed its hash: the
        // lockfile's metadata does nowhere, and a package without a checksum
        // goes by the URL it comes from, whatever `apply_computed_integrities`
        // has added since.
        //
        // The prewarm runs concurrently with fetch and so can't see the
        // not-yet-imported source-dep trees; when any globally-shared
        // source dep is present its content fingerprint is missing from
        // the prewarm hashes, so skip the reuse and recompute here where
        // every index is available.
        let cached_hashes = prewarm_graph_hashes.filter(|arc| {
            content_hashes.is_empty()
                && arc.node_hash.len() == graph_for_link.packages.len()
                && graph_for_link
                    .packages
                    .keys()
                    .all(|k| arc.node_hash.contains_key(k))
        });
        let graph_hashes = if let Some(arc) = cached_hashes {
            arc.as_ref().clone()
        } else {
            super::GraphHashing {
                project_dir: cwd,
                build_policy,
                default_trust_enabled,
                node_version,
                patch_hashes: &patch_hashes,
            }
            .hash(graph_for_link, &content_hashes)
        };
        linker = linker.with_graph_hashes(graph_hashes);
    }
    if !patches_for_linker.is_empty() {
        linker = linker.with_patches(patches_for_linker);
    }

    // Hoisted relinks used to wipe and refill EVERY placed package, which
    // deletes whatever a postinstall left behind (`build/Release/*.node`, a
    // downloaded binary) because the refill restores published tarball
    // contents and nothing else. Vouch for the packages that provably do not
    // need touching so the linker can leave them alone, matching what npm and
    // pnpm already do.
    //
    // Four conditions, and all four are needed:
    //   * the last link ran to COMPLETION — the install state is written at
    //     the end of a successful install but survives a later one that died
    //     partway, so state alone would happily vouch for a half-written tree;
    //   * the last install used the SAME layout, since an isolated tree's
    //     directories are not where the hoisted pass expects them;
    //   * the package's content fingerprint is UNCHANGED, so the bytes a
    //     refill would write are the bytes already there;
    //   * it was placed in that same directory, which a version move elsewhere
    //     in the tree can hand to another package.
    // Any doubt and the dep path is simply left out, which is exactly today's
    // wipe-and-refill.
    //
    // Only computed for hoisted, so the isolated default pays nothing.
    if matches!(node_linker, aube_linker::NodeLinker::Hoisted) {
        let reusable = reusable_hoisted_placements(
            cwd,
            after_unfinished,
            graph_for_link,
            &patch_hashes,
            modules_dir_name,
        );
        linker = linker.with_reusable_hoisted(reusable);
    }

    // The sweep lock is already held for this whole install — taken in
    // `run_inner` before the fetch phase, which publishes store entries of
    // its own through the prewarm materializer.

    // Registered BEFORE the link so a concurrent GVS prune cannot sweep the
    // shared entries this link is about to point at; rolled back below if the
    // link fails.
    if linker.uses_global_virtual_store() {
        super::super::gvs_registry::register_project(&store.virtual_store_dir(), cwd, aube_dir)
            .wrap_err("failed to register project with global virtual store")?;
    }

    // An npm `file:` directory is an importer too, outside any workspace.
    let links_importers = has_workspace
        || graph_for_link
            .importers
            .keys()
            .any(|path| path != "." && aube_linker::is_physical_importer(path));
    let stats = if links_importers {
        linker
            .link_workspace(cwd, graph_for_link, package_indices, ws_dirs)
            .map_err(|error| (error, "failed to link workspace node_modules"))
    } else {
        linker
            .link_all(cwd, graph_for_link, package_indices)
            .map_err(|error| (error, "failed to link node_modules"))
    };
    let stats = match stats {
        Ok(stats) => stats,
        Err((error, context)) => {
            if linker.uses_global_virtual_store()
                && let Err(cleanup_error) = super::super::gvs_registry::unregister_if_unreferenced(
                    &store.virtual_store_dir(),
                    cwd,
                    aube_dir,
                )
            {
                tracing::debug!("failed to clean up GVS project registration: {cleanup_error}");
            }
            return Err(miette::Report::new(error)).wrap_err(context);
        }
    };
    let unlinked = linker.unlinked(cwd, graph_for_link);
    if let Some(message) = unlinked_message(&unlinked) {
        debug_assert!(false, "{message}");
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_DEPENDENCY_NOT_LINKED,
            "{message}"
        );
    }
    if linker.uses_global_virtual_store() {
        super::super::gvs_registry::register_project(&store.virtual_store_dir(), cwd, aube_dir)
            .wrap_err("failed to record project entries in the global virtual store")?;
    }

    // Every linker mode registers, not just the shared store: the
    // extracted-tree tier under the store is keyed the same way whether or
    // not the graph hash was applied, so a project-local install still owns
    // tree entries that only its own `.aube/` names can protect, and
    // `store prune` marks live entries by walking the registered projects.
    // Recorded after the link SUCCEEDED (a project whose link had not run
    // would arm the sweep with a project that marks nothing); best-effort —
    // a registry write must never fail an install.
    if register_in_store
        && !linker.uses_global_virtual_store()
        && let Err(e) =
            super::super::gvs_registry::register_project(&store.virtual_store_dir(), cwd, aube_dir)
    {
        tracing::debug!("could not register project against the store: {e}");
    }

    tracing::debug!(
        "phase:link {:.1?} ({} files){}",
        phase_start.elapsed(),
        stats.files_linked,
        super::phase_no_work_marker(stats.files_linked == 0)
    );
    phase_timings.record("link", phase_start.elapsed());

    // Keep the exact hoisted placement map in a sidecar even for filtered
    // installs, which intentionally do not replace the main freshness state.
    // Replanning the full graph later can associate a root-level package with
    // the wrong conflicting version.
    if !virtual_store_only {
        state::write_hoisted_placements(cwd, stats.hoisted_placements.as_ref())
            .into_diagnostic()
            .wrap_err("failed to record hoisted package placements")?;
    }

    // Give the copies that projects have of one another the projects' own files.
    let mut injected_copies = inject::Copies::new();
    if has_workspace && !virtual_store_only {
        let inject_start = std::time::Instant::now();
        let copies = inject::ProjectCopies {
            root_dir: cwd,
            graph: graph_for_link,
            aube_dir,
            virtual_store_dir_max_length,
            placements: stats.hoisted_placements.as_ref(),
        };
        injected_copies = copies.fill()?;
        if !injected_copies.is_empty() {
            tracing::debug!(
                "phase:inject {:.1?} ({} copies of workspace projects)",
                inject_start.elapsed(),
                injected_copies.len()
            );
        }
        phase_timings.record("inject", inject_start.elapsed());
    }

    // 7. Link .bin entries before dependency lifecycle scripts so builds can
    //    invoke their own dependencies. Approved builds get a refresh pass in
    //    finalize because a lifecycle may replace its bin target.
    let phase_start = std::time::Instant::now();
    let managed_bin_links = link_all_bins(LinkAllBinsInput {
        project_dir: cwd,
        settings_ctx,
        modules_dir_name,
        aube_dir,
        graph: graph_for_link,
        virtual_store_dir_max_length,
        placements: stats.hoisted_placements.as_ref(),
        ws_dirs,
        manifests,
        manifest,
        node_linker,
        has_workspace,
        virtual_store_only,
        ignore_scripts,
        has_any_allow_rule: build_policy.has_any_allow_rule(),
        floor_may_allow_any,
        preserved: None,
    })?;
    // Before any script runs: one can link a command of its own.
    if let Some(prior_commands) = prior_commands {
        prior_commands.remove_unclaimed(&managed_bin_links);
    }
    tracing::debug!("phase:link_bins {:.1?}", phase_start.elapsed());
    phase_timings.record("link_bins", phase_start.elapsed());
    Ok(LinkPhaseOutput {
        stats,
        node_linker,
        virtual_store_only,
        current_leaf_hashes,
        current_subtree_hashes,
        patch_hashes,
        managed_bin_links,
        injected_copies,
        patched,
    })
}

#[cfg(test)]
mod tests {
    use super::unlinked_message;

    #[test]
    fn a_dependency_that_nothing_was_linked_for_is_named_with_its_project() {
        let unlinked = [
            ("packages/app", "card"),
            (".", "lib"),
            ("packages/ui", "card"),
            ("packages/ui", "tag"),
        ];
        let said = |count: usize| unlinked_message(&unlinked[..count]);
        assert_eq!(said(0), None);
        let one = said(1).unwrap();
        assert!(
            one.starts_with(
                "1 dependency is missing from node_modules after this install: card of \
                 packages/app. "
            ),
            "{one}"
        );
        let all = said(4).unwrap();
        assert!(all.starts_with("4 dependencies are missing "), "{all}");
        assert!(
            all.contains(
                ": card of packages/app, lib of the root project, card of packages/ui, and 1 more. "
            ),
            "{all}"
        );
    }
}
