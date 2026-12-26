use super::add_supply_chain::AdvisoryVerdict;
use super::locked_versions::{LockedGate, LockedPolicy, runs_scripts_when_fetched};
use super::{make_client, specifier};
use crate::diagnostic::IntoDiagnostic;
use crate::progress::InstallProgress;
use miette::{Context, miette};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;

mod advisory;
mod args;
mod bin_linking;
mod bin_sweep;
mod bundles;
pub(crate) mod control;
mod critical_path;
mod default_trust;
mod delta;
mod dep_selection;
mod fetch;
mod finalize;
mod folders;
mod frozen;
mod git_prepare;
mod gvs;
mod index_remap;
mod layout;
mod lifecycle;
mod link;
mod lockfile_write_overlap;
mod materialize;
mod old_tree;
// `pub` (not `pub(crate)`) so an embedder whose `current_exe()` is the binary
// the lazy node-gyp shim re-execs can reach `bootstrap_node_gyp` to service
// the re-entry by module path as well as through `embed`. Standalone aube
// reaches it the same way; widening visibility changes no behavior.
pub mod node_gyp_bootstrap;
mod own_stack;
mod resolve;
pub(crate) mod settings;
mod side_effects_cache;
mod startup;
mod summary;
mod sweep;
mod unfetched;
mod unreviewed_builds;
mod workspace;

pub(crate) use resolve::{
    lacks_what_projects_ask, lockfile_lacks_an_edit, read_replaced_members, warn_replaced_members,
    with_later_npm_fields,
};
pub(crate) use unreviewed_builds::defer_ignored_builds;

pub use crate::patches::refuse_yarn_patches;
use advisory::resolve_osv_routing_settings;
pub use args::{EmbedderInstallOverrides, InstallArgs, InstallOptions, PeerCheck, ProjectStages};
pub(crate) use bin_linking::{
    LinkDepBinsInput, ManagedBinLinks, PkgJsonCache, bin_links_changed_by_scripts,
    dep_modules_dir_for, is_built, link_dep_bins, materialized_pkg_dir, packages_in,
    project_published_from, remove_undeclared_bin_links, unbuilt_links,
};
pub(crate) use bin_sweep::{dangling_commands, remove_commands};
pub use control::{
    INSTALL_OUTPUT_CODE_LIFECYCLE_SCRIPT, InstallControl, InstallEvent, InstallOutputLevel,
    InstallOutputMode, InstallPhase, InstallProgressSnapshot, InstallPrompt, InstallPromptFuture,
    InstallPromptHandler, InstallReporter,
};
pub(crate) use default_trust::{DefaultTrustFloor, complete_commits, decide_with_floor};
pub use dep_selection::DepSelection;
pub(super) use fetch::fetch_packages;
pub(crate) use fetch::{coded, fetch_failure};
use fetch::{fetch_packages_with_root, import_local_source, version_from_dep_path, whole_commits};
pub use frozen::{FrozenMode, FrozenOverride, GlobalVirtualStoreFlags};
pub use git_prepare::{CheckoutPreparer, GitCheckout, prepare_checkout, set_checkout_preparer};
pub(crate) use gvs::detect_existing_global_virtual_store;
use index_remap::remap_indices_to_contextualized;
pub(crate) use lifecycle::{
    BuildCandidates, JailBuildPolicy, build_policy_from_manifest_sources,
    run_dep_lifecycle_scripts, run_importer_lifecycle,
};
use lifecycle::{resolve_link_strategy, run_import_on_blocking, run_root_lifecycle_script};
use old_tree::OldTree;
pub(crate) use resolve::lockfile_to_update;
pub use resolve::{
    adapt_checksums, adapt_projects, backfill_imported_graph, members_to_link, prepare_to_convert,
    record_overrides,
};
pub(crate) use sweep::linked_entries;
pub use workspace::{
    fold_project_lockfile, import_destinations, projects_missing_from,
    unshared_lockfile_workspace_root, write_imported_lockfile,
};
pub(crate) use workspace::{
    importer_project_dir, into_workspace_frame, link_npm_peers, link_projects_of_update,
    link_workspace_projects, order_lifecycle_manifests, parse_installed_graph,
    parse_project_lockfile, per_project_lockfile_root, project_lockfile_graph,
};

/// Record the project's pnpm pin in `pnpm-lock.yaml`'s env document after
/// the lockfile is written (pnpm 11+ parity; see
/// [`crate::package_manager_pin`]). Best-effort like the runtime pin: an
/// offline install that cannot resolve the pinned pnpm warns and goes on.
pub(crate) async fn sync_package_manager_pin(
    cwd: &std::path::Path,
    network_mode: aube_registry::NetworkMode,
) {
    use crate::package_manager_pin::sync_pnpm_env_lockfile;
    if let Err(error) = sync_pnpm_env_lockfile(cwd, network_mode).await {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_PACKAGE_MANAGER_PIN_NOT_RECORDED,
            "could not record the pinned pnpm in pnpm-lock.yaml: {error:?}"
        );
    }
}

/// Whether a project of a `bun.lock` trusts a package, or did when it was written.
fn bun_project_trusts(
    kind: aube_lockfile::LockfileKind,
    graph: &aube_lockfile::LockfileGraph,
    manifests: &[(String, aube_manifest::PackageJson)],
) -> bool {
    let trusts = |(_, own): &(String, aube_manifest::PackageJson)| own.declared_trust().is_some();
    kind == aube_lockfile::LockfileKind::Bun
        && (graph.trusted_dependencies.is_some() || manifests.iter().any(trusts))
}

/// Record in a lockfile that is up to date otherwise what its package manager takes
/// from `package.json` on every install: the fields it copies (`edited`), the pinned
/// pnpm, or what a Bun project trusts.
#[allow(clippy::too_many_arguments)]
async fn sync_with_manifests(
    cwd: &std::path::Path,
    kind: aube_lockfile::LockfileKind,
    graph: &aube_lockfile::LockfileGraph,
    manifests: &[(String, aube_manifest::PackageJson)],
    manifest: &aube_manifest::PackageJson,
    edited: Option<&aube_lockfile::EditedLockfile>,
    network_mode: aube_registry::NetworkMode,
) -> miette::Result<()> {
    if let Some(edited) = edited {
        edited
            .write()
            .map_err(miette::Report::new)
            .wrap_err("failed to write lockfile")?;
    }
    if kind == aube_lockfile::LockfileKind::Pnpm {
        sync_package_manager_pin(cwd, network_mode).await;
    } else if bun_project_trusts(kind, graph, manifests) {
        aube_lockfile::sync_trusted_dependencies(cwd, manifest)
            .map_err(miette::Report::new)
            .wrap_err("failed to write lockfile")?;
    }
    Ok(())
}

pub(crate) use layout::{configured_lockfile_dir, shares_lockfile};
use materialize::{
    GvsPrewarmInputs, MaterializeSender, MaterializerExited, VirtualStorePlanInputs,
    combine_install_pipeline_errors, plan_virtual_store, spawn_gvs_prewarm,
};
pub(crate) use settings::allowed_sources;
pub(crate) use settings::check_resolved_peers;
pub(crate) use settings::declared_overrides;
pub(crate) use settings::maybe_cleanup_unused_catalogs;
pub(crate) use settings::resolve_catalog_prune;
pub(crate) use settings::resolve_resolution_mode;
pub(crate) use settings::{
    ResolverConfigInputs, configure_resolver, finalize_lockfile_graph, links_bare_directories,
    resolve_dependency_policy,
};
pub(crate) use side_effects_cache::{
    SideEffectsCacheConfig, SideEffectsCacheLocation, build_ended, cached_builds,
    remove_cached_builds, side_effects_cache_root, unused_for,
};

use settings::{
    default_streaming_network_concurrency, resolve_git_shallow_hosts, resolve_link_concurrency,
    resolve_network_concurrency, resolve_side_effects_cache, resolve_side_effects_cache_readonly,
    resolve_strict_store_pkg_content_check, resolve_verify_store_integrity,
};
use startup::{
    apply_force_state_reset, emit_up_to_date, merge_branch_lockfiles_if_needed,
    modules_cache_sweep_is_default, resolve_project_cwd, try_install_fast_path,
    warn_accepted_noop_install_settings,
};
use summary::print_already_up_to_date;
use unfetched::UnfetchedArchives;
use workspace::{
    discover_workspace_plan, filter_graph_to_importers, fold_member_lockfiles,
    per_project_write_selection, pre_parse_member_lockfile, project_hook_importers,
};

/// Process-global toggle for the warm-relink store verification depth.
///
/// Default `true` == upstream behavior: the two warm-relink classifier
/// sites (`fetch::fetch_packages_with_root` and the GVS prewarm loop in
/// this module) call [`aube_store::Store::load_index_verified`], which
/// stats *every* file recorded in a package's cached index on a cache
/// hit (~150 ms on a 1.4k-package warm install). That full stat guards
/// only against external drift of the local CAS — a Docker BuildKit
/// cache mount that covers `index/` but not `files/`, a foreign sync
/// tool, a manual `rm` inside the store — and even then only partially:
/// a stale entry simply re-fetches the tarball cleanly, never silent
/// corruption (the index is the store's completeness marker; aube
/// publishes to the CAS atomically — O_TMPFILE+linkat / O_CREAT|O_EXCL
/// per file, index written LAST, a torn index is parse-rejected).
///
/// When set `false`, the warm-relink sites use the cheap
/// [`aube_store::Store::load_index`] path instead (parse the index +
/// stat only the first file per package — enough to catch the common
/// crash-residue class of a wiped CAS shard). An embedder that trusts
/// the atomically-published store (nub, Bun's model) sets
/// `warm_store_verify = false` on its embedder profile to skip the
/// per-file stat sweep.
///
/// **This is independent of import-time integrity.** It does NOT touch
/// download/tarball SHA-512 verification, the `verifyStoreIntegrity`
/// setting, or `strict-store-integrity` — those stay on regardless.
/// Only the local-cache warm-relink stat depth relaxes.
///
/// Sourced from the compile-time embedder profile (a fixed posture, not
/// per-project). Defaults to `true` (upstream) when an embedder never
/// relaxed it.
pub(crate) fn warm_store_verify() -> bool {
    aube_util::embedder().warm_store_verify
}

/// Facts about a finished install that a host cannot derive from settings
/// alone, handed to a [`PreSummaryHook`]. `uses_shared_store` folds the whole
/// global-virtual-store decision — explicit override, incompatible-package
/// trigger, CI, the hoist veto — into the one bit an end-of-install report
/// needs; `is_noop` separates a run that linked nothing from one that worked.
#[non_exhaustive]
pub struct PreSummary<'a> {
    pub cwd: &'a std::path::Path,
    pub uses_shared_store: bool,
    pub is_noop: bool,
}

/// A host callback fired once per install, after linking and before the
/// engine's own success line — the slot an embedder's report occupies so that
/// success line stays last.
pub type PreSummaryHook = Box<dyn Fn(PreSummary<'_>) + Send + Sync + 'static>;

static PRE_SUMMARY_HOOK: std::sync::OnceLock<PreSummaryHook> = std::sync::OnceLock::new();

/// Install the embedder's pre-summary hook. Set-once, matching aube's other
/// process-global embedder seams. Standalone aube never calls this, so
/// [`emit_pre_summary`] stays inert and the default path is unchanged.
pub fn set_pre_summary_hook(hook: PreSummaryHook) {
    let _ = PRE_SUMMARY_HOOK.set(hook);
}

/// Resolve [`FrozenOverride::configured`] for the current project, the way the
/// engine's own CLI does before [`InstallArgs::into_options`].
///
/// The embedder seam for a host that builds `InstallOptions` itself: the
/// resolution needs a `ResolveCtx`, which needs `commands::FileSources`, and
/// that is crate-private — so an embedder had no way to reach these settings and
/// passed `None`, silently defaulting every project to the env-aware mode
/// whatever its config said. Returns `None` when no source sets one,
/// which is [`FrozenMode::from_override`]'s "fall back to the default" input, so
/// an unset project resolves exactly as before.
///
/// Resolves from the WORKSPACE root when there is one, matching the engine's own
/// call site: the workspace yaml lives there rather than in the member. A tree
/// with no root at all reads from the cwd instead of failing — a config lookup
/// must never be what ends a command.
pub fn resolve_configured_frozen() -> Option<FrozenOverride> {
    let cwd = match crate::dirs::workspace_or_project_root() {
        Ok(root) => root,
        Err(_) => std::env::current_dir().ok()?,
    };
    let files = super::FileSources::load(&cwd);
    let raw_ws = aube_manifest::workspace::load_raw(&cwd).unwrap_or_default();
    let env = aube_settings::values::capture_env();
    let ctx = files.ctx(&raw_ws, &env, &[]);
    FrozenOverride::configured(&ctx)
}

/// `rebuild`'s counterpart of the install's unreviewed-builds report:
/// the packages in the selection (every package without one) whose build
/// scripts nothing approved, as `ERR_AUBE_IGNORED_BUILDS` under `strict`
/// and a warning otherwise — pnpm 12's `rebuild` fails the same way.
#[allow(clippy::too_many_arguments)]
pub(crate) fn report_unreviewed_rebuilds(
    cwd: &std::path::Path,
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    policy: &aube_scripts::BuildPolicy,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
    default_trust: &DefaultTrustFloor,
    selected: &BTreeSet<String>,
    strict: bool,
) -> miette::Result<()> {
    let scan = lifecycle::unreviewed_dep_builds(
        aube_dir,
        graph,
        policy,
        default_trust,
        virtual_store_dir_max_length,
        placements,
        Some(selected),
    )?;
    unreviewed_builds::report(&scan.unreviewed, strict, cwd)
}

/// The manifests an install builds its dependency build policy from: every
/// physical workspace importer when the install links them all (the
/// `recursiveInstall` default), the root alone otherwise. `rebuild` reads
/// the same set, so a package a member's manifest approves builds there too.
pub(crate) fn build_policy_manifests(
    cwd: &std::path::Path,
    root_manifest: &aube_manifest::PackageJson,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> miette::Result<Vec<aube_manifest::PackageJson>> {
    let plan = workspace::discover_workspace_plan(
        cwd,
        root_manifest,
        settings_ctx,
        &aube_workspace::selector::EffectiveFilter::default(),
    )?;
    Ok(plan
        .lifecycle_manifests
        .into_iter()
        .map(|(_, manifest)| manifest)
        .chain(enclosing_manifests(cwd)?)
        .collect())
}

/// The refusal of a frozen install with nothing to install from. For a project that the
/// workspace around it doesn't list, it says why that workspace's lockfile is none.
fn no_lockfile_error(
    project: &std::path::Path,
    kind: aube_lockfile::LockfileKind,
) -> miette::Report {
    let why = aube_manifest::workspace::enclosing_workspace(project).map(|workspace| {
        format!(
            "{} is not one of the projects of the workspace at {}, so it needs a lockfile of its own\n",
            project.display(),
            workspace.display()
        )
    });
    miette!(
        "no lockfile found and --frozen-lockfile is set\n\
         {}help: commit {} to your repository, or run `{} --no-frozen-lockfile` to generate one",
        why.unwrap_or_default(),
        kind.filename(),
        aube_util::cmd("install")
    )
}

/// The root manifests of the workspaces that the project at `cwd` stands alone in. What
/// they let build, and what they don't, holds in the project too.
fn enclosing_manifests(cwd: &std::path::Path) -> miette::Result<Vec<aube_manifest::PackageJson>> {
    aube_manifest::workspace::enclosing_workspaces(cwd)
        .iter()
        .map(|workspace| super::load_manifest_or_default(workspace))
        .collect()
}

pub(crate) fn emit_pre_summary(cwd: &std::path::Path, uses_shared_store: bool, is_noop: bool) {
    if let Some(hook) = PRE_SUMMARY_HOOK.get() {
        hook(PreSummary {
            cwd,
            uses_shared_store,
            is_noop,
        });
    }
}

/// Load a cached package index for a warm-relink classifier site,
/// choosing stat depth per the process-global [`warm_store_verify`]
/// flag: full per-file verify by default (upstream), first-file-only
/// when an embedder opted into fast-trust. A package that this install
/// suspects ([`aube_store::Store::is_suspect`]) has every file read.
/// Independent of import-time SRI / `verifyStoreIntegrity`, which is
/// enforced elsewhere on fetch.
pub(crate) fn warm_load_index(
    store: &aube_store::Store,
    name: &str,
    version: &str,
    integrity: Option<&str>,
) -> Option<aube_store::PackageIndex> {
    let verify = warm_store_verify();
    // Log the selected depth exactly once per process so a `-v` warm
    // install can confirm which path is active without per-package noise.
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(|| {
        tracing::debug!(
            verify,
            "warm-relink store verification: {}",
            if verify {
                "full (stat every cached file)"
            } else {
                "fast (first-file stat only)"
            }
        );
    });
    if store.is_suspect(name) {
        store.load_index_with_contents(name, version, integrity)
    } else if verify {
        store.load_index_verified(name, version, integrity)
    } else {
        store.load_index(name, version, integrity)
    }
}

#[cfg(test)]
mod reentrancy_tests {
    use super::*;

    fn explicit_options(project_dir: &std::path::Path) -> InstallOptions {
        let mut options = InstallOptions::with_mode(FrozenMode::Prefer);
        options.project_dir = Some(project_dir.to_path_buf());
        options.set_ignore_scripts(Some(true));
        options.skip_root_lifecycle = true;
        options.network_mode = aube_registry::NetworkMode::Offline;
        options
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_directory_installs_can_run_concurrently() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("package.json"), "{}\n").unwrap();
        std::fs::write(second.path().join("package.json"), "{}\n").unwrap();

        let (first_result, second_result) = tokio::join!(
            run(explicit_options(first.path())),
            run(explicit_options(second.path())),
        );

        first_result.unwrap();
        second_result.unwrap();
        assert!(first.path().join("aube-lock.yaml").is_file());
        assert!(second.path().join("aube-lock.yaml").is_file());
    }

    #[test]
    fn an_install_inside_another_one_leaves_its_stack_alone() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("package.json"), "{}\n").unwrap();
        let options = explicit_options(project.path());

        let outer = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(crate::dep_chain::scope(run(options)))
            })
            .unwrap();

        outer.join().unwrap().unwrap();
        assert!(project.path().join("aube-lock.yaml").is_file());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_installs_can_run_concurrently() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("package.json"), "{}\n").unwrap();
        std::fs::write(second.path().join("package.json"), "{}\n").unwrap();
        let first_lock = super::super::take_project_lock(first.path()).unwrap();
        let second_lock = super::super::take_project_lock(second.path()).unwrap();

        let (first_result, second_result) = tokio::join!(
            run_with_project_lock(explicit_options(first.path()), &first_lock),
            run_with_project_lock(explicit_options(second.path()), &second_lock),
        );

        first_result.unwrap();
        second_result.unwrap();
        assert!(first.path().join("aube-lock.yaml").is_file());
        assert!(second.path().join("aube-lock.yaml").is_file());
    }
}

pub(crate) fn package_build_is_allowed(
    policy: &aube_scripts::BuildPolicy,
    pkg: &aube_lockfile::LockedPackage,
) -> bool {
    matches!(
        default_trust::decide_package_build(policy, pkg),
        aube_scripts::AllowDecision::Allow
    )
}

/// Whether a package's virtual-store path must carry the engine fingerprint.
///
/// Deliberately a SUPERSET of the policy decision: the lifecycle phase also
/// builds packages the `defaultTrust` floor clears, and a package that builds
/// writes its artifacts into that directory. Keying only on an explicit allow
/// would give a floor-built native addon an engine-agnostic path — shared
/// across every project on the machine — so two Node majors would overwrite
/// each other's `build/Release/*.node` there.
///
/// The floor's dynamic gates (advisory vetting, the cooling window) are
/// deliberately NOT consulted: they only ever narrow what builds, and they are
/// unknown at prewarm time, which computes these same hashes before the floor
/// exists. Folding the engine for a package that then does not build costs a
/// little store dedup; omitting it for one that does is the ABI bug.
///
/// An explicit denial is final, so a denied package keeps the plain path. On
/// the engine's path it would be handed the files a project that allows the
/// build left there.
pub(crate) fn build_may_key_engine(
    policy: &aube_scripts::BuildPolicy,
    pkg: &aube_lockfile::LockedPackage,
    default_trust_enabled: bool,
) -> bool {
    match default_trust::decide_package_build(policy, pkg) {
        aube_scripts::AllowDecision::Allow => true,
        aube_scripts::AllowDecision::Deny => false,
        aube_scripts::AllowDecision::Unspecified => {
            default_trust_enabled
                // Registry-resolved only, matching `DefaultTrustFloor::trusts` so an
                // alias or a file:/git package cannot borrow a listed name's bucket.
                && pkg.local_source.is_none()
                && !pkg.registry_git_hosted
                && aube_scripts::is_default_trusted(pkg.registry_name())
        }
    }
}

/// How this project's packages are hashed ([`aube_lockfile::graph_hash`]). The hash
/// names a package's entry in the shared store, and its build in the side-effects cache
/// in every layout. The phases of an install hash for themselves, and take what an earlier
/// one wrote under the same name, so all of them have to hash the same.
#[derive(Clone, Copy)]
pub(crate) struct GraphHashing<'a> {
    pub(crate) project_dir: &'a std::path::Path,
    pub(crate) build_policy: &'a aube_scripts::BuildPolicy,
    pub(crate) default_trust_enabled: bool,
    pub(crate) node_version: Option<&'a str>,
    /// By `name@version`.
    pub(crate) patch_hashes: &'a BTreeMap<String, String>,
}

impl GraphHashing<'_> {
    /// `contents` has the fingerprints of the packages that a lockfile names by their
    /// source, by dep path. See [`aube_lockfile::graph_hash::ContentHashFn`].
    pub(crate) fn hash(
        &self,
        graph: &aube_lockfile::LockfileGraph,
        contents: &aube_util::collections::FxMap<String, String>,
    ) -> aube_lockfile::graph_hash::GraphHashes {
        self.hash_below(graph.packages.keys(), graph, contents)
    }

    /// [`Self::hash`] for `packages` and what they depend on alone.
    pub(crate) fn hash_below<'g>(
        &self,
        packages: impl IntoIterator<Item = &'g String>,
        graph: &'g aube_lockfile::LockfileGraph,
        contents: &aube_util::collections::FxMap<String, String>,
    ) -> aube_lockfile::graph_hash::GraphHashes {
        let unnamed = crate::state::no_integrity_sources(self.project_dir);
        aube_lockfile::graph_hash::compute_graph_hashes_below(
            packages,
            graph,
            &|pkg| build_may_key_engine(self.build_policy, pkg, self.default_trust_enabled),
            Some(&aube_lockfile::graph_hash::engine_name(self.node_version)),
            &|name, version| {
                let key = format!("{name}@{version}");
                self.patch_hashes.get(&key).cloned()
            },
            &|dep_path| {
                let content = contents.get(dep_path).cloned();
                content.or_else(|| unnamed(&graph.packages[dep_path]))
            },
        )
    }
}

/// The installed packages that sit on a path of their own in the shared store
/// because their build is allowed ([`build_may_key_engine`]), by graph key.
/// Recorded when a tree is linked, so `rebuild` can tell that a package it is
/// about to build still sits on the path of every project that does not, and
/// can file its build under the name the next install looks for.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct BuildKeys {
    engine: String,
    packages: BTreeSet<String>,
    /// The hash of each that names its build in the side-effects cache. A package from Git
    /// goes by its commit there.
    #[serde(default)]
    pub(crate) hashes: BTreeMap<String, String>,
    /// The ones on the default-trust list that passed every gate of the install,
    /// for `rebuild`, which runs none.
    #[serde(default)]
    pub(crate) trusted: BTreeSet<String>,
    /// Whether the scripts that make a dependency's files ran.
    pub(crate) source_scripts: bool,
}

