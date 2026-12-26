mod allowed_sources;
mod asked;
mod builder;
mod catalog;
mod conversion;
mod direct_dep_info;
mod error;
mod git_workspace;
mod local_drift;
mod local_source;
mod locked_commits;
mod locked_subdeps;
mod locked_versions;
mod named_registry;
mod npm_links;
// `locked_index` is an internal lockfile-reuse index. It is only `pub` under
// the `bench` feature so the `locked_lookup` bench can reach `LockedIndex`;
// the default build keeps it `pub(crate)`, off the public surface.
#[cfg(feature = "bench")]
pub mod locked_index;
#[cfg(not(feature = "bench"))]
pub(crate) mod locked_index;
mod manifest_rewrite;
pub use aube_util::overrides as override_rule;
mod package_ext;
mod peer_context;
pub mod platform;
mod primer;
mod recorded_extensions;
mod resolve;
mod semver_util;
mod trust;
mod types;
mod workspace_spec;

pub use allowed_sources::{SourceNotAllowedDetails, refuse_locked_sources, refuse_new_source};
pub use asked::{AskedBy, unasked_dependency};
pub use direct_dep_info::{AgeGatedUpdate, DirectDepInfo};
pub use error::{
    AgeGateDetails, CatalogDetails, Error, ExoticSubdepDetails, NoMatchDetails,
    RootPathPeerDetails, UndatedDetails, WorkspacePkgNotFoundDetails,
    WorkspaceVersionMismatchDetails,
};
pub use git_workspace::{GitWorkspaceDetails, refuse_locked_git_workspace_names};
pub use local_drift::{
    LocalArchives, LocalDependencyContext, LocalManifests, local_dependency_drift,
};
pub use local_source::{
    LocalManifest, fetch_bun_archive, fetch_git_package_name, fetch_tarball_package_json,
    is_non_registry_specifier, read_local_manifest, read_tarball_package_json,
    resolve_exec_script_path,
};
pub use locked_subdeps::refuse_locked_exotic_subdeps;
pub use locked_versions::{
    LISTED, LockedCheck, LockedFindings, LockedVersion, listed, warn_undated,
};
pub use manifest_rewrite::{rewrite_dependency, rewrite_projects};
pub use named_registry::{archived_version, misplaced_packages};
pub use npm_links::{LinkedDirectories, linked_directory_path, npm_linked_directories};
pub use package_ext::{is_deprecation_allowed, unapplied_extension};
pub use peer_context::{
    AutoInstalledPeers, DatabasePeers, PeerContextOptions, UnmetPeer, apply_peer_contexts,
    detect_unmet_peers, hoist_auto_installed_peers, lends_own_paths, peer_pass_for_import,
    remove_auto_installed_peers, repair_lockfile_peers, resolve_lockfile_peers,
};
pub use platform::{OptionalFilter, SupportedArchitectures, is_supported};
pub use primer::{
    PruneStats as PrimerPruneStats, popular_package_names, popular_package_names_are_ranked,
    prune_cache as prune_primer_cache,
};
pub use recorded_extensions::RecordedExtensions;
pub use semver_util::{
    AgeGateCause, PickResult, is_newer, peer_version_range, pick_direct_version,
    pick_version_for_add,
};
pub use trust::{
    MissingTimeDetails as MissingTrustTimeDetails, PriorTrustEvidence, TrustCheck, TrustCheckError,
    TrustDowngradeDetails, TrustRules, check_no_downgrade, check_no_downgrade_history,
    evidence_for, pick_past_downgrade, strongest_prior_evidence,
};
pub use trust::{PackageVersionPolicy, TrustEvidence, TrustExcludeParseError, TrustExcludeRules};
pub use types::{
    AgeLimit, DependencyPolicy, ExtensionReach, InjectedProjects, LockedReads, MinimumReleaseAge,
    PackageExtension, Pick, Picks, ReadPackageHook, ResolutionMode, ResolvedPackage,
    UndatedVersions,
};