impl BuildKeys {
    pub(crate) fn new(
        linked: &aube_lockfile::LockfileGraph,
        hashing: &GraphHashing<'_>,
        floor: &DefaultTrustFloor,
        source_scripts: bool,
    ) -> Self {
        let keys_where = |applies: &dyn Fn(&aube_lockfile::LockedPackage) -> bool| {
            let packages = linked.packages.iter();
            packages
                .filter(|(_, pkg)| applies(pkg))
                .map(|(dep_path, _)| dep_path.clone())
                .collect()
        };
        let packages: BTreeSet<String> = keys_where(&|pkg| {
            build_may_key_engine(hashing.build_policy, pkg, hashing.default_trust_enabled)
        });
        let hashes = hashing.hash_below(&packages, linked, &Default::default());
        let mut hashes = hashes.node_hash;
        hashes.retain(|dep_path, _| packages.contains(dep_path));
        Self {
            engine: aube_lockfile::graph_hash::engine_name(hashing.node_version).0,
            packages,
            hashes,
            trusted: keys_where(&|pkg| floor.trusts(pkg, &linked.times)),
            source_scripts,
        }
    }

    /// Carry over the packages outside `linked`, which a `--filter` install
    /// leaves where `earlier` linked them.
    pub(crate) fn keeping(mut self, earlier: Self, linked: &aube_lockfile::LockfileGraph) -> Self {
        let is_kept = |dep_path: &String| !linked.packages.contains_key(dep_path);
        if earlier.engine == self.engine {
            self.packages
                .extend(earlier.packages.into_iter().filter(is_kept));
            self.hashes
                .extend(earlier.hashes.into_iter().filter(|(key, _)| is_kept(key)));
        }
        self.trusted
            .extend(earlier.trusted.into_iter().filter(is_kept));
        self
    }

    pub(crate) fn names_any(&self) -> bool {
        !self.packages.is_empty()
    }

    /// Whether the package has the path the engine of `node_version` builds it on.
    pub(crate) fn covers(&self, dep_path: &str, node_version: Option<&str>) -> bool {
        self.engine == aube_lockfile::graph_hash::engine_name(node_version).0
            && self.packages.contains(dep_path)
    }

    /// The hashes, if they were made for the engine of `node_version`.
    pub(crate) fn hashes_on(self, node_version: Option<&str>) -> BTreeMap<String, String> {
        let is_same = self.engine == aube_lockfile::graph_hash::engine_name(node_version).0;
        if is_same {
            self.hashes
        } else {
            BTreeMap::new()
        }
    }
}

#[derive(Default)]
struct InstallPhaseTimings {
    path: Option<std::path::PathBuf>,
    phases_ms: BTreeMap<&'static str, u128>,
    /// Last kernel snapshot, captured immediately after the previous
    /// phase recorded. The next [`record`] call diffs against this and
    /// emits a `kernel.<phase>` event with the per-phase user/sys CPU,
    /// peak RSS, and page fault deltas.
    last_kernel_snap: Option<aube_util::diag_kernel::KernelSnapshot>,
}

impl InstallPhaseTimings {
    fn from_env() -> Self {
        Self {
            path: aube_util::env::diag_env("BENCH_PHASES_FILE").map(std::path::PathBuf::from),
            phases_ms: BTreeMap::new(),
            last_kernel_snap: aube_util::diag_kernel::snapshot(),
        }
    }

    fn record(&mut self, phase: &'static str, elapsed: std::time::Duration) {
        if self.path.is_some() {
            self.phases_ms.insert(phase, elapsed.as_millis());
        }
        aube_util::diag::event(
            aube_util::diag::Category::InstallPhase,
            phase,
            elapsed,
            None,
        );
        // When kernel sampling is on, emit a per-phase kernel delta so
        // user/sys CPU split, page fault counts, and peak RSS land in
        // the trace alongside the wall-time phase event.
        if aube_util::diag_kernel::enabled()
            && let Some(after) = aube_util::diag_kernel::snapshot()
        {
            if let Some(before) = self.last_kernel_snap.take() {
                aube_util::diag_kernel::emit_phase_delta(phase, before, after);
            }
            self.last_kernel_snap = Some(after);
        }
    }

    fn write(
        &self,
        cwd: &std::path::Path,
        total: std::time::Duration,
        packages: usize,
        cached: usize,
        fetched: usize,
    ) {
        let Some(path) = &self.path else {
            return;
        };
        let payload = serde_json::json!({
            "cwd": cwd,
            "scenario": aube_util::env::embedder_env("BENCH_SCENARIO")
                .and_then(|s| s.into_string().ok()),
            "total_ms": total.as_millis(),
            "packages": packages,
            "cached": cached,
            "fetched": fetched,
            "phases_ms": self.phases_ms,
        });
        let Ok(line) = serde_json::to_string(&payload) else {
            return;
        };
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            Ok(mut file) => {
                let _ = writeln!(file, "{line}");
            }
            Err(e) => tracing::debug!("failed to write install phase timings: {e}"),
        }
    }
}

/// Diagnostics-only suffix that makes a ZERO-work warm phase unmistakable in
/// the `RUST_LOG=debug` `phase:*` lines. A coherent/up-to-date tree still
/// traverses the fetch+link pipeline (OSV gate, GVS verify, bin sweep) and
/// burns real wall-time while fetching 0 packages / linking 0 files; without
/// this marker a reader misattributes that pipeline-traversal cost to actual
/// work. `" [no-work: warm/up-to-date]"` when `no_work`, else `""`. Pure
/// formatting — no behavioral effect, debug-level only.
pub(super) fn phase_no_work_marker(no_work: bool) -> &'static str {
    if no_work {
        " [no-work: warm/up-to-date]"
    } else {
        ""
    }
}

/// Persist the global no-integrity content-address bindings from a run's
/// freshly `computed` sha512s. Each no-integrity package is bound by the
/// registry tarball URL it resolves to (derived from THIS project's
/// `.npmrc` registry config via `client.tarball_url`), so the next frozen
/// warm install — including one whose `node_modules` was wiped, and any
/// other project resolving the same coordinate from the same registry —
/// content-addresses the store lookup instead of relying on a content-free
/// shared selector. Keying by the configured-registry URL (not the
/// lockfile's baked `resolved`) is the #212/#220 closure: a different
/// registry yields a different key, so cross-registry substitution can't
/// happen. `computed` holds only no-integrity packages (the fetch derives a
/// sha512 solely when the lockfile carried none); the canonical
/// (peer-suffix-stripped) dep_path matches `computed`'s keys, and peer
/// variants of one package collapse to a single URL binding.
///
/// The lockfile/frozen fetch path persists this inside
/// `fetch::fetch_packages_with_root`; this covers the streaming-resolve
/// path, whose `computed_integrities` are surfaced here, not there.
fn persist_no_integrity_index(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    computed: &BTreeMap<String, String>,
) {
    if computed.is_empty() {
        return;
    }
    let client = crate::commands::make_client(cwd);
    let bindings: BTreeMap<String, String> = graph
        .packages
        .values()
        .filter(|pkg| pkg.local_source.is_none() && pkg.integrity.is_none())
        .filter_map(|pkg| {
            let sri = computed.get(&pkg.archive_key())?;
            let url = crate::state::no_integrity_binding_key(
                &client,
                &crate::commands::locked_package(&client, pkg).ok()?,
                &pkg.version,
                pkg.tarball_url.as_deref(),
            )?;
            Some((url, sri.clone()))
        })
        .collect();
    if let Err(e) =
        crate::state::write_no_integrity_bindings(&crate::state::no_integrity_dir(cwd), &bindings)
    {
        tracing::debug!("failed to persist no-integrity content-address index: {e}");
    }
}

/// Fills the checksum of each package that has none and that `takes` selects.
/// Returns whether any was filled.
fn apply_computed_integrities(
    graph: &mut aube_lockfile::LockfileGraph,
    computed: &BTreeMap<String, String>,
    takes: impl Fn(&aube_lockfile::LockedPackage) -> bool,
) -> bool {
    let mut filled = false;
    if computed.is_empty() {
        return filled;
    }
    for pkg in graph.packages.values_mut() {
        if pkg.integrity.is_some() || pkg.local_source.is_some() || !takes(pkg) {
            continue;
        }
        if let Some(integrity) = computed.get(&pkg.archive_key()) {
            pkg.integrity = Some(integrity.clone());
            filled = true;
        }
    }
    filled
}

pub async fn run(opts: InstallOptions) -> miette::Result<()> {
    let cwd = resolve_project_cwd(&opts)?;
    let lock = super::take_project_lock(&cwd)?;
    run_scoped(opts, cwd, &lock).await
}

/// Run install while reusing a project lock owned by an outer command.
///
/// The guard determines the project directory, making lock reentrancy
/// invocation-scoped: only the command that owns this project's lock can
/// bypass acquisition. Concurrent installs for unrelated projects always
/// acquire their own filesystem lock.
pub(crate) async fn run_with_project_lock(
    mut opts: InstallOptions,
    lock: &super::project_lock::ProjectLock,
) -> miette::Result<()> {
    let cwd = lock.project_dir().to_path_buf();
    opts.project_dir = Some(cwd.clone());
    run_scoped(opts, cwd, lock).await
}

async fn run_scoped(
    opts: InstallOptions,
    cwd: std::path::PathBuf,
    lock: &super::project_lock::ProjectLock,
) -> miette::Result<()> {
    let nested = lock.is_nested();
    let token = lock.token();
    let start = move || {
        let control = opts.control.clone();
        let install = boxed_inner(opts, cwd, nested);
        control::scope(
            control,
            crate::runtime::scope(aube_scripts::scope(token, crate::dep_chain::scope(install))),
        )
    };
    if crate::dep_chain::is_inside_install() {
        own_stack::run(start).await
    } else {
        start().await
    }
}