pub const YARN_EXEC_WRAPPER: &str = r#"
const env = JSON.parse(process.env.AUBE_YARN_EXEC_ENV);
globalThis.execEnv = env;
for (const name of ['fs', 'path', 'child_process', 'os', 'crypto', 'url', 'util', 'stream', 'buffer']) {
  globalThis[name] = require(name);
}
(async () => {
  await import(url.pathToFileURL(process.argv[1]).href);
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

use semver_util::satisfies_peer;

#[cfg(test)]
use aube_lockfile::{DirectDep, LocalSource, LockedPackage, LockfileGraph};
#[cfg(test)]
use aube_manifest::PackageJson;
#[cfg(test)]
use error::{
    RegistryErrorKind, build_age_gate, build_no_match, build_release_age_missing_time,
    classify_registry_error, format_registry_help,
};
#[cfg(test)]
use local_source::{dep_path_for, should_block_exotic_subdep};
#[cfg(test)]
use package_ext::{apply_package_extensions, package_selector_matches};
#[cfg(test)]
use peer_context::{apply_hoisted_peer_contexts, effective_peer_suffix, hoist_missing_peers};
#[cfg(test)]
use semver_util::{strip_alias_prefix, version_satisfies};
#[cfg(test)]
use types::format_iso8601_utc;

use aube_lockfile::DepType;
use aube_registry::client::RegistryClient;
use aube_registry::{NamedRegistry, Packument, RegistryPackage};
use aube_util::named_registry::split_registry_version;
use aube_util::overrides::{Blocks, OverrideMap};
use aube_util::{PeerHoisting, RootPathPeers};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

// Re-export shared aube-util collection aliases under the original
// FxHashMap name to avoid touching every call site.
pub(crate) use aube_util::collections::FxMap as FxHashMap;
pub(crate) use aube_util::collections::FxSet as FxHashSet;

/// Reads a linked directory's `package.json`. See
/// [`Resolver::with_linked_manifest_reader`].
pub type LinkedManifestReader =
    std::sync::Arc<dyn Fn(&std::path::Path) -> Option<aube_manifest::PackageJson> + Send + Sync>;

/// Whether an update may move a dependency off its locked version, given its
/// name and the `(name, version)` frames above it, outermost first and none for
/// a direct dependency. See [`Resolver::with_unlocked`].
pub type Unlocked = std::sync::Arc<dyn Fn(&str, &[(String, String)]) -> bool + Send + Sync>;

/// BFS dependency resolver.
pub struct Resolver {
    client: Arc<RegistryClient>,
    cache: FxHashMap<RegistryPackage, Packument>,
    /// Optional channel to stream resolved packages as they're discovered.
    resolved_tx: Option<mpsc::Sender<ResolvedPackage>>,
    /// What went down `resolved_tx`, by key and integrity: projects resolved one after
    /// the other share most of their packages.
    streamed: FxHashSet<(String, Option<String>)>,
    /// Optional disk cache directory for packuments (with ETag revalidation).
    packument_cache_dir: Option<std::path::PathBuf>,
    /// Separate disk cache for full (non-corgi) packuments; only used
    /// when `resolution_mode` is `TimeBased` (which needs the `time:`
    /// map). Defaults to the sibling `packuments-full-v1/` directory
    /// next to `packument_cache_dir`.
    packument_full_cache_dir: Option<std::path::PathBuf>,
    /// When true (pnpm's default), required `peerDependencies` are enqueued
    /// during resolution. An importer's own peers become direct dependencies;
    /// dependency peers remain contextual to the packages that require them.
    /// When false, peers are not auto-installed and unmet dependency peers
    /// still surface through `detect_unmet_peers`.
    auto_install_peers: bool,
    /// pnpm's `exclude-links-from-lockfile`. Round-tripped through the
    /// lockfile's `settings:` header; when true, the pnpm writer omits
    /// `link:` deps from the importer `dependencies:` maps so a
    /// sibling symlink change doesn't churn the lockfile. Defaults to
    /// false (pnpm's default). Does not affect resolution itself, only
    /// the `canonical.settings.exclude_links_from_lockfile` flag the
    /// writer reads.
    exclude_links_from_lockfile: bool,
    /// User-declared override for the host platform triple, used when
    /// deciding whether an optional dep's `os`/`cpu`/`libc` constraints
    /// are satisfied. Empty fields fall back to the host.
    supported_architectures: SupportedArchitectures,
    /// Raw dependency override map from the manifest (selector key →
    /// replacement spec). Round-tripped verbatim through the lockfile
    /// for drift detection; the compiled form in `override_rules` is
    /// what the resolver hot loop actually consults.
    overrides: OverrideMap,
    /// Compiled view of `overrides`. Built by `with_overrides`.
    /// Unparseable selector keys are dropped at compile time so the
    /// matcher never has to think about them.
    override_rules: Vec<override_rule::OverrideRule>,
    /// Which of `override_rules` applies when several match a dependency.
    override_selection: override_rule::OverrideSelection,
    /// Names listed in the root manifest's `pnpm.ignoredOptionalDependencies`.
    /// Any optional dep (root or transitive) whose name is in this set is
    /// dropped before enqueueing — the resolver never fetches or locks it.
    /// Mirrors pnpm's `createOptionalDependenciesRemover` read-package hook.
    ignored_optional_dependencies: BTreeSet<String>,
    /// See [`Resolver::with_plain_ranges`].
    plain_ranges: aube_util::pkg::PlainRanges,
    /// See [`Resolver::with_member_pick`].
    member_pick: aube_util::pkg::MemberPick,
    /// See [`Resolver::with_preferred_members`].
    prefer_members: bool,
    /// pnpm's `resolution-mode`.
    resolution_mode: ResolutionMode,
    /// Project root used to resolve `file:` / `link:` paths to the
    /// target directory. Defaults to the current working directory;
    /// callers set it via `with_project_root`.
    project_root: PathBuf,
    /// Workspace member `name` → importer path, for a caller that
    /// resolves a SUBSET of the workspace's manifests. The driver
    /// otherwise derives this map from the `manifests` slice, which is
    /// only complete when the caller passes every member — true for
    /// install, false for an `update` scoped to one member. Without it
    /// a `workspace:<name>@<range>` alias naming some *other* member
    /// cannot find that member's directory. Manifest-derived entries
    /// are overlaid on top, so a caller passing the full set is
    /// unaffected.
    workspace_member_importers: BTreeMap<String, String>,
    /// See [`Resolver::with_workspace_root_name`].
    workspace_root_name: Option<String>,
    /// When true, resolver-time `exec:` generators are blocked the
    /// same way fetch-time execution is blocked.
    ignore_scripts: bool,
    /// pnpm v11's `minimumReleaseAge` triplet. `None` disables the
    /// supply-chain age gate entirely (matching `minimumReleaseAge: 0`).
    minimum_release_age: Option<MinimumReleaseAge>,
    /// Workspace catalog ranges. Outer key is the catalog name
    /// (`default` for the unnamed `catalog:` field in
    /// `pnpm-workspace.yaml`); inner key is the package name; value is
    /// the version range. When the resolver encounters a `catalog:` or
    /// `catalog:<name>` task range, it rewrites the task in place to
    /// the matching range *before* the override / npm-alias passes,
    /// while preserving the original `catalog:...` text in
    /// `original_specifier` so the lockfile importer keeps the
    /// reference verbatim.
    catalogs: BTreeMap<String, BTreeMap<String, String>>,
    /// Optional `readPackage` hook, invoked once per resolved package
    /// before its transitive deps are enqueued. See [`ReadPackageHook`].
    /// Wired up by `aube` when a `.pnpmfile.cjs` is detected and
    /// `--ignore-pnpmfile` was not set.
    read_package_hook: Option<Box<dyn ReadPackageHook>>,
    dependency_policy: DependencyPolicy,
    /// See [`Resolver::with_highest_locked_version`].
    highest_locked_version: bool,
    /// See [`Resolver::with_archives_by_version`].
    archives_by_version: bool,
    /// See [`Resolver::with_locked_tags`].
    locked_tags: bool,
    locked_reads: LockedReads,
    /// See [`Resolver::with_peers_unlocked`].
    peers_unlocked: bool,
    /// See [`Resolver::with_preferred_versions`].
    preferred_versions: BTreeMap<String, Vec<String>>,
    /// Whether a lockfile that only its versions are read from has registries in its keys.
    registries_in_keys: bool,
    /// See [`Resolver::with_recorded_peers`].
    recorded_lockfile: Option<Arc<aube_lockfile::LockfileGraph>>,
    /// See [`Resolver::with_kept_versions`].
    kept_versions: BTreeMap<String, Vec<String>>,
    /// See [`Resolver::with_manifest_preferences`].
    manifest_specifiers: BTreeMap<String, Vec<String>>,
    /// See [`Resolver::with_highest_preferred_version`].
    highest_preferred_version: bool,
    /// See [`Resolver::with_version_weights`].
    version_weights: Option<aube_util::VersionWeights>,
    /// See [`Resolver::with_locked_commits`].
    locked_commits: locked_commits::LockedCommits,
    /// See [`Resolver::with_npm_links`].
    npm_links: bool,
    /// See [`Resolver::with_linked_paths`].
    linked_paths: bool,
    /// See [`Resolver::with_section_precedence`].
    section_precedence: aube_lockfile::SectionPrecedence,
    /// The `file:` directories a resolve links, project-relative, found from
    /// the importers when `npm_links` is set.
    linked_directories: BTreeSet<String>,
    /// See [`Resolver::with_linked_manifest_reader`].
    linked_manifest_reader: Option<LinkedManifestReader>,
    /// See [`Resolver::with_unlocked`].
    unlocked: BTreeMap<String, Unlocked>,
    /// Each workspace member's name and directory. An npm root links a
    /// member's name to the member, whatever section declares it and with
    /// whatever specifier. Set by each resolve from its importers and
    /// `workspace_member_importers`.
    workspace_members: BTreeMap<String, String>,
    /// Advisory ranges to avoid when resolving audit fixes. The map is
    /// keyed by registry package name and values are npm semver ranges
    /// from `vulnerable_versions`. When a clean satisfying version
    /// exists, it wins over locked/sibling reuse and the normal highest
    /// pick; if not, resolution falls back to the ordinary pick so the
    /// caller can report the advisory as remaining.
    vulnerable_ranges: BTreeMap<String, Vec<String>>,
    /// See [`Resolver::with_picks`].
    picks: Picks,
    /// Hosts for which aube performs shallow git clones, mirroring
    /// pnpm's `git-shallow-hosts`. When a git dep's URL host is in
    /// this list, the store attempts `git fetch --depth 1 origin
    /// <sha>` (falling back to a full fetch if the server refuses);
    /// otherwise it goes straight to a full fetch. Defaults to an
    /// empty list — `aube` populates it from the generated
    /// `aube_settings::resolved::git_shallow_hosts` accessor (which
    /// carries the pnpm-compat default list baked in from
    /// `settings.toml`) via [`Self::with_git_shallow_hosts`]. Library
    /// callers who construct a `Resolver` directly must set it
    /// explicitly if they want the pnpm list; keeping the list in
    /// one place (`settings.toml`) avoids drift.
    git_shallow_hosts: Vec<String>,
    /// Content store consulted, read-only, for a remote tarball the
    /// existing lockfile already pins with an integrity: its manifest is
    /// read from the stored `package.json` instead of downloading the
    /// tarball again. `None` (the default) always downloads.
    store: Option<aube_store::Store>,
    /// See [`Resolver::with_optional_importer_peers`].
    optional_importer_peers: bool,
    /// pnpm's `peersSuffixMaxLength`. When the peer-ID suffix body on a
    /// `dep_path` (the `(name@version)(…)` portion without its outer
    /// parens) would exceed this many bytes, the post-pass replaces the
    /// whole suffix with a parenthesized short hash `(<short-hash>)` —
    /// the first 32 chars of SHA-256 of the body, matching pnpm's
    /// `createPeerDepGraphHash` lockfile format. Default 1000.
    peers_suffix_max_length: usize,
    /// See [`Resolver::with_patch_hashes`].
    patch_hashes: BTreeMap<String, String>,
    /// pnpm's `dedupe-peer-dependents`. When true (pnpm's default),
    /// the peer-context post-pass collapses multiple dep_path variants
    /// of the same canonical package into a single entry when their
    /// peer resolutions are pairwise-equivalent. When false, every
    /// distinct ancestor scope gets its own variant — useful for
    /// debugging peer-context divergence or mimicking pnpm v6/v7
    /// behavior.
    dedupe_peer_dependents: bool,
    /// pnpm's `dedupe-peers`. When true, a peer suffix names each peer
    /// without the peers that peer resolved itself. Defaults to false.
    dedupe_peers: bool,
    /// See [`Self::with_recorded_settings`].
    recorded_settings: aube_lockfile::LockfileSettings,
    /// See [`Self::with_injected_projects`].
    injected_projects: Option<InjectedProjects>,
    /// See [`PeerContextOptions::hoisting`]. Under [`PeerHoisting::Pnpm10`], a
    /// lockfile package that may hold a peer named only in `peerDependenciesMeta`
    /// also goes back to its packument, since a lockfile records one like a
    /// declared `*` peer.
    peer_hoisting: PeerHoisting,
    /// See [`PeerContextOptions::root_path_peers`].
    root_path_peers: RootPathPeers,
    /// pnpm's `resolve-peers-from-workspace-root`. When true (pnpm's
    /// default), an importer's unresolved peer can be satisfied by a
    /// dependency declared in the root importer's `package.json`, even
    /// when no ancestor scope carries that dep. Common monorepo knob:
    /// the workspace root pins shared peers like `react`, and every
    /// subpackage can peer on it without hoisting the version into
    /// every sibling.
    resolve_peers_from_workspace_root: bool,
    /// Every project has a lockfile of its own (`sharedWorkspaceLockfile: false`), so each
    /// finds its peers in that alone, and one that locked other versions keeps them.
    lockfile_per_project: bool,
    /// pnpm's `registry-supports-time-field`. When true, the resolver
    /// trusts the abbreviated (corgi) packument to carry the `time:`
    /// map and keeps using the cheap `fetch_packument_cached` path
    /// even under time-aware resolution (`TimeBased` or
    /// `minimumReleaseAge`). Defaults to false — the same assumption
    /// pnpm and npmjs.org ship with — so the resolver falls back to
    /// the full-packument fetch to get `time:` reliably. No effect
    /// when neither time-based resolution nor `minimumReleaseAge` is
    /// active, since the abbreviated path is already the only one
    /// running.
    registry_supports_time_field: bool,
    /// See [`Resolver::with_full_metadata`].
    full_metadata: bool,
    /// Use the bundled metadata primer even when the configured
    /// registry is not npmjs.org. Intended for npm-compatible mirrors
    /// and controlled benchmarks; tarball URLs are rewritten to the
    /// active registry before cache seeding so installs still fetch
    /// package bytes from the configured source.
    force_metadata_primer: bool,
    pub(crate) packument_network_concurrency: Option<usize>,
}

pub(crate) struct ResolveTask {
    pub(crate) name: String,
    pub(crate) range: String,
    /// The range that the version in `range` stands in for, which counts again where the
    /// release age or the trust policy refuses that version.
    declared: Option<String>,
    dep_type: DepType,
    is_root: bool,
    /// The parent dep_path, for wiring up transitive dep references
    parent: Option<String>,
    /// Which importer this task belongs to (e.g., "." or "packages/app")
    pub(crate) importer: String,
    /// The original specifier from package.json before any rewrites
    /// (e.g. `"npm:real-pkg@^2.0.0"` for an alias, or `"^4.17.0"` for a normal range).
    /// Only set for root deps; retained for diagnostics and skipped-optional
    /// drift metadata even when an override changes the lockfile specifier.
    pub(crate) original_specifier: Option<String>,
    /// Override-applied specifier pnpm records on a direct importer dependency.
    /// `None` when no override fired, so ordinary catalog dependencies continue
    /// to emit their raw `catalog:` manifest specifier.
    lockfile_override_specifier: Option<String>,
    /// Real registry package name for npm-alias tasks.
    ///
    /// When a task arrives with `range` like `"npm:h3@2.0.1-rc.20"`,
    /// the preprocessing loop strips the prefix and sets this field to
    /// the real package name (`"h3"`) while *keeping* `name` as the
    /// user-facing alias (`"h3-v2"`, the key the package.json used).
    /// Every identity-facing site — dep_path formation, direct-dep
    /// records, parent `dependencies` wiring, the resolved-versions
    /// dedupe map — uses `name`, so the alias survives all the way
    /// to the linker and ends up as `node_modules/<alias>/` with
    /// `LockedPackage.alias_of = Some(real_name)`. Only registry
    /// I/O (packument fetch, tarball URL derivation) consults this
    /// field.
    ///
    /// `None` for ordinary (non-aliased) tasks — `name` is already
    /// the registry name and nothing downstream needs to distinguish.
    real_name: Option<String>,
    /// Outermost-first chain of `(name, version)` ancestors above this
    /// task in the dependency graph, used by `parent>child` override
    /// selectors. Empty for root/importer deps. Each child-enqueue
    /// site is responsible for extending its parent's chain with the
    /// parent's own `(name, version)` frame.
    ///
    /// `Arc<[_]>` rather than `Vec` because the chain is immutable once
    /// built and is shared, unmodified, by every dependency a package
    /// enqueues: the child chain is materialized into a `Vec` once per
    /// package, frozen here, and each per-dep enqueue is then a refcount
    /// bump instead of a full deep clone (clone cost scaled with graph
    /// edges × depth before this).
    pub(crate) ancestors: Arc<[(String, String)]>,
    /// The nested overrides in force: above this dependency until its own
    /// override is decided, and below it from then on.
    pub(crate) blocks: Blocks,
    /// `true` when an override rewrote `range` to a `link:`/`file:`
    /// path. Override paths are anchored at the project root (where the
    /// override is declared), not at the consuming workspace package or
    /// transitive parent — same convention pnpm follows. Without this
    /// signal the local-source resolver would re-anchor `link:./libs/x`
    /// against the importer or parent dir and walk to a phantom path.
    pub(crate) range_from_override: bool,
    /// Overrides have had their one say on this dependency. They apply to the
    /// range a package declares, never to the value one wrote, so a task that is
    /// parked and comes back, or a lockfile edge that already holds that value,
    /// is not matched again.
    pub(crate) override_decided: bool,
    /// A peer that nothing provides, which `autoInstallPeers` installs.
    auto_peer: bool,
    /// `range` is the version that the lockfile has for this dependency of a package that
    /// stays.
    is_locked: bool,
    /// The one of the project's `namedRegistries` that is asked, by its name in keys.
    registry: Option<Arc<NamedRegistry>>,
    /// The specifier names that registry, so no member stands in. A plain one can lead to
    /// a named registry too, by the package's scope.
    names_registry: bool,
}

impl ResolveTask {
    /// Name to use for registry operations (packument fetch, tarball
    /// URL). Returns `real_name` for aliased tasks and `name`
    /// otherwise. Every call site that talks to the registry goes
    /// through this accessor so alias handling stays localized.
    fn registry_name(&self) -> &str {
        self.real_name.as_deref().unwrap_or(&self.name)
    }

    /// The package that a registry is asked for.
    fn package(&self) -> RegistryPackage {
        match &self.registry {
            Some(registry) => RegistryPackage::named(self.registry_name(), registry.clone()),
            None => RegistryPackage::configured(self.registry_name()),
        }
    }

    /// [`Self::package`] by the name that `locked`, which this task reuses, has it under.
    fn package_of(&self, locked: &aube_lockfile::LockedPackage) -> RegistryPackage {
        let name = locked.alias_of.as_deref();
        let name = name.unwrap_or_else(|| self.registry_name());
        match &self.registry {
            Some(registry) => RegistryPackage::named(name, registry.clone()),
            None => RegistryPackage::configured(name),
        }
    }

    /// `version` as the key of this task's package and the edges to it have it.
    fn keyed(&self, version: &str) -> String {
        match &self.registry {
            Some(registry) => format!("{}:{version}", registry.alias),
            None => version.to_string(),
        }
    }

    /// The version in `keyed`, if that is from the registry this task asks.
    fn version_of<'v>(&self, keyed: &'v str) -> Option<&'v str> {
        match (split_registry_version(keyed), &self.registry) {
            (None, None) => Some(keyed),
            (Some((alias, version)), Some(registry)) => {
                (alias == registry.alias).then_some(version)
            }
            _ => None,
        }
    }

    /// The registry name to record beside the package's own. A dependency
    /// aliased to its own name (`"foo": "npm:foo@^1"`) resolves to plain `foo`.
    fn alias_of(&self) -> Option<String> {
        self.real_name.clone().filter(|real| *real != self.name)
    }

    /// Sends the task to the registry for `package`, which is locked or settled and which it
    /// takes. That can be another package than it names: an edge in a lockfile has only the
    /// alias, and npm goes by the folder in `node_modules`. The task states the package from
    /// here on, so a lockfile that has another one in that folder doesn't decide again.
    fn look_up(&mut self, package: &aube_lockfile::LockedPackage) {
        self.range = package.version.clone();
        self.real_name = Some(package.registry_name().to_string());
        self.declared = None;
    }

    fn stand_in(&mut self, version: String) {
        let declared = std::mem::replace(&mut self.range, version);
        self.declared.get_or_insert(declared);
    }

    fn lockfile_specifier(&self) -> Option<String> {
        self.lockfile_override_specifier
            .clone()
            .or_else(|| self.original_specifier.clone())
    }

    /// Construct a root-importer task for `(name, range)` under
    /// `importer`, with the appropriate `dep_type` and no parent/ancestry.
    /// Every root-dep enqueue site uses this shape; the factory keeps
    /// the literal in one place so a new field added to `ResolveTask`
    /// lands consistently across prod/dev/optional loops.
    fn root(name: String, range: String, dep_type: DepType, importer: String) -> Self {
        let original = range.clone();
        Self {
            name,
            range,
            declared: None,
            dep_type,
            is_root: true,
            parent: None,
            importer,
            original_specifier: Some(original),
            lockfile_override_specifier: None,
            real_name: None,
            ancestors: Arc::from([]),
            blocks: Blocks::default(),
            range_from_override: false,
            override_decided: false,
            auto_peer: false,
            is_locked: false,
            registry: None,
            names_registry: false,
        }
    }

    /// Construct a transitive (non-root) task discovered by walking a
    /// parent package's dependency map. Carries the parent dep_path
    /// and what an override's selector sees above it.
    fn transitive(
        name: String,
        range: String,
        dep_type: DepType,
        parent: String,
        importer: String,
        ancestors: Arc<[(String, String)]>,
        blocks: Blocks,
    ) -> Self {
        Self {
            name,
            range,
            declared: None,
            dep_type,
            is_root: false,
            parent: Some(parent),
            importer,
            original_specifier: None,
            lockfile_override_specifier: None,
            real_name: None,
            ancestors,
            blocks,
            range_from_override: false,
            override_decided: false,
            auto_peer: false,
            is_locked: false,
            registry: None,
            names_registry: false,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod alias_tests;

#[cfg(test)]
mod remote_tarball_tests;

#[cfg(test)]
mod optional_peer_tests;

#[cfg(test)]
mod root_path_tests;

#[cfg(test)]
mod version_choice_tests;