/// The install, on the heap and compiled in this crate only.
///
/// An async function is compiled in every crate that polls it, so without this the binary
/// has the whole installer twice. Inline, the future overflowed a Tokio worker's stack.
fn boxed_inner(
    opts: InstallOptions,
    cwd: std::path::PathBuf,
    nested: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = miette::Result<()>> + Send>> {
    Box::pin(run_inner(opts, cwd, nested))
}

async fn run_inner(
    opts: InstallOptions,
    cwd: std::path::PathBuf,
    nested: bool,
) -> miette::Result<()> {
    opts.control.check_cancelled()?;
    aube_scripts::set_output_reporter(opts.control.script_output_reporter());
    let mode = opts.mode;
    let start = std::time::Instant::now();
    let mut phase_timings = InstallPhaseTimings::from_env();
    let _diag_sampler = aube_util::diag::spawn_concurrency_sampler().await;
    aube_util::diag::instant(aube_util::diag::Category::Install, "begin", None);
    let _diag_install = aube_util::diag::Span::new(aube_util::diag::Category::Install, "total");

    // A `--filter` that selects no project changes nothing, as in pnpm:
    // settled before the `--force` reset, the branch-lockfile merge and
    // every hook.
    if super::empty_selection_noop(&cwd, &opts.workspace_filter, "install")? {
        return Ok(());
    }
    let release_policy_moved = || {
        opts.revalidate_release_policy
            && crate::state::install_settings_changed_since_last_run(&cwd, &opts.cli_flags)
            && crate::state::release_policy_changed_since_last_run(&cwd, &opts.cli_flags)
    };
    // `--force` removes the state this compares with, so it is asked first.
    let release_policy_moved_before_force = opts.force && release_policy_moved();
    if !opts.dry_run {
        apply_force_state_reset(&cwd, &opts)?;
    }
    // The pnpmfiles this install runs. pnpm loads them before anything else, so a
    // lifecycle script can't add one, and a named one that is missing fails here.
    let pnpmfiles = opts.pnpmfiles(&cwd)?;
    let pnpmfile_paths = pnpmfiles.ordered();
    let pre_resolution_paths: &[std::path::PathBuf] = match opts.pre_resolution_hook_already_ran {
        true => &[],
        false => &pnpmfile_paths,
    };
    // pnpm calls `preResolution` on every install, before it decides
    // whether the lockfile is up to date — the hook is how a pnpmfile
    // observes (and logs) the lockfile it is about to resolve against.
    // The warm fast path reads neither the manifest nor the lockfile,
    // so it cannot hand the hook a truthful context; the only honest
    // way to keep the contract is to decline the fast path when a hook
    // is declared. Bounded to projects that opted into one — a pnpmfile
    // without `preResolution`, and every project without a pnpmfile at
    // all, keeps the fast path untouched.
    let pre_resolution_hook_declared =
        crate::pnpmfile::any_declares_hook(pre_resolution_paths, "preResolution").await;

    // The warm path historically tolerates workspace fields that cannot be
    // deserialized into the typed config as long as the raw settings needed
    // for freshness checks remain readable. Keep typed validation after the
    // fast-path gate so an already-current install retains that behavior.
    let files = crate::commands::FileSources::load(&cwd);
    let fast_path_workspace = aube_manifest::workspace::load_raw(&cwd).unwrap_or_default();
    let fast_path_settings_ctx =
        files.ctx(&fast_path_workspace, &opts.env_snapshot, &opts.cli_flags);

    // An argumentless `update` or a `dedupe` that runs the projects' hooks is a
    // full install to pnpm, which runs them even when nothing changed.
    let command_runs_project_hooks =
        matches!(opts.script_command, "update" | "dedupe") && !opts.skip_root_lifecycle && !nested;
    // `rebuild` links a tree whose state is current: another Node builds a
    // package on another path.
    let links_to_build = opts.source_scripts.is_some();
    let decline_fast_path = opts.dry_run
        || pre_resolution_hook_declared
        || command_runs_project_hooks
        || links_to_build;
    let fast_path_total = if decline_fast_path {
        None
    } else {
        let global_virtual_store =
            super::global_virtual_store_dir_with_ctx(&cwd, &fast_path_settings_ctx);
        // The project registry lives under the global virtual store, and every
        // project registers (see `link.rs`), so the lock is taken whenever a
        // registration may follow, not only when the store already exists.
        let gvs_lock = (global_virtual_store.exists() || opts.register_in_store)
            .then(|| super::gvs_registry::lock_for_install(&global_virtual_store))
            .transpose()?;
        let total = try_install_fast_path(&cwd, &opts, mode, modules_cache_sweep_is_default(&cwd))?;
        if total.is_some()
            && let Some(lock) = gvs_lock.as_ref()
        {
            let aube_dir = super::resolve_virtual_store_dir(&fast_path_settings_ctx, &cwd);
            // Register on the warm path too: this return is taken whenever
            // the state hashes are current — exactly the state of a project
            // installed by a pre-registry version — so without it the
            // documented repair ("run an install, then prune again") would
            // never register the projects it is written for. Under the lock,
            // which is load-bearing: an unlocked registration races a sweep
            // that has already read the registry and removes the entries it
            // is registering to protect (measured on an unlocked build: 22 of
            // 54 rounds left a broken `node_modules` with exit 0).
            if opts.register_in_store {
                super::gvs_registry::register_project(&global_virtual_store, &cwd, &aube_dir)
            } else {
                super::gvs_registry::register_fast_path_project(
                    lock,
                    &global_virtual_store,
                    &cwd,
                    &aube_dir,
                )
            }
            .wrap_err(
                "install is current, but failed to register it with the global virtual store",
            )?;
        }
        total
    };
    if let Some(total) = fast_path_total {
        emit_up_to_date(&cwd, &opts)?;
        control::complete(total);
        return Ok(());
    }
    // Only settings drift can require policy revalidation. A manifest edit,
    // missing node_modules, or other ordinary slow-path reason keeps normal
    // prefer-frozen lockfile reuse; the active-policy check happens after the
    // settings context is loaded below. Standalone aube leaves the opt-in off,
    // so it never pays this extra post-miss fingerprint.
    //
    // `settings_hash` also covers the raw workspace yaml, so it moves on any
    // catalog, overrides, or packageExtensions edit. Those cannot change the
    // age gate, and revalidation discards the lockfile (below), which
    // re-resolves the whole graph to newest-in-range. So the age policy itself
    // must have moved: a pick that was already admitted under an unchanged gate
    // only ever gets older, so it stays admissible and needs no revalidation.
    let release_policy_drift = release_policy_moved_before_force || release_policy_moved();

    // Full installs require typed workspace fields. Load the raw and typed
    // views together once the warm path has been ruled out, then use the same
    // raw map for all remaining setting resolution.
    let (ws_config_shared, raw_workspace) = aube_manifest::workspace::load_both(&cwd)
        .map_err(miette::Report::new)
        .wrap_err("failed to load workspace config")?;
    let settings_ctx = files.ctx(&raw_workspace, &opts.env_snapshot, &opts.cli_flags);

    // Yaml-only workspace roots (`pnpm-workspace.yaml` only, no root
    // `package.json`) install with a synthesized empty manifest so
    // every workspace member is installed without the root carrying
    // any deps or scripts itself. The synthesized manifest naturally
    // skips root lifecycle hooks, has no required-scripts to validate,
    // and threads through the rest of the pipeline as a manifest with
    // no direct deps would.
    let manifest_path = cwd.join("package.json");
    let (mut manifest, root_read) = if manifest_path.is_file() {
        let (manifest, read) = super::read_manifest(&manifest_path)
            .map_err(miette::Report::new)
            .wrap_err("failed to read package.json")?;
        (manifest, Some(read))
    } else {
        (aube_manifest::PackageJson::default(), None)
    };
    let project_name = manifest.name.as_deref().unwrap_or("(unnamed)");

    // Catalog discovery walks up for the workspace yaml and also pulls
    // from package.json's `workspaces.catalog` / `pnpm.catalog`, so
    // `aube install` run from a monorepo subpackage still sees the root
    // workspace's catalog. See `discover_catalogs` for the precedence
    // order.
    let workspace_catalogs = super::discover_catalogs_for_install(&cwd)?;
    let packument_cache_dir =
        super::resolved_cache_dir_with_ctx(&cwd, &settings_ctx).join("packuments-v1");
    let explicit_store_dir_override = has_explicit_store_dir_override(&opts.cli_flags);
    let dependency_policy = resolve_dependency_policy(&manifest, &settings_ctx)?;
    // Resolve the project's Node runtime before anything can spawn
    // node: the root `preinstall` hooks below must already run on the
    // switched runtime, and the virtual-store keys downstream fold
    // the node major in. The lockfile pin (when recorded) wins over
    // the manifest range, and `--offline` blocks runtime downloads
    // the same way it blocks registry fetches.
    let mut runtime_settings = crate::runtime::RuntimeSettings::from_ctx(&settings_ctx);
    if opts.network_mode == aube_registry::NetworkMode::Offline {
        runtime_settings.network = aube_runtime::NetworkMode::Offline;
    }
    let strict_store_integrity_setting = settings::resolve_strict_store_integrity(&settings_ctx);
    let lockfile_parse_options = aube_lockfile::ParseOptions {
        strict_store_integrity: strict_store_integrity_setting,
        plain_ranges: super::plain_ranges(&settings_ctx),
    };
    // An embedding host (mise, or a wrapper) can describe how Node is
    // invoked for lifecycle scripts. Seed it into the scoped runtime slot
    // before `ensure` runs — `ensure` returns early when the slot is set,
    // so aube skips its own runtime resolution and scripts invoke the
    // host's Node. A per-call runtime wins over the process-wide one.
    crate::runtime::seed_install_embedder_runtime(opts.embedder_runtime.as_ref());
    if !opts.dry_run {
        crate::runtime::ensure(
            &cwd,
            Some(&manifest),
            runtime_settings,
            crate::runtime::lockfile_node_pin(&cwd, &manifest, lockfile_parse_options).as_ref(),
        )
        .await?;
    }
    // A run inside one of the project's own scripts leaves them to the run that
    // started it. Starting them again here, as npm, pnpm, Yarn and Bun do, never
    // ends for a `postinstall` that installs, unless the script itself stops it.
    let scripts = super::LifecycleScripts::resolve(&settings_ctx).inside_project_script(nested);
    let source_scripts = match opts.source_scripts {
        Some(true) => super::LifecycleScripts::REQUESTED,
        Some(false) => super::LifecycleScripts::OFF,
        None => scripts,
    };
    if !scripts.ignored() || !source_scripts.ignored() {
        super::configure_script_settings(&cwd, &settings_ctx, Some(opts.script_command));
    }

    let layout::InstallLayoutConfig {
        modules_dir_name,
        aube_dir,
        lockfile_enabled,
        lockfile_kept,
        shared_workspace_lockfile,
        lockfile_only_effective,
        lockfile_include_tarball_url,
    } = layout::resolve_install_layout(
        &cwd,
        &settings_ctx,
        opts.lockfile_only,
        opts.strict_no_lockfile,
    )?;
    // CI freezes a lockfile somebody committed. The kept one follows `package.json`.
    let mode = match mode {
        FrozenMode::Frozen if lockfile_kept => FrozenMode::Prefer,
        mode => mode,
    };

    if !opts.dry_run {
        merge_branch_lockfiles_if_needed(
            &cwd,
            &manifest,
            &settings_ctx,
            lockfile_enabled && !lockfile_kept,
            opts.merge_git_branch_lockfiles,
        )?;
    }

    // Resolve the install-wide networking / integrity knobs once up
    // front so every downstream fetch site (the lockfile path, the
    // streaming-resolver path, and the forthcoming `aube fetch`
    // bridge) reads the same values. `network_concurrency_setting`
    // stays `Option<usize>` so each site can apply the dynamic
    // built-in fallback when the setting is absent.
    //
    // `sideEffectsCache` controls whether allowlisted dependency
    // lifecycle scripts can reuse a previously-cached post-build
    // package directory. It still respects aube's security model:
    // packages that are not allowed by BuildPolicy never run scripts
    // and never populate the side-effects cache.
    let network_concurrency_setting = resolve_network_concurrency(&settings_ctx);
    let link_concurrency_setting = resolve_link_concurrency(&settings_ctx);
    let verify_store_integrity_setting = resolve_verify_store_integrity(&settings_ctx);
    let strict_store_pkg_content_check_setting =
        resolve_strict_store_pkg_content_check(&settings_ctx);
    let side_effects_cache_setting = resolve_side_effects_cache(&settings_ctx);
    let side_effects_cache_readonly_setting = resolve_side_effects_cache_readonly(&settings_ctx);
    // `paranoid=true` forces unreviewed dep build scripts to error
    // instead of being silently skipped.
    let strict_dep_builds_setting = aube_settings::resolved::strict_dep_builds(&settings_ctx)
        || aube_settings::resolved::paranoid(&settings_ctx);
    warn_accepted_noop_install_settings(&settings_ctx);
    // `dlxCacheMaxAge` has no consumer yet (aube `dlx` uses a
    // tempdir per invocation) but resolving it here keeps the value
    // exercised through the same `ResolveCtx` the rest of the install
    // uses, so a future persistent-dlx-cache change can pick it up
    // without revisiting the resolver wiring.
    let _ = aube_settings::resolved::dlx_cache_max_age(&settings_ctx);
    tracing::debug!(
        "settings: network-concurrency={:?}, link-concurrency={:?}, verify-store-integrity={}, strict-store-pkg-content-check={}, side-effects-cache={}, side-effects-cache-readonly={}, strict-dep-builds={}",
        network_concurrency_setting,
        link_concurrency_setting,
        verify_store_integrity_setting,
        strict_store_pkg_content_check_setting,
        side_effects_cache_setting,
        side_effects_cache_readonly_setting,
        strict_dep_builds_setting,
    );

    // Resolve once for the whole install: both the fetch phase's
    // `AlreadyLinked` fast path and the linker's `aube_dir_entry_name`
    // need to encode `dep_path` into the same `.aube/<name>` filename.
    // Pinning the value here and threading it through both call sites
    // keeps them in lockstep, and the same resolved cap is re-read by
    // `aube list` / `aube why` / `aube patch` / `aube rebuild` so the
    // read-side encoding agrees with what the linker actually wrote.
    let virtual_store_dir_max_length = super::resolve_virtual_store_dir_max_length(&settings_ctx);

    let workspace_plan =
        discover_workspace_plan(&cwd, &manifest, &settings_ctx, &opts.workspace_filter)?;
    let workspace_packages = workspace_plan.workspace_packages;
    let has_workspace = workspace_plan.has_workspace;
    let is_workspace_project = workspace_plan.is_workspace_project;
    let link_all_workspace_importers = workspace_plan.link_all_workspace_importers;
    let mut manifests = workspace_plan.manifests;
    let mut manifest_reads = workspace_plan.manifest_reads;
    manifest_reads.extend(root_read.map(|read| (".".to_string(), read)));
    let left_out = workspace_plan.left_out;
    let members = workspace_plan.members;
    let ws_dirs: BTreeMap<String, std::path::PathBuf> = members
        .iter()
        .map(|(name, it)| (name.to_string(), importer_project_dir(&cwd, &it.importer)))
        .collect();
    let lifecycle_manifests = workspace_plan.lifecycle_manifests;
    let default_trust_enabled = aube_settings::resolved::default_trust(&settings_ctx);
    // The setting's env and `.npmrc` sources, not only the CLI flag, decide
    // the policy: they already route the install off the fast path
    // (`startup.rs`), and a policy that ignored them refused the builds the
    // user had allowed.
    let dangerously_allow_all_builds = opts.dangerously_allow_all_builds
        || aube_settings::resolved::dangerously_allow_all_builds(&settings_ctx);
    // Importer keys whose per-project lockfiles a filtered install may
    // (re)write. `None` for an unfiltered install (write every importer).
    // Computed once and shared by the `--lockfile-only` short-circuit, the
    // streaming-install write and every graph this install links: a hook or a
    // written lockfile can change the answer of a filter that asks git.
    let per_project_write_selection =
        per_project_write_selection(&cwd, &workspace_packages, &opts.workspace_filter)?;
    let linked_projects = |relinked_importers: &std::collections::BTreeSet<String>| {
        workspace::linked_workspace_selection(
            per_project_write_selection.as_ref(),
            !has_workspace || link_all_workspace_importers,
            relinked_importers,
        )
    };
    let old_tree = if opts.clean {
        let importers = manifests.iter().map(|(importer, _)| importer.as_str());
        let root = std::collections::BTreeSet::from([".".to_string()]);
        let selected = match per_project_write_selection.as_ref() {
            None if has_workspace && !link_all_workspace_importers => Some(&root),
            selected => selected,
        };
        OldTree::find(&cwd, &modules_dir_name, &aube_dir, importers, selected)?
    } else {
        OldTree::default()
    };
    let (build_policy, policy_warnings) =
        if let Some(override_policy) = opts.build_policy_override.as_deref() {
            (override_policy.clone(), Vec::new())
        } else {
            let (mut build_policy, policy_warnings) = build_policy_from_manifest_sources(
                lifecycle_manifests
                    .iter()
                    .map(|(_, manifest)| manifest)
                    .chain(&enclosing_manifests(&cwd)?),
                &ws_config_shared,
                dangerously_allow_all_builds,
            );
            if let Some(inherited) = opts.inherited_build_policy.as_deref() {
                build_policy.merge(inherited);
            }
            (build_policy, policy_warnings)
        };
    let inherited_build_policy_for_git_prepare = Some(std::sync::Arc::new(build_policy.clone()));

    // pnpm's root-only pre-resolution hook. Unlike the ordinary
    // `preinstall` lifecycle below, this runs exactly once from the
    // lockfile/workspace root and never fans out to member manifests.
    // The warm fast path returned above, so an already-current repeat
    // install naturally skips it. An install that leaves devDependencies
    // out skips it too (pnpm's `installRunsDevPreinstall`).
    if opts.run_dev_preinstall
        && !opts.dep_selection.prod_only()
        && opts.project_stages != ProjectStages::Npm
    {
        run_dev_preinstall(scripts, &cwd, opts.dry_run, lockfile_only_effective, None).await?;
    }

    // 1b. The root project's `preinstall`, before anything is resolved or
    //     linked, so a guard such as `npx only-allow pnpm` can still stop
    //     the install. Every other project stage — a workspace member's
    //     `preinstall` included — runs after linking (finalize step 7b),
    //     which is where pnpm runs them.
    let project_hook_importers = project_hook_importers(
        &lifecycle_manifests,
        opts.lifecycle_importers.as_ref(),
        per_project_write_selection.as_ref(),
    );
    let early_root = project_hook_importers
        .iter()
        .find(|(importer_path, _)| importer_path == ".")
        .filter(|_| {
            !opts.dry_run
                && scripts.project_hooks()
                && !lockfile_only_effective
                && !opts.skip_root_lifecycle
                && !opts.root_preinstall_already_ran
                && !aube_settings::resolved::virtual_store_only(&settings_ctx)
        });
    let root_preinstall_ran_early = early_root.is_some() || opts.root_preinstall_already_ran;
    if let Some((_, root_manifest)) = early_root {
        let phase_start = std::time::Instant::now();
        run_importer_lifecycle(
            scripts,
            &cwd,
            &cwd,
            ".",
            &modules_dir_name,
            root_manifest,
            aube_scripts::LifecycleHook::PreInstall,
        )
        .await?;
        phase_timings.record("root_preinstall", phase_start.elapsed());
    }
    // Progress UI. `None` on non-TTY stderr, in text mode (e.g. `-v`), or
    // when progress output is otherwise disabled. A normal install produces
    // *no* output other than the bar itself — everything else is tracing at
    // debug level, visible with `aube -v install`. Must be constructed after
    // any lifecycle script that writes to stderr.
    control::check_cancelled()?;
    let prog = InstallProgress::try_new();
    let prog_ref = prog.as_ref();

    let stays = || {
        let is_there = settings::detect_aube_dir_gvs_mode(&aube_dir) == Some(false);
        (opts.stays_in_project && is_there).then_some(false)
    };
    let use_global_virtual_store_override =
        gvs::resolve_global_virtual_store_override(&settings_ctx, &manifests).or_else(stays);

    // Remember which lockfile format the project currently uses so
    // every downstream write site (the `--lockfile-only` short-circuit
    // below *and* the re-resolve branch further down) can preserve it
    // instead of quietly converting the project to another filename.
    // Declaration-aware: when no lockfile exists yet but package.json
    // declares a package manager, the declared tool's format is the
    // write target (pin-over-inference), and a declaration that
    // contradicts the on-disk lockfiles — or several tools' lockfiles
    // with no declaration — fails the install here with a structured
    // error before anything is resolved or written. Must happen before
    // the `--lockfile-only` block so that path doesn't bypass the
    // format-preserving write logic. Skipped without any lockfile, since
    // nothing is written then (see below).
    let source_kind_before = if lockfile_enabled {
        crate::commands::resolve_lockfile_kind_for_write(&cwd)?
    } else {
        None
    };
    let write_kind =
        source_kind_before.unwrap_or_else(|| super::default_lockfile_kind(&settings_ctx));
    let member_lockfiles = !shared_workspace_lockfile && has_workspace;
    let lockfile_projects = if member_lockfiles {
        let projects = manifests.iter();
        projects
            .map(|(importer, _)| importer_project_dir(&cwd, importer))
            .collect()
    } else {
        vec![cwd.clone()]
    };
    if !lockfile_kept && !opts.dry_run && mode != FrozenMode::Frozen {
        for project in &lockfile_projects {
            crate::state::restore_kept_lockfile(project, write_kind, &settings_ctx)
                .into_diagnostic()
                .wrap_err("failed to write lockfile")?;
        }
    }
    // Once `legacy-peer-deps` is switched, npm's next install takes the peers out of its
    // lockfile or adds them. A frozen one leaves the file as it is.
    let without_peers = aube_util::engine_context().legacy_peer_deps;
    let lockfile_before = cwd.join(write_kind.filename());
    let peers_switched = lockfile_enabled
        && write_kind.is_npm()
        && match without_peers {
            true => aube_lockfile::npm::marks_peers(&lockfile_before),
            false => {
                aube_lockfile::on_disk(&lockfile_before).exists()
                    && crate::state::read_state_legacy_peer_deps(&cwd)
            }
        };
    let peers_unlocked = peers_switched && !without_peers;
    let rewrite_lockfile = opts.rewrite_lockfile || peers_switched;
    let mode = match mode {
        FrozenMode::Prefer if peers_switched => FrozenMode::Fix,
        mode => mode,
    };
    let optional_filter =
        settings::optional_filter(&manifest, &ws_config_shared, &settings_ctx, write_kind);

    // Hand any parseable lockfile to the resolver as `existing` so
    // unchanged specs reuse their already-pinned versions and only
    // entries whose spec actually drifted get re-resolved. Without
    // this, `aube install` after any manifest edit re-resolves every
    // transitive against the latest packument and silently bumps
    // versions that the previous lockfile had pinned (e.g.
    // `electron-to-chromium@1.5.344` → `1.5.343`), which is the
    // opposite of what pnpm/bun's default `install` does.
    //
    // Every mode but Frozen: `--no-frozen-lockfile`, `--force` and
    // `preferFrozenLockfile: false` resolve (see `resolve::Reuse` for pnpm's
    // exceptions), and keep the locked versions. `update` is what upgrades. Frozen
    // takes the lockfile as it is and never calls the resolver, except where
    // only the lockfile is wanted.
    //
    // We parse once and keep both the graph and its kind so the
    // `--lockfile-only` block below can reuse the same result for its
    // freshness check instead of re-reading + re-parsing the same file.
    //
    // A real parse error stops the install, so a corrupt lockfile is never
    // taken for none and re-resolved in silence. `No` is the way out of one: it
    // warns and starts over, as pnpm does for each of its spellings. `NotFound`
    // just means the lockfile is absent, which the downstream arms handle.
    let reads_lockfile =
        lockfile_enabled && (mode != FrozenMode::Frozen || lockfile_only_effective || opts.dry_run);
    let resolve::PreParsedLockfile {
        parsed: lockfile_pre_parse,
        conflicted: mut lockfile_conflicted,
        ..
    } = if reads_lockfile {
        resolve::pre_parse_lockfile(mode, &cwd, &manifest, lockfile_parse_options)?.warn()
    } else {
        Default::default()
    };
    // Under `sharedWorkspaceLockfile=false` the root lockfile holds only the
    // `.` importer. Fold every member's own lockfile in before the drift
    // check and the resolver hint read it: a root-only graph is stale against
    // every member manifest, so each install re-resolved the members from
    // scratch and dropped their locked versions.
    let mut lockfile_pre_parse = if member_lockfiles && reads_lockfile {
        // A member left out for a config mismatch keeps the graph stale. One that this
        // install doesn't write can have a lockfile that can't be read.
        let options = lockfile_parse_options;
        let lenient = workspace::lenient_reader(&cwd, options);
        let writes = |importer: &str| {
            let selected = per_project_write_selection.as_ref();
            selected.is_none_or(|selected| selected.contains(importer))
        };
        let read = |importer: &str, manifest: &_| {
            if !writes(importer) {
                return lenient(importer, manifest);
            }
            let read = pre_parse_member_lockfile(mode, &cwd, importer, manifest, options)?.warn();
            lockfile_conflicted |= read.conflicted;
            Ok(read.parsed.map(|(graph, _)| graph))
        };
        fold_member_lockfiles(lockfile_pre_parse, write_kind, &manifests, read)?.0
    } else {
        lockfile_pre_parse
    };
    if let Some((graph, _)) = &mut lockfile_pre_parse {
        complete_commits(&build_policy, graph);
    }
    // An embedder may require active release-age policy to be re-applied when
    // this install has already missed the unchanged-tree fast path. Prefer mode
    // then takes a fresh-metadata resolver path; explicit Frozen remains
    // lockfile-as-truth.
    let locked_policy = if opts.locked_versions_checked {
        LockedPolicy::Trusted
    } else {
        LockedPolicy::resolve(&settings_ctx)?
    };
    let revalidate_release_policy = release_policy_drift
        && !locked_policy.keeps_versions()
        && opts
            .minimum_release_age_override
            .unwrap_or_else(|| aube_settings::resolved::minimum_release_age(&settings_ctx))
            > 0;
    let project_extensions =
        resolve::ProjectExtensions::load(&manifest, &settings_ctx, &dependency_policy);
    // The `pnpmfileChecksum` a reused pnpm lockfile must record: the same
    // files and the same function the write path stamps with, so a lockfile
    // this install writes reads back fresh.
    let pnpmfile_checksum = pnpmfiles.lockfile_checksum().await?;

    // `preResolution` runs here — once, on every install, before any
    // branch on frozen mode or lockfile freshness, which is where pnpm
    // calls it (`mutateModules` fires the hook before `tryFrozenInstall`).
    // Every downstream path is covered from this one site: the
    // `--lockfile-only` / `--dry-run` short-circuit below, the
    // lockfile-reuse arm, and the cold resolve.
    //
    // The hook is handed the lockfile as it is ON DISK. `lockfile_pre_parse`
    // is deliberately `None` under `--frozen-lockfile`, which resolves
    // nothing, but `wantedLockfile` is the file, not the subset the resolver
    // is willing to reuse, so parse for the hook when one is declared and
    // nothing has been parsed yet. Under `lockfile=false` that is the kept one,
    // as pnpm falls back to its own record in `node_modules`.
    {
        let hook_lockfile =
            if pre_resolution_hook_declared && lockfile_enabled && lockfile_pre_parse.is_none() {
                aube_lockfile::parse_lockfile_with_kind_and_options(
                    &cwd,
                    &manifest,
                    lockfile_parse_options,
                )
                .ok()
                .map(|(g, _)| g)
            } else {
                None
            };
        let importer_ids: Vec<String> = manifests.iter().map(|(path, _)| path.clone()).collect();
        super::run_pnpmfile_pre_resolution(
            pre_resolution_paths,
            &cwd,
            &opts.cli_flags,
            lockfile_pre_parse
                .as_ref()
                .map(|(g, _)| g)
                .or(hook_lockfile.as_ref()),
            &manifest,
            &importer_ids,
        )
        .await?;
    }

    let mut reuse = resolve::Reuse::of(&opts, &settings_ctx, lockfile_pre_parse.as_ref());
    // A hook that takes or gives the resolved lockfile needs a resolve.
    if member_lockfiles
        || pre_resolution_hook_declared
        || reuse.edits.is_some()
            && crate::pnpmfile::any_declares_hook(&pnpmfile_paths, "afterAllResolved").await
    {
        reuse.edits = None;
    }
    let compares_lockfile = lockfile_enabled
        && match mode {
            FrozenMode::Frozen => true,
            FrozenMode::Prefer => lockfile_pre_parse.is_some(),
            FrozenMode::No | FrozenMode::Fix => reuse.keeps_current || reuse.edits.is_some(),
        };
    let mut read_package = crate::pnpmfile::ReadPackage::default();
    let mut rewritten_manifests = None;
    if compares_lockfile {
        read_package = pnpmfiles.read_package(&cwd).await?;
        let hook = read_package.hook.as_mut();
        rewritten_manifests = aube_resolver::rewrite_projects(&manifests, &dependency_policy, hook)
            .await
            .map_err(miette::Report::new)?;
    }
    let declared_manifests = rewritten_manifests.as_deref().unwrap_or(&manifests);
    if rewritten_manifests.is_some()
        && let Some((graph, _)) = &mut lockfile_pre_parse
    {
        let projects = aube_lockfile::Projects {
            root: &cwd,
            manifests: declared_manifests,
            read: &|path| aube_manifest::PackageJson::from_path(path).ok(),
        };
        graph.restore_excluded_links(projects, lockfile_parse_options.plain_ranges);
    }
    let resolve_start = resolve::ResolveStart::new(
        lockfile_pre_parse.as_ref(),
        mode,
        revalidate_release_policy,
        project_extensions.as_ref(),
        &pnpmfile_checksum,
        &settings::recorded_settings(&settings_ctx),
    );

    let resolver_for = |kind| {
        let client = make_client(&cwd).with_network_mode(opts.network_mode);
        let client = client.with_quick_retries(0);
        let inputs = ResolverConfigInputs {
            settings_ctx: &settings_ctx,
            workspace_config: &ws_config_shared,
            workspace_catalogs: &workspace_catalogs,
            minimum_release_age_override: opts.minimum_release_age_override,
            target_lockfile_kind: Some(kind),
            dependency_policy: dependency_policy.clone(),
            cache_full_packuments: true,
        };
        let resolver = aube_resolver::Resolver::new(std::sync::Arc::new(client));
        configure_resolver(resolver, &cwd, &manifest, inputs, None)
    };
    let missing_optionals = resolve::MissingOptionals {
        manifests: &manifests,
        members: &members,
        network_mode: opts.network_mode,
        resolver_for: &resolver_for,
        is_unanswered: Default::default(),
    };
    let needs_optionals = !opts.dep_selection.skip_optional();

    // `--lockfile-only` short-circuit. Resolves (or reuses a fresh
    // lockfile), writes the new lockfile, and exits before any tarball
    // fetch / link / lifecycle work. `enableModulesDir=false` follows the
    // same short-circuit so projects that persistently disable node_modules
    // materialization share the exact same control flow. `--dry-run` reuses
    // the resolve and report path without writing the lockfile. A frozen run
    // of any of them checks the lockfile like an install and stops there. The
    // frozen default of CI has no say over `--lockfile-only`
    // (`FrozenMode::default_for_env`), nor over a dry run.
    if lockfile_only_effective || opts.dry_run {
        let mut vetted = None;
        if matches!(mode, FrozenMode::Frozen) && (opts.strict_no_lockfile || !opts.dry_run) {
            match resolve::select_lockfile_result(resolve::SelectLockfileInput {
                lockfile_enabled,
                mode,
                reuse,
                cwd: &cwd,
                manifest: &manifest,
                parse_options: lockfile_parse_options,
                manifests: declared_manifests,
                read_package: read_package.hook.as_mut(),
                ws_config: &ws_config_shared,
                workspace_catalogs: &workspace_catalogs,
                is_workspace_project,
                write_kind,
                lockfile_pre_parse: lockfile_pre_parse.as_ref(),
                lockfile_conflicted,
                revalidate_release_policy,
                project_extensions: project_extensions.as_ref(),
                pnpmfile_checksum: &pnpmfile_checksum,
                dependency_policy: &dependency_policy,
                member_lockfiles,
                install_selection: &|graph| {
                    let scope = LinkScope {
                        optional_filter: &optional_filter,
                        projects: linked_projects(&workspace::relinked_importers(
                            &cwd,
                            link::resolve_node_linker(&settings_ctx)?,
                            &manifests,
                        )),
                        legacy_peers: None,
                        database_peers: None,
                        optional_peer_hoist: None,
                    };
                    Ok(selected_for_install(
                        &cwd,
                        &workspace_packages,
                        graph,
                        &opts,
                        &scope,
                    ))
                },
                allowed_sources: optional_filter.sources,
                strict_no_lockfile: opts.strict_no_lockfile,
                read_manifest: &|path: &std::path::Path| {
                    aube_manifest::PackageJson::from_path(path).ok()
                },
                recorded_settings: &settings::recorded_settings(&settings_ctx),
                missing_optionals: &missing_optionals,
            })
            .await?
            {
                Ok(selected) => {
                    super::refuse_misplaced_packages(&cwd, &selected.graph, opts.network_mode)
                        .await?;
                    if needs_optionals {
                        missing_optionals.check_frozen(&selected).await?;
                    }
                    vetted = Some((selected.graph, selected.kind));
                }
                Err(aube_lockfile::Error::NotFound(_)) if !opts.strict_no_lockfile => {}
                Err(aube_lockfile::Error::NotFound(_)) => {
                    return Err(no_lockfile_error(&cwd, write_kind));
                }
                Err(e) => {
                    return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile");
                }
            }
        }
        if !opts.dry_run {
            let installed = Default::default();
            let lockfile = lockfile_pre_parse.as_ref();
            let lockfile = lockfile.map(|(graph, kind)| (graph, *kind));
            resolve::warn_unlinked_members(&installed, lockfile, false);
            if let Some((graph, kind)) = lockfile {
                let replaced = resolve::replaced_members(&cwd, graph, kind, declared_manifests)?;
                warn_replaced_members(kind, &replaced);
            }
        }
        resolve::run_lockfile_only(resolve::LockfileOnlyInput {
            rewrite_lockfile,
            peers_unlocked,
            picks: &opts.picks,
            placements: &opts.placements,
            cwd: &cwd,
            mode,
            reuse,
            manifest: &manifest,
            manifests: &manifests,
            declared_manifests,
            read_package: read_package.hook.as_mut(),
            per_project_write_selection: per_project_write_selection.as_ref(),
            ws_config: &ws_config_shared,
            workspace_catalogs: &workspace_catalogs,
            settings_ctx: &settings_ctx,
            dependency_policy: &dependency_policy,
            lockfile_pre_parse: vetted.as_ref().or(lockfile_pre_parse.as_ref()),
            vetted: vetted.is_some(),
            lockfile_conflicted,
            revalidate_release_policy,
            locked_policy: &locked_policy,
            start: resolve_start,
            write_kind,
            lockfile_enabled,
            lockfile_include_tarball_url,
            shared_workspace_lockfile,
            has_workspace,
            is_workspace_project,
            pnpmfiles: &pnpmfiles,
            pnpmfile_checksum: &pnpmfile_checksum,
            network_mode: opts.network_mode,
            minimum_release_age_override: opts.minimum_release_age_override,
            members: &members,
            missing_optionals: &missing_optionals,
            write_lockfile: !opts.dry_run,
            peer_check: opts.peer_check,
            prog_ref,
        })
        .await?;
        read_package.finish().await;
        return Ok(());
    }

    let requested_gvs = gvs::planned_global_virtual_store(use_global_virtual_store_override);
    // The mode-change check must compare the existing `.aube/` tree against
    // what the linker will *actually* write, not the raw requested mode:
    // the linker forces per-project materialization when the hidden hoist
    // tree is on (`hoist=true`, the default) or the layout is `hoisted`.
    // Predicting the raw request instead made every non-fast-path
    // install on a default project see a spurious `disabled → enabled`
    // transition and wipe `node_modules` (issue #71). `resolve_node_linker`
    // is the same resolver the link phase uses, so the two stay in lockstep.
    let requested_node_linker = link::resolve_node_linker(&settings_ctx)?;
    let resolved_hoist = aube_settings::resolved::hoist(&settings_ctx);
    // `hoist_explicit` is `Some` only when hoist was set at some tier above the
    // built-in default (embedder defaults COUNT); under the
    // `gvs_over_default_hoist` profile only an explicit `hoist=true` vetoes the
    // shared store.
    let hoist_explicit = aube_settings::resolved::hoist_explicit(&settings_ctx);
    // An explicit `enableGlobalVirtualStore=true` alongside a layout that
    // structurally excludes the shared store (explicit `hoist=true`, or
    // `node-linker=hoisted`) is contradictory. The old coupling dropped the
    // shared-store request SILENTLY; reject it loudly at the config boundary.
    gvs::reject_gvs_layout_contradiction(
        aube_settings::resolved::enable_global_virtual_store(&settings_ctx),
        hoist_explicit,
        requested_node_linker,
    )?;
    // Resolve the (symlink-vs-disk × hidden-tree) materialization once, soundly:
    // the illegal shared-store-with-hidden-tree state is unrepresentable. Feeds
    // the mode-change reset, the prewarm, the link phase and everything finalize
    // records, so all act on the same values (issue #71 lockstep). The request
    // (`requested_gvs`) is not passed on: a record of it describes a layout the
    // linker may not have built.
    let materialize = |gvs: bool, node_linker| {
        gvs::Materialization::resolve(
            aube_util::embedder().gvs_over_default_hoist,
            gvs,
            resolved_hoist,
            hoist_explicit,
            node_linker,
        )
    };
    let requested = materialize(requested_gvs, requested_node_linker);
    let gvs::Layout {
        node_linker: resolved_node_linker,
        shared_store,
    } = gvs::Layout {
        node_linker: requested_node_linker,
        shared_store: requested.uses_shared_store(),
    }
    .fit_to_drive(
        &cwd.join(&modules_dir_name),
        &aube_dir,
        &super::global_virtual_store_dir_with_ctx(&cwd, &settings_ctx),
        &settings_ctx,
    )?;
    let materialization = materialize(shared_store, resolved_node_linker);
    let effective_gvs = materialization.uses_shared_store();
    let legacy_peer_deps = aube_util::engine_context().legacy_peer_deps;
    let removes_outdated_entries =
        link::removes_outdated_entries(&settings_ctx, resolved_node_linker, &opts);
    // `effective_gvs`, not the raw `requested_gvs`: the callee only compares its
    // argument against the on-disk tree, so passing the raw request is what
    // produced the spurious `disabled → enabled` wipe (#71). The reset itself
    // waits until just before the link phase (#841).
    let cleans_store = old_tree.holds(&aube_dir);
    let pending_mode_reset = if cleans_store {
        None
    } else {
        gvs::PendingModeReset::detect(
            &cwd,
            &aube_dir,
            &modules_dir_name,
            effective_gvs,
            &settings_ctx,
        )
    };
    let store_goes = cleans_store || pending_mode_reset.is_some();
    let mut relinked_importers =
        workspace::relinked_importers(&cwd, resolved_node_linker, &manifests);
    if pending_mode_reset.is_some() {
        // The links of every member lead to packages that go.
        let has_links = |importer: &&String| {
            importer_project_dir(&cwd, importer)
                .join(&modules_dir_name)
                .is_dir()
        };
        let importers = manifests.iter().map(|(importer, _)| importer);
        relinked_importers.extend(importers.filter(has_links).cloned());
    }
    // A member relinked from this resolution gets its lockfile rewritten to
    // match, or the next `prune` would read the old one.
    let lockfile_write_selection = per_project_write_selection.as_ref().map(|selected| {
        let mut write = selected.clone();
        write.extend(relinked_importers.iter().filter(|i| *i != ".").cloned());
        write
    });
    if per_project_write_selection
        .as_ref()
        .is_some_and(|selected| selected.is_empty())
    {
        return Err(miette!(
            "{}: filter {:?} did not match any workspace package",
            aube_util::cmd("install"),
            opts.workspace_filter
        ));
    }
    let link_scope = LinkScope {
        optional_filter: &optional_filter,
        projects: linked_projects(&relinked_importers),
        legacy_peers: (legacy_peer_deps
            && resolved_node_linker == aube_linker::NodeLinker::Isolated)
            .then(|| manifests.clone()),
        database_peers: settings::resolve_database_peers(
            &settings_ctx,
            resolved_node_linker,
            &dependency_policy,
        ),
        // npm's own tree has shown them everything there is to find.
        optional_peer_hoist: (effective_gvs && resolved_hoist && !legacy_peer_deps).then(|| {
            aube_linker::NamePatterns::new(&aube_settings::resolved::hoist_pattern(&settings_ctx))
        }),
    };
    // The flat layout has no store in the project to fill ahead of the link phase.
    let skip_prewarm = store_goes || resolved_node_linker == aube_linker::NodeLinker::Hoisted;

    // The fetch-pipelined materializer (`spawn_gvs_prewarm`) must target the
    // SAME virtual store the link phase reads from, or its work is wasted and
    // the materialize re-runs serially in `link_all`. Under the default
    // isolated layout (`hoist=true`) `link_all` materializes per-project, so
    // the prewarm must too; the raw, hoist-unaware override sent it to the
    // shared global store instead. See `prewarm_global_virtual_store_override`.
    let prewarm_gvs_override = gvs::prewarm_global_virtual_store_override(
        resolved_node_linker,
        effective_gvs,
        use_global_virtual_store_override,
    );

    // 3. Parse or resolve lockfile, streaming tarball fetches during resolution
    let phase_start = std::time::Instant::now();
    let store = std::sync::Arc::new(super::open_store_with_ctx(&cwd, &settings_ctx)?);
    store.set_project_copies({
        let (cwd, aube_dir) = (cwd.clone(), aube_dir.clone());
        let modules_dir_name = modules_dir_name.clone();
        move || {
            let placed = crate::state::read_hoisted_placements(&cwd, &modules_dir_name);
            let hoisted = placed
                .iter()
                .flat_map(|placed| placed.iter())
                .map(|(key, dir)| {
                    let name = aube_lockfile::dep_path_filename::dep_path_to_filename(
                        key,
                        virtual_store_dir_max_length,
                    );
                    (name, dir.to_path_buf())
                });
            aube_store::entries_in(&aube_dir).chain(hoisted).collect()
        }
    });
    // `patch-package` changes the files of an installed package, which are the store's
    // own where they are hard links.
    if opts.force {
        store.suspect_all();
    } else {
        store.suspect(crate::patch_package::patched_packages(&cwd, &manifests));
    }
    let tree_record = crate::state::tree_record(&cwd);
    if opts.force || tree_record == crate::state::TreeRecord::Damaged {
        store.replace_project_copies();
    }
    // A link to a package says nothing of its files, so without a record of an install that
    // finished, each package is looked for in the store.
    let trusts_links = tree_record == crate::state::TreeRecord::Readable;
    let _gvs_lock = requested_gvs
        .then(|| super::gvs_registry::lock_for_install(&store.virtual_store_dir()))
        .transpose()?;
    // Pre-create all 256 two-char shard directories in the CAS root.
    // `import_bytes` is called once per stored file (~7.5k for a medium
    // install) and previously did `mkdirp(parent)` per call — a stat
    // syscall that was the #1 hotspot in a dtrace/fs_usage profile.
    // With the shard tree pre-created, every `import_bytes` skips the
    // mkdirp entirely and lets its `create_new` open handle the
    // existence check atomically. Best-effort: a failure here is not
    // fatal because `import_bytes` retains the slow-path mkdirp
    // fallback when shards are missing.
    if let Err(e) = store.ensure_shards_exist() {
        tracing::debug!("ensure_shards_exist failed (slow path will cover): {e}");
    }
    // Fast-path gate: take an exclusive `try_lock` on
    // `<store>/v1/.install.lock`. If we get it, no other aube install is
    // running against this store right now, so the CAS write path can
    // skip the tempfile + persist_noclobber dance and write straight to
    // the final content-addressed path (`Store::enable_fast_path`). The
    // `Store` takes ownership of the guard so blocking imports retain it
    // even if their Tokio parent is aborted during error unwinding.
    // Contention falls back to the safe tempfile path — concurrent
    // installers still proceed, just at the existing speed.
    //
    // Linux normally uses atomic O_TMPFILE+linkat, but direct writes save
    // the anonymous-file publication syscall while this lock excludes other
    // aube writers.
    {
        let lock_dir = store
            .root()
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| store.root().to_path_buf());
        let _ = std::fs::create_dir_all(&lock_dir);
        let lock_path = lock_dir.join(".install.lock");
        match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => match file.try_lock() {
                Ok(()) => {
                    store.enable_fast_path(file);
                    tracing::debug!("CAS fast path enabled (exclusive store lock acquired)");
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    tracing::debug!(
                        "another aube install is using this store; staying on tempfile path"
                    );
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    tracing::debug!("store lock probe failed ({e}); staying on tempfile path");
                }
            },
            Err(e) => {
                tracing::debug!(
                    "could not open store lock at {} ({e}); staying on tempfile path",
                    lock_path.display()
                );
            }
        }
    };

    // Hold the sweep lock SHARED for the rest of this install, on every
    // platform. It has to be taken HERE and not at the link phase: the GVS
    // prewarm materializer runs during FETCH and already publishes entries
    // under their final names, so a lock taken later would leave the long
    // phase unsynchronized and a concurrent `store prune` would delete those
    // entries as unreachable. See `Store::lock_for_link`.
    let _sweep_guard = store.lock_for_link_with(|| {
        // Say so before blocking. A silent wait is reported as install time
        // afterwards, so the user reads a 24-second stall as nub being slow.
        eprintln!("Waiting for a store prune to finish...");
    });

    // What the drift check and the resolver read of each directory an npm
    // lockfile links: the state records the read the lockfile was made from.
    let drift_reads = crate::state::ManifestLog::default();
    let resolver_reads = crate::state::ManifestLog::default();
    let read_for_drift = |path: &std::path::Path| drift_reads.read(path);
    let mut lockfile_result = resolve::select_lockfile_result(resolve::SelectLockfileInput {
        lockfile_enabled,
        mode,
        reuse,
        cwd: &cwd,
        manifest: &manifest,
        parse_options: lockfile_parse_options,
        manifests: declared_manifests,
        read_package: read_package.hook.as_mut(),
        ws_config: &ws_config_shared,
        workspace_catalogs: &workspace_catalogs,
        is_workspace_project,
        write_kind,
        lockfile_pre_parse: lockfile_pre_parse.as_ref(),
        lockfile_conflicted,
        revalidate_release_policy,
        project_extensions: project_extensions.as_ref(),
        pnpmfile_checksum: &pnpmfile_checksum,
        dependency_policy: &dependency_policy,
        member_lockfiles,
        install_selection: &|graph| {
            Ok(selected_for_install(
                &cwd,
                &workspace_packages,
                graph,
                &opts,
                &link_scope,
            ))
        },
        allowed_sources: optional_filter.sources,
        strict_no_lockfile: opts.strict_no_lockfile,
        read_manifest: &read_for_drift,
        recorded_settings: &settings::recorded_settings(&settings_ctx),
        missing_optionals: &missing_optionals,
    })
    .await?;
    read_package.finish().await;
    let mut edited = None;
    if let Ok(selected) = &mut lockfile_result {
        complete_commits(&build_policy, &mut selected.graph);
        edited = selected.edited.take();
    }
    if mode == FrozenMode::Frozen
        && let Ok(selected) = &mut lockfile_result
    {
        super::refuse_misplaced_packages(&cwd, &selected.graph, opts.network_mode).await?;
        if needs_optionals {
            selected.behind |= missing_optionals.check_frozen(selected).await?;
        }
    }
    let selected = lockfile_result.as_ref().ok();
    if let Some(selected) = selected {
        let policy = &dependency_policy;
        resolve::refuse_exotic_subdeps(&selected.graph, &manifests, policy, &settings_ctx)?;
    }
    resolve::warn_unlinked_members(
        &crate::state::members_installed_as_packages(&cwd),
        selected
            .map(|selected| (&selected.graph, selected.kind))
            .or(lockfile_pre_parse
                .as_ref()
                .map(|(graph, kind)| (graph, *kind))),
        mode == FrozenMode::Frozen,
    );
    if let Some((graph, kind)) = &lockfile_pre_parse {
        let replaced = resolve::replaced_members(&cwd, graph, *kind, declared_manifests)?;
        warn_replaced_members(*kind, &replaced);
    }
    let is_unanswered = missing_optionals.is_unanswered.into_inner();
    let mut lockfile_behind =
        selected.is_some_and(|selected| selected.behind || peers_switched || is_unanswered);

    // Deprecation messages from freshly-resolved packages. Only the
    // no-lockfile branch below populates this; the lockfile-reuse branch
    // has no packument in hand. Rendered right before the install summary
    // once `filter_graph` has culled dropped packages.
    let deprecations: std::sync::Arc<
        std::sync::Mutex<Vec<crate::deprecations::DeprecationRecord>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

    // Per-direct-dep packument snapshot rendered inline by the install
    // summary printer (`+ name@version  deprecated · latest …`). Only
    // populated by the resolve-from-packuments branch — the frozen
    // lockfile reuse path has no cache to read from, so badges silently
    // degrade to empty rather than triggering extra network.
    let mut direct_dep_info: HashMap<String, aube_resolver::DirectDepInfo> = HashMap::new();

    // What the prewarm put into the store, for a check in debug builds.
    let mut prewarmed_graph: Option<std::sync::Arc<aube_lockfile::LockfileGraph>>;
    // Captures the prewarm task's `compute_graph_hashes` output so the
    // link phase can reuse it instead of recomputing the same 4-pass
    // BLAKE3 walk over `graph.packages`. Populated by the no-lockfile
    // branch when the prewarm task uses GVS; left `None` on the
    // frozen-lockfile path or when the prewarm short-circuits.
    let mut prewarm_graph_hashes: Option<std::sync::Arc<aube_lockfile::graph_hash::GraphHashes>> =
        None;
    // What the post-resolve OSV routing established about this install's
    // graph (assigned by both branches below). Input to the `defaultTrust`
    // floor.
    let osv_verdict;
    // Whether this install's graph inherits resolution-time vetting
    // from an unchanged lockfile (frozen install / `aube ci` /
    // teammate clone, or a re-resolve that reproduced the locked
    // picks). The `defaultTrust` floor uses this to trust its
    // allowlist without a per-install OSV run — see
    // `wiki/commands/pm/supply-chain-posture.md` Decision 2.
    let lockfile_vetted;
    // Per-package counterpart to `lockfile_vetted`, for the floor's
    // cooling-window waiver. The boolean above is a whole-graph fact and
    // the waiver is not — see `default_trust::InheritedPicks`.
    let inherited_picks;
    // The cold-install lockfile write runs on a `spawn_blocking` task so it
    // overlaps `filter_graph` + the link phase (see
    // `lockfile_write_overlap`). The handle escapes the resolve match arm
    // and is joined before `run_finalize_phase` re-reads the graph, so a
    // write error still surfaces. `None` on every path that wrote inline
    // (lockfile-matched fast path, killswitch disabled, `lockfile=false`,
    // or after the rare catch-up integrity rewrite joined it early).
    let mut lockfile_write_handle: Option<lockfile_write_overlap::LockfileWriteHandle> = None;
    let mut writes_lockfile = false;
    // pnpm persists a top-level `time:` block only under `resolution-mode=time-based`;
    // every other mode writes a `time:`-free lockfile even when the resolver kept
    // publish times in memory (minimumReleaseAge / trustPolicy / the defaultTrust
    // floor). Decided once here so EVERY lockfile write below — the main
    // overlapped/inline write and the catch-up integrity rewrite alike — routes its
    // graph through `lockfile_graph_for_write(_, persist_times)` and cannot diverge on
    // the `time:` axis (the integrity rewrite once wrote its own un-stripped clone,
    // re-introducing `time:`).
    let persist_times = settings::resolve_resolution_mode(&settings_ctx)
        == aube_resolver::ResolutionMode::TimeBased;
    // Takes the full graph, before the host's platform leaves something out.
    let write_lockfile = |graph: &aube_lockfile::LockfileGraph,
                          manifest: &aube_manifest::PackageJson,
                          manifests: &[(String, aube_manifest::PackageJson)]|
     -> miette::Result<_> {
        // Strip `time:` on the writer's view (a clone) WITHOUT mutating the
        // graph: the `defaultTrust` floor clones it further down and still
        // needs `graph.times`. Both write paths below consume this same view,
        // so the overlapped write and the killswitch write stay byte-identical
        // to each other.
        let write_graph = lockfile_write_overlap::lockfile_graph_for_write(graph, persist_times);
        // The serialize + reformat + atomic write is the slowest serial span
        // before the linker (10-55 ms on large trees). When the overlap is on,
        // hand it a clone of the prepared graph and run it on a blocking thread
        // so it overlaps `filter_graph` + the link phase; the handle is joined
        // before `run_finalize_phase`. `AUBE_DISABLE_LOCKFILE_WRITE_OVERLAP=1`
        // reverts to the inline serial write — byte-identical output, same error
        // point, and no extra graph clone (the pre-overlap cost).
        if lockfile_write_overlap::overlap_enabled() {
            let write_inputs = lockfile_write_overlap::LockfileWriteInputs {
                // `into_owned` reuses the `times`-stripped clone when one was
                // made, so the task owns exactly the bytes the inline path would
                // have written and the strip costs no second clone.
                graph: write_graph.into_owned(),
                manifest: manifest.clone(),
                manifests: manifests.to_vec(),
                cwd: cwd.clone(),
                write_kind,
                shared_workspace_lockfile,
                has_workspace,
                per_project_write_selection: lockfile_write_selection.clone(),
                rewrite_lockfile,
            };
            return Ok(Some(lockfile_write_overlap::spawn(write_inputs)));
        }
        lockfile_write_overlap::write_one(
            &write_graph,
            manifest,
            manifests,
            &cwd,
            write_kind,
            shared_workspace_lockfile,
            has_workspace,
            lockfile_write_selection.as_ref(),
            rewrite_lockfile,
        )?;
        Ok(None)
    };
    // An install that skipped an optional package for being unavailable must
    // not leave state that lets the next one report "already up to date"
    // without it.
    let mut lacks_optional = false;
    let mut unmet_peers = Ok(());
    let mut unfetched = UnfetchedArchives::default();
    // `dlx` deletes its project, with the lockfile.
    let keeps_lockfile = lockfile_enabled && opts.register_in_store;
    let mut optional_engines = BTreeMap::new();
    let advisory_vetting_owed = crate::state::read_state_advisory_vetting_owed(&cwd);
    let locked = match &lockfile_result {
        Ok(selected) => Some(&selected.graph),
        Err(_) => lockfile_pre_parse.as_ref().map(|(graph, _)| graph),
    };
    if opts.force
        && opts.network_mode == aube_registry::NetworkMode::Online
        && let Some(locked) = locked
    {
        fetch::forget_checkouts(locked);
    }
    // Started here, it runs beside the resolve and the downloads.
    let mut locked_gate = LockedGate::start(
        &locked_policy,
        &cwd,
        &settings_ctx,
        opts.network_mode,
        locked,
        |locked| {
            let linked = filter_graph_for_install(
                &cwd,
                &workspace_packages,
                locked,
                &opts,
                &link_scope,
                false,
            );
            Some((store.clone(), linked))
        },
    );
    let (graph, package_indices, cached_count, fetch_count) = match lockfile_result {
        Ok(resolve::SelectedLockfile {
            mut graph,
            kind,
            has_new_rows,
            ..
        }) => {
            // Whole, before the platform and the selection leave something out.
            let with_new_rows = has_new_rows.then(|| graph.clone());
            // What a classic yarn.lock lacks is resolved, with the resolver this
            // install would use; the graph as locked comes back when anything
            // was, so the new picks are vetted as a fresh resolve's are.
            let as_locked = if kind == aube_lockfile::LockfileKind::Yarn {
                let holes = graph.edges_without_entry();
                resolve::fill_missing_entries(&mut graph, kind, holes, &manifest, || {
                    configure_resolver(
                        aube_resolver::Resolver::new(std::sync::Arc::new(
                            make_client(&cwd).with_network_mode(opts.network_mode),
                        )),
                        &cwd,
                        &manifest,
                        ResolverConfigInputs {
                            settings_ctx: &settings_ctx,
                            workspace_config: &ws_config_shared,
                            workspace_catalogs: &workspace_catalogs,
                            minimum_release_age_override: opts.minimum_release_age_override,
                            // Nothing is written, so no platform widening.
                            target_lockfile_kind: None,
                            dependency_policy: dependency_policy.clone(),
                            cache_full_packuments: true,
                        },
                        None,
                    )
                })
                .await?
            } else {
                None
            };
            let provenance = default_trust::Provenance::of(
                &cwd,
                as_locked.as_ref(),
                &graph,
                advisory_vetting_owed,
            );
            let mut missing = std::collections::BTreeSet::new();
            if !graph.records_package_metadata(kind) {
                missing = resolve::fill_package_metadata_before_fetch(
                    &mut graph,
                    &make_client(&cwd).with_network_mode(opts.network_mode),
                    &packument_cache_dir,
                    &store,
                    &cwd,
                    &optional_filter.supported,
                )
                .await;
                if opts.network_mode == aube_registry::NetworkMode::Offline {
                    lacks_optional = resolve::drop_unavailable_optionals(
                        &mut graph,
                        &store,
                        &cwd,
                        &optional_filter.supported,
                    );
                }
            }
            // A package's peers aren't known until its manifest is, and they
            // decide the layout and what else is selected. Download the
            // selected packages the store lacks and resolve again, until the
            // selection adds none; the fetch below then finds them all there.
            let mut prefetched = 0;
            if !missing.is_empty() {
                locked_gate.pass(None).await?;
            }
            let mut graph = loop {
                // The resolver's inline filter never runs on this path, so this
                // one, before any tarball is fetched, is what makes a
                // cross-platform lockfile installable.
                let mut resolve_graph = |graph| {
                    resolve::resolve_lockfile_graph(
                        graph,
                        kind,
                        &cwd,
                        &settings_ctx,
                        &dependency_policy.package_extensions,
                        |graph| {
                            optional_engines =
                                aube_resolver::platform::filter_graph(graph, &optional_filter);
                        },
                    )
                };
                if missing.is_empty() {
                    break resolve_graph(graph);
                }
                let resolved = resolve_graph(graph.clone());
                let selected = filter_graph_for_install(
                    &cwd,
                    &workspace_packages,
                    &resolved,
                    &opts,
                    &link_scope,
                    false,
                );
                let wanted: BTreeMap<String, aube_lockfile::LockedPackage> = selected
                    .packages
                    .keys()
                    .map(|key| key.split('(').next().unwrap_or(key))
                    .filter(|key| missing.remove(*key))
                    .filter_map(|key| Some((key.to_string(), graph.packages.get(key)?.clone())))
                    .collect();
                if wanted.is_empty() {
                    break resolved;
                }
                control::check_cancelled()?;
                if let Some(p) = prog_ref {
                    p.set_total(prefetched + wanted.len());
                    p.set_phase("fetching");
                }
                crate::dep_chain::set_active(&graph);
                let (_, _, fetched, _) = fetch_packages_with_root(
                    &wanted,
                    &store,
                    || std::sync::Arc::new(make_client(&cwd).with_network_mode(opts.network_mode)),
                    prog_ref,
                    &cwd,
                    &aube_dir,
                    &packument_cache_dir,
                    /*materialize_tx=*/ None,
                    /*already_linked_shortcut=*/ None,
                    /*force_index_dep_paths=*/ &Default::default(),
                    virtual_store_dir_max_length,
                    source_scripts,
                    network_concurrency_setting,
                    verify_store_integrity_setting,
                    strict_store_integrity_setting,
                    strict_store_pkg_content_check_setting,
                    opts.git_prepare_depth,
                    inherited_build_policy_for_git_prepare.clone(),
                    resolve_git_shallow_hosts(&settings_ctx),
                    aube_settings::resolved::deploy_all_files(&settings_ctx),
                    &mut unfetched,
                )
                .await?;
                prefetched += fetched;
                resolve::fill_package_metadata_from_disk(&mut graph, &store, &cwd);
            };
            // A fill's picks go to the scanner a fresh resolve would run, with
            // the graph the install links: the peer pass above can select a
            // provider the locked edges alone never reach.
            if as_locked.is_some() {
                let scanner =
                    super::with_settings_ctx(&cwd, aube_settings::resolved::security_scanner);
                if !scanner.is_empty() {
                    let scanner_packages =
                        super::security_scanner::resolved_packages_for_scanner(&graph);
                    super::security_scanner::run_scanner(&scanner, &cwd, &scanner_packages).await?;
                }
            }
            // Nub's own trust check is for the versions it picks, and the
            // recorded ones are taken as they are: fetching the evidence for
            // them would turn a cold install into a metadata resolve. The gate
            // above does that where a pnpm 11 project sets `trustPolicy`.
            control::check_cancelled()?;
            let source_label = resolve::lockfile_source_label(kind);
            tracing::debug!(
                "{source_label}: {} packages for {project_name}",
                graph.packages.len()
            );
            tracing::debug!(
                "phase:resolve (from lockfile) {:.1?} ({} packages){}",
                phase_start.elapsed(),
                graph.packages.len(),
                phase_no_work_marker(graph.packages.is_empty())
            );
            phase_timings.record("resolve", phase_start.elapsed());

            // `--prod` / `--dev` / `--no-optional` and the workspace scope
            // decide what gets linked, so they decide what gets fetched too:
            // a production install must not download devDependencies into
            // the store (#1120). The progress total follows the same set.
            let mut lock_install_graph = filter_graph_for_install(
                &cwd,
                &workspace_packages,
                &graph,
                &opts,
                &link_scope,
                false,
            );
            aube_resolver::refuse_locked_git_workspace_names(&lock_install_graph, &cwd)?;
            aube_resolver::refuse_locked_sources(
                &lock_install_graph.packages,
                &lock_install_graph.importers,
                &optional_filter.sources,
            )?;
            if resolved_node_linker == aube_linker::NodeLinker::Hoisted {
                aube_linker::sys::check_folder_links(&cwd, &lock_install_graph, &ws_dirs)?;
            }

            // Lockfile path: the total is known upfront, so seed the overall
            // bar with the package count and enter the fetch phase.
            control::check_cancelled()?;
            if let Some(p) = prog_ref {
                // A prefetched package is counted again, as reused.
                p.set_total(lock_install_graph.packages.len() + prefetched);
                p.set_phase("fetching");
            }
            // Seed the chain index for diagnostic enrichment on the
            // lockfile fast path. Same effect as the resolve-fresh
            // branch above — error wrappers in `dep_chain` now know
            // each package's ancestor path.
            crate::dep_chain::set_active(&graph);
            aube_registry::slow_metadata::flush_summary();
            // Ahead of the store plan, as a package's place in the store goes by its commit.
            let commits = whole_commits(
                &lock_install_graph.packages,
                &build_policy,
                || make_client(&cwd).with_network_mode(opts.network_mode),
                &resolve_git_shallow_hosts(&settings_ctx),
            )
            .await?;
            for (key, commit) in &commits {
                for graph in [&mut graph, &mut lock_install_graph] {
                    if let Some(pkg) = graph.packages.get_mut(key) {
                        pkg.complete_commit(commit);
                    }
                }
            }
            let lock_install_graph = std::sync::Arc::new(lock_install_graph);

            // Post-resolve OSV `MAL-*` routing — lockfile-found
            // branch. `fresh_resolution = false` here because the
            // graph came from the lockfile and we never ran the
            // resolver, so the router falls through to the mirror
            // backend unless `osv_transitive_check` or
            // `advisoryCheckEveryInstall` forces the live API.
            // Same helper as the no-lockfile branch — kept here so
            // `aube ci`, `aube install --frozen-lockfile`, and
            // every frozen reinstall actually run the routing
            // (previously skipped, surfaced by review).
            //
            // Scheduling: the gate is fired as a concurrent task that
            // overlaps the tarball-download phase below, then `await`ed
            // at line `osv_verdict = …` BEFORE any build /
            // lifecycle script runs (those live in
            // `run_finalize_phase`, well after fetch + link). The set
            // of packages queried and the gating decision are
            // identical to the prior serial-before-fetch call — only
            // the `await` point moved later, hiding the OSV round-trip
            // behind the download tail. Downloading a tarball the gate
            // later flags is harmless; it is never *executed* before
            // the gate clears because the `?` on the awaited result
            // aborts the whole install before the finalize/build phase.
            let osv_settings = resolve_osv_routing_settings(&cwd);
            let lock_osv_cwd = cwd.clone();
            let lock_osv_graph = graph.clone();
            let lock_osv_transitive_check = opts.osv_transitive_check;
            let lock_osv_network_mode = opts.network_mode;
            let lock_fresh_resolution = provenance.fresh_resolution;
            // Single-task `JoinSet` (abort-on-drop): a few fallible `?`
            // sites sit between here and the gate `await` below
            // (link-strategy / patch loading, the fetch). If any
            // early-returns, the install is aborting before the build
            // phase, and dropping the set cancels the in-flight probe so
            // it doesn't keep doing network I/O post-error. On the
            // normal path the verdict is consumed via `join_next()`
            // below, strictly before any build / lifecycle script.
            let mut lock_osv_set: tokio::task::JoinSet<miette::Result<AdvisoryVerdict>> =
                tokio::task::JoinSet::new();
            lock_osv_set.spawn(async move {
                super::add_supply_chain::run_post_resolve_osv_routing(
                    &lock_osv_cwd,
                    &lock_osv_graph,
                    lock_osv_network_mode,
                    aube_store::dirs::cache_dir().as_deref(),
                    lock_fresh_resolution,
                    lock_osv_transitive_check,
                    osv_settings.advisory_check,
                    osv_settings.advisory_check_on_install,
                    osv_settings.advisory_bloom_check,
                    osv_settings.advisory_check_every_install,
                )
                .await
            });
            // A graph straight from the lockfile (frozen reinstall /
            // `aube ci` / clone) carries the advisory + cooling vetting
            // performed when the lockfile was written, so the `defaultTrust`
            // floor inherits it rather than requiring a (correctly skipped)
            // per-install OSV run. Picks a fill resolved do not, nor a
            // lockfile whose writer's check was owed.
            lockfile_vetted = provenance.lockfile_vetted;
            inherited_picks = provenance.inherited_picks;

            // Check index cache, fetch missing tarballs. Tarball client
            // is lazy because eager construction costs ~20ms even when
            // no request gets sent, dominating no-op install time.
            //
            // Pipeline GVS materialization into the fetch tail. Same
            // shape as the no-lockfile branch. Channel feeds a
            // concurrent materializer that reflinks into GVS, hiding
            // link-step-1 cost behind the fetch tail.
            let phase_start = std::time::Instant::now();
            let network_mode = opts.network_mode;
            let cwd_for_client = cwd.clone();
            if lock_install_graph
                .packages
                .values()
                .filter_map(|package| package.local_source.as_ref())
                .any(runs_scripts_when_fetched)
            {
                locked_gate.pass(None).await?;
            }

            let lock_node_version = crate::engines::build_node_version();
            let lock_build_policy = std::sync::Arc::new(build_policy.clone());
            let lock_strategy = resolve_link_strategy(&cwd, &settings_ctx, effective_gvs)?;
            let (lock_patches, lock_patch_hashes) =
                crate::patches::load_patches_for_linker(&cwd, &graph)?;
            let lock_materialize_graph = lock_install_graph.clone();
            prewarmed_graph =
                cfg!(debug_assertions).then(|| std::sync::Arc::clone(&lock_materialize_graph));
            // Hoisted out of the prewarm task (where it used to run
            // concurrently with fetch) because the already-linked
            // shortcut below cannot classify an entry without it. The
            // prewarm and link phases reuse the same hashes.
            let lock_virtual_store_plan = plan_virtual_store(VirtualStorePlanInputs {
                cwd: &cwd,
                graph: &lock_materialize_graph,
                store: &store,
                link_strategy: lock_strategy,
                virtual_store_dir_max_length,
                // The hoist-aware override, not the raw request: the plan is
                // what both the prewarm and the already-linked shortcut compare
                // against, so it has to name the layout the link phase produces.
                use_global_virtual_store_override: prewarm_gvs_override,
                patch_hashes: lock_patch_hashes,
                node_version: lock_node_version,
                build_policy: lock_build_policy,
                removes_outdated_entries,
                default_trust_enabled,
                force: opts.force,
            })
            .await?;
            let lock_prewarm_inputs = GvsPrewarmInputs {
                graph: lock_materialize_graph,
                store: store.clone(),
                cwd: cwd.clone(),
                virtual_store_dir_max_length,
                link_strategy: lock_strategy,
                link_concurrency: link_concurrency_setting,
                patches: lock_patches,
                use_global_virtual_store_override: prewarm_gvs_override,
                virtual_store_plan: lock_virtual_store_plan.clone(),
                virtual_store_dir: aube_dir.clone(),
            };
            let (lock_materialize_tx, lock_materialize_handle) =
                spawn_gvs_prewarm(skip_prewarm, locked_gate.cleared(), lock_prewarm_inputs);
            let lock_project_local_dep_paths = if effective_gvs {
                gvs::legacy_vite_project_local_closure(&lock_install_graph)
            } else {
                Default::default()
            };

            unfetched = UnfetchedArchives::of(lock_install_graph.clone(), kind, false);
            let fetch_result = fetch_packages_with_root(
                &lock_install_graph.packages,
                &store,
                || {
                    std::sync::Arc::new(
                        make_client(&cwd_for_client).with_network_mode(network_mode),
                    )
                },
                prog_ref,
                &cwd,
                &aube_dir,
                &packument_cache_dir,
                Some(lock_materialize_tx),
                // Workspace installs disable the `AlreadyLinked` fast path
                // under the upstream default (full warm-store-verify): the
                // historical rationale was that `link_workspace` would
                // invalidate the classification. That no longer holds —
                // `link_workspace` preserves `.aube/<dep_path>` virtual-store
                // entries across warm re-runs (Step 1b's Fresh/Missing/Stale
                // state machine readlinks them; it does not wipe `.aube/`).
                // So when an embedder opts into fast-trust
                // (`warm_store_verify = false` on the embedder profile) we
                // re-enable the shortcut for workspaces too, skipping a serial
                // per-package `load_index` inside the linker. Default (verify
                // on) keeps upstream behavior exactly. An explicit `--store-dir`
                // always disables it: the entry on disk was linked against a
                // different store.
                /*already_linked_shortcut=*/
                (trusts_links
                    && !(store_goes
                        || explicit_store_dir_override
                        || has_workspace && warm_store_verify()))
                .then_some(&lock_virtual_store_plan),
                &lock_project_local_dep_paths,
                virtual_store_dir_max_length,
                source_scripts,
                network_concurrency_setting,
                verify_store_integrity_setting,
                strict_store_integrity_setting,
                strict_store_pkg_content_check_setting,
                opts.git_prepare_depth,
                inherited_build_policy_for_git_prepare.clone(),
                resolve_git_shallow_hosts(&settings_ctx),
                aube_settings::resolved::deploy_all_files(&settings_ctx),
                &mut unfetched,
            )
            .await;
            // Don't abort the materializer on fetch err: the failing
            // fetch task drops its `tx`, so the materializer's `rx`
            // closes and it exits naturally. Awaiting first lets a real
            // materializer error (the likely root cause of a generic
            // "materializer task exited..." fetch err) surface instead.
            let (indices, cached, fetched, _) = match fetch_result {
                Ok(t) => t,
                Err(e) => {
                    // Fetch failed: the install is aborting, so no build
                    // script will run. Dropping the OSV set aborts the
                    // in-flight probe so it doesn't keep doing network I/O
                    // after the CLI has errored.
                    drop(lock_osv_set);
                    return Err(combine_install_pipeline_errors(lock_materialize_handle, e).await);
                }
            };
            let (cached, fetched) = (cached.saturating_sub(prefetched), fetched + prefetched);
            if prefetched > 0
                && let Some(p) = prog_ref
            {
                p.set_total(lock_install_graph.packages.len());
            }
            // Materializer stats roll into link via GVS-already-linked
            // fast path. Errors abort install.
            let _ = lock_materialize_handle.await.into_diagnostic()??;
            control::check_cancelled()?;
            // Gate: consume the OSV verdict that ran concurrently with
            // the download phase above. This `await` is strictly before
            // the link + finalize phases, so a `MAL-*` finding aborts
            // the install (via `?`) before any dependency build /
            // lifecycle script can execute — the security posture is
            // unchanged, only the OSV round-trip now overlaps downloads
            // instead of serializing ahead of them. `join_next()` is
            // `Some` (exactly one spawned task); inner `?` = OSV finding
            // / required-check failure, outer `?` = task-join panic.
            osv_verdict = match lock_osv_set.join_next().await {
                Some(joined) => joined.into_diagnostic()??,
                None => unreachable!("OSV JoinSet had exactly one spawned task"),
            };
            locked_gate.pass(None).await?;
            if let Some(mut graph) = with_new_rows {
                crate::commands::prepare_resolved_graph_for_lockfile_write(&mut graph);
                lockfile_write_handle = write_lockfile(&graph, &manifest, &manifests)?;
            }
            tracing::debug!(
                "phase:fetch {:.1?} ({fetched} packages){}",
                phase_start.elapsed(),
                phase_no_work_marker(fetched == 0)
            );
            phase_timings.record("fetch", phase_start.elapsed());

            (graph, indices, cached, fetched)
        }
        Err(aube_lockfile::Error::NotFound(_))
            if !(matches!(mode, FrozenMode::Frozen) && opts.strict_no_lockfile) =>
        {
            // No lockfile — resolve + fetch tarballs concurrently
            tracing::debug!("No lockfile found, resolving dependencies for {project_name}...");
            control::check_cancelled()?;
            if let Some(p) = prog_ref {
                // The locked package count is a floor for the total, so the
                // resolving bar shows real progress instead of an empty
                // placeholder.
                if let Some((graph, _)) = lockfile_pre_parse.as_ref() {
                    p.set_total_floor(graph.packages.len());
                }
                p.set_phase("resolving");
            }
            // Resolve node version + build policy up front so the
            // GVS-prewarm materializer (spawned below the resolver
            // await) can compute the same graph hashes the link phase
            // will. Keeping a single source of truth avoids any
            // subdir-name drift between prewarm and link step 1.
            let node_version_for_prewarm = crate::engines::build_node_version();
            let build_policy_for_prewarm = std::sync::Arc::new(build_policy.clone());
            let client =
                std::sync::Arc::new(make_client(&cwd).with_network_mode(opts.network_mode));
            // Speculative TLS + TCP + HTTP/2 handshake. Fires while the
            // rest of this function builds the resolver, parses the
            // manifest, and reads the lockfile. By the time the
            // resolver requests its first packument the connection
            // pool is already warm, hiding ~50-150 ms of handshake on
            // cold installs. `AUBE_DISABLE_SPECULATIVE_TLS=1` opts
            // out.
            let declared = manifests.iter().flat_map(|(_, manifest)| {
                [
                    &manifest.dependencies,
                    &manifest.dev_dependencies,
                    &manifest.optional_dependencies,
                    &manifest.peer_dependencies,
                ]
                .into_iter()
                .flatten()
                .filter_map(|(key, spec)| specifier::configured_package(key, spec))
            });
            let locked = lockfile_pre_parse
                .iter()
                .flat_map(|(graph, _)| graph.packages.values())
                .filter(|package| package.local_source.is_none())
                .map(aube_lockfile::LockedPackage::registry_name);
            client.prewarm_connection(declared.chain(locked));
            let tarball_client = client.clone();
            let completed = with_later_npm_fields(resolve_start.graph, &client, &cwd).await?;
            let locked = completed.as_ref().or(resolve_start.graph);

            // Set up streaming resolver with disk-backed packument cache.
            // Resolver options are applied via `configure_resolver` so the
            // `--lockfile-only` short-circuit produces an identical lockfile.
            // `AUBE_CONCURRENCY` is an emergency override for users on slow
            // private registries (Artifactory, Nexus) where the default
            // 128 in-flight tarballs trigger 429/503 throttling. Honored
            // ahead of `network_concurrency_setting` so the env var wins
            // over npmrc + workspace yaml.
            let env_concurrency =
                aube_util::concurrency::parse_concurrency_env().map(|n| n as usize);
            let fetch_network_concurrency = env_concurrency
                .or(network_concurrency_setting)
                .unwrap_or_else(default_streaming_network_concurrency);
            // Channel capacity is decoupled from fetch concurrency: the
            // mpsc just buffers ResolvedPackage handoffs so the BFS
            // never blocks on send() while the fetch coordinator is
            // mid-tarball. Sized to absorb deep-tree bursts without
            // backpressure on graphs into the tens of thousands of
            // packages; fetch parallelism is still gated by
            // `fetch_network_concurrency` downstream.
            let stream_capacity = fetch_network_concurrency.saturating_mul(16).max(1024);
            let (resolver, mut resolved_rx) =
                aube_resolver::Resolver::with_stream_capacity(client, stream_capacity);
            // `preResolution` already ran, up where every install path
            // passes through it. Only the `readPackage` host is started
            // here, because it belongs to the resolve that follows.
            control::check_cancelled()?;
            let (read_package_host, read_package_forwarders) =
                match crate::pnpmfile::ReadPackageHostChain::spawn(&pnpmfile_paths, &cwd)
                    .await
                    .wrap_err("failed to start pnpmfile readPackage host")?
                {
                    Some((h, f)) => (Some(h), f),
                    None => (None, Vec::new()),
                };
            let read_package_hook: Option<Box<dyn aube_resolver::ReadPackageHook>> =
                read_package_host.map(|h| Box::new(h) as Box<dyn aube_resolver::ReadPackageHook>);
            let mut resolver = configure_resolver(
                resolver,
                &cwd,
                &manifest,
                ResolverConfigInputs {
                    settings_ctx: &settings_ctx,
                    workspace_config: &ws_config_shared,
                    workspace_catalogs: &workspace_catalogs,
                    minimum_release_age_override: opts.minimum_release_age_override,
                    // Same disambiguation as the `--lockfile-only` path:
                    // `None` only when no lockfile will be written, so
                    // widening to every common platform doesn't happen
                    // just to be discarded.
                    target_lockfile_kind: lockfile_enabled.then_some(write_kind),
                    dependency_policy: dependency_policy.clone(),
                    cache_full_packuments: true,
                },
                read_package_hook,
            )?
            .with_unfetched_optionals(aube_resolver::UnfetchedOptionals::Reported(
                keeps_lockfile.then_some(write_kind),
            ))
            .with_locked_reads(resolve_start.reads)
            .with_peers_unlocked(peers_unlocked)
            .with_picks(opts.picks.clone())
            .with_linked_manifest_reader({
                let reads = resolver_reads.clone();
                std::sync::Arc::new(move |path: &std::path::Path| reads.read(path))
            });

            // Spawn the tarball fetch coordinator — it starts fetching as
            // packages arrive from the resolver, overlapping network I/O.
            // Clone the registry client up front so the post-fetch
            // lockfile-write step (below) can still use it to derive
            // tarball URLs when `lockfileIncludeTarballUrl=true` — the
            // `tokio::spawn` below moves one clone into the fetch
            // coordinator's task.
            let post_fetch_client = tarball_client.clone();
            let fetch_store = store.clone();
            let fetch_progress = prog.clone();
            let fetch_project_root = cwd.clone();
            let fetch_local_client = tarball_client.clone();
            let fetch_git_prepare_depth = opts.git_prepare_depth;
            let fetch_inherited_build_policy = inherited_build_policy_for_git_prepare.clone();
            let fetch_verify_integrity = verify_store_integrity_setting;
            let fetch_strict_integrity = strict_store_integrity_setting;
            let fetch_strict_pkg_content_check = strict_store_pkg_content_check_setting;
            // Unless the resolver reads those from the registry.
            let fetch_locked_without_integrity: std::collections::HashSet<String> = (resolve_start
                .graph)
                .filter(|_| resolve_start.reads == aube_resolver::LockedReads::None)
                .into_iter()
                .flat_map(|graph| graph.packages.values())
                .filter(|pkg| pkg.integrity.is_none())
                .map(|pkg| pkg.registry_key())
                .collect();
            let fetch_git_shallow_hosts = resolve_git_shallow_hosts(&settings_ctx);
            let fetch_deploy_all_files = aube_settings::resolved::deploy_all_files(&settings_ctx);
            // Host-side filter for the streaming fetch. The
            // resolver widens its graph filter for aube-lock.yaml so
            // the committed lockfile carries native optionals for every
            // common platform, but that widening mustn't make us
            // download every foreign-platform tarball up front — most
            // of them will disappear when `filter_graph` trims optional
            // edges below, and only a required dep that doesn't fit the
            // host actually needs the fetch. A post-resolve catch-up
            // pass picks up those stragglers from the finalized graph;
            // here we just defer. `filter_graph` takes the same filter,
            // so a deferred package that survives the trim is exactly
            // one the catch-up must fetch.
            let fetch_filter = optional_filter.clone();
            // Under `--prod` / `--dev` / `--no-optional` the resolver still
            // walks every dependency set (the lockfile records them all), but
            // which packages survive the selection is only known once it
            // finishes: a package first reached through a devDependency can
            // turn out to be a production one too. So registry tarballs wait
            // for the catch-up pass below, which fetches only what the
            // filtered graph keeps (#1120). Local sources still import up
            // front, because their lockfile integrity comes from the bytes.
            let fetch_defer_registry = opts.dep_selection.is_filtered();
            // A package whose scripts run as it is fetched waits there too,
            // until the versions in the lockfile have passed.
            let fetch_defer_scripts = locked_gate.is_running();
            // Each imported (dep_path, index) feeds the GVS-prewarm
            // materializer running concurrently with the rest of fetch. It
            // needs the whole graph, so what is found before that waits here.
            // So does what the install can go without.
            let (materializer_starts, materializer) =
                tokio::sync::oneshot::channel::<(MaterializeSender, UnfetchedArchives)>();
            // Clone the shared deprecations accumulator into the
            // spawned task. The install command reads it back after
            // `filter_graph` prunes the post-resolve graph.
            let fetch_deprecations_tx = deprecations.clone();
            let fetch = Box::pin(async move {
                /*
                 * Adaptive tarball concurrency. Loaded from the
                 * cross run persistent store when available so the
                 * limiter starts where a previous run converged
                 * instead of cold ramping from the ceiling. Falls
                 * back to seed 256 (h2 stream cap) on first ever
                 * run. Floor 4 keeps progress under continuous
                 * 429 / 503. Persisted back at end of fetch phase
                 * so the next invocation benefits.
                 */
                // Honor user-configured `networkConcurrency` (or
                // `AUBE_NETWORK_CONCURRENCY` env override) as the
                // seed. Adaptive grow/shrink still operate around
                // it. Floor 4 keeps progress under continuous
                // throttling regardless of seed.
                let tarball_seed = fetch_network_concurrency.max(4);
                let tarball_max = tarball_seed.max(256);
                let persistent = aube_util::adaptive::global_persistent_state();
                let semaphore = match persistent.as_ref() {
                    Some(state) => aube_util::adaptive::AdaptiveLimit::from_persistent(
                        state,
                        "tarball:default",
                        tarball_seed,
                        4,
                        tarball_max,
                    ),
                    None => aube_util::adaptive::AdaptiveLimit::new(tarball_seed, 4, tarball_max),
                };
                let semaphore_for_persist = std::sync::Arc::clone(&semaphore);
                let persistent_for_save = persistent.clone();
                // Hoist env-driven flags out of the per-tarball loop.
                let streaming_sha512_enabled =
                    aube_util::env::embedder_env("DISABLE_STREAMING_SHA512").is_none();
                let tarball_stream_enabled =
                    aube_util::env::embedder_env("DISABLE_TARBALL_STREAM").is_none();
                // JoinSet over bare Vec<JoinHandle>. If the first
                // fetch errors and we return via `?`, a plain Vec
                // drops the remaining JoinHandles which detaches the
                // tasks. They keep fetching tarballs and writing
                // to the CAS while the CLI has already errored.
                // JoinSet aborts every outstanding task on drop,
                // matches the pattern ensure_dep_scripts uses.
                let mut handles: tokio::task::JoinSet<
                    miette::Result<(String, aube_store::PackageIndex, Option<String>)>,
                > = tokio::task::JoinSet::new();
                let mut fetching: HashMap<tokio::task::Id, String> = HashMap::new();
                let mut indices: BTreeMap<String, aube_store::PackageIndex> = BTreeMap::new();
                let mut computed_integrities: BTreeMap<String, String> = BTreeMap::new();
                let mut cached_count = 0usize;
                // Drives the resolving-phase denominator estimate.
                // `received + pkg.pending` is a non-strict lower bound
                // on the final resolved-package count; raising it via
                // `set_total_floor` makes the bar fill as the
                // BFS-frontier high-water mark grows. Tracked locally
                // because the resolver's view is per-send, not a
                // single shared atomic.
                let mut resolved_received: usize = 0;

                // Global URL-keyed no-integrity binding dir, so the
                // streaming-resolve warm read hits the hex index instead of
                // missing on the (removed) root key. The streaming path
                // resolves packages one at a time, so it reads each binding
                // by its tarball URL on the fly rather than projecting a
                // batch map (the frozen/warm batch path does the latter).
                let fetch_no_integrity_dirs =
                    crate::state::no_integrity_read_dirs(&fetch_project_root);
                let fetch_no_integrity_present = !fetch_no_integrity_dirs.is_empty();

                while let Some(mut pkg) = resolved_rx.recv().await {
                    if let Some(ref msg) = pkg.deprecated {
                        fetch_deprecations_tx.lock().unwrap().push(
                            crate::deprecations::DeprecationRecord {
                                name: pkg.name.clone(),
                                version: pkg.version.clone(),
                                dep_path: pkg.dep_path.clone(),
                                message: msg.clone(),
                            },
                        );
                    }
                    // Each resolved package bumps the overall denominator by
                    // one. Cached packages are immediately credited against
                    // the numerator; missing ones get a transient child row.
                    //
                    // Bumping the denominator *before* the platform-deferred
                    // skip below is intentional: the catch-up pass (after
                    // `filter_graph`) credits surviving deferred packages
                    // against the numerator, and skipping the increment
                    // here would let the numerator overrun the denominator
                    // (the historical "2/1 packages" display bug). The
                    // overcount on dropped optionals is reconciled by a
                    // single `set_total(graph.packages.len())` after
                    // `filter_graph` runs.
                    resolved_received += 1;
                    if let Some(p) = fetch_progress.as_ref() {
                        p.inc_total(1);
                        // Raise the resolving-phase denominator floor
                        // toward the resolver's current frontier so
                        // the bar fills against a meaningful target
                        // instead of an empty placeholder. Stamping
                        // the frontier on each `ResolvedPackage`
                        // keeps the protocol shape unchanged.
                        p.set_total_floor(resolved_received + pkg.pending);
                        if let Some(sz) = pkg.unpacked_size {
                            p.inc_estimated_bytes(&pkg.dep_path, sz);
                        }
                    }
                    pkg.dep_path = pkg.archive_key();

                    // Defer packages that don't fit this host to the
                    // post-filter_graph catch-up pass: almost all of
                    // them are optional natives that `filter_graph` is
                    // about to drop, so fetching up front would just
                    // waste bandwidth. That includes URL-tarball
                    // natives (`@next/swc-*` from a preview build),
                    // which carry their manifest's platform arrays.
                    if !fetch_filter.fits(&pkg.os, &pkg.cpu, &pkg.libc, &pkg.engines) {
                        tracing::debug!(
                            "deferring tarball fetch for {}@{}: platform or engine mismatch (catch-up will cover survivors)",
                            pkg.name,
                            pkg.version
                        );
                        continue;
                    }
                    let deferred = match &pkg.local_source {
                        Some(source) => fetch_defer_scripts && runs_scripts_when_fetched(source),
                        None => fetch_defer_registry,
                    };
                    if deferred {
                        continue;
                    }

                    // Local (`file:` / `link:`) deps materialize from
                    // disk, not the registry — short-circuit the
                    // tarball pipeline.
                    if let Some(ref local) = pkg.local_source {
                        match import_local_source(
                            &fetch_store,
                            &fetch_project_root,
                            local,
                            Some(&fetch_local_client),
                            source_scripts,
                            fetch_git_prepare_depth,
                            fetch_inherited_build_policy.clone(),
                            &fetch_git_shallow_hosts,
                            fetch_deploy_all_files,
                            &pkg.name,
                            &pkg.version,
                            // The resolve that sent this package has its files in the cache.
                            None,
                        )
                        .await
                        {
                            Ok(Some(index)) => {
                                indices.insert(pkg.dep_path, index);
                                cached_count += 1;
                                if let Some(p) = fetch_progress.as_ref() {
                                    p.inc_reused(1);
                                }
                            }
                            Ok(None) => {
                                if let Some(p) = fetch_progress.as_ref() {
                                    p.inc_reused(1);
                                }
                            }
                            Err(e) => return Err(e),
                        }
                        continue;
                    }

                    // Check index cache first. `registry_name()` is
                    // the real package name on the registry — equal
                    // to `name` for the common case, and the alias's
                    // real target for npm-alias entries (where the
                    // alias-qualified name would miss the cache and
                    // later 404 the tarball fetch). Integrity is part
                    // of the cache key so a github-sourced tarball
                    // under the same (name, version) can't return the
                    // registry-cached file list.
                    //
                    // Stat depth follows the warm-store-verify seam:
                    // full per-file verify by default (upstream), or
                    // first-file-only under an embedder that opted into
                    // fast-trust via `warm_store_verify = false` on the embedder profile.
                    // Either way a stale index drops here and re-fetches
                    // the tarball cleanly instead of letting the
                    // materializer die later with
                    // `ERR_AUBE_MISSING_STORE_FILE`. Independent of
                    // import-time SRI / `verifyStoreIntegrity`.
                    let pkg_registry_name = pkg.registry_name().to_string();
                    let registry_package =
                        fetch_local_client.package(&pkg_registry_name, pkg.named_registry())?;
                    // Content-address the lookup; a no-integrity package
                    // with no binding yet has no read key and falls through
                    // to fetch rather than reading the content-free root
                    // selector. The binding is keyed by the configured
                    // registry's tarball URL (the #212/#220 closure), read
                    // on demand for this one coordinate.
                    let no_integrity_key = (pkg.integrity.is_none() && fetch_no_integrity_present)
                        .then(|| {
                            let url = crate::state::no_integrity_binding_key(
                                &fetch_local_client,
                                &registry_package,
                                &pkg.version,
                                pkg.tarball_url.as_deref(),
                            )?;
                            crate::state::read_no_integrity_binding_in(
                                &fetch_no_integrity_dirs,
                                &url,
                            )
                        })
                        .flatten();
                    let read_key = pkg.integrity.as_deref().or(no_integrity_key.as_deref());
                    if let Some(read_key) = read_key
                        && let Some(index) = warm_load_index(
                            &fetch_store,
                            &pkg_registry_name,
                            &pkg.version,
                            Some(read_key),
                        )
                    {
                        // What the lockfile records must not depend on the store
                        // having the package.
                        if let Some(integrity) = no_integrity_key {
                            computed_integrities.insert(pkg.dep_path.clone(), integrity);
                        }
                        indices.insert(pkg.dep_path, index);
                        cached_count += 1;
                        if let Some(p) = fetch_progress.as_ref() {
                            p.inc_reused(1);
                        }
                        continue;
                    }

                    let sem = semaphore.clone();
                    let store = fetch_store.clone();
                    let client = tarball_client.clone();
                    let row = fetch_progress
                        .as_ref()
                        .map(|p| p.start_fetch(&pkg.name, &pkg.version));
                    let bytes_progress = fetch_progress.clone();

                    // A package the resolve kept from the lockfile has the
                    // lockfile's integrity, or none when the lockfile has none.
                    let integrity_source = if fetch_locked_without_integrity
                        .contains(&registry_package.at(&pkg.version))
                    {
                        lifecycle::IntegritySource::Lockfile
                    } else {
                        lifecycle::IntegritySource::Registry
                    };
                    let key = pkg.dep_path.clone();
                    let task = handles.spawn(crate::dep_chain::scope_current(async move {
                        let _row = row;
                        let _diag_tar = aube_util::diag::Span::new(aube_util::diag::Category::Fetch, "tarball")
                            .with_meta_fn(|| format!(r#"{{"name":{},"version":{}}}"#,
                                aube_util::diag::jstr(&pkg.name), aube_util::diag::jstr(&pkg.version)));
                        let _diag_tar_inflight = aube_util::diag::inflight(aube_util::diag::Slot::Tar);
                        let permit_wait = std::time::Instant::now();
                        let permit = sem.acquire().await;
                        let permit_wait_ms = permit_wait.elapsed();
                        let pkg_id_for_diag = format!("{}@{}", pkg.name, pkg.version);
                        if permit_wait_ms.as_millis() > 1 {
                            aube_util::diag::event_lazy(aube_util::diag::Category::Fetch, "tarball_permit_wait", permit_wait_ms, || format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(&pkg.name)));
                        }
                        aube_util::diag::attribute_wait(
                            aube_util::diag::Slot::Tar,
                            &pkg_id_for_diag,
                            permit_wait_ms,
                        );
                        let _tar_holder = aube_util::diag::register_holder(
                            aube_util::diag::Slot::Tar,
                            &pkg_id_for_diag,
                        );
                        let url = match &pkg.tarball_url {
                            Some(url) => client.locked_tarball_url(url).into_owned(),
                            None => client.tarball_url(&registry_package, &pkg.version),
                        };

                        tracing::trace!("Fetching {}@{}", pkg.name, pkg.version);

                        let pkg_display_name = pkg.name.clone();
                        let pkg_version = pkg.version.clone();
                        let dep_path = pkg.dep_path.clone();
                        let integrity = pkg.integrity.clone();

                        let stream_eligible = tarball_stream_enabled
                            && integrity
                                .as_deref()
                                .is_none_or(|s| s.starts_with("sha512-"));
                        aube_util::diag::instant_lazy(aube_util::diag::Category::Fetch, "tarball_path", || format!(r#"{{"streaming":{},"name":{}}}"#, stream_eligible, aube_util::diag::jstr(&pkg.name)));
                        if stream_eligible {
                            let streamed = crate::commands::install::lifecycle::fetch_and_import_tarball_streaming(
                                &client,
                                &store,
                                &url,
                                &pkg_display_name,
                                &pkg_registry_name,
                                &pkg_version,
                                integrity.as_deref(),
                                integrity_source,
                                fetch_verify_integrity,
                                fetch_strict_integrity,
                                fetch_strict_pkg_content_check,
                            )
                            .await;
                            match streamed {
                                Ok((index, bytes_len, computed_integrity)) => {
                                    permit.record_success();
                                    if let Some(p) = bytes_progress.as_ref() {
                                        p.inc_downloaded_bytes(bytes_len);
                                    }
                                    return Ok::<_, miette::Report>((
                                        dep_path,
                                        index,
                                        computed_integrity,
                                    ));
                                }
                                // Falls through to the buffered fetch below, which
                                // downloads the whole body again and records the permit.
                                Err(e) if e.retry_buffered => {
                                    tracing::warn!(
                                        error = %e.report,
                                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSPORT,
                                        "retrying HTTP request after transport error",
                                    );
                                }
                                Err(e) => {
                                    if e.is_throttle {
                                        permit.record_throttle();
                                    } else {
                                        permit.record_cancelled();
                                    }
                                    return Err(e.into());
                                }
                            }
                        }

                        let fetch_outcome = if streaming_sha512_enabled {
                            client
                                .fetch_tarball_bytes_streaming_sha512(&url)
                                .await
                                .map(|(b, d)| (b, Some(d)))
                                .map_err(|e| {
                                    let throttled = e.is_throttle();
                                    (
                                        fetch::fetch_failure(
                                            &e,
                                            format!(
                                                "failed to fetch {}@{}: {e}{}",
                                                pkg.name,
                                                pkg.version,
                                                crate::dep_chain::format_chain_for(&pkg.name, &pkg.version)
                                            ),
                                        ),
                                        throttled,
                                    )
                                })
                        } else {
                            client.fetch_tarball_bytes(&url).await.map(|b| (b, None)).map_err(|e| {
                                let throttled = e.is_throttle();
                                (
                                    fetch::fetch_failure(
                                        &e,
                                        format!(
                                            "failed to fetch {}@{}: {e}{}",
                                            pkg.name,
                                            pkg.version,
                                            crate::dep_chain::format_chain_for(&pkg.name, &pkg.version)
                                        ),
                                    ),
                                    throttled,
                                )
                            })
                        };
                        let (bytes, streamed_digest) = match fetch_outcome {
                            Ok(v) => {
                                permit.record_success();
                                v
                            }
                            Err((report, throttled)) => {
                                if throttled {
                                    permit.record_throttle();
                                } else {
                                    permit.record_cancelled();
                                }
                                return Err(report);
                            }
                        };
                        if let Some(p) = bytes_progress.as_ref() {
                            p.inc_downloaded_bytes(bytes.len() as u64);
                        }

                        let computed_integrity = integrity
                            .is_none()
                            .then(|| match streamed_digest.as_ref() {
                                Some(digest) => aube_store::sha512_integrity_from_digest(digest),
                                None => aube_store::sha512_integrity(&bytes),
                            });
                        let (index, _) = run_import_on_blocking(
                            store.clone(),
                            bytes,
                            streamed_digest,
                            pkg_display_name.clone(),
                            pkg_registry_name.clone(),
                            pkg_version.clone(),
                            integrity.clone(),
                            integrity_source,
                            fetch_verify_integrity,
                            fetch_strict_integrity,
                            fetch_strict_pkg_content_check,
                        )
                        .await?;
                        if let Some(integrity) = computed_integrity.as_deref()
                            && let Err(e) =
                                store.save_index(&pkg_registry_name, &pkg_version, Some(integrity), &index)
                        {
                            tracing::warn!(
                                code = aube_codes::warnings::WARN_AUBE_CACHE_WRITE_FAILED,
                                "Failed to cache index for {}@{} with computed integrity: {e}",
                                pkg_display_name,
                                pkg_version
                            );
                        }

                        Ok::<_, miette::Report>((dep_path, index, computed_integrity))
                    }));
                    fetching.insert(task.id(), key);
                }

                let (materialize_tx, mut unfetched) =
                    materializer.await.map_err(|_| MaterializerExited)?;
                for (dep_path, index) in &indices {
                    let sent = materialize_tx.send((dep_path.clone(), index.clone()));
                    sent.await.map_err(|_| MaterializerExited)?;
                }

                // Collect all fetch results via JoinSet. Drop on
                // error aborts outstanding siblings.
                let mut fetch_count = handles.len();
                while let Some(joined) = handles.join_next_with_id().await {
                    let (task, result) = joined.into_diagnostic()?;
                    let (dep_path, index, computed_integrity) = match result {
                        Ok(fetched) => fetched,
                        Err(error) => {
                            unfetched.go_without(&fetching[&task], error)?;
                            fetch_count -= 1;
                            continue;
                        }
                    };
                    let sent = materialize_tx.send((dep_path.clone(), index.clone()));
                    sent.await.map_err(|_| MaterializerExited)?;
                    if let Some(integrity) = computed_integrity {
                        computed_integrities.insert(dep_path.clone(), integrity);
                    }
                    indices.insert(dep_path, index);
                }
                // Explicitly drop the materialize sender so the
                // materializer consumer sees the channel close and
                // exits its receive loop.
                drop(materialize_tx);
                if let Some(state) = persistent_for_save.as_ref() {
                    semaphore_for_persist.persist(state, "tarball:default");
                }
                Ok::<_, miette::Report>((
                    indices,
                    cached_count,
                    fetch_count,
                    computed_integrities,
                    unfetched,
                ))
            });
            let fetch = crate::runtime::scope_current(fetch);
            let fetch = aube_scripts::scope_current(fetch);
            let fetch_handle = tokio::spawn(fetch);

            // Run resolution (this streams packages to the fetch coordinator).
            // With a lockfile, it reuses already-pinned
            // versions for unchanged specs and only re-resolves entries whose
            // spec drifted.
            aube_util::diag::instant(aube_util::diag::Category::Install, "resolve_begin", None);
            let _diag_resolve =
                aube_util::diag::Span::new(aube_util::diag::Category::Install, "phase_resolve");
            let resolve_result = if has_workspace {
                resolver
                    .resolve_workspace(&manifests, locked, &members)
                    .await
            } else {
                resolver.resolve(&manifest, locked).await
            }
            .map_err(miette::Report::new)
            .wrap_err("failed to resolve dependencies");

            if resolve_result.is_err() {
                fetch_handle.abort();
                return resolve_result.map(|_| unreachable!());
            }
            let mut graph = resolve_result.unwrap();
            let npm_tree_is_one_file =
                write_kind.is_npm() && (shared_workspace_lockfile || !has_workspace);
            lockfile_behind |= graph.is_unfinished;
            crate::commands::member_links::assert_members_linked(
                &cwd,
                write_kind,
                &manifests,
                &graph,
                locked,
                &opts.picks,
            );
            crate::commands::add::save_settled_ranges(
                &cwd,
                &opts.picks,
                &opts.placements,
                &mut graph,
                &mut manifest,
                &mut manifests,
                &mut manifest_reads,
            )?;
            // Snapshot per-direct-dep packument facts before dropping the
            // resolver — its `cache` field owns the only copy and the
            // install summary printer runs much later, well after the
            // channel-closing drop below.
            direct_dep_info = resolver.direct_dep_info(&graph);
            // Drop the resolver to close the channel, signaling the fetch
            // coordinator to finish, then drain the readPackage stderr
            // forwarders so every `ctx.log` record from resolve flushes
            // to stdout before afterAllResolved emits its own pnpm:hook
            // records. Doing this in the order drop → drain → hook keeps
            // resolve-time logs strictly ahead of afterAllResolved-time
            // logs in the ndjson stream.
            drop(resolver);
            crate::pnpmfile::ReadPackageHostChain::drain_forwarders(read_package_forwarders).await;
            crate::pnpmfile::run_after_all_resolved_chain(
                &pnpmfile_paths,
                &cwd,
                &manifest,
                &mut graph,
            )
            .await?;
            // Record the project's patch configuration (manifest /
            // workspace-yaml `patchedDependencies` + sha256 of each
            // patch file) on the graph before anything downstream
            // clones it — the lockfile writers need it to emit pnpm
            // 10's `{hash, path}` block and `(patch_hash=…)` suffixes
            // / bun's `patchedDependencies` block, without which the
            // real PMs reject or silently unpatch a frozen install.
            crate::patches::record_patches_on_graph(&cwd, &mut graph, write_kind)?;
            // Overlay per-package metadata a re-resolve may not carry —
            // `license`, which abbreviated (corgi) packuments leave out,
            // `funding`, bun's `configVersion` — from the
            // existing lockfile when one was on disk. Without this,
            // `aube install --no-frozen-lockfile` drops those fields
            // on every re-resolve even though the resolved versions
            // didn't change, which churns the lockfile diff against
            // formats (npm, bun) that preserve them.
            if let Some((prior, _)) = lockfile_pre_parse.as_ref() {
                graph.overlay_metadata_from(completed.as_ref().unwrap_or(prior));
            }
            graph.record_project_fields(&manifests, write_kind);
            // A pnpm lockfile's patchedDependencies block describes the
            // resolution that produced that lockfile; it is not authoritative
            // after manifest/workspace drift forced a fresh resolve. Replace
            // the metadata overlaid above with the current declarations so a
            // deleted patch from the stale lockfile is neither read during
            // materialization nor written back. This also prevents pnpm 11's
            // hash-only scalar entries from being mistaken for file paths.
            if matches!(write_kind, aube_lockfile::LockfileKind::Pnpm) {
                graph.patched_dependencies = crate::patches::read_patched_dependencies(&cwd)?;
            }
            // What a package finds for its peers under npm's `legacy-peer-deps` is what
            // npm's tree has, and the prewarm below links it.
            if link_scope.legacy_peers.is_some() && npm_tree_is_one_file {
                graph.npm_tree =
                    aube_lockfile::npm::tree(&cwd.join(write_kind.filename()), &graph, &manifest);
            }
            tracing::debug!("Resolved {} packages", graph.packages.len());
            unmet_peers = check_resolved_peers(&settings_ctx, &manifest, &graph, opts.peer_check)?;
            // Seed the chain index for diagnostic enrichment. Any
            // post-resolver error wrapping `(name, version)` via
            // `crate::dep_chain::format_chain_for` now sees a
            // chain back to the importer.
            crate::dep_chain::set_active(&graph);
            aube_registry::slow_metadata::flush_summary();

            // Post-resolve OSV `MAL-*` routing — no-lockfile /
            // re-resolve branch. The lockfile-found branch has the
            // parallel call before its own fetch so both paths
            // run through the same router. See
            // `add_supply_chain::run_post_resolve_osv_routing` for
            // the decision table. Fires before the pluggable
            // scanner so a confirmed-malicious advisory aborts
            // without spawning the scanner.
            let prior_lockfile = lockfile_pre_parse.as_ref().map(|(g, _)| g);
            let provenance = default_trust::Provenance::resolved(
                &cwd,
                prior_lockfile,
                &graph,
                advisory_vetting_owed,
            );
            let fresh_resolution = provenance.fresh_resolution;
            inherited_picks = provenance.inherited_picks;
            let osv_settings = resolve_osv_routing_settings(&cwd);
            // Fire the OSV gate as a concurrent task that overlaps the
            // tail of the in-flight tarball downloads (`fetch_handle`,
            // spawned during resolution above and still draining here),
            // then `await` it just before the fetch await below —
            // strictly before link + finalize, so the gate still aborts
            // the install before any dependency build / lifecycle script
            // runs. Set of packages queried + the gating decision are
            // unchanged; only the `await` point moved past the download
            // tail. A flagged tarball may finish downloading, but it is
            // never executed before the gate clears (the `?` on the
            // awaited verdict aborts ahead of the finalize/build phase).
            let fresh_osv_cwd = cwd.clone();
            let fresh_osv_graph = graph.clone();
            let fresh_osv_transitive_check = opts.osv_transitive_check;
            let fresh_osv_network_mode = opts.network_mode;
            // Single-task `JoinSet` rather than a bare `tokio::spawn`
            // so the OSV probe is aborted-on-drop: between here and the
            // gate `await` below sit several fallible `?` sites (the
            // security scanner, patch/link-strategy loading, the
            // fetch-join). If any of them early-returns, the install is
            // aborting before the build phase anyway, and the `JoinSet`
            // drop cancels the in-flight probe so no detached task keeps
            // doing network I/O after the CLI has errored. The verdict
            // is consumed via `join_next()` on the success path below.
            let mut fresh_osv_set: tokio::task::JoinSet<miette::Result<AdvisoryVerdict>> =
                tokio::task::JoinSet::new();
            fresh_osv_set.spawn(async move {
                super::add_supply_chain::run_post_resolve_osv_routing(
                    &fresh_osv_cwd,
                    &fresh_osv_graph,
                    fresh_osv_network_mode,
                    aube_store::dirs::cache_dir().as_deref(),
                    fresh_resolution,
                    fresh_osv_transitive_check,
                    osv_settings.advisory_check,
                    osv_settings.advisory_check_on_install,
                    osv_settings.advisory_bloom_check,
                    osv_settings.advisory_check_every_install,
                )
                .await
            });
            lockfile_vetted = provenance.lockfile_vetted;

            // Bun-compatible security scanner runs against the
            // *resolved* graph — full transitive set with concrete
            // versions, matching Bun's contract. Fires before fetch
            // so a `fatal` advisory aborts without wasting bandwidth
            // on tarball downloads. Fail-closed on any subprocess
            // failure (see `commands::security_scanner`); empty
            // `securityScanner` (the default) short-circuits to a
            // no-op without spawning `node`.
            let scanner = super::with_settings_ctx(&cwd, aube_settings::resolved::security_scanner);
            if !scanner.is_empty() {
                let scanner_packages =
                    super::security_scanner::resolved_packages_for_scanner(&graph);
                super::security_scanner::run_scanner(&scanner, &cwd, &scanner_packages).await?;
            }

            control::check_cancelled()?;
            if let Some(p) = prog_ref {
                p.set_phase("fetching");
            }
            tracing::debug!(
                "phase:resolve (fresh) {:.1?} ({} packages){}",
                phase_start.elapsed(),
                graph.packages.len(),
                phase_no_work_marker(graph.packages.is_empty())
            );
            phase_timings.record("resolve", phase_start.elapsed());
            drop(_diag_resolve);
            aube_util::diag::instant(aube_util::diag::Category::Install, "resolve_end", None);

            // fetch_handle streams imported (dep_path, index) tuples
            // into the materializer, which reflinks each into
            // ~/.cache/aube/virtual-store. Used to run serially after
            // fetch as link step 1. Now overlaps with in-flight
            // downloads and post-resolve bookkeeping. Link step 1
            // below hits pkg_nm_dir.exists() fast path and only writes
            // the per-project .aube/<dep_path> symlink.
            let materialize_phase_start = std::time::Instant::now();
            let materialize_graph_arc = std::sync::Arc::new(filter_graph_for_install(
                &cwd,
                &workspace_packages,
                &graph,
                &opts,
                &link_scope,
                false,
            ));
            prewarmed_graph =
                cfg!(debug_assertions).then(|| std::sync::Arc::clone(&materialize_graph_arc));
            let materialize_strategy = resolve_link_strategy(&cwd, &settings_ctx, effective_gvs)?;
            let (materialize_patches, materialize_patch_hashes) =
                crate::patches::load_patches_for_linker(&cwd, &graph)?;
            // Shared with the catch-up fetch below, which needs it to
            // classify already-linked packages the same way the linker
            // will.
            let materialize_virtual_store_plan = plan_virtual_store(VirtualStorePlanInputs {
                cwd: &cwd,
                graph: &materialize_graph_arc,
                store: &store,
                link_strategy: materialize_strategy,
                virtual_store_dir_max_length,
                use_global_virtual_store_override: prewarm_gvs_override,
                patch_hashes: materialize_patch_hashes,
                node_version: node_version_for_prewarm.clone(),
                build_policy: build_policy_for_prewarm.clone(),
                removes_outdated_entries,
                default_trust_enabled,
                force: opts.force,
            })
            .await?;
            let materialize_inputs = GvsPrewarmInputs {
                graph: materialize_graph_arc.clone(),
                store: store.clone(),
                cwd: cwd.clone(),
                virtual_store_dir_max_length,
                link_strategy: materialize_strategy,
                link_concurrency: link_concurrency_setting,
                patches: materialize_patches,
                use_global_virtual_store_override: prewarm_gvs_override,
                virtual_store_plan: materialize_virtual_store_plan.clone(),
                virtual_store_dir: aube_dir.clone(),
            };
            aube_util::diag::instant(
                aube_util::diag::Category::Install,
                "materialize_spawn",
                None,
            );
            let (materialize_tx, materialize_handle) =
                spawn_gvs_prewarm(skip_prewarm, locked_gate.cleared(), materialize_inputs);
            // Not received if the fetch has failed, which its handle says below.
            let lacking = UnfetchedArchives::of(materialize_graph_arc.clone(), write_kind, true);
            let _ = materializer_starts.send((materialize_tx, lacking));

            // On fetch err, await the materializer (don't abort): the
            // failing fetch task drops its `tx`, so the materializer's
            // `rx` closes and it exits naturally. Awaiting first lets a
            // real materializer error (the likely root cause of a
            // generic "materializer task exited..." fetch err) surface
            // instead.
            let _diag_fetch_wait =
                aube_util::diag::Span::new(aube_util::diag::Category::Install, "phase_fetch_await");
            let fetch_phase_start = std::time::Instant::now();
            let fetch_result = match fetch_handle.await.into_diagnostic()? {
                Ok(v) => v,
                Err(e) => {
                    // Fetch failed → install is aborting, no build script
                    // will run. Dropping `fresh_osv_set` aborts the
                    // in-flight OSV probe so it doesn't keep doing
                    // network I/O after the CLI has errored.
                    drop(fresh_osv_set);
                    return Err(combine_install_pipeline_errors(materialize_handle, e).await);
                }
            };
            // Gate: consume the OSV verdict that ran concurrently with
            // the download tail. Strictly before link + finalize, so a
            // `MAL-*` finding aborts (via `?`) before any dependency
            // build / lifecycle script can execute. Posture unchanged —
            // only the `await` point moved past the fetch tail. The
            // `join_next()` Option is `Some` (we spawned exactly one
            // task); inner `?` surfaces an OSV finding / required-check
            // failure, outer `?` a task-join panic.
            osv_verdict = match fresh_osv_set.join_next().await {
                Some(joined) => joined.into_diagnostic()??,
                None => unreachable!("OSV JoinSet had exactly one spawned task"),
            };
            locked_gate.pass(Some(&graph)).await?;
            control::check_cancelled()?;
            let (canonical_indices, mut cached, mut fetched, computed_integrities, lacking) =
                fetch_result;
            unfetched = lacking;
            tracing::debug!(
                "phase:fetch {:.1?} ({fetched} packages, {cached} cached){}",
                fetch_phase_start.elapsed(),
                phase_no_work_marker(fetched == 0)
            );
            phase_timings.record("fetch", fetch_phase_start.elapsed());
            drop(_diag_fetch_wait);
            aube_util::diag::instant(aube_util::diag::Category::Install, "fetch_await_end", None);
            // Drain the materializer; its stats get rolled into the
            // final link stats below. Errors abort the install just like
            // a failing link phase would.
            let _diag_mat_wait = aube_util::diag::Span::new(
                aube_util::diag::Category::Install,
                "phase_materialize_await",
            );
            let (prewarm_stats, prewarm_hashes_from_task) =
                materialize_handle.await.into_diagnostic()??;
            drop(_diag_mat_wait);
            aube_util::diag::instant(
                aube_util::diag::Category::Install,
                "materialize_await_end",
                None,
            );
            prewarm_graph_hashes = prewarm_hashes_from_task;
            tracing::debug!(
                "phase:prewarm-gvs {:.1?} ({} packages, {} files){}",
                materialize_phase_start.elapsed(),
                prewarm_stats.packages_linked,
                prewarm_stats.files_linked,
                phase_no_work_marker(prewarm_stats.files_linked == 0)
            );
            phase_timings.record("prewarm_gvs", materialize_phase_start.elapsed());

            // The fetch coordinator streamed `ResolvedPackage`s from the
            // resolver's *first pass*, which uses canonical `name@version`
            // dep_paths. After the resolver's peer-context post-pass, the
            // graph has contextualized dep_paths — same underlying files,
            // but the indices map needs to be re-keyed to match so the
            // linker can find each variant by the dep_path on its
            // `LockedPackage`. Multiple contextualized variants of the
            // same canonical package share a single set of files, so
            // only additional placements need to clone the PackageIndex.
            let mut indices = remap_indices_to_contextualized(canonical_indices, &graph);
            persist_no_integrity_index(&cwd, &graph, &computed_integrities);
            // npm and Bun leave a locked package without a checksum as it is, so for
            // their lockfiles the graph gets the computed ones after it is written. A
            // package pinned elsewhere gets its own in every format, since a frozen
            // install refuses it without one.
            let fills_missing_integrity = !matches!(
                write_kind,
                aube_lockfile::LockfileKind::Npm
                    | aube_lockfile::LockfileKind::NpmShrinkwrap
                    | aube_lockfile::LockfileKind::Bun
            );
            let records_integrity = |pkg: &aube_lockfile::LockedPackage| {
                fills_missing_integrity
                    || post_fetch_client
                        .is_pinned_elsewhere(pkg.registry_name(), pkg.tarball_url.as_deref())
            };
            apply_computed_integrities(&mut graph, &computed_integrities, records_integrity);

            // Write the lockfile in whatever format the project was already
            // using, or the configured creation default when none existed.
            if lockfile_enabled {
                writes_lockfile = true;
                if lockfile_include_tarball_url {
                    crate::commands::record_tarball_urls(&post_fetch_client, &mut graph);
                }
                // What a tarball ships isn't linked beside its package, and what it lacks
                // is. The prewarm didn't know that.
                if write_kind.is_npm() && bundles::record_bundled_packages(&mut graph, &indices) {
                    prewarmed_graph = None;
                    prewarm_graph_hashes = None;
                }
                // Record/refresh the devEngines runtime pin before the
                // graph hits disk (pnpm 10.14+ parity).
                crate::runtime::refresh_lockfile_pin(
                    &mut graph,
                    &manifest,
                    crate::runtime::RuntimeSettings::from_ctx(&settings_ctx),
                    write_kind,
                )
                .await?;
                // Record pnpm's config checksums (pnpm-lock.yaml only) so
                // the written lockfile carries the same drift markers pnpm
                // would. The helper skips non-pnpm formats.
                settings::stamp_pnpm_config_checksums(
                    &mut graph,
                    write_kind,
                    &manifest,
                    &settings_ctx,
                    &pnpmfiles,
                )
                .await?;
                // Annotate the full (pre-host-filter) graph with pnpm-parity
                // snapshot metadata (`optional: true`, `transitivePeerDependencies`)
                // before the write and before the host-only `filter_graph` below.
                crate::commands::prepare_resolved_graph_for_lockfile_write(&mut graph);
                // The hoisted linker installs npm's tree, which a graph read
                // from the lockfile records and a fresh resolve takes from the
                // writer's placement. Read before the write below replaces the
                // file whose tree a rewrite keeps.
                if matches!(resolved_node_linker, aube_linker::NodeLinker::Hoisted)
                    && npm_tree_is_one_file
                {
                    graph.npm_tree = aube_lockfile::npm::tree(
                        &cwd.join(write_kind.filename()),
                        &graph,
                        &manifest,
                    );
                }
                lockfile_write_handle = write_lockfile(&graph, &manifest, &manifests)?;
            } else {
                tracing::debug!("no lockfile: skipping lockfile write");
            }
            let mut lockfile_graph_for_integrity_rewrite = lockfile_enabled.then(|| graph.clone());
            apply_computed_integrities(&mut graph, &computed_integrities, |_| true);

            // Trim the in-memory graph down to host-installable optionals
            // before it reaches the linker. When the resolver widened its
            // platform filter for aube-lock.yaml, the graph (and now the
            // lockfile) carries native packages for every major platform;
            // `node_modules` must still only get the host's. Mirrors the
            // filter pass the lockfile-happy branch above runs against a
            // parsed lockfile. A no-op when the manifest didn't trigger
            // widening (graph was already host-only).
            optional_engines = aube_resolver::platform::filter_graph(&mut graph, &optional_filter);

            // Reconcile the progress denominator and the running
            // estimated-download total. The streaming pass bumped
            // `inc_total` once per *resolved* package and recorded
            // each `unpacked_size`; `filter_graph` just dropped the
            // platform-mismatched optionals, so both totals overcount
            // by the culled entries (the historical "stays at 90%"
            // and over-inflated `~X MB` segments). Resetting against
            // the surviving graph produces a stable cur/total ratio
            // and a size estimate that reflects only what will
            // actually install.
            //
            // A filtered dependency selection fetches only what it links, so
            // the registry tarballs it deferred and dropped leave both totals.
            let install_graph = if opts.dep_selection.is_filtered() {
                Some(filter_graph_for_install(
                    &cwd,
                    &workspace_packages,
                    &graph,
                    &opts,
                    &link_scope,
                    false,
                ))
            } else {
                None
            };
            let skipped_by_selection = |dep_path: &str, pkg: &aube_lockfile::LockedPackage| {
                install_graph.as_ref().is_some_and(|g| {
                    pkg.local_source.is_none()
                        && !g.holds(dep_path)
                        && !indices.contains_key(dep_path)
                })
            };
            if let Some(p) = prog_ref {
                let counted = || {
                    graph
                        .packages
                        .iter()
                        .filter(|(k, v)| !skipped_by_selection(k, v))
                        .map(|(k, _)| k)
                };
                p.set_total(counted().count());
                p.reconcile_estimated_bytes(counted());
            }

            // Catch-up fetch: the streaming coordinator deferred
            // mismatched registry tarballs on the assumption
            // `filter_graph` would drop them. Anything still in
            // `graph.packages` without a store index is a survivor
            // (i.e. reached via a non-optional edge) and needs its
            // tarball before the linker runs. In practice this set is
            // usually empty: platform-constrained packages are almost
            // always `optionalDependencies`, and `filter_graph` culls
            // those. What is left is a required package whose `engines`
            // or `os`/`cpu` this host doesn't meet — we still install it
            // with a warning, matching pnpm's `packageIsInstallable`
            // behavior.
            let missing_packages: BTreeMap<String, aube_lockfile::LockedPackage> = graph
                .packages
                .iter()
                // Scope to what the streaming skip above can have
                // deferred: registry tarballs, local sources whose own
                // manifest fails the host check (a required native
                // `filter_graph` kept), the ones whose scripts run as
                // they are fetched, and the copies of workspace projects,
                // which a resolve settles last. Every other local source
                // already ran its `import_local_source` + `inc_reused`
                // up front; link-only deps legitimately leave no
                // `indices` entry, so a plain `!indices.contains_key`
                // filter would re-import them and double-credit `reused`
                // (reused > resolved → WARN_AUBE_PROGRESS_OVERFLOW).
                .filter(|(dep_path, pkg)| {
                    !indices.contains_key(*dep_path)
                        && !unfetched.contains(pkg)
                        && !skipped_by_selection(dep_path, pkg)
                        && (pkg.local_source.as_ref().is_none_or(|source| {
                            fetch_defer_scripts && runs_scripts_when_fetched(source)
                                || matches!(source, aube_lockfile::LocalSource::Directory(_))
                        }) || !optional_filter.fits(&pkg.os, &pkg.cpu, &pkg.libc, &pkg.engines))
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !missing_packages.is_empty() {
                tracing::debug!(
                    "catch-up fetch for {} package(s) deferred by the streaming filter but kept by filter_graph",
                    missing_packages.len()
                );
                let catchup_start = std::time::Instant::now();
                let cwd_for_catchup_client = cwd.clone();
                let catchup_network_mode = opts.network_mode;
                let project_local_dep_paths = if effective_gvs {
                    gvs::legacy_vite_project_local_closure(&graph)
                } else {
                    Default::default()
                };
                let (catchup_indices, catchup_cached, catchup_fetched, catchup_integrities) =
                    fetch_packages_with_root(
                        &missing_packages,
                        &store,
                        || {
                            std::sync::Arc::new(
                                make_client(&cwd_for_catchup_client)
                                    .with_network_mode(catchup_network_mode),
                            )
                        },
                        prog_ref,
                        &cwd,
                        &aube_dir,
                        &packument_cache_dir,
                        /*materialize_tx=*/ None,
                        // Same warm-store-verify gate as the primary fetch
                        // above: re-enable the workspace `AlreadyLinked`
                        // shortcut only under fast-trust.
                        /*already_linked_shortcut=*/
                        (trusts_links
                            && !(store_goes
                                || explicit_store_dir_override
                                || has_workspace && warm_store_verify()))
                        .then_some(&materialize_virtual_store_plan),
                        &project_local_dep_paths,
                        virtual_store_dir_max_length,
                        source_scripts,
                        network_concurrency_setting,
                        verify_store_integrity_setting,
                        strict_store_integrity_setting,
                        strict_store_pkg_content_check_setting,
                        opts.git_prepare_depth,
                        inherited_build_policy_for_git_prepare.clone(),
                        resolve_git_shallow_hosts(&settings_ctx),
                        aube_settings::resolved::deploy_all_files(&settings_ctx),
                        &mut unfetched,
                    )
                    .await?;
                if !catchup_integrities.is_empty() {
                    apply_computed_integrities(&mut graph, &catchup_integrities, |_| true);
                    if let Some(lock_graph) = lockfile_graph_for_integrity_rewrite.as_mut()
                        && apply_computed_integrities(
                            lock_graph,
                            &catchup_integrities,
                            records_integrity,
                        )
                    {
                        // The integrity rewrite overwrites the lockfile the
                        // overlapped write produced. Join the in-flight write
                        // first so the two never race the same atomic-write
                        // rename and the on-disk result is the rewrite (the
                        // serial ordering the inline path had: write, then
                        // catch-up rewrite). Consumes the handle so the
                        // post-match join is a no-op.
                        if let Some(handle) = lockfile_write_handle.take() {
                            lockfile_write_overlap::join(handle).await?;
                        }
                        // Same `time:`-strip the main write applied: this
                        // rewrite overwrites that output, so it must honor
                        // `persist_times` identically or it re-introduces a
                        // `time:` block on non-time-based lockfiles.
                        let lock_write_graph = lockfile_write_overlap::lockfile_graph_for_write(
                            lock_graph,
                            persist_times,
                        );
                        lockfile_write_overlap::write_one(
                            &lock_write_graph,
                            &manifest,
                            &manifests,
                            &cwd,
                            write_kind,
                            shared_workspace_lockfile,
                            has_workspace,
                            lockfile_write_selection.as_ref(),
                            false,
                        )
                        .wrap_err("failed to record the computed integrity")?;
                    }
                }
                indices.extend(catchup_indices);
                cached += catchup_cached;
                fetched += catchup_fetched;
                phase_timings.record("catchup_fetch", catchup_start.elapsed());
            }

            (graph, indices, cached, fetched)
        }
        Err(aube_lockfile::Error::NotFound(_)) => {
            // Reachable when mode == Frozen, strict_no_lockfile == true,
            // and no lockfile is on disk. Today that's `aube ci` /
            // `aube clean-install`, which match `npm ci` semantics.
            return Err(no_lockfile_error(&cwd, write_kind));
        }
        Err(e) => {
            return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile");
        }
    };

    tracing::debug!("Packages: {cached_count} cached, {fetch_count} fetched");

    // `catalogPrune` (gated by the setting) rewrites
    // `aube-workspace.yaml` / `pnpm-workspace.yaml` to drop entries no
    // importer references. Runs once after we have the final graph so
    // the same helper covers both lockfile-read and fresh-resolve
    // paths (the `--lockfile-only` short-circuit above already handled
    // its own return). Pruning is independent of the lockfile write
    // below since the resolver already recorded the used subset in
    // `graph.catalogs`.
    maybe_cleanup_unused_catalogs(
        &cwd,
        &settings_ctx,
        &manifests,
        &workspace_catalogs,
        &graph.catalogs,
    )?;

    // 5a. The verdict on what was resolved, now that the lockfile is written.
    //     Without `strict-peer-dependencies`, unmet peers are silent, matching
    //     bun/npm/yarn: a warning for every mismatch buried the few that matter.
    unmet_peers?;

    // 5b. Apply --prod / --dev / --no-optional filters. Drops the corresponding
    //     direct dep roots from every importer and prunes transitive packages
    //     only reachable through them. The filtered graph is what gets passed
    //     to the linker, so node_modules won't contain the excluded deps.
    //     The lockfile on disk is untouched.
    let mut graph_for_link =
        filter_graph_for_install(&cwd, &workspace_packages, &graph, &opts, &link_scope, true);
    let later = match keeps_lockfile {
        true => aube_resolver::AddedLater::ByInstall,
        false => aube_resolver::AddedLater::ByCommand,
    };
    if unfetched.leave_out(&mut graph_for_link, later)? {
        lacks_optional = true;
        prewarmed_graph = None;
        prewarm_graph_hashes = None;
    }
    // npm's peers can give one version several entries, where the resolve had one.
    let mut package_indices = package_indices;
    if link_scope.legacy_peers.is_some() {
        let read = graph.packages.iter();
        let read = read.filter(|(dep_path, _)| package_indices.contains_key(*dep_path));
        let read = read.map(|(dep_path, pkg)| (pkg.archive_key(), dep_path));
        let read: BTreeMap<String, &String> = read.collect();
        for (dep_path, pkg) in &graph_for_link.packages {
            if !package_indices.contains_key(dep_path)
                && let Some(read_as) = read.get(&pkg.archive_key())
            {
                let index = package_indices[*read_as].clone();
                package_indices.insert(dep_path.clone(), index);
            }
        }
    }
    // The hoisted linker takes nothing from the prewarm, and its graph has npm's tree
    // only since the lockfile was written.
    debug_assert!(
        matches!(resolved_node_linker, aube_linker::NodeLinker::Hoisted)
            || prewarmed_graph.is_none_or(|it| links_alike(&it, &graph_for_link)),
        "the prewarm put another graph into the store than this install links"
    );

    // 5c. Validate root + dependency `engines.node` constraints against
    //     the current Node version. Runs against `graph_for_link` so
    //     `--prod` / `--no-optional` excluded packages don't trip
    //     `engine-strict`: a dev-only dep pinning Node >=20 should not
    //     block a Node 18 production install. Defaults to warning on
    //     mismatch; fails the install when `engine-strict` is set and the
    //     project's package manager has such a rule. Packages with
    //     unparseable versions or ranges are treated as "no opinion" so
    //     malformed fields or unusual Node builds don't block installs.
    // 5c. Resolve node version, build policy, and validate engines.
    //     All three go through the `settings_ctx` loaded once at the
    //     top of `run`, so there's a single `.npmrc` read and a
    //     single workspace-yaml parse for the whole install.
    let engine_strict =
        write_kind.honors_engine_strict() && aube_settings::resolved::engine_strict(&settings_ctx);
    // `childConcurrency` caps how many dep lifecycle scripts run in
    // parallel during the post-link allowBuilds phase. Matches pnpm's
    // default of 5 when unset. Zero gets clamped up to 1 inside
    // `run_dep_lifecycle_scripts` so a malformed config can't wedge
    // the install.
    let child_concurrency = aube_settings::resolved::child_concurrency(&settings_ctx) as usize;
    let (jail_policy, jail_policy_warnings) =
        JailBuildPolicy::from_settings(&settings_ctx, &ws_config_shared);
    let node_version_override = aube_settings::resolved::node_version(&settings_ctx);
    // Two questions with two answers: the `engines.node` check honors the
    // validation-only `node-version` override; the ABI cache keys must reflect
    // the Node that actually compiles the artifacts, which the override never
    // switches.
    let node_version = crate::engines::effective_node_version(node_version_override.as_deref());
    let build_node_version = crate::engines::build_node_version();
    crate::engines::run_checks(
        // The tree on disk is the old one.
        (!store_goes).then_some(aube_dir.as_path()),
        &manifest,
        &manifests,
        &graph_for_link,
        &package_indices,
        node_version.as_deref(),
        engine_strict,
        virtual_store_dir_max_length,
        aube_util::embedder().self_engines_check,
    )?;

    // Emit policy-config warnings regardless of `--ignore-scripts`.
    // User wants to know about typos in `allowBuilds` even if scripts
    // will not run, otherwise they reenable scripts later and wonder
    // why nothing runs. Bar is active here (set_phase=linking comes
    // soon, set_phase=fetching already ran). Raw eprintln smears
    // output across bar frames. Route through safe_eprintln which
    // pauses the bar and holds the terminal lock for atomic output.
    for w in &policy_warnings {
        control::output(InstallOutputLevel::Warning, None, w.to_string());
    }
    for w in aube_manifest::workspace::unenforced_settings(settings_ctx.workspace_yaml) {
        control::output(InstallOutputLevel::Warning, None, w);
    }
    for w in &jail_policy_warnings {
        control::output(InstallOutputLevel::Warning, None, w.to_string());
    }

    // Built here (before linking) — the link phase needs it too: the
    // `defaultTrust` floor can authorize a package's build scripts even
    // with no explicit allow rule, and those scripts must see their own
    // deps' bins on PATH, so the per-dep `.bin` linking pass
    // (`link_dep_bins`) has to fire whenever scripts *might* run, not
    // only when an allow rule exists. Same gate the lifecycle phase
    // uses in `finalize.rs`. `from_settings` is pure (reads settings,
    // no I/O), so constructing it early is free.
    let default_trust_floor = default_trust::DefaultTrustFloor::from_settings(
        &settings_ctx,
        opts.minimum_release_age_override,
        osv_verdict == AdvisoryVerdict::Vetted,
        lockfile_vetted,
        inherited_picks,
    )?;
    // Every pre-link gate has passed: only now is it safe to drop a tree
    // linked under the other virtual-store mode (#841), or the one that a
    // clean install replaces.
    let kept_dirs = || {
        let mut keep = vec![store.store_v1_dir(), store.virtual_store_dir()];
        let projects = lockfile_projects.iter();
        keep.extend(projects.filter_map(|dir| aube_lockfile::kept_lockfile_dir(dir)));
        keep
    };
    if let Some(reset) = pending_mode_reset {
        reset.reset(&kept_dirs())?;
    }
    old_tree.remove(&cwd, &aube_dir, kept_dirs, write_kind)?;
    let tree_change = crate::state::TreeChange::begin(&cwd)
        .into_diagnostic()
        .wrap_err("failed to mark the install as unfinished")?;
    crate::state::remove_linked_graph(&cwd);
    if !lockfile_kept {
        for project in &lockfile_projects {
            crate::state::remove_kept_lockfile(project, &settings_ctx);
        }
    }
    let link::LinkPhaseOutput {
        stats,
        node_linker,
        virtual_store_only,
        current_leaf_hashes,
        current_subtree_hashes,
        patch_hashes,
        managed_bin_links,
        injected_copies,
        patched,
    } = link::run_link_phase(link::LinkPhaseInput {
        cwd: &cwd,
        after_unfinished: tree_change.after_unfinished(),
        register_in_store: opts.register_in_store,
        settings_ctx: &settings_ctx,
        node_linker: resolved_node_linker,
        store: store.as_ref(),
        graph_for_link: &graph_for_link,
        package_indices: &package_indices,
        ws_dirs: &ws_dirs,
        manifests: &manifests,
        manifest: &manifest,
        build_policy: &build_policy,
        default_trust_enabled,
        node_version: build_node_version.as_deref(),
        prewarm_graph_hashes: prewarm_graph_hashes.as_ref(),
        aube_dir: &aube_dir,
        modules_dir_name: &modules_dir_name,
        virtual_store_dir_max_length,
        link_concurrency_setting,
        materialization,
        has_workspace,
        removes_outdated_entries,
        ignore_scripts: scripts.ignored(),
        floor_may_allow_any: default_trust_floor.may_allow_any(),
        prog_ref,
        phase_timings: &mut phase_timings,
    })?;
    // Join the overlapped lockfile write before finalize re-reads the
    // graph. The write ran concurrently with the link phase above; a write
    // error surfaces here (it is not dropped). `None` on every inline-write
    // path, so this is a no-op there.
    if let Some(handle) = lockfile_write_handle.take() {
        lockfile_write_overlap::join(handle).await?;
    }
    // CI's frozen mode keeps a lockfile that is there as it is, and writes a missing one.
    if lockfile_enabled
        && (writes_lockfile || !matches!(mode, FrozenMode::Frozen))
        && (shared_workspace_lockfile || !has_workspace)
    {
        sync_with_manifests(
            &cwd,
            write_kind,
            &graph,
            &manifests,
            &manifest,
            edited.as_ref(),
            opts.network_mode,
        )
        .await?;
    }
    for linked in graph.file_link_importers() {
        let path = cwd.join(linked).join("package.json");
        if let Some(read) = resolver_reads.get(&path).or_else(|| drift_reads.get(&path)) {
            manifest_reads.entry(linked.to_string()).or_insert(read);
        }
    }
    let finalized = finalize::run_finalize_phase(finalize::FinalizePhaseInput {
        cwd: &cwd,
        tree_change,
        nested,
        settings_ctx: &settings_ctx,
        store: store.as_ref(),
        graph: &graph,
        graph_for_link: &graph_for_link,
        ws_dirs: &ws_dirs,
        manifests: &manifests,
        manifest_reads: &manifest_reads,
        left_out: &left_out,
        manifest: &manifest,
        lifecycle_manifests: &lifecycle_manifests,
        project_hook_importers: &project_hook_importers,
        root_preinstall_ran_early,
        project_stages: opts.project_stages,
        direct_dep_info: &direct_dep_info,
        deprecations: &deprecations,
        build_policy: &build_policy,
        default_trust_floor: &default_trust_floor,
        jail_policy: &jail_policy,
        stats: &stats,
        patched: &patched,
        managed_bin_links: &managed_bin_links,
        node_linker,
        has_workspace,
        shared_store: effective_gvs,
        virtual_store_only,
        current_leaf_hashes,
        current_subtree_hashes,
        patch_hashes,
        modules_dir_name: &modules_dir_name,
        aube_dir: &aube_dir,
        virtual_store_dir_max_length,
        child_concurrency,
        node_version: build_node_version.as_deref(),
        side_effects_cache_setting,
        side_effects_cache_readonly_setting,
        strict_dep_builds_setting,
        scripts,
        source_scripts: !source_scripts.ignored(),
        links_to_build,
        skip_root_lifecycle: opts.skip_root_lifecycle,
        npm_link_lifecycle: settings::links_file_directories(
            lockfile_enabled.then_some(write_kind),
        ),
        workspace_selection: link_scope.projects,
        lockfile_behind,
        locked_versions_checked: opts.locked_versions_checked || locked_policy.checks(),
        injected_copies,
        optional_engines: (optional_filter.node_version.is_some()
            || !write_kind.skips_optional_by_engine())
        .then_some(optional_engines),
        // A check that could not run, over picks no vetting was inherited for.
        advisory_vetting_owed: osv_verdict == AdvisoryVerdict::Owed && !lockfile_vetted,
        dep_selection: opts.dep_selection,
        cli_flags: &opts.cli_flags,
        cached_count,
        fetch_count,
        start,
        prog_ref,
        phase_timings: &mut phase_timings,
    })
    .await;
    // Finalize writes state before it can still fail on build policy, so
    // drop it on either outcome. What it linked is still what is installed.
    if lacks_optional {
        let _ = crate::state::invalidate_state(&cwd);
    }
    finalized
}

#[cfg(test)]
mod build_may_key_engine_tests {
    use super::*;

    fn pkg(name: &str) -> aube_lockfile::LockedPackage {
        aube_lockfile::LockedPackage {
            name: name.into(),
            version: "1.0.0".into(),
            dep_path: format!("{name}@1.0.0"),
            ..Default::default()
        }
    }

    fn empty_policy() -> aube_scripts::BuildPolicy {
        aube_scripts::BuildPolicy::from_config(&BTreeMap::new(), &[], &[], false).0
    }

    #[test]
    fn floor_trusted_package_keys_the_engine_without_an_explicit_allow() {
        // The regression: the lifecycle phase builds `better-sqlite3` off the
        // default-trust floor, but the virtual-store path folded the engine
        // only for an explicitly allowed package — so its native build landed
        // in a machine-global directory shared by every Node major.
        let policy = empty_policy();
        assert!(
            build_may_key_engine(&policy, &pkg("better-sqlite3"), true),
            "a floor-built package writes native artifacts and must key the engine"
        );
        assert!(
            !build_may_key_engine(&policy, &pkg("better-sqlite3"), false),
            "with the floor off the package cannot build, so the path stays engine-agnostic"
        );
        assert!(
            !build_may_key_engine(&policy, &pkg("left-pad"), true),
            "an unlisted package the floor never trusts must not fold the engine"
        );
    }

    #[test]
    fn floor_trust_does_not_extend_to_non_registry_sources() {
        // Mirrors `DefaultTrustFloor::trusts`: an alias or a file:/git package
        // must not borrow a listed name's bucket.
        let policy = empty_policy();
        let mut local = pkg("better-sqlite3");
        local.local_source = Some(aube_lockfile::LocalSource::Directory("../vendored".into()));
        assert!(!build_may_key_engine(&policy, &local, true));

        let mut hosted = pkg("better-sqlite3");
        hosted.registry_git_hosted = true;
        assert!(!build_may_key_engine(&policy, &hosted, true));
    }
}

#[cfg(test)]
mod graph_hashing_tests {
    use super::*;

    #[test]
    fn a_floor_built_package_keys_its_dependents_to_the_engine() {
        // `better-sqlite3` builds off the `defaultTrust` floor, without an explicit allow.
        let mut graph = aube_lockfile::LockfileGraph::default();
        let mut consumer = locked("app-db");
        consumer
            .dependencies
            .insert("better-sqlite3".into(), "1.0.0".into());
        for pkg in [consumer, locked("better-sqlite3"), locked("left-pad")] {
            graph.packages.insert(pkg.dep_path.clone(), pkg);
        }
        let build_policy = aube_scripts::BuildPolicy::default();
        let hash = |node, default_trust_enabled| {
            GraphHashing {
                project_dir: std::path::Path::new("."),
                build_policy: &build_policy,
                default_trust_enabled,
                node_version: Some(node),
                patch_hashes: &BTreeMap::new(),
            }
            .hash(&graph, &Default::default())
            .node_hash
        };
        let changed = |default_trust_enabled| {
            let (node22, node24) = (
                hash("22.15.0", default_trust_enabled),
                hash("24.0.0", default_trust_enabled),
            );
            let packages = graph.packages.keys();
            let changed = packages.filter(|&dep_path| node22[dep_path] != node24[dep_path]);
            changed.map(String::as_str).collect::<Vec<_>>()
        };
        assert_eq!(changed(true), ["app-db@1.0.0", "better-sqlite3@1.0.0"]);
        assert!(changed(false).is_empty(), "nothing in this graph may build");
    }

    #[test]
    fn a_denied_package_never_shares_a_path_with_its_built_copy() {
        // On the default-trust list, so only an explicit decision separates
        // the two.
        let pkg = locked("better-sqlite3");
        let policy = |allow: bool| {
            let rules = BTreeMap::from([(
                "better-sqlite3".to_string(),
                aube_manifest::AllowBuildRaw::Bool(allow),
            )]);
            aube_scripts::BuildPolicy::from_config(&rules, &[], &[], false).0
        };
        assert!(build_may_key_engine(&policy(true), &pkg, true));
        assert!(!build_may_key_engine(&policy(false), &pkg, true));
    }

    #[test]
    fn build_keys_follow_the_last_install_that_linked_each_package() {
        let graph = |names: &[&str]| {
            let mut graph = aube_lockfile::LockfileGraph::default();
            for name in names {
                graph.packages.insert(format!("{name}@1.0.0"), locked(name));
            }
            graph
        };
        let keys = |linked: &aube_lockfile::LockfileGraph, allow: &[&str], node: &str| {
            let rules = allow
                .iter()
                .map(|name| (name.to_string(), aube_manifest::AllowBuildRaw::Bool(true)))
                .collect();
            let policy = aube_scripts::BuildPolicy::from_config(&rules, &[], &[], false).0;
            let floor = DefaultTrustFloor::rebuilding(["a@1.0.0".to_string()].into());
            let hashing = GraphHashing {
                project_dir: std::path::Path::new(""),
                build_policy: &policy,
                default_trust_enabled: false,
                node_version: Some(node),
                patch_hashes: &BTreeMap::new(),
            };
            BuildKeys::new(linked, &hashing, &floor, true)
        };
        let (all, only_b) = (graph(&["a", "b", "c"]), graph(&["b"]));

        let full = keys(&all, &["a", "b"], "22.15.0");
        assert!(full.covers("a@1.0.0", Some("22.16.0")));
        assert!(!full.covers("c@1.0.0", Some("22.16.0")), "not allowed");
        assert!(!full.covers("a@1.0.0", Some("24.0.0")), "another Node ABI");

        // `--filter` relinks `b` alone, now denied; `c` was approved since.
        let filtered = keys(&only_b, &["a", "c"], "22.15.0").keeping(full, &only_b);
        assert!(filtered.covers("a@1.0.0", Some("22.15.0")));
        assert!(!filtered.covers("b@1.0.0", Some("22.15.0")));
        assert!(!filtered.covers("c@1.0.0", Some("22.15.0")), "not relinked");
        assert!(filtered.hashes.keys().eq(&filtered.packages));
        let switched = keys(&only_b, &["b"], "24.0.0").keeping(filtered, &only_b);
        assert!(!switched.covers("a@1.0.0", Some("24.0.0")));
        assert_eq!(switched.trusted, ["a@1.0.0".to_string()].into());
        assert!(switched.hashes.keys().eq(&switched.packages));
        assert!(switched.hashes_on(Some("22.15.0")).is_empty());
    }

    fn locked(name: &str) -> aube_lockfile::LockedPackage {
        aube_lockfile::LockedPackage {
            name: name.into(),
            version: "1.0.0".into(),
            integrity: Some(format!("sha512-{name}")),
            dep_path: format!("{name}@1.0.0"),
            ..Default::default()
        }
    }
}

/// What an install links beyond its dependency selection, the same for every
/// graph it derives for fetching, materializing and linking.
struct LinkScope<'a> {
    optional_filter: &'a aube_resolver::OptionalFilter,
    /// The projects to link, or `None` for every one. See
    /// [`workspace::linked_workspace_selection`].
    projects: Option<std::collections::BTreeSet<String>>,
    /// The manifest of every project, under npm's `legacy-peer-deps` in the isolated layout.
    /// Packages and projects are linked to what npm's tree has for their peers then.
    legacy_peers: Option<Vec<(String, aube_manifest::PackageJson)>>,
    /// `None` for a layout where a package finds what its manifest doesn't name without
    /// them, as under npm.
    database_peers: Option<aube_resolver::DatabasePeers<'a>>,
    /// The names the hidden hoist admits, under the shared store. A package there can't
    /// see that hoist, so it is linked to what the hoist would have shown it for the
    /// optional peers it declares.
    optional_peer_hoist: Option<aube_linker::NamePatterns>,
}

/// The part of `graph` that the sections and projects this install selects
/// reach.
fn selected_for_install(
    cwd: &std::path::Path,
    workspace_packages: &[std::path::PathBuf],
    graph: &aube_lockfile::LockfileGraph,
    opts: &InstallOptions,
    scope: &LinkScope<'_>,
) -> aube_lockfile::LockfileGraph {
    if !opts.dep_selection.is_filtered() && scope.projects.is_none() {
        let mut graph = graph.clone();
        aube_resolver::platform::filter_graph(&mut graph, scope.optional_filter);
        return graph;
    }
    filter_graph_for_install(cwd, workspace_packages, graph, opts, scope, false)
}

/// The graph this install links: what `graph` has for this host, the dependency
/// selection and the projects, with the links that no lockfile records.
///
/// The prewarm writes store entries from it while the downloads run, and the link phase
/// then takes each entry it finds. An entry's name is a hash of what the graph links it
/// to, so a second way to derive that graph fills an entry with links that its name
/// doesn't stand for, or leaves a package in two folders and a program with two
/// instances of it. The steps depend on each other in this order: a package that only
/// another platform installs is neither a reason to keep something nor a target for a
/// link.
fn filter_graph_for_install(
    cwd: &std::path::Path,
    workspace_packages: &[std::path::PathBuf],
    graph: &aube_lockfile::LockfileGraph,
    opts: &InstallOptions,
    scope: &LinkScope<'_>,
    log_dropped_packages: bool,
) -> aube_lockfile::LockfileGraph {
    let mut graph = graph.clone();
    aube_resolver::platform::filter_graph(&mut graph, scope.optional_filter);
    // A `file:` directory npm links is not a project of its own: it is
    // installed through the edge that links it, so it goes with the projects
    // that still reach it once the selection has dropped what it drops.
    let members: std::collections::BTreeSet<String> = workspace_packages
        .iter()
        .filter_map(|dir| crate::commands::workspace_importer_path(cwd, dir).ok())
        .collect();
    let linked: std::collections::BTreeSet<String> = graph
        .file_link_importers()
        .into_iter()
        .filter(|path| !members.contains(*path))
        .map(str::to_string)
        .collect();
    let selected = if opts.dep_selection.is_filtered() {
        let sel = opts.dep_selection;
        // `--no-optional` omits optional dependencies at every depth, not
        // only the importer's own: readers mirror a package's optional
        // edges into `dependencies`, so cut them before the closure walk. A
        // package also reached through a required edge stays.
        if sel.skip_optional() {
            for pkg in graph.packages.values_mut() {
                for name in std::mem::take(&mut pkg.optional_dependencies).into_keys() {
                    pkg.dependencies.remove(&name);
                }
            }
        }
        let selected = sel.select(&graph);
        let dropped = graph.packages.len() - selected.packages.len();
        if log_dropped_packages && dropped > 0 {
            tracing::debug!("{}: skipping {dropped} packages", sel.label());
        }
        selected
    } else {
        graph
    };
    // Before the projects are selected, or which of them an install names would decide what
    // a package that they share is linked to.
    let mut selected = selected;
    if let Some(manifests) = &scope.legacy_peers {
        aube_lockfile::npm::link_peers(&mut selected, |importer| {
            let project = manifests.iter().find(|(path, _)| path == importer);
            project.map(|(_, manifest)| manifest)
        });
    }
    let selected = match &scope.database_peers {
        Some(peers) => peers.link(selected, cwd),
        None => selected,
    };

    let projects = match &scope.projects {
        Some(projects) => projects.clone(),
        None => {
            let importers = selected.importers.keys();
            let projects = importers.filter(|path| !linked.contains(*path));
            projects.cloned().collect()
        }
    };
    let keep = selected.reach_linked_importers(projects, &linked);
    let mut installed = if selected.importers.keys().all(|path| keep.contains(path)) {
        selected
    } else {
        filter_graph_to_importers(&selected, &keep)
    };
    // Once more, as only what this install links is a reason to keep a package that doesn't
    // run here, as in pnpm from 11.18 on.
    if opts.dep_selection.is_filtered() || scope.projects.is_some() {
        aube_resolver::platform::filter_graph(&mut installed, scope.optional_filter);
    }
    if let Some(names) = &scope.optional_peer_hoist {
        installed.link_unresolved_optional_peers(&|name| names.matches(name));
    }
    installed
}

/// Whether two graphs link the same packages to the same packages.
fn links_alike(a: &aube_lockfile::LockfileGraph, b: &aube_lockfile::LockfileGraph) -> bool {
    a.packages.len() == b.packages.len()
        && a.packages.iter().all(|(key, pkg)| {
            let other = b.packages.get(key);
            other.is_some_and(|other| pkg.dependencies == other.dependencies)
        })
}

fn has_explicit_store_dir_override(cli_flags: &[(String, String)]) -> bool {
    super::has_embedder_store_override()
        || aube_settings::values::string_from_cli("storeDir", cli_flags).is_some()
}

/// Run pnpm's root-only pre-resolution hook from the workspace/lockfile root.
///
/// Kept as a command-level boundary because `update` resolves before chaining
/// into the install pipeline and must invoke the same hook before its resolver.
pub(crate) async fn run_dev_preinstall(
    scripts: super::LifecycleScripts,
    project_dir: &std::path::Path,
    dry_run: bool,
    lockfile_only: bool,
    initialize_environment_for: Option<&str>,
) -> miette::Result<()> {
    if !scripts.project_hooks() || dry_run || lockfile_only {
        return Ok(());
    }
    let root_dir =
        crate::dirs::find_workspace_root(project_dir).unwrap_or_else(|| project_dir.to_path_buf());
    if let Some(command) = initialize_environment_for {
        super::ready_project_scripts(&root_dir, command).await?;
    }
    let root_manifest = super::load_manifest_or_default(&root_dir)?;
    let modules_dir_name = super::resolve_modules_dir_name_for_cwd(&root_dir);
    run_root_lifecycle_script(
        scripts,
        &root_dir,
        &modules_dir_name,
        &root_manifest,
        "pnpm:devPreinstall",
    )
    .await
}

/// The workspace root's `preinstall`, for a command that changes the
/// lockfile itself before chaining an install (`update`). pnpm runs it
/// before resolution, so a failing guard leaves the lockfile untouched.
pub(crate) async fn run_root_preinstall(
    scripts: super::LifecycleScripts,
    project_dir: &std::path::Path,
    lockfile_only: bool,
    command: &str,
) -> miette::Result<()> {
    if !scripts.project_hooks() || lockfile_only {
        return Ok(());
    }
    let root_dir =
        crate::dirs::find_workspace_root(project_dir).unwrap_or_else(|| project_dir.to_path_buf());
    let root_manifest = super::load_manifest_or_default(&root_dir)?;
    if !root_manifest
        .scripts
        .contains_key(aube_scripts::LifecycleHook::PreInstall.script_name())
        || super::with_settings_ctx(&root_dir, aube_settings::resolved::virtual_store_only)
    {
        return Ok(());
    }
    super::ready_project_scripts(&root_dir, command).await?;
    let modules_dir_name = super::resolve_modules_dir_name_for_cwd(&root_dir);
    run_importer_lifecycle(
        scripts,
        &root_dir,
        &root_dir,
        ".",
        &modules_dir_name,
        &root_manifest,
        aube_scripts::LifecycleHook::PreInstall,
    )
    .await
}

#[cfg(test)]
mod computed_integrity_tests {
    use super::*;

    #[test]
    fn computed_integrity_updates_peer_variants() {
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.packages.insert(
            "consumer@1.0.0(peer@2.0.0)".into(),
            aube_lockfile::LockedPackage {
                name: "consumer".into(),
                version: "1.0.0".into(),
                dep_path: "consumer@1.0.0(peer@2.0.0)".into(),
                ..Default::default()
            },
        );
        graph.packages.insert(
            "already@1.0.0".into(),
            aube_lockfile::LockedPackage {
                name: "already".into(),
                version: "1.0.0".into(),
                dep_path: "already@1.0.0".into(),
                integrity: Some("sha512-existing".into()),
                ..Default::default()
            },
        );
        let computed = BTreeMap::from([
            (
                "consumer@npm:consumer@1.0.0".into(),
                "sha512-computed".into(),
            ),
            ("already@npm:already@1.0.0".into(), "sha512-new".into()),
        ]);

        apply_computed_integrities(&mut graph, &computed, |_| true);

        assert_eq!(
            graph.packages["consumer@1.0.0(peer@2.0.0)"]
                .integrity
                .as_deref(),
            Some("sha512-computed")
        );
        assert_eq!(
            graph.packages["already@1.0.0"].integrity.as_deref(),
            Some("sha512-existing")
        );
    }
}

#[cfg(test)]
mod explicit_store_dir_override_tests {
    use super::has_explicit_store_dir_override;

    #[test]
    fn recognizes_canonical_and_kebab_case_cli_keys() {
        assert!(has_explicit_store_dir_override(&[(
            "storeDir".into(),
            "/store".into(),
        )]));
        assert!(has_explicit_store_dir_override(&[(
            "store-dir".into(),
            "/store".into(),
        )]));
        assert!(!has_explicit_store_dir_override(&[(
            "cache-dir".into(),
            "/cache".into(),
        )]));
    }
}
