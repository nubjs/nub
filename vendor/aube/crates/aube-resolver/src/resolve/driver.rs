//! BFS resolution driver.
//!
//! Bundles the per-resolution accumulators that used to live as
//! function-local variables in `Resolver::resolve_workspace`. The
//! driver borrows the parent `Resolver` for its mutable cache + read
//! hook plus all read-only configuration, while owning the state that
//! gets walked / mutated during the BFS itself: the queue, the
//! `resolved` graph, the time-based cutoff bookkeeping, the catalog
//! picks, the fetch scheduler, etc.
//!
//! Splitting this out turns `resolve_workspace` from a 2,000-line
//! function-with-macros into a thin orchestrator that constructs a
//! `ResolveDriver` and calls `run`. The per-task body still lives in
//! one method (`process_task`) for now — the per-branch dispatch
//! inside it (preprocess → local-source → workspace-link →
//! sibling-dedupe → lockfile-reuse → fetch-and-pick) is staged for a
//! later refactor.

mod configuration;
mod locked_places;
mod npm_peers;
mod project_peers;
mod queue;
mod root_peers;
mod version_choice;

use self::configuration::{freed_dependencies, reads_every_dependency};
use self::npm_peers::NpmPeers;
use self::project_peers::ProjectPeers;
use self::queue::TaskQueue;
use self::version_choice::VersionChoice;
use super::ImporterMemberLinks;
use super::fetch::{FetchKey, FetchScheduler, FetchSource, PackumentNeed, TrustHistory};
use super::seed::{kept_optional_peers, seed_direct_deps};
use super::vulnerable::{is_vulnerable, prefer_non_vulnerable_pick};
use crate::allowed_sources::SourceNotAllowedDetails;
use crate::asked::{self, Overrides, can_stand_for};
use crate::git_workspace::GitWorkspaceDetails;
use crate::local_drift::drop_unresolved;
use crate::local_source::{
    LocalManifest, cached_remote_tarball, dep_path_for, edge_names_a_source, git_source,
    is_non_registry_specifier, is_same_source, probe_remote_tarball_manifest, read_local_manifest,
    resolve_exec_manifest, resolve_git_source, resolve_remote_tarball, should_block_exotic_subdep,
    source_matches_declaration,
};
use crate::locked_commits::{
    GitDependency, HeldCommit, LockedCommits, asks_for_held, same_files, same_package,
};
use crate::locked_index::LockedIndex;
use crate::locked_versions::warn_undated;
use crate::manifest_rewrite::rewrite_dependency;
use crate::named_registry::{abandoned_packages, is_from, misplaced_packages};
use crate::peer_context::{OwnPath, PickedPeers, ProjectCopies, names_a_path, peers_in_scope};
use crate::platform::{DeclaredBy, LeftOut, leave_out_what_needs, required_packages};
use crate::semver_util::{
    AgeGateCause, AgeVerdict, PickResult, PublishTimes, highest_stable_version, is_newer,
    is_semver_range, normalize_range, peer_version_range, pick_version, version_satisfies,
};
use crate::unfetched::{AddedLater, Gap, Unfetched};
use crate::workspace_spec::range_binds_member;
use crate::{
    Error, ExoticSubdepDetails, FxHashMap, FxHashSet, LockedReads, MinimumReleaseAge, Pick,
    ResolutionMode, ResolveTask, ResolvedPackage, Resolver, RootPathPeerDetails, UndatedVersions,
    UnfetchedOptionals, WorkspacePkgNotFoundDetails, WorkspaceVersionMismatchDetails, error,
    is_deprecation_allowed, is_supported, override_rule,
};
use aube_lockfile::pnpm::linked_dir;
use aube_lockfile::{
    AskedPackage, DepType, DirectDep, GitSource, LocalSource, LockedPackage, LockfileGraph,
    without_peers,
};
use aube_manifest::PackageJson;
use aube_registry::client::RegistryClient;
use aube_registry::{NetworkMode, RegistryPackage};
use aube_util::adaptive::{AdaptiveLimit, PersistentState};
use aube_util::name_match::NamePatternSet;
use aube_util::named_registry::{
    aliased_version, is_registry_alias, plain_version, split_registry_version, unaliased_version,
};
use aube_util::overrides::{Above, Blocks, Declared, Section};
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{
    MemberPick, NpmSpec, PlainRanges, WorkspaceSpec, parse_npm_spec, parse_workspace_spec,
    strip_alias_prefix,
};
use aube_util::{FreesOverridden, LockedProviders, PeerHoisting, RootPathPeers};
use aube_workspace::{Member, Members};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

/// A dependency of a package reused from the lockfile, as it goes back on the
/// queue; the fields are [`ResolveTask`]'s.
struct ReusedEdge {
    range: String,
    /// The package behind an alias. The edge itself has only the version.
    real_name: Option<String>,
    /// The nested overrides in force below, or `None` for an edge that overrides
    /// are matched against again.
    decided: Option<Blocks>,
    range_from_override: bool,
    locked_for: Option<String>,
    /// Set for a peer, which waits for [`ResolveDriver::settle_recorded_peer`].
    peer: Option<RecordedBinding>,
}

impl ReusedEdge {
    /// One that goes by the range its package declares, as on a fresh resolve.
    fn declared(range: &str) -> Self {
        Self {
            range: range.to_string(),
            real_name: None,
            decided: None,
            range_from_override: false,
            locked_for: None,
            peer: None,
        }
    }
}

/// Name the packages of `before` that a named registry was asked for and another
/// one gave, once `after` holds others: they may have been installed.
fn warn_replaced_packages(client: &RegistryClient, before: &LockfileGraph, after: &LockfileGraph) {
    for AskedPackage {
        dependency,
        specifier,
        registry,
        locked,
    } in misplaced_packages(before, client)
    {
        let name = locked.registry_name();
        let now = after.packages.values().find(|now| {
            now.registry_name() == name
                && now.version == locked.version
                && is_from(client, now, Some(&registry))
        });
        if now.is_some_and(|now| now.integrity == locked.integrity) {
            continue;
        }
        let from = match locked.named_registry() {
            Some(alias) => alias.to_string(),
            None => aube_util::url::redact_url(client.config_registry_for(name)).to_string(),
        };
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_PACKAGE_FROM_WRONG_REGISTRY,
            "{dependency} was locked to {name}@{} from {from}, but {specifier} asks {} for it: replaced",
            locked.version,
            aube_util::url::redact_url(&registry.url),
        );
    }
}

/// The workspace around the projects a [`ResolveDriver`] resolves, which can be one of
/// many.
#[derive(Clone, Copy)]
pub(crate) struct Workspace<'a> {
    pub(crate) manifests: &'a [(String, PackageJson)],
    /// What every project's lockfile holds.
    pub(crate) locked: Option<&'a LockfileGraph>,
    /// The projects that a dependency can link to.
    pub(crate) members: &'a Members,
}

/// A project that a dependency leads to.
struct Sibling {
    name: String,
    version: String,
    importer: String,
}

impl Sibling {
    fn new(name: &str, member: &Member) -> Self {
        Sibling {
            name: name.to_string(),
            version: member.version.clone(),
            importer: member.importer.clone(),
        }
    }
}

/// Why a package can't be installed, although it exists: what it requires can't be had.
enum Missing {
    /// The trust policy refuses every version.
    Refused(crate::trust::TrustDowngradeDetails),
    /// The registry doesn't give `wanted`, a `name@range`.
    Unfetched { wanted: String, error: Error },
}

pub(crate) struct ResolveDriver<'a> {
    resolver: &'a mut Resolver,
    existing: Option<&'a LockfileGraph>,
    /// Whether the lockfile that this resolve started from has registries in its keys.
    registries_in_keys: bool,
    /// See [`aube_lockfile::keys_go_by_address`].
    keys_go_by_address: bool,
    /// See [`abandoned_packages`].
    abandoned: FxHashSet<&'a str>,
    members: &'a Members,
    /// The workspace's root, if Bun's rules say what a peer takes; see [`Self::range_at_root`].
    bun_root: Option<&'a PackageJson>,
    /// The `package.json` of each project, by importer path. `readPackage` has seen it.
    projects: FxHashMap<&'a str, &'a PackageJson>,
    /// The importer path of each project of this resolve → where a link to it
    /// leads; see [`Self::member_dir`].
    linked_dirs: BTreeMap<String, String>,

    /// The current task's name and range, when a member meets them and
    /// [`PlainRanges::Registry`] leaves it unlinked.
    unlinked_sibling: Option<(String, String)>,

    /// The importer dependencies that bound to a workspace member, as importer ->
    /// dependency name -> (member directory, member version). `name@version`
    /// alone cannot say so: `latest` can select the registry copy at the member's
    /// own version.
    importer_member_links: ImporterMemberLinks,

    /// Borrowed set of names present in the existing lockfile. See
    /// [`Self::may_be_reused`].
    existing_names: FxHashSet<&'a str>,
    /// By-name index over `existing`'s packages. Collapses the three
    /// per-task `existing.packages.values().find(..)` scans (lockfile
    /// reuse, the `locked_version` hint, local-source integrity) from
    /// `O(lockfile)` to a single name-bucket lookup. Buckets preserve
    /// `BTreeMap::values()` order so the first match is identical to
    /// what a linear scan returns. Empty when `existing` is `None`.
    locked_index: LockedIndex<'a>,
    locked_commits: LockedCommits,
    /// The keys of the packages in `existing` that a project leads to, once asked for.
    reached_in_lockfile: std::sync::OnceLock<HashSet<String>>,
    /// Per-importer set of declared dep names (`dependencies` ∪
    /// `devDependencies` ∪ `optionalDependencies` ∪ synthesized
    /// non-optional `peerDependencies`). Consulted by the peer-dep
    /// enqueue path to suppress `auto-install-peers` when the importer
    /// (or root, under `resolve-peers-from-workspace-root`) has already
    /// declared the peer.
    importer_declared_dep_names: BTreeMap<String, BTreeSet<String>>,
    /// The names that the workspace's root may have from a path which is its own alone
    /// ([`RootPathPeers`]). Which of them it has shows once it is resolved.
    root_paths: BTreeSet<String>,
    /// The peers that took the version of such a path -> that version and the path.
    root_path_versions: BTreeMap<String, (String, String)>,

    /// Locked packages keyed by dep_path. The output graph's packages
    /// field.
    resolved: BTreeMap<String, LockedPackage>,
    /// `name → resolved versions seen this run`, as the keys have them. Drives sibling dedupe.
    /// Pre-sized for typical monorepo (5000-dep graphs take one grow).
    resolved_versions: FxHashMap<String, Vec<String>>,
    /// Set where a range takes the version that pnpm's weights give it, instead of any
    /// that is settled.
    choice: Option<VersionChoice<'a>>,
    /// The versions an update settled on although the lockfile may hold them:
    /// what one of its tasks picked again, and, with `true`, what a project being
    /// updated pins. See [`Self::shares_unlocked`].
    kept_by_update: FxHashMap<String, BTreeMap<String, bool>>,
    /// The overrides the existing lockfile recorded, and those this resolve will
    /// record. Where the two agree on a dependency, its lockfile edges stand.
    previous_override_rules: Vec<override_rule::OverrideRule>,
    recorded_override_rules: Vec<override_rule::OverrideRule>,
    /// Names that hold a nested override of the existing lockfile → what that
    /// lockfile has below them; see [`Self::held_nested_override`].
    previously_below: BTreeMap<String, HashSet<String>>,
    /// See [`freed_dependencies`].
    freed: BTreeSet<String>,
    /// See [`Self::moved_by_override`].
    overrides_in_lockfile: Vec<override_rule::OverrideRule>,
    /// Importer paths → the name and version of each project whose direct
    /// dependencies an override's `parent>child` reaches when it is `parent`.
    importer_idents: BTreeMap<String, (String, String)>,
    /// Importer paths → the nested overrides in force there.
    importer_blocks: BTreeMap<String, Blocks>,
    /// The nested overrides each package was reached under, by dep_path; see
    /// [`Self::reach`].
    reached_under: FxHashMap<String, Blocks>,
    /// Importer paths → direct dep records, populated as root tasks
    /// resolve.
    importers: BTreeMap<String, Vec<DirectDep>>,
    /// BFS queue of pending tasks. Seeded with the direct deps from
    /// every importer; the per-task body pushes transitives as it
    /// resolves.
    queue: TaskQueue,
    /// dep_paths whose package has been written into `resolved` and
    /// whose transitives have been enqueued. The set holds `Arc<str>`
    /// so frequent re-checks against the same dep_path don't trigger
    /// allocations.
    visited: FxHashSet<Arc<str>>,
    /// Round-tripped to the lockfile's top-level `time:` block.
    /// Populated opportunistically from whatever packuments we fetch:
    /// empty when the metadata omits `time` (corgi from npmjs.org in
    /// default mode), filled otherwise.
    resolved_times: BTreeMap<String, String>,
    /// Per-importer record of optionals dropped on this run (platform
    /// mismatch or `pnpm.ignoredOptionalDependencies`).
    skipped_optional_dependencies: BTreeMap<String, BTreeMap<String, String>>,
    /// Packument fetches that failed (registry 404, network error, etc.),
    /// keyed by request identity. Errors are stored here instead of
    /// propagated from `join_next` so a failed fetch for one package
    /// doesn't crash the wrong task or suppress another exact version.
    /// Checked after the fetch-wait loop to decide skip (optional) vs
    /// propagate (required).
    failed_fetches: FxHashMap<FetchKey, Error>,
    /// Second fetches that failed, for a package whose cached packument has no match.
    failed_refetches: FxHashMap<RegistryPackage, Error>,
    /// Manifests fetched one version at a time, by package and version. They stay
    /// out of the packument cache, where a pick would take them for the whole history.
    manifests: FxHashMap<(RegistryPackage, String), aube_registry::VersionMetadata>,
    /// Compact trust histories fetched alongside an exact optional pick,
    /// keyed by package. Presence also marks the cached packument as
    /// non-authoritative, forcing a full refresh before a range pick.
    trust_histories: FxHashMap<RegistryPackage, TrustHistory>,
    /// `name@refused -> substitute` for every pick the trust gate refused and
    /// the resolver then backtracked past, so the substitution notice is
    /// printed once per outcome rather than once per parent that depends on
    /// the package.
    trust_repicks: FxHashSet<String>,
    /// Packages that require what can't be had, by dep path. Which of them an optional
    /// dependency brings is known only once everything is resolved.
    missing_below: BTreeMap<String, Missing>,
    unfetched: BTreeMap<Gap, BTreeMap<String, Unfetched>>,
    /// The picks that passed the age limit and the trust check only because their
    /// registry keeps no publish times.
    undated_by_limit: BTreeSet<String>,
    undated_by_trust: BTreeSet<String>,
    /// Catalog picks gathered as the BFS rewrites `catalog:` task
    /// ranges. Outer key: catalog name. Inner: package name → spec.
    catalog_picks: BTreeMap<String, BTreeMap<String, String>>,
    /// Transitives parked while the TimeBased cutoff is still pending
    /// (i.e. wave 0 of direct deps hasn't finished). Re-enqueued in
    /// FIFO order once the cutoff fires.
    deferred_transitives: Vec<ResolveTask>,
    /// Auto-installed (`auto-install-peers=true`) transitive peers, parked
    /// until the ENTIRE main tree has resolved and drained in the
    /// queue-empty branch of `bfs_loop`. Mirrors pnpm's peer hoist as a
    /// second phase: a missing peer binds to the highest ALREADY-RESOLVED
    /// version satisfying its range, never the registry-wide highest — so a
    /// wildcard/loose peer resolved before the hard deps that constrain it
    /// can't drag a major nothing depends on into the graph (the Expo/RN
    /// `@babel/core` 8-vs-7 break). Full rationale at the drain site.
    deferred_auto_peers: Vec<ResolveTask>,
    /// Required peers of the packages in the tree, for [`Self::take_missing_peers`]
    /// to pick the missing ones from.
    parked_peers: Vec<ResolveTask>,
    /// How many packages the tree held when it last did, unless a peer was bound since.
    parked_peers_checked: Option<usize>,
    /// A lockfile's optional edges that a database entry names, parked until
    /// the other versions in the graph are known. A lockfile cannot say whether
    /// such an edge is that repair, as an older Nub wrote it, or an optional
    /// dependency the package declares. Decided at the drain site.
    deferred_database_edges: Vec<ResolveTask>,
    /// Peers a reused package recorded in a pnpm-style lockfile, decided at the
    /// drain site, once every importer's own versions are known.
    deferred_peers: Vec<RecordedPeer>,
    /// Those of them that go by what the rest of the tree holds: the optional ones where
    /// ranges go by pnpm's weights.
    optional_peers: Vec<RecordedPeer>,
    /// How many packages the tree held when [`Self::locked_peers`] was last asked.
    locked_peers_checked: Option<usize>,
    npm_peers: NpmPeers,
    picked_peers: PickedPeers,
    project_peers: ProjectPeers,
    /// As `parked_peers_checked`, for [`Self::pick_root_peers`].
    root_peers_checked: Option<usize>,
    /// The versions importers depend on directly, by name, for [`Self::deferred_peers`].
    importer_versions: Option<FxHashMap<String, Vec<String>>>,
    /// See [`Self::is_dropped`], by name.
    dropped: FxHashMap<String, bool>,
    /// See [`Self::has_left_scope`], by package and peer.
    left_scope: FxHashMap<(String, String), bool>,
    /// Whether [`Self::fetch_manifests_in_doubt`] has run.
    fetched_in_doubt: bool,
    /// The versions [`Self::deferred_peers`] took from the lockfile because nothing
    /// resolved was in range, by name.
    lockfile_only_versions: FxHashMap<String, FxHashSet<String>>,

    /// ISO-8601 UTC cutoff string used by the version picker. Seeded
    /// from `minimum_release_age` for supply-chain mitigation;
    /// extended by the TimeBased cutoff once wave 0 resolves.
    published_by: Option<String>,
    /// The TimeBased-resolution component of the cutoff, kept separate
    /// from the merged `published_by`. `None` until wave 0 fires the
    /// time-based wall (and stays `None` when time-based mode is off).
    /// Acts as a hard floor that even `minimumReleaseAgeExclude`-exempt
    /// versions must clear — the exclude relaxes only the
    /// minimumReleaseAge age-gate, never the time-based wall.
    time_cutoff: Option<String>,
    /// The `minimumReleaseAge` cutoff alone (never merged with the
    /// TimeBased wall), retained so `process_task` can detect a loose-mode
    /// fallback pick: a `Found` version whose publish time is past this
    /// cutoff and which isn't age-exempt is the lowest-satisfying fallback,
    /// which the embedder auto-persists to `minimumReleaseAgeExclude`.
    /// `None` when the age gate is off or strict (strict aborts before a
    /// fallback pick is ever returned).
    age_gate_cutoff: Option<String>,
    /// Direct deps still awaiting a terminal outcome (resolved,
    /// dropped, or filtered). Drops to zero once wave 0 completes and
    /// triggers the TimeBased cutoff computation.
    direct_deps_pending: usize,
    /// True when the TimeBased cutoff hasn't been computed yet. While
    /// true, transitives that reach the version-pick step are parked
    /// in `deferred_transitives`.
    cutoff_pending: bool,
    /// The packument document read, and whether the resolver needs its
    /// `time:` map.
    packument_need: PackumentNeed,

    lockfile_reuse_count: u32,

    fetcher: FetchScheduler,
    /// (Persistent-state arc, semaphore arc) — the cross-run
    /// concurrency limiter state. `None` when the cross-run store
    /// isn't available; `Some` keeps the handles alive so we can
    /// persist the converged operating point at the end of `run`.
    packument_persist_handle: Option<(Arc<PersistentState>, Arc<AdaptiveLimit>)>,
}

impl<'a> ResolveDriver<'a> {
    pub(crate) fn new(
        resolver: &'a mut Resolver,
        manifests: &[(String, PackageJson)],
        existing: Option<&'a LockfileGraph>,
        workspace: Workspace<'a>,
    ) -> Self {
        let mut queue: VecDeque<ResolveTask> = VecDeque::with_capacity(512);
        let mut importers: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();
        let (auto_install_peers, optional_peers) = (
            resolver.auto_install_peers,
            resolver.optional_importer_peers,
        );
        let root = workspace.manifests.iter().find(|(path, _)| path == ".");
        let bun_root = root
            .filter(|_| resolver.peer_hoisting == PeerHoisting::Bun)
            .map(|(_, root)| root);
        // Bun links the project that an optional peer names, since the workspace has it.
        let is_project = |importer: &str, peer: &str| {
            let root = bun_root.filter(|root| root.direct_dependency_range(peer).is_none());
            let is_member = workspace.members.beside_root(peer).is_some();
            importer != "."
                && root.is_some_and(|root| root.bun_peer_range(peer, "*", is_member).is_some())
        };
        let installs_peer = |importer: &str, manifest: &PackageJson, peer: &str| {
            let required = optional_peers || !manifest.peer_dependency_is_optional(peer);
            auto_install_peers && (required || is_project(importer, peer))
        };
        // Where the projects' optional peers are installed anyway, their ranges count.
        let kept_peers = match existing {
            Some(locked) if auto_install_peers && !optional_peers => {
                let mut kept = kept_optional_peers(manifests, locked, &resolver.unlocked);
                kept.retain(|task| !is_project(&task.importer, &task.name));
                kept
            }
            _ => Vec::new(),
        };
        let importer_blocks = resolver.project_blocks(workspace.manifests, workspace.members);
        // A dependency that an override takes away provides no peer.
        let mut rules = resolver.override_rules.iter();
        let removes = rules.any(|rule| rule.replacement.as_deref() == Some("-"));
        let is_removed = |importer: &str, manifest: &PackageJson, name: &str, spec: &str| {
            let blocks = importer_blocks.get(importer).cloned().unwrap_or_default();
            let given = resolver.override_of((importer, manifest), &blocks, name, spec);
            given == Some("-")
        };
        let importer_declared_dep_names: BTreeMap<String, BTreeSet<String>> = manifests
            .iter()
            .map(|(importer_path, manifest)| {
                let peers = manifest.peer_dependencies.iter();
                let peers = peers.filter(|(peer, _)| installs_peer(importer_path, manifest, peer));
                let declared = (manifest.dependencies.iter())
                    .chain(&manifest.dev_dependencies)
                    .chain(&manifest.optional_dependencies)
                    .chain(peers);
                let declared = declared.filter(|(name, spec)| {
                    !removes || !is_removed(importer_path, manifest, name, spec)
                });
                let mut names: BTreeSet<String> = declared.map(|(name, _)| name.clone()).collect();
                let kept = kept_peers.iter();
                let kept = kept.filter(|task| task.importer == *importer_path);
                names.extend(kept.map(|task| task.name.clone()));
                (importer_path.clone(), names)
            })
            .collect();
        let root_paths = root_path_names(resolver, manifests);
        let linked_dirs = workspace
            .manifests
            .iter()
            .map(|(path, manifest)| (path.clone(), linked_dir(path, manifest)))
            .collect();
        let projects = workspace
            .manifests
            .iter()
            .map(|(path, manifest)| (path.as_str(), manifest))
            .collect();
        // ISO-8601 UTC cutoff string. npm's registry `time` map uses
        // `Z`-suffixed UTC timestamps throughout, which sort
        // lexicographically — so a raw `String` doubles as a
        // comparable instant without pulling in a date library.
        let published_by: Option<String> = resolver
            .minimum_release_age
            .as_ref()
            .and_then(|m| m.cutoff());
        if let Some(c) = published_by.as_deref() {
            tracing::debug!("minimumReleaseAge cutoff: {}", c);
        }
        // The age-gate cutoff for loose-mode fallback detection: the same
        // computed cutoff, but only in non-strict mode (strict aborts on
        // `AgeGated` and never returns a fallback pick to detect). Kept
        // separate from `published_by`, which the TimeBased wall later merges.
        let age_gate_cutoff: Option<String> = match resolver.minimum_release_age.as_ref() {
            Some(m) if !m.strict => published_by.clone(),
            _ => None,
        };

        seed_direct_deps(
            manifests,
            &resolver.ignored_optional_dependencies,
            resolver.section_precedence,
            workspace.members,
            installs_peer,
            &mut queue,
            &mut importers,
        );
        queue.extend(kept_peers);
        let weights = resolver.version_weights;
        let one_project_at_a_time = weights.is_some_and(|it| it.one_project_at_a_time);
        let queue = TaskQueue::new(queue, one_project_at_a_time);

        // Adaptive packument concurrency. Loaded from the cross-run
        // persistent store when available so the limiter resumes the
        // converged operating point of the previous run instead of
        // cold ramping. Falls back to seed 256 (h2 stream cap) on a
        // fresh install. Floor 4 keeps progress under continuous
        // throttling. User-configured `networkConcurrency` is honored
        // as the seed.
        let packument_seed = resolver.packument_network_concurrency.unwrap_or(256).max(4);
        let packument_max = packument_seed.max(256);
        let persistent = aube_util::adaptive::global_persistent_state();
        let shared_semaphore = match persistent.as_ref() {
            Some(state) => AdaptiveLimit::from_persistent(
                state,
                "packument:default",
                packument_seed,
                4,
                packument_max,
            ),
            None => AdaptiveLimit::new(packument_seed, 4, packument_max),
        };
        let packument_persist_handle = persistent
            .as_ref()
            .map(|p| (Arc::clone(p), Arc::clone(&shared_semaphore)));

        // Time-based mode and `minimumReleaseAge` both need the
        // packument's `time:` map. `registry-supports-time-field=true`
        // lets the cheaper abbreviated path stay on the hot path.
        let needs_time = (resolver.resolution_mode == ResolutionMode::TimeBased
            || resolver.minimum_release_age.is_some()
            || resolver.dependency_policy.trust_check.is_some())
            && !resolver.registry_supports_time_field;
        let packument_need = if needs_time {
            PackumentNeed::Time
        } else if resolver.full_metadata {
            PackumentNeed::Metadata
        } else {
            PackumentNeed::Abbreviated
        };

        let direct_deps_pending = queue.len();
        let cutoff_pending = resolver.resolution_mode == ResolutionMode::TimeBased;
        let fetcher = FetchScheduler::new(resolver, shared_semaphore, packument_need);

        let existing_names: FxHashSet<&'a str> = existing
            .map(|g| g.packages.values().map(|p| p.name.as_str()).collect())
            .unwrap_or_default();
        let locked_index = LockedIndex::new(existing);
        let abandoned = existing
            .map(|graph| abandoned_packages(graph, &resolver.client))
            .unwrap_or_default();
        let locked_commits = match existing {
            Some(graph) => LockedCommits::new(graph, !resolver.npm_links),
            None => std::mem::take(&mut resolver.locked_commits),
        };
        let recorded_override_rules = override_rule::compile(&resolver.recorded_overrides());
        let previous_override_rules = workspace
            .locked
            .map(|graph| override_rule::compile(&graph.overrides))
            .unwrap_or_default();
        // The directories that npm links are importers too.
        let members = workspace.members.iter();
        let mut importer_of: BTreeMap<String, String> = members
            .map(|(name, member)| (name.to_string(), member.importer.clone()))
            .collect();
        for (importer, manifest) in workspace.manifests {
            if let Some(name) = &manifest.name {
                importer_of
                    .entry(name.clone())
                    .or_insert_with(|| importer.clone());
            }
        }
        let previously_below = workspace
            .locked
            .into_iter()
            .flat_map(|graph| {
                let importer_of = &importer_of;
                previous_override_rules
                    .iter()
                    .filter_map(|rule| Some(&rule.block.last()?.name))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|name| (name.clone(), graph.held_below(name, importer_of)))
            })
            .collect();
        let importer_idents = manifests
            .iter()
            .filter_map(|(path, manifest)| {
                let selection = resolver.override_selection;
                let ident = aube_lockfile::project_ident(path, manifest, selection)?;
                Some((path.clone(), ident))
            })
            .collect();
        let frees = weights.is_some_and(|it| it.frees_overridden != FreesOverridden::Nothing);
        let recorded = resolver.recorded_lockfile.clone();
        let locked = existing.or(recorded.as_deref()).filter(|_| frees);
        let freed = locked.map_or_else(BTreeSet::new, |locked| {
            let before = override_rule::compile(&locked.overrides);
            freed_dependencies(&before, &recorded_override_rules)
        });
        let reads_all = existing.is_some_and(|it| {
            resolver.locked_reads == LockedReads::All
                || reads_every_dependency(resolver, it, &recorded_override_rules)
        });
        let choice = weights.map(|weights| {
            let projects = workspace.manifests;
            VersionChoice::new(weights, resolver, projects, &importer_blocks, reads_all)
        });
        let takes_whole = |choice: &VersionChoice<'_>| !choice.takes_nothing_whole();
        let overrides_in_lockfile = match choice.as_ref().is_some_and(takes_whole) {
            true => {
                let rules = recorded_override_rules.iter();
                let new = rules.filter(|rule| !previous_override_rules.contains(rule));
                new.cloned().collect()
            }
            false => Vec::new(),
        };

        let registries_in_keys = existing.map_or(resolver.registries_in_keys, |graph| {
            graph.registries_in_keys || resolver.registries_in_keys
        });

        Self {
            resolver,
            existing,
            registries_in_keys,
            keys_go_by_address: aube_lockfile::keys_go_by_address(registries_in_keys),
            members: workspace.members,
            bun_root,
            projects,
            linked_dirs,
            unlinked_sibling: None,
            importer_member_links: BTreeMap::new(),
            abandoned,
            existing_names,
            locked_index,
            locked_commits,
            reached_in_lockfile: Default::default(),
            importer_declared_dep_names,
            root_paths,
            root_path_versions: BTreeMap::new(),
            resolved: BTreeMap::new(),
            resolved_versions: FxHashMap::with_capacity_and_hasher(1024, Default::default()),
            choice,
            kept_by_update: FxHashMap::default(),
            previous_override_rules,
            recorded_override_rules,
            previously_below,
            freed,
            overrides_in_lockfile,
            importer_idents,
            importer_blocks,
            reached_under: FxHashMap::default(),
            importers,
            queue,
            visited: FxHashSet::with_capacity_and_hasher(2048, Default::default()),
            resolved_times: BTreeMap::new(),
            skipped_optional_dependencies: BTreeMap::new(),
            failed_fetches: FxHashMap::default(),
            failed_refetches: FxHashMap::default(),
            manifests: FxHashMap::default(),
            trust_histories: FxHashMap::default(),
            trust_repicks: FxHashSet::default(),
            missing_below: BTreeMap::new(),
            unfetched: Default::default(),
            undated_by_limit: BTreeSet::new(),
            undated_by_trust: BTreeSet::new(),
            catalog_picks: BTreeMap::new(),
            deferred_transitives: Vec::new(),
            deferred_auto_peers: Vec::new(),
            parked_peers: Vec::new(),
            parked_peers_checked: None,
            deferred_database_edges: Vec::new(),
            deferred_peers: Vec::new(),
            optional_peers: Vec::new(),
            locked_peers_checked: None,
            npm_peers: NpmPeers::default(),
            picked_peers: PickedPeers::new(),
            project_peers: ProjectPeers::default(),
            root_peers_checked: None,
            importer_versions: None,
            dropped: FxHashMap::default(),
            left_scope: FxHashMap::default(),
            fetched_in_doubt: false,
            lockfile_only_versions: FxHashMap::default(),
            published_by,
            time_cutoff: None,
            age_gate_cutoff,
            direct_deps_pending,
            cutoff_pending,
            packument_need,
            lockfile_reuse_count: 0,
            fetcher,
            packument_persist_handle,
        }
    }

    pub(crate) async fn run(mut self) -> Result<LockfileGraph, Error> {
        let resolve_start = Instant::now();
        self.seed_initial_prefetches();
        self.bfs_loop().await?;
        self.fetcher.drain().await;
        if !self.missing_below.is_empty() {
            self.leave_out_what_needs_missing()?;
        }

        let resolve_elapsed = resolve_start.elapsed();
        tracing::debug!(
            "resolver: {:.1?} total, {} packuments fetched ({:.1?} wall), {} reused from lockfile, {} packages resolved",
            resolve_elapsed,
            self.fetcher.fetched,
            self.fetcher.waited,
            self.lockfile_reuse_count,
            self.resolved.len()
        );
        let resolved_count = self.resolved.len();
        let lockfile_reuse_count = self.lockfile_reuse_count;
        let packument_fetch_count = self.fetcher.fetched;
        let packument_cache_count = self.resolver.cache.len();
        let packument_version_count: usize = self
            .resolver
            .cache
            .values()
            .map(|packument| packument.versions.len())
            .sum();
        aube_util::diag::instant_lazy(aube_util::diag::Category::Resolver, "decision_mix", || {
            format!(
                r#"{{"resolved":{},"lockfile_reused":{},"packuments_fetched":{},"packuments_cached":{},"packument_versions_cached":{}}}"#,
                resolved_count,
                lockfile_reuse_count,
                packument_fetch_count,
                packument_cache_count,
                packument_version_count
            )
        });

        let injected = self.resolver.injected_projects;
        // With a lockfile of its own, a project doesn't see what the others depend on, so
        // it keeps its copies.
        let copies = injected
            .filter(|injected| injected.dedupe && !self.resolver.lockfile_per_project)
            .map(|_| ProjectCopies {
                projects: self
                    .members
                    .iter()
                    .map(|(_, member)| member.importer.as_str())
                    .filter(|importer| *importer != ".")
                    .collect(),
                locked: self.existing,
            });
        let judged = self
            .existing
            .filter(|it| !it.npm_tree.is_empty())
            .map(|existing| {
                let overrides = self.overrides_in_effect();
                let (projects, blocks) = (&self.importer_idents, &self.importer_blocks);
                overrides.places(existing, projects, blocks).judged_finds()
            });
        let mut contextualized = self.resolver.finalize_resolved_graph(
            self.importers,
            self.resolved,
            &self.resolved_versions,
            self.resolved_times,
            self.skipped_optional_dependencies,
            self.catalog_picks,
            &self.importer_member_links,
            copies.as_ref(),
            &self.picked_peers,
            self.registries_in_keys,
            self.existing,
            &judged.unwrap_or_default(),
        )?;
        if let Some((state, sem)) = self.packument_persist_handle {
            sem.persist(&state, "packument:default");
        }
        if let Some(existing) = self.existing.filter(|_| !self.abandoned.is_empty()) {
            warn_replaced_packages(&self.resolver.client, existing, &contextualized);
        }
        let unfetched_optionals = self.resolver.unfetched_optionals;
        contextualized.is_unfinished = unfetched_optionals.adds_later(&self.unfetched);
        if let UnfetchedOptionals::Reported(kind) = unfetched_optionals {
            crate::unfetched::warn(&self.unfetched, |gap| AddedLater::to(kind, gap));
        }
        warn_undated(
            !self.undated_by_limit.is_empty(),
            !self.undated_by_trust.is_empty(),
            &(&self.undated_by_limit | &self.undated_by_trust),
        );
        Ok(contextualized)
    }

    /// Fire prefetches for every seeded root dep up front, so their
    /// packuments are already in flight by the time the first task is
    /// popped. What a named registry is asked for is among them, also by an
    /// override, which can apply below a package that is yet to be read.
    fn seed_initial_prefetches(&mut self) {
        let mut wanted: Vec<RegistryPackage> = Vec::new();
        let names_registries = !self.resolver.client.named_registries().is_empty();
        if names_registries {
            let rules = self.resolver.override_rules.iter();
            for rule in rules.filter(|rule| !rule.target.is_pattern()) {
                let name = &rule.target.name;
                let spec = rule.replacement.as_deref();
                let spec = spec.and_then(|spec| self.expand_catalog(name, spec));
                let asked = spec.and_then(|spec| self.named_request(name, &spec));
                let asked = asked.map(|(package, _)| package);
                wanted.extend(asked.filter(|package| !self.locks_name(package.name())));
            }
        }
        for task in self.queue.iter() {
            if names_registries
                && let Some(spec) = self.asked_range(task)
                && let Some((package, range)) = self.named_request(&task.name, &spec)
            {
                let is_unlocked = self.is_unlocked(&task.importer, &task.name, &task.ancestors);
                if is_unlocked || !self.locks_name(package.name()) {
                    self.ask_for_newest(task, &package, &range);
                    wanted.push(package);
                }
                continue;
            }
            if self.range_at_root(task).is_some() {
                continue;
            }
            let package = self.plain_package(&task.name);
            // Time-aware resolution needs publish times and trust evidence
            // from package history. Exact optionals use the compact-history
            // path so every platform variant can stay in the lockfile without
            // retaining every release's dependency metadata.
            if self.packument_need.needs_time()
                && task.dep_type == DepType::Optional
                && node_semver::Version::parse(&task.range).is_ok()
            {
                let ready = self
                    .resolver
                    .cache
                    .get(&package)
                    .is_some_and(|packument| packument.versions.contains_key(&task.range));
                if !ready {
                    self.fetcher
                        .ensure_exact_optional_fetch(&package, task.range.as_str());
                }
                continue;
            }
            if !self
                .resolver
                .is_prefetchable(task.name.as_str(), task.range.as_str(), self.members)
            {
                continue;
            }
            if !self.may_be_reused(&task.importer, &task.name, &task.ancestors) {
                self.ask_for_newest(task, &package, &task.range);
                wanted.push(package);
            }
        }
        for package in wanted {
            if !self.resolver.cache.contains_key(&package) {
                self.fetcher.ensure_fetch(&package, false);
            }
        }
    }

    /// Have the registry asked for `package` where a project means the newest version by its
    /// dependency `task`, in `range`: one that an update moves, and one on a tag such as
    /// `latest`.
    fn ask_for_newest(&self, task: &ResolveTask, package: &RegistryPackage, range: &str) {
        let moves = || self.is_unlocked(&task.importer, &task.name, &task.ancestors);
        if task.is_root && (aube_util::pkg::is_tag(range) || moves()) {
            self.resolver.client.ask_for_newest(package);
        }
    }

    /// Whether the lockfile may answer for `name`, below `ancestors` in `importer`'s tree,
    /// without its metadata, so that nothing is asked for ahead. Strictly an optimization: the
    /// wait-for-fetch loop calls [`Self::ensure_fetch`] unconditionally. What an update lets
    /// move is asked for ahead, or its requests would go out one after the other.
    fn may_be_reused(&self, importer: &str, name: &str, ancestors: &[(String, String)]) -> bool {
        self.locks_name(name) && !self.is_unlocked(importer, name, ancestors)
    }

    fn locks_name(&self, name: &str) -> bool {
        self.resolver.locked_reads != LockedReads::All && self.existing_names.contains(name)
    }

    fn plain_package(&self, name: &str) -> RegistryPackage {
        self.resolver.plain_package(name, self.keys_go_by_address)
    }

    fn named_request(&self, name: &str, spec: &str) -> Option<(RegistryPackage, String)> {
        self.resolver
            .named_request(name, spec, self.keys_go_by_address)
    }

    /// What `task`, a direct dependency, asks for once its catalog entry and an
    /// override are in.
    fn asked_range(&self, task: &ResolveTask) -> Option<String> {
        let declared = self.expand_catalog(&task.name, &task.range)?;
        let importer = self.importer_idents.get(&task.importer);
        let blocks = self.importer_blocks.get(&task.importer);
        let section = Some(task.section());
        let picked = self.resolver.override_selection.pick(
            &self.resolver.override_rules,
            Declared::new(&task.name, &task.range, section).with_range(&declared),
            Above {
                parents: importer.map_or(&[][..], std::slice::from_ref),
                blocks: blocks.unwrap_or(&Blocks::default()),
            },
        );
        match picked.filter(|_| self.resolver.overrides_projects) {
            Some(spec) => self.expand_catalog(&task.name, spec),
            None => Some(declared),
        }
    }

    /// `spec`, or the range of the catalog entry it names. `None` for a missing
    /// entry, which `preprocess_task` reports.
    fn expand_catalog(&self, name: &str, spec: &str) -> Option<String> {
        let entry = self.resolver.resolve_catalog_spec(name, spec).ok()?;
        Some(entry.map_or_else(|| spec.to_string(), |(_, range)| range))
    }

    /// Leaves out the optional dependencies that need a package in `missing_below`.
    fn leave_out_what_needs_missing(&mut self) -> Result<(), Error> {
        let mut graph = LockfileGraph {
            importers: std::mem::take(&mut self.importers),
            packages: std::mem::take(&mut self.resolved),
            ..Default::default()
        };
        let mut missing_below = std::mem::take(&mut self.missing_below);
        let unfetched_optionals = self.resolver.unfetched_optionals;
        let above = missing_below.keys().cloned().collect();
        let stops_at_own = |key: &str| match &missing_below[key] {
            Missing::Refused(_) => !aube_util::engine_context().lacks_refused_optional(true),
            Missing::Unfetched { .. } => unfetched_optionals.stops(true, false),
        };
        let left_out = match leave_out_what_needs(&mut graph, above, stops_at_own) {
            Ok(left_out) => left_out,
            Err(key) => {
                return Err(
                    match missing_below.remove(&key).expect("it was asked for") {
                        Missing::Refused(downgrade) => Error::TrustDowngrade(Box::new(downgrade)),
                        Missing::Unfetched { error, .. } => error,
                    },
                );
            }
        };
        self.importers = graph.importers;
        self.resolved = graph.packages;
        let mut named = BTreeSet::new();
        for LeftOut {
            by,
            name,
            specifier,
            package,
            missing,
        } in left_out
        {
            let is_new = named.insert(package.clone());
            match &missing_below[&missing] {
                Missing::Refused(downgrade) if is_new => downgrade.warn_left_out_above(&package),
                Missing::Refused(_) => {}
                Missing::Unfetched {
                    wanted,
                    error: error @ Error::NoMatch(_),
                } if !error.is_unanswered() => {
                    if is_new && unfetched_optionals != UnfetchedOptionals::Ignored {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_SKIPPED_OPTIONAL_NO_MATCHING_VERSION,
                            "skipping optional dep {package}: it requires {wanted}, and no version \
                             matches that",
                        );
                    }
                }
                // The lockfile doesn't say that it goes without the package, so that a later
                // install adds it.
                Missing::Unfetched { wanted, error } => {
                    let gap = Gap::of(&by, &self.resolved, Some(wanted.clone()));
                    if let DeclaredBy::Package(key) = by
                        && let Some(package) = self.resolved.get_mut(&key)
                    {
                        package.unfetched_optional.insert(name);
                    }
                    let missing = self.unfetched.entry(gap).or_default();
                    missing.insert(package, Unfetched::of(error));
                    continue;
                }
            }
            if let DeclaredBy::Project(importer) = by
                && let Some(specifier) = specifier
            {
                let skipped = &mut self.skipped_optional_dependencies;
                skipped.entry(importer).or_default().insert(name, specifier);
            }
        }
        Ok(())
    }

    /// End the task of an optional dependency that this resolve leaves out. The lockfile
    /// says so if a project declares it.
    fn leave_out(&mut self, task: &ResolveTask) {
        if !task.is_root {
            return;
        }
        if let Some(spec) = &task.original_specifier {
            self.skipped_optional_dependencies
                .entry(task.importer.clone())
                .or_default()
                .insert(task.name.clone(), spec.clone());
        }
        self.note_root_done();
    }

    /// Decrement the pending-directs counter when a root task reaches
    /// a terminal state. Used by the TimeBased cutoff trigger at the
    /// top of the outer loop.
    fn note_root_done(&mut self) {
        if self.direct_deps_pending > 0 {
            self.direct_deps_pending -= 1;
        }
    }

    /// Spawn a packument fetch via the scheduler if one isn't already
    /// running for `package` and the packument isn't already cached.
    ///
    /// Gated *only* on in-flight + cache — callers that want to skip
    /// prefetching names already covered by the lockfile check
    /// [`Self::may_be_reused`] explicitly before invoking this.
    fn ensure_fetch(&mut self, package: &RegistryPackage) {
        let force_refresh = self.trust_histories.contains_key(package);
        let needs_full = !self.resolver.cache.contains_key(package) || force_refresh;
        let key = FetchKey::Full(package.clone());
        if needs_full && !self.failed_fetches.contains_key(&key) {
            self.fetcher.ensure_fetch(package, force_refresh);
        }
    }

    fn ensure_exact_optional_fetch(&mut self, package: &RegistryPackage, version: &str) {
        let ready = self
            .resolver
            .cache
            .get(package)
            .is_some_and(|packument| packument.versions.contains_key(version));
        let key = FetchKey::Exact(package.clone(), version.to_string());
        if !ready && !self.failed_fetches.contains_key(&key) {
            self.fetcher.ensure_exact_optional_fetch(package, version);
        }
    }

    /// Have what an optional dependency of the package at the end of `ancestors` needs on its
    /// way.
    fn fetch_optional_ahead(
        &mut self,
        importer: &str,
        name: &str,
        range: &str,
        ancestors: &[(String, String)],
    ) {
        if self.packument_need.needs_time() && node_semver::Version::parse(range).is_ok() {
            self.ensure_exact_optional_fetch(&self.plain_package(name), range);
        } else if !self.may_be_reused(importer, name, ancestors)
            && self.resolver.is_prefetchable(name, range, self.members)
        {
            self.ensure_fetch(&self.plain_package(name));
        }
    }

    /// Whether the entry of `locked` lists an optional peer that only the package's own
    /// manifest settles. `meta_only` are the peers known to be in `peerDependenciesMeta` alone.
    ///
    /// pnpm 9 and 10 never supply a peer a package names only there, and they tell one apart
    /// by reading the package's own manifest whenever its lockfile entry lists peers. pnpm's
    /// lockfile records such a peer as an optional `*` peer, the same as a declared one.
    ///
    /// The manifest also settles an optional peer an older Nub recorded from a compatibility
    /// database, before `database_peers` took those out of the peer set.
    fn has_peer_in_doubt(&self, locked: &LockedPackage, meta_only: &BTreeSet<String>) -> bool {
        let extensions = &self.resolver.dependency_policy.package_extensions;
        let (name, version) = (locked.registry_name(), &locked.version);
        let peers = locked.peer_dependencies.iter();
        let mut optional = peers.filter(|(peer, _)| peer_is_optional(locked, peer));
        locked.local_source.is_none()
            && optional.any(|(peer, range)| {
                (range == "*"
                    && self.resolver.peer_hoisting == PeerHoisting::Pnpm10
                    && !meta_only.contains(peer))
                    || crate::package_ext::is_database_peer(extensions, name, version, peer)
            })
    }

    /// Have the manifests of all locked packages with a peer in doubt on their way, once.
    /// A resolve that reuses one of them reuses most, and it reaches them one after the
    /// other.
    fn fetch_manifests_in_doubt(&mut self) {
        let Some(locked) = self.existing.filter(|_| !self.fetched_in_doubt) else {
            return;
        };
        self.fetched_in_doubt = true;
        let locked = locked.packages.values();
        let locked = locked.filter(|it| self.has_peer_in_doubt(it, &it.meta_only_peers));
        let client = &self.resolver.client;
        let packages = locked.filter_map(|it| {
            let package = client.package(it.registry_name(), it.named_registry());
            Some((package.ok()?, it.version.clone()))
        });
        let packages = packages.collect();
        self.fetch_manifests_ahead(packages);
    }

    fn fetch_manifests_ahead(&mut self, packages: Vec<(RegistryPackage, String)>) {
        for (package, version) in packages {
            self.ensure_manifest_fetch(&package, &version);
        }
    }

    /// Have the manifest of `package` at `version` on its way, unless it is known, it
    /// cannot be had, or the disk cache comes first. Returns whether to wait for it.
    fn ensure_manifest_fetch(&mut self, package: &RegistryPackage, version: &str) -> bool {
        let id = (package.clone(), version.to_string());
        if self.resolver.client.network_mode() != NetworkMode::Online
            || self.cache_satisfies(package, Some(version))
            || self.manifests.contains_key(&id)
        {
            return false;
        }
        let key = FetchKey::Manifest(id.0, id.1);
        if self.failed_fetches.contains_key(&key) {
            return false;
        }
        self.fetcher.ensure_manifest_fetch(package, version);
        true
    }

    fn cache_satisfies(
        &self,
        package: &RegistryPackage,
        exact_optional_version: Option<&str>,
    ) -> bool {
        let Some(packument) = self.resolver.cache.get(package) else {
            return false;
        };
        if let Some(version) = exact_optional_version {
            return packument.versions.contains_key(version);
        }
        !self.trust_histories.contains_key(package)
    }

    fn record_fetch_result(
        &mut self,
        package: RegistryPackage,
        packument: aube_registry::Packument,
        trust_history: Option<TrustHistory>,
    ) {
        merge_fetch_result(
            &mut self.resolver.cache,
            &mut self.trust_histories,
            package,
            packument,
            trust_history,
        );
    }

    /// Goes on without `task`, a dependency that can't be had because of `error`, or stops with
    /// that where the project's package manager does. What requires the dependency is left out
    /// as well then, up to an optional one.
    fn go_without(&mut self, task: &ResolveTask, error: Error) -> Result<(), Error> {
        let ResolveTask { name, range, .. } = task;
        let wanted = format!("{name}@{range}");
        if task.dep_type != DepType::Optional {
            let Some(parent) = task.parent.as_ref().filter(|it| self.may_lack(task, it)) else {
                return Err(error);
            };
            let missing = Missing::Unfetched { wanted, error };
            self.missing_below.insert(parent.clone(), missing);
            return Ok(());
        }
        tracing::debug!("skipping optional dep {wanted}: {error}");
        let is_locked = self.is_locked(task);
        let parent = task.parent.as_ref();
        let parent = parent.and_then(|key| self.resolved.get_mut(key));
        let is_own = parent.as_deref().is_none_or(crate::trust::is_local);
        let unfetched_optionals = self.resolver.unfetched_optionals;
        let is_unanswered = error.is_unanswered();
        if unfetched_optionals.stops(is_own && is_unanswered, is_locked) {
            return Err(Error::UnfetchedOptional {
                wanted,
                is_locked,
                error: Box::new(error),
            });
        }
        match &error {
            // The registry has other versions. What nobody ever had, nobody misses.
            Error::NoMatch(_) if !is_unanswered => {
                if unfetched_optionals != UnfetchedOptionals::Ignored {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_SKIPPED_OPTIONAL_NO_MATCHING_VERSION,
                        "skipping optional dep {name}: no version matches `{range}`",
                    );
                }
                self.leave_out(task);
                return Ok(());
            }
            _ if is_unanswered || is_locked => {
                let package = parent.map(|parent| {
                    parent.unfetched_optional.insert(name.clone());
                    parent.spec_key()
                });
                let requires = None;
                let missing = self.unfetched.entry(Gap { package, requires }).or_default();
                missing.insert(wanted, Unfetched::of(&error));
            }
            _ => {}
        }
        if task.is_root {
            self.note_root_done();
        }
        Ok(())
    }

    /// Whether the project's package manager could install without `task`, which `parent`
    /// requires: an optional dependency may be all that brings `parent`. The error of what a
    /// project requires isn't kept back until everything is resolved.
    fn may_lack(&self, task: &ResolveTask, parent: &String) -> bool {
        let unfetched_optionals = self.resolver.unfetched_optionals;
        unfetched_optionals.lacks_what_needs_missing()
            && !task.auto_peer
            && !required_packages(&self.importers, &self.resolved).contains(parent)
            && !unfetched_optionals.stops(false, self.is_locked(task))
    }

    /// Whether the lockfile has a version that `task` takes, which other machines install. A
    /// dedupe resolves without it, but replaces it all the same.
    fn is_locked(&self, task: &ResolveTask) -> bool {
        let has = |lockfile: &LockedIndex<'_>| {
            let is_wanted = |locked: &LockedPackage| self.is_wanted(task, locked);
            lockfile
                .find_highest_of_package(task.registry_name(), &task.range, is_wanted)
                .is_some()
        };
        let replaced = self.resolver.recorded_lockfile.as_deref();
        has(&self.locked_index) || replaced.is_some_and(|it| has(&LockedIndex::new(Some(it))))
    }

    /// Outer BFS loop. Pops tasks until the queue drains, with a
    /// TimeBased-cutoff trigger at the top that fires once wave 0
    /// completes.
    async fn bfs_loop(&mut self) -> Result<(), Error> {
        loop {
            // TimeBased cutoff trigger. Fires the first time
            // `direct_deps_pending` hits zero with the cutoff still
            // pending — at which point every direct dep has been
            // version-picked (or terminated in preprocessing),
            // `resolved_times` holds their publish times, and we can
            // derive the max to seed `published_by` for the
            // transitives we deferred.
            if self.cutoff_pending && self.direct_deps_pending == 0 {
                let direct_dep_paths: FxHashSet<&String> = self
                    .importers
                    .values()
                    .flat_map(|deps| deps.iter().map(|d| &d.dep_path))
                    .collect();
                let mut max_time: Option<&String> = None;
                for (dep_path, t) in self.resolved_times.iter() {
                    if !direct_dep_paths.contains(dep_path) {
                        continue;
                    }
                    if max_time.map(|m| t > m).unwrap_or(true) {
                        max_time = Some(t);
                    }
                }
                if let Some(existing_graph) = self.existing {
                    for (dep_path, t) in &existing_graph.times {
                        if !direct_dep_paths.contains(dep_path) {
                            continue;
                        }
                        if max_time.map(|m| t > m).unwrap_or(true) {
                            max_time = Some(t);
                        }
                    }
                }
                if let Some(m) = max_time {
                    tracing::debug!("time-based resolution cutoff: {}", m);
                    self.time_cutoff = Some(m.clone());
                    self.published_by = Some(match self.published_by.take() {
                        Some(existing) if existing.as_str() < m.as_str() => existing,
                        _ => m.clone(),
                    });
                }
                self.cutoff_pending = false;
                self.queue.extend(self.deferred_transitives.drain(..));
            }

            let Some(task) = self.queue.pop_front() else {
                if !self.deferred_transitives.is_empty() {
                    return Err(Error::Registry(
                        "(resolver)".to_string(),
                        format!(
                            "{} transitives still deferred when resolve completed",
                            self.deferred_transitives.len()
                        ),
                    ));
                }
                // Before the auto-installed peers, whose pool these versions belong to.
                // The kept ones go first, for the rest to see what they hold.
                if !self.deferred_peers.is_empty() {
                    let kept = |peer: &RecordedPeer| peer.binding.is_kept();
                    let next = self.deferred_peers.iter().rposition(kept);
                    let peer = self.deferred_peers.swap_remove(next.unwrap_or(0));
                    self.settle_recorded_peer(peer).await?;
                    continue;
                }
                // Main tree fully resolved: bind the parked auto-installed
                // peers against the complete preferred pool, one at a time so a
                // genuinely-missing peer that must hit the registry contributes
                // its own transitives (and nested peers) back before the next
                // is bound. `try_peer_reuse` reuses the highest already-resolved
                // satisfying version; a peer nothing satisfies (or one whose
                // range is a `catalog:`/`npm:` spec that fails the semver check)
                // falls through to `process_task` via `queue`, which applies
                // the catalog/alias/override rewrites (those of the package's
                // own peer range came first, in `park_peer`).
                if self.deferred_auto_peers.is_empty() {
                    if self.pick_project_peers().await? {
                        continue;
                    }
                    // First, so that what is missing takes the versions that stay.
                    if self.fit_npm_peers().await? {
                        continue;
                    }
                    self.take_missing_peers();
                    self.open_project_peers();
                }
                if let Some(peer_task) = self.deferred_auto_peers.pop() {
                    self.settle_parked_peer(peer_task).await?;
                    continue;
                }
                if self.project_peers.is_open() || self.pick_root_peers().await? {
                    continue;
                }
                // The ones to bind again go first, since they can bring the package's own
                // dependency back.
                if !self.optional_peers.is_empty() {
                    let open = |peer: &RecordedPeer| !peer.binding.is_kept();
                    let next = self.optional_peers.iter().rposition(open);
                    let peer = self.optional_peers.swap_remove(next.unwrap_or(0));
                    self.settle_recorded_peer(peer).await?;
                    continue;
                }
                // The edge stays while its target does. Otherwise it may be the
                // repair going stale, which each install makes anew, or a
                // dependency the package declares, which takes its manifest to
                // tell. Asking only here keeps an unchanged graph from fetching.
                if let Some(edge) = self.deferred_database_edges.pop() {
                    let target_stays = |edge: &ResolveTask| {
                        let versions = self.resolved_versions.get(&edge.name);
                        versions.is_some_and(|versions| versions.contains(&edge.range))
                    };
                    let stays = target_stays(&edge);
                    if !stays {
                        let others = self.deferred_database_edges.iter();
                        let others = others.filter(|edge| !target_stays(edge));
                        let packages = others.filter_map(|edge| self.published_parent(edge));
                        let packages = packages.collect();
                        self.fetch_manifests_ahead(packages);
                    }
                    if stays || self.parent_declares(&edge).await? {
                        self.queue.push_back(edge);
                    }
                    continue;
                }
                if self.queue_locked_peers() {
                    continue;
                }
                return Ok(());
            };

            self.unlinked_sibling = None;
            let root_path = self.root_path_versions.get(&task.name);
            let root_path = root_path
                .filter(|(version, _)| task.auto_peer && task.range == *version)
                .map(|(version, path)| RootPathPeerDetails {
                    name: task.name.clone(),
                    version: version.clone(),
                    path: path.clone(),
                    parent: task.parent.clone().unwrap_or_default(),
                });
            // One of `queue_locked_peers`.
            let is_locked_peer =
                !task.is_root && task.parent.is_none() && task.dep_type == DepType::Optional;
            let fills_gap = self.fills_gap(&task);
            let done = match self.process_task(task).await {
                Err(error) if is_locked_peer && error.is_refusal() => Ok(()),
                Err(error) if fills_gap && error.is_refusal() => {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_OPTIONAL_NOT_IN_LOCKFILE,
                        "the lockfile lacks an optional package that is not added now: {error}"
                    );
                    Ok(())
                }
                done => done,
            };
            done.map_err(|error| match (root_path, self.unlinked_sibling.take()) {
                (Some(details), _) => Error::RootPathPeer(Box::new(details), Box::new(error)),
                (None, Some((name, range))) => Error::UnlinkedSibling {
                    name,
                    range,
                    error: Box::new(error),
                },
                (None, None) => error,
            })?;
        }
    }
}

impl<'a> ResolveDriver<'a> {
    /// Wait until the packument of `package` is there, or can't be had.
    async fn await_packument(&mut self, package: &RegistryPackage) -> Result<(), Error> {
        let fetch = FetchKey::Full(package.clone());
        while !self.cache_satisfies(package, None) && !self.failed_fetches.contains_key(&fetch) {
            self.ensure_fetch(package);
            self.record_next_fetch(package).await?;
        }
        Ok(())
    }

    /// Wait for one in-flight packument fetch and record what came back.
    async fn record_next_fetch(&mut self, awaited: &RegistryPackage) -> Result<(), Error> {
        match self.fetcher.join_next().await {
            Some(Ok((_, Ok((package, packument, FetchSource::Manifest, _))))) => {
                for (version, manifest) in packument.versions {
                    self.manifests.insert((package.clone(), version), manifest);
                }
            }
            Some(Ok((key, Ok((package, packument, source, trust_history))))) => {
                if let FetchKey::Exact(exact, _) = &key {
                    self.failed_fetches.remove(&FetchKey::Full(exact.clone()));
                }
                if source == FetchSource::Network {
                    self.fetcher.live.insert(package.clone());
                }
                self.record_fetch_result(package, packument, trust_history);
                self.fetcher.fetched += 1;
            }
            Some(Ok((key, Err(e)))) => {
                // Store failed fetches in the side table instead
                // of propagating immediately. pnpm parity.
                match &e {
                    Error::Registry(..) | Error::Unpublished(..) | Error::NoMatch(..) => {}
                    _ => return Err(e),
                }
                self.failed_fetches.insert(key, e);
            }
            Some(Err(join_err)) => {
                return Err(Error::Registry("(join)".to_string(), join_err.to_string()));
            }
            None => {
                // join_next returns None only when the JoinSet is
                // empty. ensure_fetch above guarantees at least one
                // task is in flight if the cache still doesn't
                // hold this name, so None means the spawn failed
                // silently. Surface it.
                return Err(Error::Registry(
                    awaited.name().to_string(),
                    "packument fetch disappeared before completing".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Whether `edge`'s package declares it. A manifest that cannot be read keeps the
    /// edge: a stale repair costs one package, a lost dependency breaks one.
    async fn parent_declares(&mut self, edge: &ResolveTask) -> Result<bool, Error> {
        Ok(self.own_dependency(edge).await? != OwnDependency::No)
    }

    /// `edge` as its package declares it, going by the published manifest after
    /// package extensions and `readPackage`, as a fresh resolve sees it.
    async fn own_dependency(&mut self, edge: &ResolveTask) -> Result<OwnDependency, Error> {
        let Some((package, version)) = self.published_parent(edge) else {
            return Ok(OwnDependency::Unknown);
        };
        let Some(mut manifest) = self.manifest_of(&package, &version).await? else {
            return Ok(OwnDependency::Unknown);
        };
        // The registry can list an optional dependency under `dependencies` as well.
        let optional = manifest.optional_dependencies.remove(&edge.name);
        let ignored = &self.resolver.ignored_optional_dependencies;
        Ok(match (optional, manifest.dependencies.remove(&edge.name)) {
            (Some(_), _) if ignored.matches_name(&edge.name) => OwnDependency::No,
            (Some(range), _) => OwnDependency::Range(DepType::Optional, range),
            (None, Some(range)) => OwnDependency::Range(DepType::Production, range),
            (None, None) => OwnDependency::No,
        })
    }

    /// `edge`'s package and its version, if it came from a registry.
    fn published_parent(&self, edge: &ResolveTask) -> Option<(RegistryPackage, String)> {
        let parent = self.resolved.get(edge.parent.as_ref()?)?;
        if parent.local_source.is_some() {
            return None;
        }
        let client = &self.resolver.client;
        let package = client.package(parent.registry_name(), parent.named_registry());
        Some((package.ok()?, parent.version.clone()))
    }

    /// What the age limit does with versions that their package's metadata doesn't date.
    fn undated_versions(&self) -> UndatedVersions {
        let age = self.resolver.minimum_release_age.as_ref();
        age.map_or(UndatedVersions::Refused, MinimumReleaseAge::undated)
    }

    /// Direct deps in time-based and lowest-direct modes pick the lowest
    /// satisfying version; everything else picks highest.
    fn picks_lowest(&self, task: &ResolveTask) -> bool {
        let mode = self.resolver.resolution_mode;
        task.is_root
            && matches!(
                mode,
                ResolutionMode::TimeBased | ResolutionMode::LowestDirect
            )
    }

    /// Drive a single task through preprocess → local-source → workspace-link → sibling-dedupe → lockfile-reuse → fetch-and-pick.
    ///
    /// Returns `Ok(())` whether the task settled on a version, was
    /// dropped by an override, or was deferred for the TimeBased
    /// cutoff. `Err(_)` propagates to the BFS loop and ends the
    /// resolve.
    #[allow(clippy::too_many_lines)]
    async fn process_task(&mut self, mut task: ResolveTask) -> Result<(), Error> {
        if !self.preprocess_task(&mut task)? {
            return Ok(());
        }
        // Not before an override or a catalog has given the range that a locked version has
        // to be in.
        self.follow_lockfile(&mut task).await?;

        // Before the non-registry dispatch, whose exotic-subdep guard would
        // refuse a first-party package. A root-declared `link:` is the user's
        // explicit local path, so it goes through the dispatch even when it
        // leads to a member.
        if !task.is_root
            && let Some(member) = self.linked_member(&task)
        {
            return self.link_member(task, &member).await;
        }

        // `workspace:<member>@<range>` / `workspace:<relative-path>` name
        // a member the dependency key does not, so they have to be bound
        // before the non-registry dispatch and before the key→member
        // lookup below.
        if let Some(member) = self.bind_workspace_alias(&mut task)? {
            return self.link_member(task, &member).await;
        }

        if is_non_registry_specifier(&task.range) {
            return self.handle_local_source_task(task).await;
        }

        if let Some(alias) = self.undeclared_registry(&task) {
            // As for one that the registry doesn't have.
            if task.dep_type == DepType::Optional {
                tracing::debug!("skipping optional dep {}: no registry {alias}", task.name);
                if task.is_root {
                    self.note_root_done();
                }
                return Ok(());
            }
            let client = &self.resolver.client;
            client
                .package(&task.name, Some(alias))
                .map_err(|error| Error::MissingNamedRegistry(error.into()))?;
        }

        // The lockfile records the specifier the task was made from, so narrowing
        // the range here makes every way to settle it agree on the version.
        if task.is_root
            && task.lockfile_override_specifier.is_none()
            && let Some(picked) = self
                .pick(
                    &task.importer,
                    &task.name,
                    task.original_specifier.as_deref(),
                )
                .and_then(Pick::version)
            && version_satisfies(picked, &task.range)
        {
            task.range = picked.to_string();
        }

        // A member stands in only for what an importer declares, unless
        // `linkWorkspacePackages` is `deep`: a package's own semver dependency on
        // that name comes from the registry. A local package is first-party code,
        // so its dependency still links, and a missing peer is installed as if
        // the importer declared it. Bun links what a package declares by the same rule, once: a
        // version that the lockfile has for it stays.
        let parent_is_local = task
            .parent
            .as_ref()
            .and_then(|parent| self.resolved.get(parent))
            .is_some_and(|parent| parent.local_source.is_some());
        let deep = self.resolver.plain_ranges == PlainRanges::ProjectsDeep
            || self.resolver.peer_hoisting == PeerHoisting::Bun && task.locked_for.is_none();
        let mut sibling = None;
        if task.is_root
            || task.auto_peer
            || task.range.starts_with("workspace:")
            || parent_is_local
            || deep
        {
            if let Some(member) = self.named_member(&task) {
                let link = LocalSource::Link(self.member_dir(&member.importer).into());
                if !self.stays_beside(&task, ".", &link.dep_path(&task.name)) {
                    return self.link_member(task, &member).await;
                }
            }
            sibling = self.sibling_to_weigh(&task);
        }
        if task.real_name.is_none()
            && let Some(given) = self.given_by_root(&task.name, &task.range)
            && !self.stays_beside(&task, ".", &dep_path_for(&task.name, &given))
        {
            self.link_to_existing_version(&task, &given);
            return Ok(());
        }

        // `workspace:` never means "go to the registry". Reaching here
        // with the protocol still on the range means no member carries
        // this name in a version it admits, so say that instead of letting a
        // literal `workspace:*` hit the registry as if it were a version range.
        if let Some(range) = task.range.strip_prefix("workspace:") {
            return Err(match self.members.get(&task.name) {
                Some(it) => workspace_version_mismatch(&task, &task.name, range, &it.version),
                None => self.workspace_pkg_not_found(&task, &task.name),
            });
        }

        if task.is_root
            && self.resolver.unlocked.contains_key(&task.importer)
            && node_semver::Version::parse(&task.range).is_ok()
        {
            let keyed = self.keyed(&task, task.registry_name(), &task.range);
            self.keep_by_update(&task.name, &keyed, true);
        }

        if sibling.is_some()
            && self.resolver.member_pick != MemberPick::Pnpm11
            && self.importer_pin(&task).is_some()
        {
            sibling = None;
        }
        if self.resolver.prefer_members
            && let Some(preferred) = &sibling
        {
            return self.link_member(task, preferred).await;
        }
        if let Some(weighed) = &sibling
            && let Some(locked) = self
                .importer_pin(&task)
                .or_else(|| self.locked_for_range(&task))
        {
            if !is_newer(&locked.version, &weighed.version) {
                return self.link_member(task, weighed).await;
            }
            sibling = None;
        }

        let mut by_weight = self.goes_by_weight(&task);
        if self.choice.is_none()
            && !self.leaves_locked(&task)
            && self.importer_pin(&task).is_none()
            && let Some(recorded) = self.recorded_in_catalog(&task)
        {
            let recorded = recorded.to_string();
            task.stand_in(recorded);
        }
        if by_weight {
            if self.cutoff_pending && !task.is_root {
                self.deferred_transitives.push(task);
                return Ok(());
            }
            if let Some(version) = self.weigh(&task).await?
                && sibling
                    .as_ref()
                    .is_none_or(|sibling| is_newer(&version, &sibling.version))
            {
                task.stand_in(version);
                by_weight = false;
            }
        }

        // A version settled for another dependency says nothing of what the
        // registry has for this one, unless it already outranks the sibling.
        if !by_weight
            && let Some(settled) = self.settled_version(&task)
            && sibling
                .as_ref()
                .is_none_or(|sibling| is_newer(plain_version(&settled), &sibling.version))
        {
            let dep_path = dep_path_for(&task.name, &settled);
            if !self.newly_reached(&task, &dep_path) {
                self.link_to_existing_version(&task, &settled);
                return Ok(());
            }
            if let Some(package) = self.resolved.get(&dep_path) {
                task.look_up(package);
            }
        }

        if !by_weight && self.try_lockfile_reuse(&mut task).await? {
            return Ok(());
        }
        let declared = task.declared.take();
        let mut chosen = declared.map(|declared| std::mem::replace(&mut task.range, declared));

        // Packument not in cache. Spawn its fetch if one
        // isn't already running, then wait for packument
        // fetches to land until this task's packument is
        // available. Other fetches that happen to complete
        // while we're waiting get cached opportunistically,
        // which is exactly what lets the pipeline overlap
        // network and CPU: by the time a later task is
        // popped its packument is usually already sitting
        // in the cache because it landed while an earlier
        // task was being waited on.
        let wait_start = std::time::Instant::now();
        // Cache is keyed by the package as the *registry* has it —
        // for aliased tasks `task.name` is the user-facing alias
        // (e.g. `h3-v2`), which would never hit.
        let package = task.package();
        let _diag_task_wait =
            aube_util::diag::Span::new(aube_util::diag::Category::Resolver, "task_wait_packument")
                .with_meta_fn(|| {
                    format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(package.name()))
                });
        let exact_optional_version = (self.packument_need.needs_time()
            && task.dep_type == DepType::Optional
            && node_semver::Version::parse(&task.range).is_ok())
        .then_some(task.range.as_str());
        let fetch_key = exact_optional_version.map_or_else(
            || FetchKey::Full(package.clone()),
            |version| FetchKey::Exact(package.clone(), version.to_string()),
        );
        // A compact exact result that landed after an optional full-fetch
        // failure proves the package is reachable and leaves a trust-history
        // marker requiring authoritative full metadata. Discard the stale
        // prefetch failure so this range task can perform that refresh.
        if exact_optional_version.is_none() && self.trust_histories.contains_key(&package) {
            self.failed_fetches.remove(&fetch_key);
        }
        if !self.cache_satisfies(&package, exact_optional_version) {
            self.ask_for_newest(&task, &package, &task.range);
        }
        while !self.cache_satisfies(&package, exact_optional_version)
            && (!self.failed_fetches.contains_key(&fetch_key)
                || (exact_optional_version.is_none()
                    && self.fetcher.has_active_exact_fetch(&package)))
        {
            if let Some(version) = exact_optional_version {
                self.ensure_exact_optional_fetch(&package, version);
            } else {
                self.ensure_fetch(&package);
            }
            self.record_next_fetch(&package).await?;
        }
        self.fetcher.waited += wait_start.elapsed();

        // A different request shape may have populated this task's data while
        // its own request failed (for example, a full fetch satisfying an
        // exact optional). In that case the usable cache entry wins.
        if self.cache_satisfies(&package, exact_optional_version) {
            self.failed_fetches.remove(&fetch_key);
        }

        // The sibling is all there is to install.
        if let Some(sibling) = &sibling
            && self.failed_fetches.contains_key(&fetch_key)
        {
            return self.link_member(task, sibling).await;
        }

        // Post-loop: if this task's packument fetch failed, decide
        // whether to skip (optional) or propagate (required).
        // For optional deps the error stays in `failed_fetches` so
        // sibling tasks that share the same transitive optional dep
        // don't re-fetch and re-fail for each importer.
        if let Some(error) = self.failed_fetches.get(&fetch_key) {
            return self.go_without(&task, error.clone());
        }

        // TimeBased wave-0 gate. Transitives that reach
        // the version-pick step while the cutoff is still
        // unknown must wait until the direct deps have
        // been picked and the cutoff has been derived;
        // otherwise they'd pick against a `None` cutoff
        // and miss the filter. In `Highest` mode (the
        // default), `cutoff_pending` starts false and this
        // is a no-op.
        if self.cutoff_pending && !task.is_root {
            self.deferred_transitives.push(task);
            return Ok(());
        }

        // Version-pick + transitive enqueue. Was a separate
        // sub-loop over `processed_batch` in the old wave
        // code; here it's inline as the tail of the per-task
        // pipeline now that we know the packument is in
        // cache.
        // Find locked version. The vulnerability check is a *post*
        // filter on the single name+range match (a vulnerable match is
        // dropped, not skipped past), so look up the first in-range
        // candidate and apply `.filter(..)` to it.
        let kept;
        let held = if by_weight || self.leaves_locked(&task) {
            None
        } else {
            let is_wanted = |locked: &LockedPackage| self.is_wanted(&task, locked);
            let (name, range) = (task.name.as_str(), task.range.as_str());
            match self
                .locked_index
                .find_first_in_range(name, range, is_wanted)
            {
                // pnpm prefers the versions it has locked of a package under any name.
                None if self.resolver.peer_hoisting.is_pnpm() => {
                    let package = task.registry_name();
                    self.locked_index
                        .find_highest_of_package(package, range, is_wanted)
                }
                held => held,
            }
        };
        let mut preferred: Vec<&str> = match held {
            Some(locked) => vec![&locked.version],
            None if by_weight => Vec::new(),
            None => {
                let is_freed = self.is_freed(&task.name, task.auto_peer);
                let mut versions = match is_freed {
                    true => Vec::new(),
                    false => self.resolver.preferred_versions(&task),
                };
                if versions.is_empty()
                    && let Some(offered) = self.resolver.cache.get(&package)
                {
                    versions.extend(self.settled_elsewhere(&task, offered));
                }
                kept = versions;
                kept.iter().map(String::as_str).collect()
            }
        };
        preferred
            .retain(|v| !is_vulnerable(task.registry_name(), v, &self.resolver.vulnerable_ranges));

        let pick_lowest = self.picks_lowest(&task);
        // `minimumReleaseAgeExclude` is applied per-candidate-version
        // inside `pick_version` via the `is_age_exempt` closure below. A
        // name-only exclude rule matches every version; a `pkg@1.2.3`
        // rule waves only those versions. The exclude relaxes ONLY the
        // minimumReleaseAge age-gate — never the time-based hard wall —
        // so exempt versions are still checked against `exempt_cutoff`
        // (the time-based component alone) instead of being fully waved
        // through. Non-exempt versions are checked against the merged
        // `cutoff_for_pkg` = min(minimumReleaseAge, time-based). When
        // time-based mode is off, `exempt_cutoff` is `None`, so exempt
        // versions bypass the cutoff entirely (the prior behavior).
        let cutoff_for_pkg = self.published_by.as_deref();
        let exempt_cutoff = self.time_cutoff.as_deref();
        // Strict semantics in two cases:
        //   - `minimumReleaseAgeStrict=true` (the user opted in
        //     to hard failures), or
        //   - the cutoff comes from `--resolution-mode=time-based`
        //     alone, with no `minimumReleaseAge` configured. The
        //     time-based cutoff is intended as a hard wall — if
        //     no version fits, the *correct* fix is for the user
        //     to update the lockfile, not for the resolver to
        //     silently pick a different version.
        let strict = match self.resolver.minimum_release_age.as_ref() {
            Some(m) => m.strict,
            None => true,
        };
        let registry_name = task.registry_name().to_string();
        // `minimumReleaseAgeExclude` exemption, shared by the version
        // pick and the vulnerability re-pick below. Matches against the
        // registry name (not `task.name`, the user-facing alias) so an
        // `npm:real-pkg`-aliased dep is exempted by its real name — the
        // same identity the age/publish-time data and the trust-policy
        // sibling (`check_no_downgrade`) key on. Reuses an already-parsed
        // version when the caller has one, falling back to a name-only
        // match for unparseable versions.
        let kept = self.resolver.kept_versions.get(&registry_name);
        let age = self.resolver.minimum_release_age.as_ref();
        let is_age_exempt = |ver: &str, parsed: Option<&node_semver::Version>| {
            kept.is_some_and(|kept| kept.iter().any(|version| version == ver))
                || age.is_some_and(|age| age.exempts(&registry_name, ver, parsed))
        };
        // pnpm 11 and 12 first look for a version within a range that a project declares, and
        // that finds a release for `*` even where `latest` names a prerelease.
        let member_pick = self.resolver.member_pick;
        let prefers_release = task.is_root
            && task.range == "*"
            && matches!(member_pick, MemberPick::Pnpm11 | MemberPick::Pnpm12);
        let selected_pick = loop {
            let packument = self.resolver.cache.get(&package).ok_or_else(|| {
                Error::Registry(registry_name.clone(), "packument not in cache".to_string())
            })?;
            let undated = self.undated_versions();
            let range = match &chosen {
                Some(version) => version,
                None if prefers_release && highest_stable_version(packument).is_some() => ">=0.0.0",
                None => &task.range,
            };
            let pick = pick_version(
                packument,
                range,
                &preferred,
                pick_lowest,
                cutoff_for_pkg,
                exempt_cutoff,
                strict,
                undated,
                is_age_exempt,
            );
            match pick {
                // Whatever led to the version first had it checked.
                PickResult::Found(meta)
                    if sibling.is_none()
                        && task.dep_type != DepType::Optional
                        && self.is_taken(&task, &meta.version) =>
                {
                    let keyed = self.keyed(&task, task.registry_name(), &meta.version);
                    self.link_to_existing_version(&task, &keyed);
                    return Ok(());
                }
                PickResult::Found(meta) => break meta.clone(),
                PickResult::AgeGated(_) if chosen.is_some() => chosen = None,
                PickResult::AgeGated(_) | PickResult::NoMatch if sibling.is_some() => {
                    let member = sibling.expect("checked by the guard");
                    return self.link_member(task, &member).await;
                }
                // Only surface `AgeGate` when the cutoff actually
                // came from `minimumReleaseAge`. When it came from
                // `--resolution-mode=time-based` alone, the user
                // never opted into the supply-chain age gate, so
                // the failure should report as a plain no-match
                // instead of a misleading "older than 0 minutes".
                PickResult::AgeGated(cause) => {
                    match (self.resolver.minimum_release_age.as_ref(), cause) {
                        // An undeterminable age is a different refusal with
                        // disjoint remedies (#581): no window would have
                        // admitted these versions, so it carries its own code
                        // and message rather than an age gate the reader is
                        // told to widen.
                        (Some(age), AgeGateCause::Undeterminable) => {
                            return Err(Error::ReleaseAgeMissingTime(Box::new(
                                error::build_release_age_missing_time(
                                    &task,
                                    packument,
                                    age.undated,
                                ),
                            )));
                        }
                        (Some(mra), AgeGateCause::TooNew) => {
                            return Err(Error::AgeGate(Box::new(error::build_age_gate(
                                &task, packument, mra.limit,
                            ))));
                        }
                        (None, _) => {
                            let mode = self.resolver.client.network_mode();
                            let err = error::build_no_match(&task, packument, mode);
                            return Err(Error::NoMatch(Box::new(err)));
                        }
                    }
                }
                // What the cache holds can be older than the version.
                PickResult::NoMatch
                    if !self.fetcher.live.contains(&package)
                        && self.resolver.client.distrust_cached(&package) =>
                {
                    match self.fetcher.fetch_again(&package).await {
                        Ok((package, packument, ..)) => {
                            self.resolver.cache.insert(package, packument);
                        }
                        Err(e) => {
                            self.failed_refetches.insert(package.clone(), e);
                        }
                    }
                }
                PickResult::NoMatch if chosen.is_some() => chosen = None,
                // Whether the version exists is unknown, as when the first fetch fails.
                PickResult::NoMatch if self.failed_refetches.contains_key(&package) => {
                    let error = self.failed_refetches[&package].clone();
                    return self.go_without(&task, error);
                }
                // An optional dep whose range matches nothing is skipped
                // rather than fatal. A registry carrying only some
                // of a package's platform bindings would otherwise fail
                // the whole install over a dep the platform filter below
                // is about to drop anyway. The age-gate arm above stays
                // fatal on purpose — that's a supply-chain signal the
                // user opted into, not a package the registry lacks.
                PickResult::NoMatch => {
                    let mode = self.resolver.client.network_mode();
                    let err = error::build_no_match(&task, packument, mode);
                    return self.go_without(&task, Error::NoMatch(Box::new(err)));
                }
            }
        };
        let packument = self.resolver.cache.get(&package).ok_or_else(|| {
            Error::Registry(registry_name.clone(), "packument not in cache".to_string())
        })?;
        let undated = self.undated_versions();
        let mut picked_ref = prefer_non_vulnerable_pick(
            task.registry_name(),
            packument,
            &task.range,
            &selected_pick,
            pick_lowest,
            cutoff_for_pkg,
            exempt_cutoff,
            undated,
            &self.resolver.vulnerable_ranges,
            is_age_exempt,
        );
        // Trust-policy enforcement runs *before* any other
        // post-pick processing (mirrors pnpm's placement
        // immediately after `pickPackage`). Skip when policy is
        // off so the off-by-default case is a single enum
        // compare. The check needs the live packument's `time`
        // map and all version metadata, both of which are still
        // in scope here from L1191.
        // A compact history fetched alongside an exact optional pick carries
        // the prior releases' trust evidence without their dependency
        // metadata, so the check reads it instead of the version-truncated
        // packument that landed with it.
        let trust_check = self.resolver.dependency_policy.trust_check.as_ref();
        if let Some(check) = trust_check
            && check.is_unanswered(&registry_name, &picked_ref.version, packument)
        {
            (self.undated_by_trust).insert(package.at(&picked_ref.version));
        }
        if let Some(check) = trust_check
            && let Err(err) = match self.trust_histories.get(&package) {
                Some(history) => crate::trust::check_no_downgrade_compact(
                    packument,
                    &picked_ref.version,
                    picked_ref,
                    history,
                    check,
                ),
                None => crate::trust::check_no_downgrade(
                    packument,
                    &picked_ref.version,
                    picked_ref,
                    check,
                ),
            }
        {
            let downgrade = match err {
                crate::trust::TrustCheckError::Downgrade(d) => d,
                // A packument with no `time` entry for the picked version is a
                // metadata anomaly, not a refused candidate: there is nothing
                // to backtrack THROUGH, since the same missing-time shape is
                // what every other candidate would be judged on. Stays fatal.
                crate::trust::TrustCheckError::MissingTime(d) => {
                    return Err(Error::TrustCheckMissingTime(Box::new(d)));
                }
            };
            // Backtrack the way the age gate already does. `pick_version`
            // treats a too-new release as "keep looking down the range", so a
            // package that publishes one version manually between two attested
            // ones deadlocks the two gates against each other: the age gate
            // walks down to the manual publish and the trust gate refuses it,
            // while a fully-signed release one version lower satisfies the
            // range and is never considered. Refusing is still the outcome
            // when NO satisfying version clears both gates, so neither gate is
            // weakened — only the order of "refuse" and "keep looking" changes.
            // pnpm 10 refuses at once.
            let another = (check.rules != crate::TrustRules::Pnpm10).then(|| {
                crate::trust::repick_past_downgrade(
                    packument,
                    task.registry_name(),
                    &task.range,
                    &downgrade.picked_version,
                    pick_lowest,
                    cutoff_for_pkg,
                    exempt_cutoff,
                    undated,
                    check,
                    &self.resolver.vulnerable_ranges,
                    is_age_exempt,
                )
            });
            match another.flatten() {
                Some(meta) => {
                    // Never silent: the user asked for a range and is getting
                    // something other than its head, for a supply-chain reason
                    // they may want to act on. Deduped per refusal AND
                    // substitute, because the same package resolves once per
                    // parent that depends on it and two disjunctive ranges can
                    // share a refused head while landing on different
                    // substitutes — keying on the refusal alone would suppress
                    // the second and leave the printed line naming a version
                    // one of the parents is not on.
                    if self.trust_repicks.insert(format!(
                        "{}@{} -> {}",
                        downgrade.name, downgrade.picked_version, meta.version
                    )) {
                        downgrade.warn_skipped(&meta.version);
                    }
                    picked_ref = meta;
                }
                None if self.installs_without_refused(&task, check.rules) => {
                    if task.dep_type != DepType::Optional
                        && let Some(parent) = &task.parent
                    {
                        let missing = Missing::Refused(downgrade);
                        self.missing_below.insert(parent.clone(), missing);
                        return Ok(());
                    }
                    if self.trust_repicks.insert(format!(
                        "{}@{} -> ",
                        downgrade.name, downgrade.picked_version
                    )) {
                        downgrade.warn_left_out();
                    }
                    self.leave_out(&task);
                    return Ok(());
                }
                None => return Err(Error::TrustDowngrade(Box::new(downgrade))),
            }
        }

        if let Some(sibling) = &sibling
            && !is_newer(&picked_ref.version, &sibling.version)
        {
            return self.link_member(task, sibling).await;
        }

        // Clone the picked metadata into an owned value so we can
        // both run the `readPackage` hook (which needs a
        // disjoint `&mut self` borrow) and, later, mutate the
        // resolver's own caches without holding a borrow into
        // `self.cache`. Also grab the publish-time entry now,
        // for the same reason.
        let mut picked_owned = picked_ref.clone();
        let picked_publish_time = packument.time.get(&picked_ref.version).cloned();
        let times = PublishTimes::read(packument, undated);
        if age.is_some()
            && cutoff_for_pkg.is_some_and(|cutoff| times.pass_unknown(&picked_ref.version, cutoff))
            && !is_age_exempt(&picked_ref.version, None)
        {
            (self.undated_by_limit).insert(package.at(&picked_ref.version));
        }
        // Loose-mode age-gate fallback surfacing. When `minimumReleaseAge` is
        // set without strict mode, `pick_version` returns the lowest satisfying
        // version even when it's younger than the cutoff. A `Found` pick that is
        // too new for `age_gate_cutoff` — and which isn't age-exempt — is exactly
        // that fallback (strict mode aborts before returning `Found`).
        let is_young_fallback = self.age_gate_cutoff.is_some()
            && times.verdict(&picked_ref.version, self.age_gate_cutoff.as_deref())
                == AgeVerdict::TooNew
            && !is_age_exempt(&picked_ref.version, None);
        // A tag the gate steered to an older version (#681, see
        // `aube_util::TagStandIn`). Surface it: `dlx` deletes its scratch
        // project, so this is the only trace that the tool which ran is not
        // the one the user asked for.
        //
        // Keyed on `minimum_release_age` being configured at all, NOT on
        // `age_gate_cutoff` — that field is deliberately `None` in strict
        // mode (it exists to spot loose-mode immature fallbacks, which strict
        // mode never produces), and strict is exactly the posture that made
        // this a hard failure in the first place. Time-based resolution is
        // excluded for a different reason: it rewrites the whole graph to a
        // date by design and needs no per-package note.
        //
        // Root deps only. The notice answers "which version of the thing I
        // asked for am I getting"; a transitive dep that happens to declare a
        // tag is the resolver doing its job and not something the caller named.
        if self.resolver.minimum_release_age.is_some()
            && task.is_root
            && let Some(tagged) = packument.dist_tags.get(&task.range)
            && tagged != &picked_ref.version
            // The trust gate can move a pick below the tag too, and this
            // notice names the release-age limit. Fire it only when
            // the tag genuinely fails the age cutoff, so a trust re-pick does
            // not get reported as an age-gate fallback.
            && !times.clear(
                tagged,
                if is_age_exempt(tagged, None) {
                    exempt_cutoff
                } else {
                    cutoff_for_pkg
                },
            )
        {
            aube_util::record_age_gate_downgrade(task.registry_name(), &picked_ref.version, tagged);
        }
        // Skip the readPackage hook entirely for a `(name, version)`
        // pair we've already fully processed via a prior task. The
        // mutated dep maps only drive the transitive enqueue below,
        // and that block is short-circuited by the `visited` guard
        // later in this iteration — so running the hook here would
        // just burn an IPC round-trip whose result is discarded.
        let prehook_dep_path = dep_path_for(
            &task.name,
            &self.keyed(&task, task.registry_name(), &picked_ref.version),
        );
        let already_visited = self.visited.contains(prehook_dep_path.as_str())
            && !self.newly_reached(&task, &prehook_dep_path);

        let own_links = if already_visited {
            Vec::new()
        } else {
            self.published_links(&picked_owned)
        };
        let applied_extension = match &self.resolver.dependency_policy.recorded_extensions {
            Some(rules) if !already_visited => rules.extend(&mut picked_owned, None)?,
            _ => None,
        };
        // The peers as the package declares them, before the repairs and the hook below.
        let manifest_peers = aube_lockfile::ManifestPeers {
            peer_dependencies: picked_owned.peer_dependencies.clone(),
            peer_dependencies_meta: lockfile_peer_meta(&picked_owned.peer_dependencies_meta),
        };
        if !already_visited {
            picked_owned = rewrite_dependency(
                picked_owned,
                &self.resolver.dependency_policy,
                self.resolver.read_package_hook.as_mut(),
            )
            .await?;
        }
        let version_meta = &picked_owned;

        // Optional deps that don't match the host platform get
        // silently dropped — pnpm parity. Required deps with a
        // bad platform still get installed; the warning matches
        // pnpm's `packageIsInstallable` behavior.
        let platform_ok = is_supported(
            &version_meta.os,
            &version_meta.cpu,
            &version_meta.libc,
            &self.resolver.supported_architectures,
        );
        if !platform_ok {
            if task.dep_type == DepType::Optional {
                tracing::debug!(
                    "skipping optional dep {}@{}: unsupported platform (os={:?} cpu={:?} libc={:?})",
                    task.name,
                    version_meta.version,
                    version_meta.os,
                    version_meta.cpu,
                    version_meta.libc
                );
                self.leave_out(&task);
                return Ok(());
            }
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNSUPPORTED_PLATFORM_INSTALL,
                "required dep {}@{} declares unsupported platform (os={:?} cpu={:?} libc={:?}); installing anyway",
                task.name,
                version_meta.version,
                version_meta.os,
                version_meta.cpu,
                version_meta.libc
            );
        }

        let version = version_meta.version.clone();
        let keyed = self.keyed(&task, task.registry_name(), &version);
        let dep_path = dep_path_for(&task.name, &keyed);
        if by_weight && let Some(choice) = &mut self.choice {
            choice.record_unweighed(&task, &version);
        }

        // Record the picked version's publish time so (a) the
        // time-based cutoff computation at the end of wave 0 can
        // derive `published_by` from the directs, (b) the lockfile
        // write emits a `time:` block under time-based mode, and (c)
        // the embedder's `defaultTrust` floor can read `graph.times`
        // for its cooling-window gate. Gated on
        // `should_keep_in_memory_times()` — time-based OR
        // `minimumReleaseAge` OR `trustPolicy=no-downgrade` — because
        // all three need the in-memory publish dates during the
        // resolve. Lockfile-`time:` persistence is gated separately at
        // the write site (`persist_times`), so a Highest-mode install
        // with `minimumReleaseAge` keeps `graph.times` populated yet
        // still writes a `time:`-free lockfile (pnpm parity).
        //
        // Fall back to the prior lockfile's time when the
        // packument doesn't carry one: what `aube update` lets
        // move isn't reused from the lockfile, so the fallback
        // further up doesn't fire for it. Without this one the
        // resolver-fetched corgi (no time) would silently drop
        // the dep's `time:` entry on every update, even when
        // the version didn't change. Reported in discussion
        // #345 (mrazauskas).
        if self.resolver.should_keep_in_memory_times() {
            if let Some(t) = picked_publish_time.as_ref() {
                self.resolved_times.insert(dep_path.clone(), t.clone());
            } else if let Some(g) = self.existing
                && let Some(t) = g.times.get(&dep_path)
            {
                self.resolved_times.insert(dep_path.clone(), t.clone());
            }
        }

        // The embedder can persist the package to `minimumReleaseAgeExclude`,
        // matching pnpm's loose-mode behavior. The sink is inert unless the
        // embedder armed it, so standalone aube is unaffected.
        if is_young_fallback {
            aube_util::record_age_gated_fallback_pick(task.registry_name(), &version);
        }

        // Record root dep
        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }

        // Wire parent
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            parent_pkg
                .dependencies
                .insert(task.name.clone(), keyed.clone());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), keyed.clone());
            }
        }

        if self.leaves_locked(&task) {
            self.keep_by_update(&task.name, &keyed, false);
        }

        // Skip if already fully processed this exact version
        self.reach(&mut task, &dep_path);
        if self.visited.contains(dep_path.as_str()) {
            self.take_over(&task, &dep_path);
            if task.is_root {
                self.note_root_done();
            }
            return Ok(());
        }
        self.visited.insert(std::sync::Arc::from(dep_path.as_str()));
        self.record_parent(&task, &dep_path);

        tracing::trace!("resolved {}@{}", task.name, version);

        // Forward a deprecation message to the install command,
        // subject to `allowedDeprecatedVersions` suppression.
        // User-facing rendering is the CLI's job — doing it here
        // would fire per resolved version with no way for the
        // caller to batch or filter direct-vs-transitive.
        let deprecated_msg: Option<Arc<str>> = version_meta.deprecated.as_deref().and_then(|msg| {
            let suppressed = is_deprecation_allowed(
                &task.name,
                &version,
                &self.resolver.dependency_policy.allowed_deprecated_versions,
            );
            (!suppressed).then(|| Arc::<str>::from(msg))
        });

        // Track this version
        self.resolved_versions
            .entry(task.name.clone())
            .or_default()
            .push(keyed);

        // Prefer the modern SRI `dist.integrity`; fall back to the
        // legacy hex `dist.shasum` (as `sha1-<base64>`) the way npm's
        // classic client does. Scoped/private registries that predate —
        // or proxy without regenerating — `dist.integrity` still ship
        // `dist.shasum`, and deriving a verifiable integrity here keeps
        // them off the unverifiable tarball-only path, whose lockfile
        // entry the parser then rejects with no bypass.
        let integrity = version_meta.dist.as_ref().and_then(|d| {
            d.integrity
                .clone()
                .or_else(|| d.shasum.as_deref().and_then(aube_store::shasum_to_sri))
        });
        // Always stash the registry tarball URL on the locked
        // package. pnpm / yarn writers gate emission on
        // `lockfile_include_tarball_url` (so the pnpm
        // round-trip stays byte-identical for projects that
        // opted out); the npm writer emits `resolved:` on
        // every package entry unconditionally, which is what
        // npm itself writes. Carrying the URL on every
        // LockedPackage lets both policies work without a
        // second packument fetch at write time.
        let tarball_url = version_meta.dist.as_ref().map(|d| d.tarball.clone());
        let registry_git_hosted = tarball_url
            .as_deref()
            .is_some_and(|url| url.contains("://npm.pkg.github.com/"));

        // Stream this resolved package for early tarball fetching.
        // `alias_of` mirrors what the LockedPackage below
        // will carry — the streaming fetch consumer in
        // install.rs uses it to derive the real tarball URL
        // for aliased packages where `name` alone (`h3-v2`)
        // would 404.
        if let Some(ref tx) = self.resolver.resolved_tx
            && !self.resolved.contains_key(&dep_path)
            && first_sent(&mut self.resolver.streamed, &dep_path, integrity.as_deref())
        {
            let pending = self.queue.len()
                + self.fetcher.in_flight_count()
                + self.deferred_transitives.len()
                + self.deferred_auto_peers.len();
            let _ = tx
                .send(ResolvedPackage {
                    dep_path: dep_path.clone(),
                    name: task.name.clone(),
                    version: version.clone(),
                    integrity: integrity.clone(),
                    tarball_url: tarball_url.clone(),
                    alias_of: task.alias_of(),
                    local_source: None,
                    os: version_meta.os.clone(),
                    cpu: version_meta.cpu.clone(),
                    libc: version_meta.libc.clone(),
                    engines: version_meta.engines.clone(),
                    deprecated: deprecated_msg.clone(),
                    unpacked_size: version_meta.dist.as_ref().and_then(|d| d.unpacked_size),
                    pending,
                })
                .await;
        }

        // The chain above all that this package declares.
        let mut child_ancestors = task.ancestors.to_vec();
        child_ancestors.push((task.name.clone(), version.clone()));
        let child_ancestors: Arc<[(String, String)]> = child_ancestors.into();
        let peers = self.listed_peers(
            version_meta.peer_dependencies.clone(),
            lockfile_peer_meta(&version_meta.peer_dependencies_meta),
            &version_meta.optional_dependencies,
            &child_ancestors,
            task.real_name.as_deref(),
            &task.blocks,
        );
        let manifest_peers = manifest_peers.unless_same(&peers.ranges, &peers.meta);
        // `bundledDependencies` names are shipped inside the
        // tarball itself and must not be resolved from the
        // registry. If we did enqueue them, we'd fetch a
        // (possibly different) version and plant a sibling
        // symlink inside `.aube/<parent>@ver/node_modules/`
        // that would shadow the bundled copy during Node's
        // directory walk. Compute the skip set once here and
        // store the names on the LockedPackage so restore
        // (from lockfile, skipping this code path) also
        // knows to avoid the sibling symlinks — see the
        // `.dependencies` write-through downstream.
        // A bare-path bin is named after the real registry package, not the
        // alias: `"h3-v2": "npm:h3@…"` links `h3`.
        let manifest = manifest_fields(
            version_meta,
            task.real_name.as_deref().unwrap_or(&task.name),
        );
        let bundled_names: FxHashSet<String> =
            manifest.bundled_dependencies.iter().cloned().collect();

        self.resolved.insert(
            dep_path.clone(),
            LockedPackage {
                name: task.name.clone(),
                version: version.clone(),
                integrity,
                peer_dependencies: peers.ranges,
                peer_dependencies_meta: peers.meta,
                meta_only_peers: peers.meta_only,
                manifest_peers,
                dep_path: dep_path.clone(),
                tarball_url,
                registry_git_hosted,
                // `name` is the alias for npm-aliased tasks
                // (`"h3-v2": "npm:h3@..."` → name = "h3-v2"),
                // so stash the real registry name here. The
                // lockfile writer + installer consult
                // `alias_of` whenever they need to hit the
                // registry, matching how the npm-lockfile
                // reader populates this field.
                alias_of: task.alias_of(),
                // Declared ranges straight from the packument's
                // `dependencies` / `optionalDependencies`. Fed
                // back out by npm / yarn / bun writers so
                // nested package entries keep the original
                // specifiers instead of collapsing to pins.
                declared_dependencies: {
                    let mut m = version_meta.dependencies.clone();
                    for (k, v) in &version_meta.optional_dependencies {
                        m.insert(k.clone(), v.clone());
                    }
                    m
                },
                declared_dependencies_known: true,
                declared_optional: version_meta.optional_dependencies.keys().cloned().collect(),
                applied_extension,
                // `force_tarball_url` is re-derived by finalize_resolved_graph's
                // named-registry pass. `inBundle` and `hasShrinkwrap` are
                // placement / tarball-shipped properties no packument holds:
                // they survive only from a parsed npm lockfile, and the
                // bundled packages are read from the tarball once it is
                // fetched.
                ..manifest
            },
        );

        // Enqueue transitive deps. Kick off a background
        // packument fetch the instant we discover the dep
        // name — so by the time the task is popped off the
        // queue below, its packument is usually already in
        // flight (and often already in cache). This is where
        // the pipeline overlaps fetches with CPU work without
        // any explicit wave barrier.
        let is_optional_peer = |name: &str| {
            let meta = version_meta.peer_dependencies_meta.get(name);
            meta.is_some_and(|meta| meta.optional)
        };
        // An override can have removed the peer and left the dependency.
        let listed = &self.resolved[&dep_path].peer_dependencies;
        let replaced = |name: &str| {
            version_meta.peer_dependencies.contains_key(name)
                && listed.contains_key(name)
                && !version_meta.optional_dependencies.contains_key(name)
                && self.installs_peer_instead(is_optional_peer(name))
        };
        let own_deps: BTreeSet<&str> = version_meta
            .dependencies
            .keys()
            .map(String::as_str)
            .filter(|name| !replaced(name))
            .chain(
                version_meta
                    .optional_dependencies
                    .keys()
                    .map(String::as_str),
            )
            .chain(bundled_names.iter().map(String::as_str))
            .collect();
        let is_own_link = |name: &String, range: &String| {
            let mut links = own_links.iter();
            links.any(|link| (&link.0, &link.1) == (name, range))
        };
        let selection = self.resolver.override_selection;
        let above = Above {
            parents: &selection.named_parents(&child_ancestors, task.real_name.as_deref()),
            blocks: &task.blocks,
        };
        // Not what an override of the project replaces, or the lockfile has.
        let optional = version_meta.optional_dependencies.iter();
        let refused: BTreeSet<&String> = (version_meta.dependencies.iter())
            .map(|dep| (dep, Section::Prod))
            .chain(optional.map(|dep| (dep, Section::Optional)))
            .filter(|((name, range), _)| is_own_link(name, range) || self.is_exotic(range))
            .filter(|((name, range), section)| {
                let declared = Declared::new(name, range, Some(*section));
                self.enter_override(declared, above).0.is_none()
            })
            .filter(|((name, range), _)| {
                self.held_source(&task.importer, &dep_path, name, range, &child_ancestors)
                    .is_none()
            })
            .map(|((name, _), _)| name)
            .collect();
        for (dep_name, dep_range) in &version_meta.dependencies {
            if bundled_names.contains(dep_name) || !own_deps.contains(dep_name.as_str()) {
                continue;
            }
            if refused.contains(dep_name) {
                return Err(Error::BlockedExoticSubdep(Box::new(ExoticSubdepDetails {
                    name: dep_name.clone(),
                    spec: dep_range.clone(),
                    parent: dep_path.clone(),
                    ancestors: child_ancestors.to_vec(),
                    importer: task.importer.clone(),
                })));
            }
            if !self.may_be_reused(&task.importer, dep_name, &child_ancestors)
                && self.resolver.is_prefetchable(
                    dep_name.as_str(),
                    dep_range.as_str(),
                    self.members,
                )
            {
                self.ensure_fetch(&self.plain_package(dep_name));
            }
            self.queue.push_back(ResolveTask::transitive(
                dep_name.clone(),
                dep_range.clone(),
                DepType::Production,
                dep_path.clone(),
                task.importer.clone(),
                child_ancestors.clone(),
                task.blocks.clone(),
            ));
        }

        for (dep_name, dep_range) in &version_meta.optional_dependencies {
            if bundled_names.contains(dep_name) {
                continue;
            }
            if self
                .resolver
                .ignored_optional_dependencies
                .matches_name(dep_name)
            {
                continue;
            }
            if refused.contains(dep_name) {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_EXOTIC_SUBDEP_SKIPPED,
                    "skipping optional dependency {dep_name} of {} — \
                             exotic specifier \"{dep_range}\" blocked by blockExoticSubdeps",
                    task.name
                );
                continue;
            }
            self.fetch_optional_ahead(&task.importer, dep_name, dep_range, &child_ancestors);
            self.queue.push_back(ResolveTask::transitive(
                dep_name.clone(),
                dep_range.clone(),
                DepType::Optional,
                dep_path.clone(),
                task.importer.clone(),
                child_ancestors.clone(),
                task.blocks.clone(),
            ));
        }

        // Peer dependencies: park the required peers nothing in scope
        // provides; see `park_auto_install_peers`.
        self.park_auto_install_peers(
            &task,
            &version_meta.peer_dependencies,
            is_optional_peer,
            |name| {
                let peer = version_meta.peer_dependencies.get_key_value(name);
                own_deps.contains(name)
                    || peer.is_some_and(|(name, range)| is_own_link(name, range))
            },
            &dep_path,
            &child_ancestors,
        );

        // Root task just completed its full version-pick
        // path. Decrement the pending-directs counter so
        // the TimeBased cutoff trigger at the top of the
        // outer loop can fire once wave 0 is resolved.
        if task.is_root {
            self.note_root_done();
        }
        Ok(())
    }

    /// Resolve a `file:` / `link:` / `git:` / remote-tarball task.
    ///
    /// Anchors `link:`/`file:` paths against the importer for root
    /// deps and against the parent package's source root for
    /// transitives (and the project root for override-substituted
    /// paths, since overrides are declared at the root). Git +
    /// remote-tarball specs anchor on nothing. Transitive
    /// `link:`/`file:` from a registry-hosted parent errors out —
    /// there's no on-disk path to resolve against.
    ///
    /// Side effects: wires the importer + parent edges, inserts the
    /// package into `resolved`, streams to the early-fetch consumer,
    /// and enqueues the local package's transitives (except for
    /// `link:`, whose transitives are the target's responsibility).
    async fn handle_local_source_task(&mut self, mut task: ResolveTask) -> Result<(), Error> {
        // Root-declared `pnpm.overrides` opts the user into the
        // rewritten `link:`/`file:` target by name, so they bypass
        // the exotic-subdep block — otherwise an override aimed at a
        // transitive of a registry package would always lose to the
        // default-on guard.
        let guarded = !task.range_from_override
            && should_block_exotic_subdep(
                &task,
                &self.resolved,
                self.resolver.dependency_policy.block_exotic_subdeps,
            );
        let held = (task.parent.as_ref().filter(|_| guarded)).and_then(|parent| {
            self.held_source(
                &task.importer,
                parent,
                &task.name,
                &task.range,
                &task.ancestors,
            )
        });
        let blocked = |task: &ResolveTask| {
            Error::BlockedExoticSubdep(Box::new(ExoticSubdepDetails {
                name: task.name.clone(),
                spec: task.range.clone(),
                parent: task
                    .parent
                    .clone()
                    .unwrap_or_else(|| "<unknown>".to_string()),
                ancestors: task.ancestors.to_vec(),
                importer: task.importer.clone(),
            }))
        };
        if guarded && held.is_none() {
            return Err(blocked(&task));
        }
        if let Some(details) = GitWorkspaceDetails::of(&task.range, &task.importer, &task.ancestors)
        {
            return Err(Error::GitWorkspaceName(Box::new(details)));
        }
        // Pull the parent's on-disk package root, when the parent
        // is a directory-backed source. `exec:` stores the
        // generator script path, not the generated package
        // directory, so it cannot safely anchor relative transitive
        // local specifiers.
        let parent_source_root: Option<std::path::PathBuf> = (!task.is_root)
            .then(|| {
                task.parent
                    .as_ref()
                    .and_then(|dp| self.resolved.get(dp))
                    .and_then(|pkg| pkg.local_source.as_ref())
                    .and_then(|src| match src {
                        LocalSource::Directory(p)
                        | LocalSource::Link(p)
                        | LocalSource::Portal(p) => Some(self.resolver.project_root.join(p)),
                        _ => None,
                    })
            })
            .flatten();
        // Override-substituted link:/file: paths are
        // project-root-relative regardless of where the consumer
        // lives — pin them at the root before any importer/parent
        // fallback wins.
        let importer_root = if task.range_from_override {
            self.resolver.project_root.clone()
        } else {
            parent_source_root.clone().unwrap_or_else(|| {
                if task.importer == "." {
                    self.resolver.project_root.clone()
                } else {
                    self.resolver.project_root.join(&task.importer)
                }
            })
        };
        let Some(raw_local) = LocalSource::parse(&task.range, &importer_root) else {
            return Err(Error::Registry(
                task.name.clone(),
                format!("unparseable local specifier: {}", task.range),
            ));
        };
        // Git and remote-tarball specifiers don't reference a path,
        // so they pass through regardless of parent shape.
        // `link:`/`file:` transitives only resolve when we either
        // (a) located a parent source root or (b) inherited the
        // path from a project-root-anchored override.
        if !task.is_root
            && parent_source_root.is_none()
            && !task.range_from_override
            && matches!(
                raw_local,
                LocalSource::Directory(_)
                    | LocalSource::Tarball(_)
                    | LocalSource::Link(_)
                    | LocalSource::Portal(_)
                    | LocalSource::Exec(_)
            )
        {
            return Err(Error::Registry(
                task.name.clone(),
                format!(
                    "transitive local specifier {} cannot be resolved without the parent package source root",
                    task.range
                ),
            ));
        }
        let by_project = || {
            let asks = |dep: &DirectDep| dep.specifier.as_ref() == Some(&task.range);
            task.is_root || self.importers.values().flatten().any(asks)
        };
        let allowed = self.resolver.dependency_policy.allowed_sources;
        if let Some(refused) = SourceNotAllowedDetails::of(&allowed, &raw_local, by_project) {
            let refused = Error::SourceNotAllowed(Box::new(SourceNotAllowedDetails {
                name: task.name.clone(),
                spec: aube_util::url::redact_url(&task.range),
                importer: task.importer.clone(),
                ancestors: task.ancestors.to_vec(),
                ..refused
            }));
            if task.dep_type != DepType::Optional {
                return Err(refused);
            }
            tracing::warn!("skipping optional dependency {}: {refused}", task.name);
            self.leave_out(&task);
            return Ok(());
        }
        // A URL the lockfile pins with an integrity, whose bytes the store
        // still holds, resolves without the network, as a locked registry
        // package does.
        let cached_remote = match (&raw_local, &self.resolver.store) {
            (LocalSource::RemoteTarball(t), Some(store)) if !self.leaves_locked(&task) => self
                .locked_index
                .remote_tarball(&task.name, &t.url)
                .and_then(|(locked, tarball)| cached_remote_tarball(store, locked, tarball)),
            _ => None,
        };
        if let Some(locked) = held
            && let Some(key) = self.key_of_held(&task, locked)
            && self.reuse(&mut task, locked, key).await?
        {
            return Ok(());
        }
        // For a host-only lockfile, an optional URL tarball whose manifest
        // says it cannot run here is dropped without downloading it:
        // `package.json` comes from the head of the body, which npm packs
        // first, and `next`'s eight `@next/swc-*` binaries are ~30 MiB each.
        // A portable lockfile skips the probe and downloads every variant,
        // as npm and pnpm do: the integrity of a URL tarball exists only in
        // its bytes, and an entry without one is refused by the strict
        // reader and cannot be installed by a frozen install elsewhere.
        if let LocalSource::RemoteTarball(t) = &raw_local
            && task.dep_type == DepType::Optional
            && !self.resolver.supported_architectures.accept_all
            && let Some(probed) = match &cached_remote {
                Some((_, manifest)) => Some(manifest.clone()),
                None => probe_remote_tarball_manifest(&t.url, self.resolver.client.as_ref()).await,
            }
            && !is_supported(
                &probed.os,
                &probed.cpu,
                &probed.libc,
                &self.resolver.supported_architectures,
            )
        {
            tracing::debug!(
                "skipping optional dep {}: unsupported platform (os={:?} cpu={:?} libc={:?})",
                task.name,
                probed.os,
                probed.cpu,
                probed.libc,
            );
            self.leave_out(&task);
            return Ok(());
        }
        let (local, manifest, integrity) = if let LocalSource::Git(ref g) = raw_local {
            let locked = self.locked_commit(&task);
            let mut resolved = self.resolve_git(&task, g, locked.as_ref()).await;
            if let (Some(commit), Err(Error::GitCommitMissing(..))) = (&locked, &resolved)
                && !guarded
            {
                resolved = self.replace_lost_commit(&task, g, &commit.id).await;
            }
            let (resolved_local, manifest, integrity) = resolved.map_err(|e| {
                Error::Registry(
                    task.name.clone(),
                    format!(
                        "git resolve {}: {e}",
                        aube_util::url::redact_url(&task.range)
                    ),
                )
            })?;
            let integrity = integrity.or_else(|| {
                self.locked_index.find_local_source_integrity(
                    &task.name,
                    &manifest.version,
                    &resolved_local,
                )
            });
            (resolved_local, manifest, integrity)
        } else if let LocalSource::RemoteTarball(ref t) = raw_local {
            // An optional that fails to download is skipped, as a registry
            // optional whose fetch fails is. A portable lockfile downloads
            // every platform's variant, so without this one unreachable
            // tarball for another platform would fail the whole install.
            let resolved = match cached_remote {
                Some(hit) => Ok(hit),
                None => resolve_remote_tarball(&task.name, t, self.resolver.client.as_ref()).await,
            };
            let (resolved_local, manifest) = match resolved {
                Ok(resolved) => resolved,
                Err(e) if task.dep_type == DepType::Optional => {
                    tracing::warn!(
                        "skipping optional dependency {}: remote tarball {} could not be fetched: {e}",
                        task.name,
                        aube_util::url::redact_url(&task.range),
                    );
                    if task.is_root {
                        self.note_root_done();
                    }
                    return Ok(());
                }
                Err(e) => {
                    return Err(Error::Registry(
                        task.name.clone(),
                        format!(
                            "remote tarball {}: {e}",
                            aube_util::url::redact_url(&task.range)
                        ),
                    ));
                }
            };
            let integrity = match &resolved_local {
                LocalSource::RemoteTarball(tarball) if !tarball.integrity.is_empty() => {
                    Some(tarball.integrity.clone())
                }
                _ => None,
            };
            (resolved_local, manifest, integrity)
        } else {
            // Rewrite the path to be relative to the project root so
            // every downstream consumer can resolve it with a single
            // `project_root.join(rel)`.
            let local = raw_local.rebase(&importer_root, &self.resolver.project_root);
            // A directory npm links: its own dependencies belong to the
            // importer at its path, which the caller supplied.
            let local = match local {
                LocalSource::Directory(path) => match crate::npm_links::linked_directory_path(
                    &raw_local,
                    &importer_root,
                    &self.resolver.project_root,
                ) {
                    Some(key) if self.resolver.linked_directories.contains(&key) => {
                        LocalSource::Link(key.into())
                    }
                    _ => LocalSource::Directory(path),
                },
                other => other,
            };
            let manifest = if matches!(local, LocalSource::Exec(_)) {
                if self.resolver.ignore_scripts {
                    return Err(Error::Registry(
                        task.name.clone(),
                        format!(
                            "{} requires executing its generator, but scripts are disabled",
                            local.specifier()
                        ),
                    ));
                }
                resolve_exec_manifest(&task.name, &local, &self.resolver.project_root).await?
            } else if let LocalSource::Directory(_) = &local
                && let Some(project) = self.projects.get(local.path_posix().as_str())
            {
                LocalManifest::from_package_json((*project).clone())
            } else {
                read_local_manifest(&raw_local, &importer_root)
                    .unwrap_or_else(|_| LocalManifest::from_package_json(Default::default()))
            };
            // pnpm and bun record a `file:` tarball's checksum, which is what tells a
            // rebuilt one apart.
            let integrity = match &local {
                LocalSource::Tarball(path) => std::fs::read(self.resolver.project_root.join(path))
                    .ok()
                    .map(|bytes| aube_store::sha512_integrity(&bytes)),
                _ => None,
            };
            (local, manifest, integrity)
        };
        let is_held = |held: &LockedPackage| {
            let source = held.local_source.as_ref();
            source.is_some_and(|source| same_files(source, &local))
        };
        if guarded && !held.is_some_and(is_held) {
            return Err(blocked(&task));
        }
        self.take_local_package(task, local, manifest, integrity)
            .await
    }

    /// Resolve `task` to the package at `local`, whose `package.json` says `manifest`.
    async fn take_local_package(
        &mut self,
        mut task: ResolveTask,
        mut local: LocalSource,
        mut manifest: LocalManifest,
        integrity: Option<String>,
    ) -> Result<(), Error> {
        let applied_extension = match &self.resolver.dependency_policy.recorded_extensions {
            Some(rules) => rules.extend(&mut manifest, Some(&local))?,
            None => None,
        };
        let own_name = Some(manifest.name.clone()).filter(|name| !name.is_empty());
        let fields = manifest_fields(&manifest, own_name.as_deref().unwrap_or(&task.name));
        let bundled_dependencies = &fields.bundled_dependencies;
        // A bundled name keeps its declared range, as on the registry path:
        // npm's entry lists it, though only the tarball's copy meets it.
        let bundled_declared: Vec<(String, String, bool)> = bundled_dependencies
            .iter()
            .filter_map(|name| {
                let optional = manifest.optional_dependencies.get(name);
                let optional = optional.map(|range| (range, true));
                let (range, optional) = optional
                    .or_else(|| manifest.dependencies.get(name).map(|range| (range, false)))?;
                Some((name.clone(), range.clone(), optional))
            })
            .collect();
        // The peers as the package declares them, before the rewrites below.
        let manifest_peers = aube_lockfile::ManifestPeers {
            peer_dependencies: manifest.peer_dependencies.clone(),
            peer_dependencies_meta: lockfile_peer_meta(&manifest.peer_dependencies_meta),
        };
        let manifest = if matches!(local, LocalSource::Link(_)) {
            manifest
        } else {
            let manifest = LocalManifest {
                name: own_name.clone().unwrap_or_else(|| task.name.clone()),
                ..manifest
            };
            let hook = self.resolver.read_package_hook.as_mut();
            rewrite_dependency(manifest, &self.resolver.dependency_policy, hook).await?
        };
        let LocalManifest {
            version: real_version,
            dependencies: mut target_deps,
            optional_dependencies: mut target_optional_deps,
            peer_dependencies,
            peer_dependencies_meta,
            ..
        } = manifest;
        let peer_dependencies_meta = lockfile_peer_meta(&peer_dependencies_meta);
        let (os, cpu, libc) = (&fields.os, &fields.cpu, &fields.libc);
        // Same platform rule as a registry package: an optional that
        // cannot run here is dropped (a portable lockfile's accept-all
        // set keeps it for the platforms that can), a required one is
        // installed with a warning.
        if !is_supported(os, cpu, libc, &self.resolver.supported_architectures) {
            if task.dep_type == DepType::Optional {
                tracing::debug!(
                    "skipping optional dep {}@{}: unsupported platform (os={os:?} cpu={cpu:?} libc={libc:?})",
                    task.name,
                    task.range,
                );
                self.leave_out(&task);
                return Ok(());
            }
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNSUPPORTED_PLATFORM_INSTALL,
                "required dep {}@{} declares unsupported platform (os={os:?} cpu={cpu:?} libc={libc:?}); installing anyway",
                task.name,
                task.range,
            );
        }
        attach_integrity_to_git_source(&mut local, integrity.as_deref());
        // `"db": "file:./packages/database"` installs `@acme/database` as `db`.
        // The package keeps its name, as one behind an `npm:` alias does. A
        // `link:` target is no package of this lockfile.
        let alias_of =
            own_name.filter(|name| *name != task.name && !matches!(local, LocalSource::Link(_)));
        drop_unresolved(
            &mut target_deps,
            &mut target_optional_deps,
            bundled_dependencies,
            &self.resolver.ignored_optional_dependencies,
        );
        let bundled: FxHashSet<String> = bundled_dependencies.iter().cloned().collect();
        // The ranges the manifest declared, which the npm / bun / yarn
        // writers emit on a child entry instead of the resolved pin.
        let mut declared_optional: BTreeSet<String> =
            target_optional_deps.keys().cloned().collect();
        let mut declared: BTreeMap<String, String> = target_deps
            .iter()
            .chain(target_optional_deps.iter())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (name, range, optional) in bundled_declared {
            if optional {
                declared_optional.insert(name.clone());
            }
            declared.insert(name, range);
        }
        let dep_path = local.dep_path(&task.name);
        self.reach(&mut task, &dep_path);
        let linked_name = task.name.clone();
        let mut child_ancestors = task.ancestors.to_vec();
        child_ancestors.push((linked_name.clone(), real_version.clone()));
        let child_ancestors: Arc<[(String, String)]> = child_ancestors.into();
        let peers = self.listed_peers(
            peer_dependencies.clone(),
            peer_dependencies_meta.clone(),
            &target_optional_deps,
            &child_ancestors,
            alias_of.as_deref(),
            &task.blocks,
        );
        let manifest_peers = manifest_peers.unless_same(&peers.ranges, &peers.meta);

        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }

        // Wire parent → this exotic transitive. Without this, the
        // parent snapshot's `dependencies` map omits the
        // git/url/file subdep entirely, so the linker never creates
        // the sibling symlink inside the parent's node_modules and
        // the package fails to resolve at runtime. The value is the
        // dep_path tail (e.g. `git+<hash>`) so the linker can
        // reconstruct the full dep_path by concatenating
        // `{name}@{value}`.
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            // `local.dep_path(name)` always returns `{name}@{tail}`;
            // if that invariant ever breaks we'd silently store a
            // malformed dep value that the pnpm writer would emit
            // as-is.
            let name_prefix = format!("{}@", task.name);
            debug_assert!(
                dep_path.starts_with(&name_prefix),
                "local.dep_path returned {dep_path:?} without expected prefix {name_prefix:?}"
            );
            let dep_tail = dep_path
                .strip_prefix(&name_prefix)
                .unwrap_or(&dep_path)
                .to_string();
            parent_pkg
                .dependencies
                .insert(task.name.clone(), dep_tail.clone());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), dep_tail);
            }
        }

        if self.visited.insert(std::sync::Arc::from(dep_path.as_str())) {
            self.record_parent(&task, &dep_path);
            let (os, cpu, libc) = (fields.os.clone(), fields.cpu.clone(), fields.libc.clone());
            let engines = fields.engines.clone();
            let revisited = self.resolved.insert(
                dep_path.clone(),
                LockedPackage {
                    name: linked_name.clone(),
                    alias_of: alias_of.clone(),
                    version: real_version.clone(),
                    integrity: integrity.clone(),
                    dep_path: dep_path.clone(),
                    local_source: Some(local.clone()),
                    peer_dependencies: peers.ranges,
                    peer_dependencies_meta: peers.meta,
                    meta_only_peers: peers.meta_only,
                    manifest_peers,
                    declared_dependencies: declared,
                    declared_dependencies_known: true,
                    declared_optional,
                    applied_extension,
                    ..fields
                },
            );
            // The copy of a project can still give way to a link.
            let is_settled =
                self.resolver.injected_projects.is_none() || self.copied_project(&local).is_none();
            if let Some(ref tx) = self.resolver.resolved_tx
                && revisited.is_none()
                && is_settled
                && first_sent(&mut self.resolver.streamed, &dep_path, integrity.as_deref())
            {
                let pending = self.queue.len()
                    + self.fetcher.in_flight_count()
                    + self.deferred_transitives.len()
                    + self.deferred_auto_peers.len();
                let _ = tx
                    .send(ResolvedPackage {
                        dep_path: dep_path.clone(),
                        name: linked_name.clone(),
                        version: real_version.clone(),
                        integrity: integrity.clone(),
                        tarball_url: None,
                        alias_of: alias_of.clone(),
                        local_source: Some(local.clone()),
                        os,
                        cpu,
                        libc,
                        engines,
                        deprecated: None,
                        unpacked_size: None,
                        pending,
                    })
                    .await;
            }
            // Enqueue transitive deps of the local package
            // (directories, tarballs, portals, and exec outputs —
            // `link:` deps are fully the target's responsibility).
            if !matches!(local, LocalSource::Link(_)) {
                // An exotic optional child `should_block_exotic_subdep`
                // would refuse is skipped with a warning instead of failing
                // the install, as it is under a registry parent. Required
                // children still reach the guard in their own task.
                let children_guarded = self.resolver.dependency_policy.block_exotic_subdeps
                    && !matches!(
                        local,
                        LocalSource::Directory(_) | LocalSource::Portal(_) | LocalSource::Exec(_)
                    );
                let is_optional_peer = |name: &str| {
                    let meta = peer_dependencies_meta.get(name);
                    meta.is_some_and(|meta| meta.optional)
                };
                let listed = &self.resolved[&dep_path].peer_dependencies;
                target_deps.retain(|name, _| {
                    let optional = is_optional_peer(name);
                    !peer_dependencies.contains_key(name)
                        || !listed.contains_key(name)
                        || bundled.contains(name)
                        || !self.installs_peer_instead(optional)
                });
                let own_deps: BTreeSet<String> = target_deps
                    .keys()
                    .chain(target_optional_deps.keys())
                    .cloned()
                    .collect();
                for (child_name, child_range) in target_deps {
                    self.queue.push_back(ResolveTask::transitive(
                        child_name,
                        child_range,
                        DepType::Production,
                        dep_path.clone(),
                        task.importer.clone(),
                        child_ancestors.clone(),
                        task.blocks.clone(),
                    ));
                }
                let selection = self.resolver.override_selection;
                let above = Above {
                    parents: &selection.named_parents(&child_ancestors, alias_of.as_deref()),
                    blocks: &task.blocks,
                };
                for (child_name, child_range) in target_optional_deps {
                    let is_held = || {
                        let (importer, above) = (&task.importer, &child_ancestors);
                        self.held_source(importer, &dep_path, &child_name, &child_range, above)
                            .is_some()
                    };
                    let child = Declared::new(&child_name, &child_range, Some(Section::Optional));
                    if children_guarded
                        && is_non_registry_specifier(&child_range)
                        && self.enter_override(child, above).0.is_none()
                        && !is_held()
                    {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_EXOTIC_SUBDEP_SKIPPED,
                            "skipping optional dependency {child_name} of {} — \
                                     exotic specifier \"{child_range}\" blocked by blockExoticSubdeps",
                            task.name
                        );
                        continue;
                    }
                    self.queue.push_back(ResolveTask::transitive(
                        child_name,
                        child_range,
                        DepType::Optional,
                        dep_path.clone(),
                        task.importer.clone(),
                        child_ancestors.clone(),
                        task.blocks.clone(),
                    ));
                }
                self.park_auto_install_peers(
                    &task,
                    &peer_dependencies,
                    is_optional_peer,
                    |name| own_deps.contains(name) || bundled.contains(name),
                    &dep_path,
                    &child_ancestors,
                );
            }
        } else {
            self.take_over(&task, &dep_path);
        }
        if task.is_root {
            self.note_root_done();
        }
        Ok(())
    }

    /// The peers that a lockfile lists for a package. One that the package names in
    /// `peerDependenciesMeta` alone (debug's `supports-color`) counts as a peer of any
    /// version.
    ///
    /// pnpm's lists what is left once the overrides have rewritten the manifest, and no
    /// peer that is the package's own optional dependency too, since nothing on the path
    /// replaces that. npm's and Bun's list what the manifest does.
    fn listed_peers(
        &self,
        mut ranges: BTreeMap<String, String>,
        mut meta: BTreeMap<String, aube_lockfile::PeerDepMeta>,
        optional: &BTreeMap<String, String>,
        ancestors: &[(String, String)],
        real_name: Option<&str>,
        blocks: &Blocks,
    ) -> ListedPeers {
        if self.resolver.peer_hoisting.is_pnpm() {
            let selection = self.resolver.override_selection;
            let parents = &selection.named_parents(ancestors, real_name);
            self.override_peers(&mut ranges, &mut meta, Above { parents, blocks });
            let ignored = &self.resolver.ignored_optional_dependencies;
            for name in optional.keys().filter(|name| !ignored.matches_name(name)) {
                ranges.remove(name);
                meta.remove(name);
            }
        }
        let mut meta_only = BTreeSet::new();
        for name in meta.keys() {
            if !ranges.contains_key(name) {
                ranges.insert(name.clone(), "*".to_string());
                meta_only.insert(name.clone());
            }
        }
        ListedPeers {
            ranges,
            meta,
            meta_only,
        }
    }

    /// The range that a package asks for its peer in once it is overridden, or `None` if the
    /// peer is removed. A value that is no range, such as an alias or a tag, leaves it alone.
    fn overridden_peer(&self, name: &str, declared: &str, above: Above<'_>) -> Option<String> {
        let peer = Declared::new(name, declared, Some(Section::Peer));
        let Some(value) = self.enter_override(peer, above).0 else {
            return Some(declared.to_string());
        };
        let range = if gives_peer_range(value) {
            value
        } else {
            declared
        };
        (value != "-").then(|| range.to_string())
    }

    /// Give each peer the range that its override does.
    fn override_peers(
        &self,
        ranges: &mut BTreeMap<String, String>,
        meta: &mut BTreeMap<String, aube_lockfile::PeerDepMeta>,
        above: Above<'_>,
    ) {
        if self.resolver.override_rules.is_empty() {
            return;
        }
        // Before, a removed peer that is optional stayed as one of any version.
        let engine = aube_util::engine_context();
        let removes_meta = engine.pnpm_has_change((28, 0), (7, 0));
        let removes_meta_only = engine.pnpm_has_change((28, 6), (11, 0));
        for (name, declared) in std::mem::take(ranges) {
            if let Some(range) = self.overridden_peer(&name, &declared, above) {
                ranges.insert(name, range);
            } else if removes_meta {
                meta.remove(&name);
            }
        }
        if removes_meta_only {
            let removed = |name: &str| {
                let peer = Declared::new(name, "*", Some(Section::Peer));
                self.enter_override(peer, above).0 == Some("-")
            };
            meta.retain(|name, _| ranges.contains_key(name) || !removed(name));
        }
    }

    /// Whether a peer is installed for the project in the place of its package's own
    /// dependency of that name, by the peer's range (`omitPeersFromDependencies` in pnpm).
    fn installs_peer_instead(&self, optional: bool) -> bool {
        !optional && self.resolver.auto_install_peers && self.resolver.peer_hoisting.is_pnpm()
    }

    /// Whether the lockfile holds a dependency of the package's own under the name of
    /// its peer, rather than what provides the peer.
    fn keeps_own_copy(&self, locked_pkg: &LockedPackage, name: &str) -> bool {
        locked_pkg.peer_dependencies.contains_key(name)
            && !self.installs_peer_instead(peer_is_optional(locked_pkg, name))
            && self
                .existing
                .is_some_and(|locked| locked.satisfies_own_peer(locked_pkg, name))
    }

    /// npm binds a parked peer to the workspace root's own version while that is in
    /// range. Otherwise the peer gets a copy of its own beside the package.
    fn try_root_peer(&mut self, task: &ResolveTask) -> bool {
        if self.root_paths.contains(&task.name) {
            return false;
        }
        let root_deps = self.importers.get(".").into_iter().flatten();
        let Some(root) = root_deps
            .filter(|dep| dep.name == task.name)
            .filter_map(|dep| self.resolved.get(&dep.dep_path))
            .find(|root| version_satisfies(&root.version, &task.range))
            .filter(|_| self.resolver.resolve_peers_from_workspace_root)
        else {
            return false;
        };
        if root.local_source.is_none() {
            let version = root.version.clone();
            self.link_to_existing_version(task, &version);
        }
        true
    }

    /// The lockfile of an npm project, for the projects that an update leaves as they are.
    fn left_locked(&self) -> Option<&'a LockfileGraph> {
        let npm = self.resolver.peer_hoisting == PeerHoisting::Npm;
        self.existing.filter(|_| npm)
    }

    /// Whether npm leaves the version that the lockfile has for `task`, although the project at
    /// `importer` has the package at `key` for it. npm moves nothing that is in its range, so a
    /// local copy only takes the place of others when it's new, not when its version changes.
    fn stays_beside(&self, task: &ResolveTask, importer: &str, key: &str) -> bool {
        let Some(locked) = self.left_locked() else {
            return false;
        };
        let is_locked = task.locked_for.is_some() || self.importer_pin(task).is_some();
        let mut rows = locked.importers.get(importer).into_iter().flatten();
        is_locked && rows.any(|row| row.name == task.name && row.dep_path == key)
    }

    /// What the root of an npm project has under `name` from a folder, an archive, a URL, or a
    /// repository, if its version is in `range`. It has a link to every workspace package as
    /// well. npm puts all of that at the top of `node_modules`, where whatever else asks for
    /// the name finds it, so the registry's package of that name would be the wrong one. An
    /// update of other projects leaves the root as it's locked.
    fn given_by_root(&self, name: &str, range: &str) -> Option<String> {
        if !self.resolver.npm_links {
            return None;
        }
        let locked = self.existing;
        let root = self.importers.get(".");
        let mut root = root.or_else(|| locked?.importers.get("."))?.iter();
        let dep_path = &root.find(|dep| dep.name == name)?.dep_path;
        let given = self.resolved.get(dep_path);
        let given = given.or_else(|| locked?.packages.get(dep_path))?;
        let is_given = given.local_source.is_some() && version_satisfies(&given.version, range);
        let tail = dep_path.strip_prefix(name)?.strip_prefix('@')?;
        is_given.then(|| tail.to_string())
    }

    /// Park the required peers of a just-resolved package, for
    /// [`Self::take_missing_peers`] to pick the missing ones once the main tree is
    /// known. Under npm's and Bun's rules those that this first path to the package
    /// provides are left out.
    ///
    /// pnpm's `auto-install-peers=true` fills in missing required peers,
    /// but it does not install optional peer alternatives the user did
    /// not ask for, and it does not install a second compatible peer when
    /// the importer already declares that peer name at an incompatible
    /// version — pnpm keeps the direct dependency and reports an unmet
    /// peer. With `auto-install-peers=false` nothing is parked, other than for a path of
    /// the workspace's root, whose version pnpm still installs; unmet
    /// peers still surface through `detect_unmet_peers`. The post-pass
    /// (`apply_peer_contexts`) decides which version each consumer sees
    /// and assigns the peer-suffixed dep_paths.
    ///
    /// Peers the package also declares as a regular or optional dep (or
    /// bundles) are skipped: those already have a task of their own.
    fn park_auto_install_peers(
        &mut self,
        task: &ResolveTask,
        peers: &BTreeMap<String, String>,
        is_optional_peer: impl Fn(&str) -> bool,
        is_own_dep: impl Fn(&str) -> bool,
        dep_path: &str,
        child_ancestors: &Arc<[(String, String)]>,
    ) {
        for (dep_name, dep_range) in peers {
            let is_root_path = self.root_paths.contains(dep_name);
            if !self.resolver.auto_install_peers && !is_root_path {
                continue;
            }
            // Optional peers are opt-in integrations, not auto-install
            // candidates. Users who need one must declare it in their
            // own manifest so the normal dep loops resolve it explicitly.
            // In a Bun workspace, a project of that name is there already.
            let at_root = self.peer_range_at_root(dep_name, dep_range);
            if at_root.is_none() && is_optional_peer(dep_name) {
                continue;
            }
            let importer_declares_peer = self
                .importer_declared_dep_names
                .get(&task.importer)
                .is_some_and(|names| names.contains(dep_name));
            let root_declares_peer = task.importer != "."
                && !is_root_path
                && self.root_provided_peers().contains(dep_name);
            let peer_dep_is_ancestor = task.ancestors.iter().any(|(name, _)| name == dep_name);
            let provided = importer_declares_peer || peer_dep_is_ancestor;
            // A project that lacks the peer gets the one at the root, not this path's.
            let left_to_path = !self.resolver.peer_hoisting.is_pnpm() && at_root.is_none();
            if root_declares_peer || is_own_dep(dep_name) || provided && left_to_path {
                continue;
            }
            let dep_range = at_root.unwrap_or(dep_range.as_str());
            if !provided
                && !is_root_path
                && !self.may_be_reused(&task.importer, dep_name, child_ancestors)
                && self
                    .resolver
                    .is_prefetchable(dep_name.as_str(), dep_range, self.members)
            {
                self.ensure_fetch(&self.plain_package(dep_name));
            }
            // Park, don't enqueue: bound only after the main tree drains
            // (see `deferred_auto_peers` / the drain in `bfs_loop`), so the
            // peer reuses an already-resolved version instead of racing the
            // hard deps and pulling in a registry-highest major.
            self.park_peer(ResolveTask {
                auto_peer: true,
                ..ResolveTask::transitive(
                    dep_name.clone(),
                    dep_range.to_string(),
                    DepType::Production,
                    dep_path.to_string(),
                    task.importer.clone(),
                    child_ancestors.clone(),
                    task.blocks.clone(),
                )
            });
        }
    }

    /// Park a missing peer. pnpm looks for it in the range that the package has after its
    /// override, the one that the lockfile lists.
    fn park_peer(&mut self, mut peer: ResolveTask) {
        if self.resolver.peer_hoisting.is_pnpm() && !self.resolver.override_rules.is_empty() {
            let above = Above {
                parents: &self.parents_in_selectors(&peer),
                blocks: &peer.blocks,
            };
            let Some(range) = self.overridden_peer(&peer.name, &peer.range, above) else {
                return;
            };
            peer.range = range;
        }
        self.parked_peers.push(peer);
    }

    /// Park the peer of `edge`, whose provider is gone, as that of a package that isn't
    /// locked. Its `range` is overridden already.
    fn park_lost_peer(&mut self, edge: ResolveTask, range: String) {
        let Some(parent) = edge.parent else {
            return;
        };
        self.parked_peers_checked = None;
        self.parked_peers.push(ResolveTask {
            auto_peer: true,
            ..ResolveTask::transitive(
                edge.name,
                range,
                DepType::Production,
                parent,
                edge.importer,
                edge.ancestors,
                edge.blocks,
            )
        });
    }

    /// The range that the root of a Bun workspace has a peer under, which stands in for the
    /// `range` that a project or a package gives it.
    fn peer_range_at_root(&self, name: &str, range: &str) -> Option<&'a str> {
        let is_member = self.members.beside_root(name).is_some();
        self.bun_root?.bun_peer_range(name, range, is_member)
    }

    /// [`Self::peer_range_at_root`], if `task` is for a peer that a project has itself.
    fn range_at_root(&self, task: &ResolveTask) -> Option<String> {
        if !task.is_root || task.importer == "." {
            return None;
        }
        let range = self.peer_range_at_root(&task.name, &task.range)?;
        let project = self.projects.get(task.importer.as_str())?;
        let is_only_a_peer = project.direct_dependency_range(&task.name).is_none();
        is_only_a_peer.then(|| self.expand_catalog(&task.name, range))?
    }

    /// What the root has from a path of its own, by name, with the specifier. The root is
    /// resolved by the time a peer is missing.
    fn resolved_root_paths(&self) -> BTreeMap<String, (String, OwnPath)> {
        let deps = self.importers.get(".").into_iter().flatten();
        let named = deps.filter(|dep| self.root_paths.contains(&dep.name));
        let paths = named.filter_map(|dep| {
            let is_project = |path: &str| self.importer_declared_dep_names.contains_key(path);
            let own = OwnPath::of(self.resolved.get(&dep.dep_path)?, is_project)?;
            let specifier = dep.specifier.clone().unwrap_or_default();
            Some((dep.name.clone(), (specifier, own)))
        });
        paths.collect()
    }

    /// The names whose version in the workspace root serves every project. npm takes
    /// one only in range, which is known once the root is resolved: `try_root_peer`.
    fn root_provided_peers(&self) -> &BTreeSet<String> {
        static NONE: BTreeSet<String> = BTreeSet::new();
        self.importer_declared_dep_names
            .get(".")
            .filter(|_| {
                self.resolver.resolve_peers_from_workspace_root
                    && self.resolver.peer_hoisting != PeerHoisting::Npm
            })
            .unwrap_or(&NONE)
    }

    /// What is above `task`, by the names an override's selector has for it.
    fn parents_in_selectors<'t>(&'t self, task: &'t ResolveTask) -> Cow<'t, [(String, String)]> {
        if task.is_root {
            let importer = self.importer_idents.get(&task.importer);
            return importer.map_or(&[][..], std::slice::from_ref).into();
        }
        let parent = task.parent.as_ref().and_then(|p| self.resolved.get(p));
        let real_name = parent.and_then(|parent| parent.alias_of.as_deref());
        let selection = self.resolver.override_selection;
        selection.named_parents(&task.ancestors, real_name)
    }

    /// Apply catalog, override, and `npm:`/`jsr:` alias rewrites
    /// in-place on `task`, in that order: an override may replace a
    /// `catalog:` reference, and may itself be an alias.
    ///
    /// Returns `Ok(true)` to continue processing, `Ok(false)` when an
    /// override of `"-"` dropped the dep entirely (caller should skip
    /// to the next task), or `Err(_)` for malformed `jsr:` specs.
    fn preprocess_task(&mut self, task: &mut ResolveTask) -> Result<bool, Error> {
        // The raw `catalog:...` text stays in `original_specifier`; the
        // separate lockfile field changes only if an override fires.
        let catalog = self
            .resolver
            .resolve_catalog_spec(&task.name, &task.range)?;
        // One pick, on what the package declares, as pnpm overrides a manifest
        // once. Picking again on the value the first pick wrote would let
        // `foo@1: 2` and `foo@2: 3` chain.
        let is_exempt = task.is_root && !self.resolver.overrides_projects;
        let picked = if std::mem::replace(&mut task.override_decided, true) || is_exempt {
            None
        } else {
            let range = catalog.as_ref().map_or(&task.range, |(_, range)| range);
            if task.is_root {
                let blocks = self.importer_blocks.get(&task.importer);
                task.blocks = blocks.cloned().unwrap_or_default();
            }
            // What pnpm installs for a package's peer is declared nowhere. So no override for
            // one parent or section goes for it, and until 11.18 none did.
            let is_undeclared = task.auto_peer && self.resolver.peer_hoisting.is_pnpm();
            let (section, parents) = match is_undeclared {
                true => (None, Cow::default()),
                false => (Some(task.section()), self.parents_in_selectors(task)),
            };
            let (picked, below) = self.resolver.override_selection.enter(
                &self.resolver.override_rules,
                Declared::new(&task.name, &task.range, section).with_range(range),
                Above {
                    parents: &parents,
                    blocks: &task.blocks,
                },
            );
            task.blocks = below;
            let reaches = !is_undeclared || aube_util::engine_context().pnpm_reaches((11, 18, 0));
            picked.filter(|_| reaches).map(str::to_string)
        };
        match picked {
            // pnpm's removal marker: the dep edge is dropped, before `-` can
            // reach the registry resolver.
            Some(removed) if removed == "-" => {
                tracing::trace!("override: {}@{} -> dropped", task.name, task.range);
                if task.is_root {
                    self.note_root_done();
                }
                return Ok(false);
            }
            Some(spec) => {
                // An override may itself point at a catalog entry
                // (e.g. `"overrides": {"foo": "catalog:"}`).
                let spec = match self.resolver.resolve_catalog_spec(&task.name, &spec)? {
                    Some((_, range)) => range,
                    None => spec,
                };
                let spec = if self.resolver.override_selection.names_the_member(&spec)
                    && self.members.get(&task.name).is_some()
                {
                    "workspace:*".to_string()
                } else {
                    spec
                };
                tracing::trace!("override: {}@{} -> {}", task.name, task.range, spec);
                // pnpm records the override-applied specifier for direct
                // importer dependencies, catalog expansion included.
                if task.is_root {
                    task.lockfile_override_specifier =
                        Some(self.resolver.override_specifier(&spec, &task.importer));
                }
                let spec = self.resolver.with_path_protocol(spec);
                // Overrides are declared at the project root, so a substituted
                // `link:`, `file:` or `workspace:` path is project-root-relative —
                // mark the task so the local-source branch anchors it correctly.
                task.range_from_override = self.resolver.override_selection.starts_at_root(&spec)
                    && (is_non_registry_specifier(&spec)
                        || matches!(parse_workspace_spec(&spec), Some(WorkspaceSpec::Path(_))));
                task.range = spec;
                task.real_name = None;
            }
            None => {
                if let Some((catalog_name, range)) = catalog {
                    tracing::trace!("catalog: {} {} -> {}", task.name, task.range, range);
                    self.catalog_picks
                        .entry(catalog_name)
                        .or_default()
                        .insert(task.name.clone(), range.clone());
                    task.range = range;
                }
                if aube_util::pkg::is_path_spec(&task.range) {
                    let path = std::mem::take(&mut task.range);
                    task.range = self.resolver.with_path_protocol(path);
                }
            }
        }

        if task.lockfile_override_specifier.is_none()
            && let Some(range) = self.range_at_root(task)
        {
            task.range = range;
        }

        match parse_npm_spec(&task.range) {
            Some(NpmSpec::Alias { name, range }) => {
                // Keep `task.name` as the user-facing alias; stash
                // the registry name on `real_name`. Only packument /
                // tarball fetch sites (via `task.registry_name()`)
                // hit the real package.
                //
                // Without a range, Bun takes the project of that name at any version.
                let in_bun = self.resolver.peer_hoisting == PeerHoisting::Bun;
                let member = self.members.get(name).filter(|_| in_bun);
                let links = member.is_some_and(|it| self.resolver.links_plain_range(it));
                let range = range.unwrap_or(if links { "*" } else { "latest" });
                tracing::trace!("npm alias: {} -> {name}@{range}", task.name);
                task.real_name = Some(name.to_string());
                task.range = range.to_string();
            }
            Some(NpmSpec::Range(range)) => task.range = range.to_string(),
            None => {}
        }
        // `jsr:<range>` and `jsr:<@scope/name>[@<range>]` both
        // land here. JSR's npm-compat endpoint serves every
        // package under `@jsr/<scope>__<name>`; keep `task.name`
        // as the JSR-facing identity and stash the npm-compat
        // name in `real_name`. Only registry IO should see
        // `@jsr/...`.
        let jsr = aube_registry::jsr::parse_jsr_spec(&task.name, &task.range)
            .map_err(|reason| Error::Registry(task.name.clone(), reason))?;
        if let Some(jsr) = jsr {
            let range = jsr.range.unwrap_or("latest").to_string();
            tracing::trace!("jsr: {} -> {}@{}", task.name, jsr.npm_name, range);
            task.real_name = Some(jsr.npm_name);
            task.range = range;
        }

        // `blockExoticSubdeps` has refused an address that a package declares by now.
        let archived = (self.resolver).archived_version(task.registry_name(), &task.range);
        if let Some((name, version)) = archived {
            task.real_name = (name != task.name).then_some(name);
            task.range = version;
        }

        // Named-registry protocol (pnpm `namedRegistries`), run LAST so a
        // built-in scheme always wins a collision. `original_specifier`,
        // captured at task construction, keeps the importer's lockfile entry
        // verbatim.
        let package = match self.named_request(task.registry_name(), &task.range) {
            Some((package, range)) => {
                // An edge of a lockfile has the registry for a plain range too.
                task.names_registry = task.is_root || package != self.plain_package(package.name());
                task.range = range;
                package
            }
            None => self.plain_package(task.registry_name()),
        };
        if package.name() != task.registry_name() {
            task.real_name = Some(package.name().to_string());
        }
        task.registry = package.registry().cloned();

        Ok(true)
    }

    /// Wire `task` into the resolver graph as a reuse of an
    /// already-known `version`.
    ///
    /// Updates the importer's direct-dep list (when `task.is_root`),
    /// records the dep edge on the parent package's `dependencies`
    /// map (plus `optional_dependencies` when applicable), and bumps
    /// the pending-directs counter. Used by both the workspace-link
    /// and sibling-dedupe branches, which differ only in where they
    /// source the `version` from.
    fn link_to_existing_version(&mut self, task: &ResolveTask, version: &str) {
        let dep_path = dep_path_for(&task.name, version);
        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            parent_pkg
                .dependencies
                .insert(task.name.clone(), version.to_string());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), version.to_string());
            }
        }
        self.take_over(task, &dep_path);
        if task.is_root {
            self.note_root_done();
        }
    }

    /// Bind a `workspace:` spec that names a member the dependency KEY
    /// does not: the alias form (`"card": "workspace:components-card@*"`)
    /// and the relative-path form (`"card": "workspace:../card"`), both
    /// documented by pnpm and both an error here before this ran.
    ///
    /// The rewrite target is `link:`, and that is faithful rather than a
    /// shortcut: pnpm records the plain form, the alias form and the path
    /// form all three as `version: link:../card` in the importer entry,
    /// so this produces exactly the graph the lockfile writer would have
    /// to synthesize anyway. `original_specifier` is captured at task
    /// construction, so the importer's `specifier:` still reads back the
    /// `workspace:` text the user wrote.
    ///
    /// Runs BEFORE the key→member lookup in `named_member`, because
    /// the alias target outranks a key that also happens to name a member
    /// — real pnpm resolves `"pkg3": "workspace:pkg2@*"` to pkg2 even
    /// when a member named pkg3 exists.
    ///
    /// An installed package has no importer to anchor a path at, so for one
    /// this returns the member to link instead. A `readPackage` hook puts the
    /// alias there, to swap a dependency for a member. The path of an override
    /// starts at the project root.
    fn bind_workspace_alias(&self, task: &mut ResolveTask) -> Result<Option<Sibling>, Error> {
        let (target, range) = match parse_workspace_spec(&task.range) {
            // A path addresses a directory, not a name. Hand it straight
            // to the local-source resolver, which anchors a root-declared
            // `link:` at the importer — the same anchor pnpm uses.
            Some(WorkspaceSpec::Path(path)) => {
                if task.is_root || task.range_from_override {
                    let protocol = if self.is_injected(task) {
                        "file"
                    } else {
                        "link"
                    };
                    task.range = format!("{protocol}:{path}");
                }
                return Ok(None);
            }
            Some(WorkspaceSpec::Alias { name, range }) => (name, range),
            // The plain form. `named_member` owns it.
            Some(WorkspaceSpec::Range(_)) | None => return Ok(None),
        };
        let Some(member) = self.members.get(target) else {
            return Err(self.workspace_pkg_not_found(task, target));
        };
        if !self.takes_member(&member.version, range) {
            let version = &member.version;
            return Err(workspace_version_mismatch(task, target, range, version));
        }
        if !task.is_root && !task.range_from_override || self.is_injected(task) {
            return Ok(Some(Sibling::new(target, member)));
        }
        let dir = self.member_dir(&member.importer);
        let rel = aube_lockfile::link_from_importer(&task.importer, &dir);
        tracing::trace!(
            "workspace alias: {} {} -> link:{}",
            task.name,
            task.range,
            rel
        );
        task.range = format!("link:{rel}");
        Ok(None)
    }

    /// Where a link to the member at `importer` leads. A caller that resolves part of
    /// the workspace passes only the paths of the other members.
    fn member_dir(&self, importer: &str) -> String {
        if let Some(dir) = self.linked_dirs.get(importer) {
            return dir.clone();
        }
        let path = self.resolver.project_root.join(importer);
        match PackageJson::from_path(&path.join("package.json")) {
            Ok(manifest) => linked_dir(importer, &manifest),
            Err(_) => importer.to_string(),
        }
    }

    /// Build the "names a package this workspace does not have" error,
    /// carrying the member list so the message can name what IS here.
    fn workspace_pkg_not_found(&self, task: &ResolveTask, target: &str) -> Error {
        let known = self.members.iter().map(|(name, _)| name.to_string());
        Error::WorkspacePkgNotFound(Box::new(WorkspacePkgNotFoundDetails {
            dep_name: task.name.clone(),
            spec: task
                .original_specifier
                .clone()
                .unwrap_or_else(|| task.range.clone()),
            target: target.to_string(),
            importer: task.importer.clone(),
            known: known.collect(),
        }))
    }

    /// The member that an installed package's `link:`, `portal:` or `file:` leads to:
    /// the one in that directory, or else the one the dependency is named
    /// after. A lockfile holds the path from the project root, and records a
    /// package's edge to a member this way, be it a peer
    /// (`vue@link:packages/vue`) or a dependency that a hook swapped for the
    /// member.
    fn linked_member(&self, task: &ResolveTask) -> Option<Sibling> {
        // One that a local package declares starts at that package.
        let from_project_root = task
            .parent
            .as_ref()
            .and_then(|parent| self.resolved.get(parent))
            .is_none_or(|parent| parent.local_source.is_none());
        // The lockfile's edge to a copy of the member.
        if let Some(path) = task.range.strip_prefix("file:") {
            return self.member_at(path).filter(|_| from_project_root);
        }
        let path = linked_path(&task.range)?;
        self.member_at(path)
            .filter(|_| from_project_root)
            .or_else(|| Some(Sibling::new(&task.name, self.members.get(&task.name)?)))
    }

    /// The member in the directory at `path`, seen from the project root, or the package that
    /// npm links there.
    fn member_at(&self, path: &str) -> Option<Sibling> {
        let root = &self.resolver.project_root;
        let path = LocalSource::Link(path.into()).rebase(root, root);
        let path = normalize_dep_path(&path.path_posix());
        let mut members = self.members.iter();
        let at_path = |it: &Member| it.importer == path || self.member_dir(&it.importer) == path;
        if let Some((name, member)) = members.find(|(_, it)| at_path(it)) {
            return Some(Sibling::new(name, member));
        }
        let mut projects = self.linked_dirs.iter();
        let (importer, _) = projects.find(|(it, dir)| **it == path || **dir == path)?;
        let manifest = self.projects.get(importer.as_str())?;
        Some(Sibling {
            name: manifest.name.clone()?,
            version: manifest.version.clone().unwrap_or_else(|| "0.0.0".into()),
            importer: importer.clone(),
        })
    }

    /// The links that a package was published with, if `blockExoticSubdeps` is on. Only
    /// the project may link one of its own there: pnpm 11 and 12 refuse a link that no
    /// hook has changed.
    fn published_links(&self, published: &aube_registry::VersionMetadata) -> Vec<(String, String)> {
        if !self.resolver.dependency_policy.block_exotic_subdeps {
            return Vec::new();
        }
        let all = (published.dependencies.iter())
            .chain(&published.optional_dependencies)
            .chain(&published.peer_dependencies);
        all.filter(|(_, range)| linked_path(range).is_some())
            .map(|(name, range)| (name.clone(), range.clone()))
            .collect()
    }

    /// Whether `blockExoticSubdeps` keeps a package from depending on `range`. A
    /// member isn't exotic: a `readPackage` hook puts the link to one there. See
    /// [`Self::published_links`] for one that the package has itself.
    fn is_exotic(&self, range: &str) -> bool {
        self.resolver.dependency_policy.block_exotic_subdeps
            && is_non_registry_specifier(range)
            && linked_path(range).is_none_or(|path| self.member_at(path).is_none())
    }

    /// Whether a `workspace:` range takes the member at `version`. pnpm before 12
    /// resolves a link as an update each time, and that takes any version.
    fn takes_member(&self, version: &str, range: &str) -> bool {
        matches!(
            self.resolver.member_pick,
            MemberPick::Pnpm10 | MemberPick::Pnpm11
        ) || range_binds_member(version, range, true)
    }

    /// The member that `task` links by its name: for an explicit `workspace:`
    /// protocol that [takes it](Self::takes_member), or a bare semver range that
    /// the member meets, where [`PlainRanges`] links those and the registry has no
    /// say.
    fn named_member(&mut self, task: &ResolveTask) -> Option<Sibling> {
        // `"ui": "npm:other@1"` asks for `other`, whichever member its key names. Only Bun
        // links a member called `other`.
        let name = task.registry_name();
        if name != task.name && self.resolver.peer_hoisting != PeerHoisting::Bun {
            return None;
        }
        let member = self.members.get(name)?;
        let found = || Sibling::new(name, member);
        // An aliased tail (`workspace:pkg2@*`) never gets here:
        // `bind_workspace_alias` runs first, which is what lets the alias
        // target outrank a dependency key that happens to name a member too.
        if let Some(rest) = task.range.strip_prefix("workspace:") {
            return self.takes_member(&member.version, rest).then(found);
        }
        if !range_binds_member(&member.version, &task.range, false) {
            return None;
        }
        if self.resolver.plain_ranges == PlainRanges::Registry {
            self.unlinked_sibling = Some((name.to_string(), task.range.clone()));
            return None;
        }
        let links = self.resolver.member_pick == MemberPick::Member
            && self.resolver.links_plain_range(member);
        links.then(found)
    }

    /// Whether a project links what the workspace has under `name`. One that this resolve
    /// leaves alone does as the lockfile says.
    fn is_linked(&self, name: &str) -> bool {
        let mut links = self.importer_member_links.values();
        let locked = self.existing.into_iter().flat_map(|it| &it.importers);
        let mut kept = locked
            .filter(|(importer, _)| !self.importers.contains_key(*importer))
            .flat_map(|(_, rows)| rows);
        let is_link = |spec: &str| spec.starts_with("workspace:");
        links.any(|of_project| of_project.contains_key(name))
            || kept.any(|row| row.name == name && row.specifier.as_deref().is_some_and(is_link))
    }

    /// The member to weigh against the registry's package, by one of pnpm's
    /// [`MemberPick`]s: it links unless the registry has a newer version for the
    /// task. pnpm goes by the package an alias names, and weighs any version of
    /// the member against a tag.
    fn sibling_to_weigh(&self, task: &ResolveTask) -> Option<Sibling> {
        if self.resolver.member_pick == MemberPick::Member || task.names_registry {
            return None;
        }
        let member = self.members.get(task.registry_name())?;
        let meets = !is_semver_range(&task.range)
            || range_binds_member(&member.version, &task.range, false);
        let weighs = self.resolver.links_plain_range(member) && meets;
        weighs.then(|| Sibling::new(task.registry_name(), member))
    }

    /// The project that `local` is a copy of, or of the directory it is published from.
    fn copied_project(&self, local: &LocalSource) -> Option<&'a PackageJson> {
        let LocalSource::Directory(_) = local else {
            return None;
        };
        let dir = local.path_posix();
        let published = || {
            let (importer, _) = self.linked_dirs.iter().find(|(_, it)| **it == dir)?;
            self.projects.get(importer.as_str())
        };
        self.projects.get(dir.as_str()).or_else(published).copied()
    }

    /// Whether `task`, which leads to a workspace project, gets a copy of it: see
    /// [`InjectedProjects`](crate::InjectedProjects). What a copy depends on goes by the
    /// `package.json` of its project.
    fn is_injected(&self, task: &ResolveTask) -> bool {
        let Some(injected) = self.resolver.injected_projects else {
            return false;
        };
        if task.range.starts_with("link:") || task.range.starts_with("portal:") {
            return false;
        }
        if injected.all || task.auto_peer {
            return injected.all;
        }
        let asking = match &task.parent {
            None => self.projects.get(task.importer.as_str()).copied(),
            Some(parent) => (self.resolved.get(parent))
                .and_then(|parent| self.copied_project(parent.local_source.as_ref()?)),
        };
        asking.is_some_and(|it| it.dependencies_meta_injected().contains(&task.name))
    }

    /// Wire `task` to the workspace project `member`: a link to it, or a copy of it.
    ///
    /// On the heap, as in [`Resolver::resolve_workspace`]: [`Self::process_task`] awaits it in
    /// eight places.
    fn link_member<'s>(
        &'s mut self,
        task: ResolveTask,
        member: &'s Sibling,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 's>> {
        Box::pin(self.link_or_copy_member(task, member))
    }

    async fn link_or_copy_member(
        &mut self,
        mut task: ResolveTask,
        member: &Sibling,
    ) -> Result<(), Error> {
        let Sibling {
            name,
            version,
            importer,
        } = member;
        let dir = self.member_dir(importer);
        if self.is_injected(&task)
            && let Some(project) = self.projects.get(importer.as_str())
        {
            let manifest = LocalManifest::from_package_json((*project).clone());
            let local = LocalSource::Directory(dir.into());
            return self.take_local_package(task, local, manifest, None).await;
        }
        if task.is_root && *name != task.name {
            let rel = aube_lockfile::link_from_importer(&task.importer, &dir);
            task.range = format!("link:{rel}");
            return self.handle_local_source_task(task).await;
        }
        if task.is_root && dir == *importer {
            self.importer_member_links
                .entry(task.importer.clone())
                .or_default()
                .insert(task.name.clone(), (dir, version.clone()));
            self.link_to_existing_version(&task, version);
            return Ok(());
        }
        // A member is an importer and has no package entry, so a package's edge to
        // it lands on the `link:` package pnpm records there. So does a project's
        // that leads elsewhere than to the member's own folder.
        let local = LocalSource::Link(dir.into());
        let key = local.dep_path(&task.name);
        let tail = key
            .strip_prefix(&format!("{}@", task.name))
            .unwrap_or(&key)
            .to_string();
        self.resolved
            .entry(key.clone())
            .or_insert_with(|| LockedPackage {
                name: task.name.clone(),
                version: version.clone(),
                dep_path: key,
                local_source: Some(local),
                ..Default::default()
            });
        self.link_to_existing_version(&task, &tail);
        Ok(())
    }

    /// Try to resolve `task` against an entry in the existing
    /// lockfile.
    ///
    /// Runs after sibling dedupe — these are the two "free" paths
    /// that avoid registry IO. When the lockfile carries a satisfying
    /// non-vulnerable entry, this:
    ///   1. drops optional deps whose platform doesn't fit the host
    ///      (so frozen installs work on a different machine than
    ///      where the lockfile was written),
    ///   2. wires up the importer + parent edges,
    ///   3. streams the resolved package to the early-fetch
    ///      consumer (`resolved_tx`),
    ///   4. re-inserts the locked package into `resolved` (carrying
    ///      peer deps forward so the post-pass sees them without a
    ///      packument refetch),
    ///   5. enqueues the locked package's transitives.
    ///
    /// Returns true when a lockfile entry handled the task (whether
    /// fully resolved or dropped as a platform-mismatched optional).
    async fn try_lockfile_reuse(&mut self, task: &mut ResolveTask) -> Result<bool, Error> {
        let Some(locked_pkg) = self
            .importer_pin(task)
            .or_else(|| self.locked_for_range(task))
            .or_else(|| self.locked_under_another_name(task))
        else {
            return Ok(false);
        };
        let keyed = self.keyed(task, locked_pkg.registry_name(), &locked_pkg.version);
        let key = dep_path_for(&task.name, &keyed);
        let reused = self.reuse(task, locked_pkg, key).await?;
        if !reused {
            // Only the packument has what is missing. Go back to it, keeping this version.
            let declared = task.declared.take().unwrap_or_else(|| task.range.clone());
            task.look_up(locked_pkg);
            // Under another configuration, the version is only the first choice.
            let is_anew = self.resolver.locked_reads == LockedReads::All;
            task.declared = is_anew.then_some(declared);
        }
        Ok(reused)
    }

    /// Settle `task` with `locked_pkg` from the lockfile, as the package at `dep_path`.
    /// Returns false where the lockfile lacks something that takes.
    async fn reuse(
        &mut self,
        task: &mut ResolveTask,
        locked_pkg: &'a LockedPackage,
        dep_path: String,
    ) -> Result<bool, Error> {
        // Drop optional deps whose platform constraints don't match
        // the active host / supported set. Handles frozen/lockfile
        // installs on a different machine than the one that wrote
        // the lockfile.
        if task.dep_type == DepType::Optional
            && !is_supported(
                &locked_pkg.os,
                &locked_pkg.cpu,
                &locked_pkg.libc,
                &self.resolver.supported_architectures,
            )
        {
            tracing::debug!(
                "skipping optional dep {}@{}: platform mismatch",
                task.name,
                locked_pkg.version
            );
            self.leave_out(task);
            return Ok(true);
        }
        let version = locked_pkg.version.clone();
        let package = locked_pkg.registry_name();
        let alias_of = match locked_pkg.name == task.name {
            true => locked_pkg.alias_of.clone(),
            false => (package != task.name).then(|| package.to_string()),
        };
        let is_read = match self.resolver.locked_reads {
            LockedReads::None => false,
            LockedReads::WithoutIntegrity => {
                locked_pkg.integrity.is_none() && locked_pkg.yarn_checksum.is_none()
            }
            LockedReads::All => true,
        };
        if is_read && locked_pkg.local_source.is_none() && !locked_pkg.in_bundle {
            return Ok(false);
        }
        // Only its own manifest says what other `packageExtensions` make of it.
        if let Some(rules) = &self.resolver.dependency_policy.recorded_extensions
            && locked_pkg.local_source.is_none()
            && self
                .existing
                .is_some_and(|graph| !rules.fits(graph, locked_pkg))
        {
            return Ok(false);
        }
        let tail = dep_path.strip_prefix(&*task.name);
        let keyed = tail.and_then(|tail| tail.strip_prefix('@'));
        let keyed = keyed.unwrap_or(&dep_path).to_string();
        self.reach(task, &dep_path);
        let mut child_ancestors = task.ancestors.to_vec();
        child_ancestors.push((task.name.clone(), version.clone()));
        let child_ancestors: Arc<[(String, String)]> = child_ancestors.into();
        let mut unlocked = self
            .unlocked_edges(task, locked_pkg, &child_ancestors)
            .await?;
        for peer in self.unlocked_peers(locked_pkg) {
            unlocked.insert(peer.clone(), None);
        }
        let selection = self.resolver.override_selection;
        let parents = selection.named_parents(&child_ancestors, locked_pkg.alias_of.as_deref());
        let above = Above {
            parents: &parents,
            blocks: &task.blocks,
        };
        let Some(edges) = self.reused_edges(locked_pkg, above, &unlocked) else {
            return Ok(false);
        };

        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            parent_pkg
                .dependencies
                .insert(task.name.clone(), keyed.clone());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), keyed.clone());
            }
        }
        if self.visited.insert(std::sync::Arc::from(dep_path.as_str())) {
            self.record_parent(task, &dep_path);
            // See [`Self::key_of_held`] for a source that isn't the lockfile's.
            let known = self.resolved.get(&dep_path);
            let local_source = known.map_or(&locked_pkg.local_source, |it| &it.local_source);
            let local_source = local_source.clone();
            // A range binds to the registry.
            if local_source.is_none() {
                self.resolved_versions
                    .entry(task.name.clone())
                    .or_default()
                    .push(keyed);
            }

            // Carry any round-tripped publish time forward so (a) the
            // cutoff computation at the end of wave 0 can see reused
            // directs alongside freshly-resolved ones and (b) the
            // next lockfile write preserves the existing `time:`
            // entry even when this install reuses the locked version
            // without re-fetching a packument.
            if self.resolver.should_keep_in_memory_times()
                && let Some(g) = self.existing
                && let Some(t) = g.times.get(&dep_path)
            {
                self.resolved_times.insert(dep_path.clone(), t.clone());
            }

            if let Some(ref tx) = self.resolver.resolved_tx
                && !self.resolved.contains_key(&dep_path)
                && first_sent(
                    &mut self.resolver.streamed,
                    &dep_path,
                    locked_pkg.integrity.as_deref(),
                )
            {
                let pending = self.queue.len()
                    + self.fetcher.in_flight_count()
                    + self.deferred_transitives.len()
                    + self.deferred_auto_peers.len();
                let _ = tx
                    .send(ResolvedPackage {
                        dep_path: dep_path.clone(),
                        name: task.name.clone(),
                        version: version.clone(),
                        integrity: locked_pkg.integrity.clone(),
                        tarball_url: locked_pkg.tarball_url.clone(),
                        // Carry the alias identity through the reuse
                        // path — the existing `locked_pkg` already
                        // records it if the lockfile held an aliased
                        // entry, so the streaming fetch still hits
                        // the real registry name.
                        alias_of: alias_of.clone(),
                        local_source: local_source.clone(),
                        os: locked_pkg.os.clone(),
                        cpu: locked_pkg.cpu.clone(),
                        libc: locked_pkg.libc.clone(),
                        engines: locked_pkg.engines.clone(),
                        // Lockfile reuse skips the packument fetch, so
                        // we have no deprecation message to forward
                        // here. `aube deprecations` re-queries
                        // packuments live for the after-the-fact view.
                        deprecated: None,
                        // Same reasoning: lockfile reuse doesn't
                        // refetch the packument and LockedPackage
                        // doesn't carry size metadata, so the
                        // size-estimate segment stays absent.
                        unpacked_size: None,
                        pending,
                    })
                    .await;
            }

            let mut reused = LockedPackage {
                name: task.name.clone(),
                version: version.clone(),
                integrity: locked_pkg.integrity.clone(),
                dependencies: BTreeMap::new(),
                optional_dependencies: BTreeMap::new(),
                peer_dependencies: locked_pkg.peer_dependencies.clone(),
                peer_dependencies_meta: locked_pkg.peer_dependencies_meta.clone(),
                meta_only_peers: locked_pkg.meta_only_peers.clone(),
                manifest_peers: locked_pkg.manifest_peers.clone(),
                dep_path: dep_path.clone(),
                local_source: local_source.clone(),
                os: locked_pkg.os.clone(),
                cpu: locked_pkg.cpu.clone(),
                libc: locked_pkg.libc.clone(),
                bundled_dependencies: locked_pkg.bundled_dependencies.clone(),
                bundled_dependencies_declared: locked_pkg.bundled_dependencies_declared,
                optional: locked_pkg.optional,
                transitive_peer_dependencies: locked_pkg.transitive_peer_dependencies.clone(),
                tarball_url: locked_pkg.tarball_url.clone(),
                registry_git_hosted: locked_pkg.registry_git_hosted,
                force_tarball_url: locked_pkg.force_tarball_url,
                alias_of,
                yarn_checksum: locked_pkg.yarn_checksum.clone(),
                yarn_archive_url: locked_pkg.yarn_archive_url.clone(),
                bun_git_tag: locked_pkg.bun_git_tag.clone(),
                bun_bundled: locked_pkg.bun_bundled.clone(),
                version_unrecorded: locked_pkg.version_unrecorded,
                engines: locked_pkg.engines.clone(),
                bin: locked_pkg.bin.clone(),
                declared_dependencies: locked_pkg.declared_dependencies.clone(),
                declared_dependencies_known: locked_pkg.declared_dependencies_known,
                declared_optional: locked_pkg.declared_optional.clone(),
                unfetched_optional: Default::default(),
                license: locked_pkg.license.clone(),
                funding: locked_pkg.funding.clone(),
                npm_only: locked_pkg.npm_only.clone(),
                extra_meta: locked_pkg.extra_meta.clone(),
                has_install_script: locked_pkg.has_install_script,
                has_prepare_script: locked_pkg.has_prepare_script,
                has_shrinkwrap: locked_pkg.has_shrinkwrap,
                in_bundle: locked_pkg.in_bundle,
                bundled_packages: locked_pkg.bundled_packages.clone(),
                deprecated: locked_pkg.deprecated.clone(),
                applied_extension: locked_pkg.applied_extension.clone(),
                npm_patch: locked_pkg.npm_patch.clone(),
            };
            // A lockfile from npm, bun or yarn records the peers the manifest
            // declares, so reuse makes the repairs a fresh resolve makes.
            crate::package_ext::repair_locked_peers(
                &mut reused,
                &self.resolver.dependency_policy.package_extensions,
            );
            // One that the package does not declare goes, as it does in pnpm.
            let mut undeclared: Vec<String> = Vec::new();
            if self.has_peer_in_doubt(locked_pkg, &reused.meta_only_peers) {
                let package = task.package_of(locked_pkg);
                if self.ensure_manifest_fetch(&package, &version) {
                    self.fetch_manifests_in_doubt();
                }
                if let Some(manifest) = self.manifest_of(&package, &version).await? {
                    let declares = |peer: &String| {
                        manifest.peer_dependencies.contains_key(peer)
                            || manifest.peer_dependencies_meta.contains_key(peer)
                    };
                    undeclared = locked_pkg
                        .peer_dependencies
                        .keys()
                        .filter(|peer| peer_is_optional(locked_pkg, peer) && !declares(peer))
                        .cloned()
                        .collect();
                    for peer in &undeclared {
                        reused.peer_dependencies.remove(peer);
                        reused.peer_dependencies_meta.remove(peer);
                        if let Some(recorded) = reused.manifest_peers.as_mut() {
                            recorded.peer_dependencies.remove(peer);
                            recorded.peer_dependencies_meta.remove(peer);
                        }
                    }
                    undeclared.retain(|peer| {
                        !manifest.dependencies.contains_key(peer)
                            && !manifest.optional_dependencies.contains_key(peer)
                    });
                    reused.meta_only_peers = manifest
                        .peer_dependencies_meta
                        .into_keys()
                        .filter(|peer| !manifest.peer_dependencies.contains_key(peer))
                        .collect();
                }
            }
            // The keys of this resolve name no peer yet, so what the lockfile's say of a
            // package's own copy of one stays as a declaration, at the version it has.
            if !locked_pkg.declared_dependencies_known {
                let own = edges
                    .iter()
                    .filter(|(name, _)| self.keeps_own_copy(locked_pkg, name));
                reused
                    .declared_dependencies
                    .extend(own.map(|(name, edge)| ((*name).clone(), edge.range.clone())));
            }
            // The lockfile records no edge to the copy a resolve
            // auto-installed for a repair, so install it as a fresh resolve
            // does; the parked task reuses the copy when the lockfile has one.
            let mut missing_peers: BTreeMap<String, String> = reused
                .repaired_peers()
                .filter(|(peer, _)| !locked_pkg.dependencies.contains_key(*peer))
                .map(|(peer, range)| (peer.clone(), range.clone()))
                .collect();
            let peer_dependencies = reused.peer_dependencies.clone();
            let meta_only_peers = reused.meta_only_peers.clone();
            self.resolved.insert(dep_path.clone(), reused);

            for (dep_name, reused) in edges {
                if undeclared.contains(dep_name) {
                    continue;
                }
                let is_missing = !locked_pkg.dependencies.contains_key(dep_name);
                if is_missing {
                    let range = &reused.range;
                    self.fetch_optional_ahead(&task.importer, dep_name, range, &child_ancestors);
                }
                let dep_type =
                    if is_missing || locked_pkg.optional_dependencies.contains_key(dep_name) {
                        DepType::Optional
                    } else {
                        DepType::Production
                    };
                let override_decided = reused.decided.is_some();
                let mut edge = ResolveTask::transitive(
                    dep_name.clone(),
                    reused.range,
                    dep_type,
                    dep_path.clone(),
                    task.importer.clone(),
                    child_ancestors.clone(),
                    reused.decided.unwrap_or_else(|| task.blocks.clone()),
                );
                edge.real_name = reused.real_name;
                edge.override_decided = override_decided;
                edge.range_from_override = reused.range_from_override;
                edge.is_locked = reused.peer.is_none();
                edge.locked_for = reused.locked_for;
                if let Some(binding) = reused.peer
                    && let Some(range) = peer_dependencies.get(dep_name)
                {
                    let path_only = self.resolver.peer_hoisting == PeerHoisting::Pnpm10
                        && meta_only_peers.contains(dep_name);
                    self.defer_peer(RecordedPeer {
                        edge,
                        range: peer_version_range(range).into_owned(),
                        binding: if path_only {
                            RecordedBinding::PathOnly
                        } else {
                            binding
                        },
                    });
                    continue;
                }
                if locked_pkg.optional_dependencies.contains_key(dep_name)
                    && crate::package_ext::is_database_peer(
                        &self.resolver.dependency_policy.package_extensions,
                        locked_pkg.registry_name(),
                        &version,
                        dep_name,
                    )
                {
                    self.deferred_database_edges.push(edge);
                } else {
                    self.queue.push_back(edge);
                }
            }
            self.expect_release(&task.importer, locked_pkg, &dep_path);
            missing_peers.extend(
                locked_pkg
                    .peer_dependencies
                    .iter()
                    .filter(|(peer, _)| unlocked.get(*peer).is_some_and(Option::is_none))
                    .map(|(peer, range)| (peer.clone(), range.clone())),
            );
            self.park_auto_install_peers(
                task,
                &missing_peers,
                |name| {
                    locked_pkg
                        .peer_dependencies_meta
                        .get(name)
                        .is_some_and(|meta| meta.optional)
                },
                |_| false,
                &dep_path,
                &child_ancestors,
            );
        } else {
            self.take_over(task, &dep_path);
        }
        self.lockfile_reuse_count += 1;
        if task.is_root {
            self.note_root_done();
        }
        Ok(true)
    }

    /// Whether another dependency picked `version` too, so that all is there for `task`. What
    /// comes from the lockfile was not picked, and no policy has seen it.
    fn is_taken(&self, task: &ResolveTask, version: &str) -> bool {
        let keyed = self.keyed(task, task.registry_name(), version);
        let dep_path = dep_path_for(&task.name, &keyed);
        self.existing.is_none()
            && self.visited.contains(dep_path.as_str())
            && !self.newly_reached(task, &dep_path)
    }

    /// Whether `task` brings nested overrides to the package at `dep_path` that
    /// were not in force when it was visited.
    fn newly_reached(&self, task: &ResolveTask, dep_path: &str) -> bool {
        let known = self.reached_under.get(dep_path);
        self.visited.contains(dep_path)
            && known.map_or(task.blocks != Blocks::default(), |known| {
                known.join(&task.blocks) != *known
            })
    }

    /// Put `task`, about to visit the package at `dep_path`, under the nested
    /// overrides of every path that has led to the package.
    ///
    /// A package resolves its dependencies once, whatever paths lead to it. An
    /// override meant for one of those paths applies whichever came first, as in
    /// npm, so a path that brings one opens the package again.
    fn reach(&mut self, task: &mut ResolveTask, dep_path: &str) {
        if self.newly_reached(task, dep_path) {
            self.visited.remove(dep_path);
            self.drop_edges_of(|package| package == dep_path);
        }
        if let Some(known) = self.reached_under.get(dep_path) {
            task.blocks = task.blocks.join(known);
        }
        if task.blocks != Blocks::default() {
            self.reached_under
                .insert(dep_path.to_string(), task.blocks.clone());
        }
    }

    /// Drop the dependencies and peers still to resolve of each package that `is_gone`.
    fn drop_edges_of(&mut self, is_gone: impl Fn(&str) -> bool) {
        self.missing_below.retain(|package, _| !is_gone(package));
        let stays = |edge: &ResolveTask| !edge.parent.as_deref().is_some_and(&is_gone);
        self.queue.retain(stays);
        self.deferred_transitives.retain(stays);
        self.deferred_auto_peers.retain(stays);
        self.parked_peers.retain(stays);
        self.parked_peers_checked = None;
        self.deferred_database_edges.retain(stays);
        self.deferred_peers.retain(|peer| stays(&peer.edge));
        self.optional_peers.retain(|peer| stays(&peer.edge));
    }

    /// What the command behind this resolve picked for a direct dependency.
    fn pick(&self, importer: &str, name: &str, declared: Option<&str>) -> Option<&Pick> {
        let picks = &self.resolver.picks;
        match declared.and_then(aube_util::pkg::catalog_name) {
            Some(catalog) => picks.catalogs.get(catalog),
            None => picks.projects.get(importer),
        }?
        .get(name)
    }

    /// Whether an update lets `name`, below `ancestors` in `importer`'s tree, leave its locked
    /// version; see [`Resolver::with_unlocked`](crate::Resolver::with_unlocked).
    fn is_unlocked(&self, importer: &str, name: &str, ancestors: &[(String, String)]) -> bool {
        let unlocked = self.resolver.unlocked.get(importer);
        unlocked.is_some_and(|unlocked| unlocked(name, ancestors))
    }

    /// Whether the lockfile's versions of `name`, as a dependency or as a peer, went with the
    /// override that gave them.
    fn is_freed(&self, name: &str, as_peer: bool) -> bool {
        let frees = self.choice.as_ref().map(|it| it.weights.frees_overridden);
        self.freed.contains(name) && (!as_peer || frees == Some(FreesOverridden::AlsoPeers))
    }

    /// Whether `task` can leave its locked version.
    fn leaves_locked(&self, task: &ResolveTask) -> bool {
        self.is_freed(&task.name, task.auto_peer)
            || self.is_unlocked(&task.importer, &task.name, &task.ancestors)
    }

    /// What the lockfile has for the dependency of `parent` on `name`, if that is a
    /// repository or an archive, asked for as it was then. Each install of the lockfile
    /// installs it, so there `blockExoticSubdeps` has nothing to keep out any more.
    ///
    /// `None` below a package that an update lets move, which asks for everything anew, and
    /// for an entry that no project leads to, which no install installs.
    fn held_source(
        &self,
        importer: &str,
        parent: &str,
        name: &str,
        range: &str,
        ancestors: &[(String, String)],
    ) -> Option<&'a LockedPackage> {
        let existing = self.existing?;
        let ((parent_name, _), above) = ancestors.split_last()?;
        if self.resolver.dependency_policy.block_locked_exotic_subdeps
            || self.is_unlocked(importer, name, ancestors)
            || self.is_unlocked(importer, parent_name, above)
        {
            return None;
        }
        let parent = self.resolved.get(parent)?;
        let same_parent = (self.locked_index.named(&parent.name))
            .filter(|locked| !locked.in_bundle && same_package(locked, parent));
        let mut held = same_parent.filter_map(|locked| {
            let held = existing.dependency(locked, name)?;
            let asked = locked.declared_dependencies.get(name);
            asks_for_held(held.local_source.as_ref()?, asked, range).then_some((locked, held))
        });
        let (_, held) = held.find(|(locked, _)| {
            let reached = self
                .reached_in_lockfile
                .get_or_init(|| existing.reached_keys());
            reached.contains(&locked.dep_path)
        })?;
        Some(held)
    }

    /// The key that `held` gets in this resolve, or `None` to look at the package instead:
    /// where an update lets one of its dependencies move, or where a peer needs its version
    /// and the lockfile has none.
    ///
    /// A project that depends on the same commit itself spells it its own way, which gives
    /// the package another key than npm's and Bun's lockfiles do.
    fn key_of_held(&self, task: &ResolveTask, held: &LockedPackage) -> Option<String> {
        let source = held.local_source.as_ref()?;
        let mut below = task.ancestors.to_vec();
        below.push((task.name.clone(), held.version.clone()));
        let mut dependencies = held.dependencies.keys();
        let is_peer = || {
            let mut packages = self
                .existing
                .into_iter()
                .flat_map(|it| it.packages.values());
            packages.any(|package| package.peer_dependencies.contains_key(&task.name))
        };
        if dependencies.any(|name| self.is_unlocked(&task.importer, name, &below))
            || held.recorded_version().is_none() && is_peer()
        {
            return None;
        }
        let same = |package: &&LockedPackage| {
            let is_same = |other| same_files(source, other);
            package.name == task.name && package.local_source.as_ref().is_some_and(is_same)
        };
        let known = self.resolved.values().find(same);
        Some(known.map_or_else(|| source.dep_path(&task.name), |it| it.dep_path.clone()))
    }

    /// The commit the lockfile holds for a git dependency that stays there. One a git
    /// package brings leaves with it, except from npm's lockfile, as in pnpm, Bun and
    /// npm.
    fn locked_commit(&self, task: &ResolveTask) -> Option<HeldCommit> {
        let parent = match &task.parent {
            Some(parent) => Some(self.resolved.get(parent)?),
            None => None,
        };
        let brought_by_git = parent
            .and_then(|pkg| pkg.local_source.as_ref())
            .is_some_and(|source| git_source(source).is_some());
        let declared = task.original_specifier.as_deref();
        let picked = self.pick(&task.importer, &task.name, declared);
        let leaves = task.is_root && picked == Some(&Pick::NewestCommit)
            || self.leaves_locked(task)
            || !self.resolver.npm_links
                && brought_by_git
                && task
                    .ancestors
                    .split_last()
                    .is_some_and(|((parent, _), above)| {
                        self.is_unlocked(&task.importer, parent, above)
                    });
        if leaves {
            return None;
        }
        let commit = self.locked_commits.find(&GitDependency {
            importer: &task.importer,
            parent,
            name: &task.name,
            section: Some(task.section()),
            range: &task.range,
            overridden: task.range_from_override,
            overrides: &self.recorded_override_rules,
            above: Above {
                parents: &self.parents_in_selectors(task),
                blocks: &task.blocks,
            },
        });
        commit.cloned()
    }

    /// Fetches a git dependency at `locked_commit`, or at what it asks for by now.
    async fn resolve_git(
        &mut self,
        task: &ResolveTask,
        git: &GitSource,
        locked_commit: Option<&HeldCommit>,
    ) -> Result<(LocalSource, LocalManifest, Option<String>), Error> {
        let shallow = aube_store::git_host_in_list(&git.url, &self.resolver.git_shallow_hosts);
        let locked_tarball = |codeload: &str| {
            let store = self.resolver.store.as_ref()?;
            let (locked, tarball) = self.locked_index.remote_tarball(&task.name, codeload)?;
            cached_remote_tarball(store, locked, tarball)
        };
        resolve_git_source(
            &task.name,
            git,
            locked_commit,
            shallow,
            &self.resolver.client,
            locked_tarball,
        )
        .await
    }

    /// What a git dependency leads to once its repository has dropped `commit`, which
    /// the lockfile holds for it, as after a force-push.
    async fn replace_lost_commit(
        &mut self,
        task: &ResolveTask,
        git: &GitSource,
        commit: &str,
    ) -> Result<(LocalSource, LocalManifest, Option<String>), Error> {
        let declared = self.declared_repository(task).await?;
        let git = declared.as_ref().unwrap_or(git);
        let found = self.resolve_git(task, git, None).await?;
        if let Some(now) = git_source(&found.0) {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_GIT_COMMIT_GONE,
                "{} moved from commit {commit} to {}: {} no longer has the commit the lockfile holds",
                task.name,
                now.resolved,
                aube_util::url::redact_url(&git.url),
            );
        }
        Ok(found)
    }

    /// What the registry package that has `task` declares for it. Reused from the
    /// lockfile, its dependency asks for the locked commit instead.
    async fn declared_repository(
        &mut self,
        task: &ResolveTask,
    ) -> Result<Option<GitSource>, Error> {
        let parent = task.parent.as_ref().and_then(|p| self.resolved.get(p));
        let Some(parent) = parent.filter(|parent| parent.local_source.is_none()) else {
            return Ok(None);
        };
        if task.range_from_override {
            return Ok(None);
        }
        let mut declared = parent.declared_dependencies.get(&task.name).cloned();
        if declared.is_none()
            && let Some((package, version)) = self.published_parent(task)
        {
            let manifest = self.manifest_of(&package, &version).await?;
            declared = manifest.and_then(|manifest| {
                let required = manifest.dependencies.get(&task.name);
                let optional = || manifest.optional_dependencies.get(&task.name);
                required.or_else(optional).cloned()
            });
        }
        let source = declared.and_then(|range| LocalSource::parse(&range, Path::new("")));
        Ok(source.and_then(|source| match source {
            LocalSource::Git(git) => Some(git),
            _ => None,
        }))
    }

    fn keep_by_update(&mut self, name: &str, version: &str, pinned: bool) {
        let kept = self.kept_by_update.entry(name.to_string()).or_default();
        *kept.entry(version.to_string()).or_default() |= pinned;
    }

    /// Whether an unlocked `task` takes `version`, which is one from a key, because
    /// another task settled on it. It shares what it would without the lockfile,
    /// which is not a version only a locked part of the tree settled on, and an old
    /// version some package asks for doesn't bring it below the one it had. What the
    /// project itself pins holds for its whole tree.
    fn shares_unlocked(&self, task: &ResolveTask, version: &str) -> bool {
        let kept = self.kept_by_update.get(&task.name);
        let kept = kept.and_then(|kept| kept.get(version));
        if kept == Some(&true) {
            return true;
        }
        let locked = self.locked_index.find_highest_satisfying(
            &task.name,
            &task.range,
            |locked| self.is_wanted(task, locked),
            &self.resolver.vulnerable_ranges,
        );
        let parse = |version: &str| node_semver::Version::parse(plain_version(version)).ok();
        let below = locked.is_some_and(|locked| parse(version) < parse(&locked.version));
        !below && (kept.is_some() || !self.locked_index.holds(&task.name, version))
    }

    /// The dependencies an update lets move below a package that itself stays:
    /// the range the package declares for each, or `None` for a peer, which is
    /// supplied again as a fresh package's is. A pnpm-style lockfile keeps no
    /// declared ranges, so they come from the packument.
    async fn unlocked_edges(
        &mut self,
        task: &ResolveTask,
        locked_pkg: &LockedPackage,
        ancestors: &[(String, String)],
    ) -> Result<BTreeMap<String, Option<String>>, Error> {
        let names: Vec<&String> = locked_pkg
            .dependencies
            .keys()
            .filter(|name| {
                self.freed.contains(*name) || self.is_unlocked(&task.importer, name, ancestors)
            })
            .collect();
        // The registry has no manifest for a git or tarball package.
        if names.is_empty() || locked_pkg.local_source.is_some() {
            return Ok(BTreeMap::new());
        }
        let declared = if locked_pkg.declared_dependencies_known {
            locked_pkg.declared_dependencies.clone()
        } else {
            let package = task.package_of(locked_pkg);
            let manifest = self.manifest_of(&package, &locked_pkg.version).await?;
            let Some(mut manifest) = manifest else {
                return Ok(BTreeMap::new());
            };
            manifest
                .dependencies
                .append(&mut manifest.optional_dependencies);
            manifest.dependencies
        };
        Ok(names
            .into_iter()
            .filter_map(|name| {
                let peer = locked_pkg.peer_dependencies.contains_key(name);
                let installed =
                    peer && self.installs_peer_instead(peer_is_optional(locked_pkg, name));
                let range = declared.get(name).filter(|_| !installed).cloned();
                (range.is_some() || peer).then(|| (name.clone(), range))
            })
            .collect())
    }

    /// The dependencies of a package reused from the lockfile, or `None` when
    /// only its packument has the range one of them declares. What an update
    /// lets move takes its range from `unlocked`; see [`Self::unlocked_edges`].
    ///
    /// An edge holds what the dependency resolved to, after any override, and
    /// stands in for the declared range while the overrides that name the
    /// dependency are the ones the lockfile recorded. It is not matched again:
    /// `foo@1: 2` beside `foo@2: 3` would then move it on every install. Where
    /// those overrides changed, or a nested one holds here or did, only what the
    /// package declares can meet them. npm, bun and yarn lockfiles keep that
    /// beside the edge.
    fn reused_edges(
        &self,
        locked_pkg: &'a LockedPackage,
        above: Above<'_>,
        unlocked: &BTreeMap<String, Option<String>>,
    ) -> Option<Vec<(&'a String, ReusedEdge)>> {
        let frames = override_rule::ancestor_frames(above.parents);
        let changed = |name: &str, section: Option<Section>| {
            let (now, before) = (&self.recorded_override_rules, &self.previous_override_rules);
            let claiming = |rule: &&override_rule::OverrideRule| {
                rule.claims(name, section, &frames, above.blocks)
            };
            let mut here = now.iter().filter(claiming);
            !here.clone().eq(before.iter().filter(claiming))
                || here.any(|rule| !rule.block.is_empty())
                || self.held_nested_override(locked_pkg, name)
        };
        let declared = locked_pkg
            .declared_dependencies_known
            .then_some(&locked_pkg.declared_dependencies);
        // A removal leaves no edge to find once its override is gone.
        let restores_a_dependency = self.previous_override_rules.iter().any(|rule| {
            let is_restored = |name: &String| {
                let is_there = match rule.section {
                    Some(Section::Peer) => locked_pkg.peer_dependencies.contains_key(name),
                    _ => locked_pkg.dependencies.contains_key(name),
                };
                !is_there && changed(name, rule.section)
            };
            rule.replacement.as_deref() == Some("-")
                && match declared {
                    Some(declared) => {
                        let mut names = declared.keys().filter(|name| rule.target.names(name));
                        names.any(is_restored)
                    }
                    // Nothing tells the names that a pattern took away.
                    None if rule.target.is_pattern() => {
                        self.recorded_override_rules != self.previous_override_rules
                    }
                    None => is_restored(&rule.target.name),
                }
        });
        // Nor does an optional peer that nothing provides, and the range recorded for a peer
        // is what its override gives.
        let moves_a_peer = declared.is_none()
            && locked_pkg
                .peer_dependencies
                .keys()
                .any(|name| changed(name, Some(Section::Peer)));
        if restores_a_dependency || moves_a_peer || self.leads_to_abandoned(locked_pkg) {
            return None;
        }
        let is_npm = self.resolver.peer_hoisting == PeerHoisting::Npm;
        let missing = locked_pkg.declared_optional.iter().filter(|name| {
            is_npm
                && !locked_pkg.in_bundle
                && lacks_optional(locked_pkg, name)
                && !locked_pkg.lists_as_bundled(name)
                && !(self.resolver.ignored_optional_dependencies).matches_name(name)
        });
        let missing = missing.filter_map(|name| {
            let range = locked_pkg.declared_dependencies.get(name)?;
            Some(Some((name, ReusedEdge::declared(range))))
        });
        locked_pkg
            .dependencies
            .iter()
            // What a tarball ships is there with its whole closure, and npm's lockfile
            // still lists it. Walking the edge would fetch the closure separately, and
            // fail offline.
            .filter(|(name, _)| !locked_pkg.shipped().any(|it| it == *name))
            .filter(|(name, _)| unlocked.get(*name).is_none_or(Option::is_some))
            .map(|(name, edge)| {
                if let Some(Some(range)) = unlocked.get(name) {
                    return Some((name, ReusedEdge::declared(range)));
                }
                // Bun and yarn readers keep `name@version`, pnpm's a version with
                // its peer suffix.
                let edge = edge
                    .strip_prefix(name.as_str())
                    .and_then(|rest| rest.strip_prefix('@'))
                    .unwrap_or(edge);
                let edge = edge.split('(').next().unwrap_or(edge);
                let section = Some(locked_pkg.section_of(name));
                let peer = self.recorded_binding(locked_pkg, name, edge);
                let edge = match declared {
                    Some(_) => self.reused_declared_edge(locked_pkg, name, edge, above),
                    None if changed(name, section) => None,
                    // Bound to another locked version, or to whatever the path has.
                    None if peer.as_ref().is_some_and(|peer| !peer.is_kept()) => {
                        let bound = match &peer {
                            Some(RecordedBinding::Replace(version)) => version,
                            _ => edge,
                        };
                        let rules = &self.resolver.override_rules;
                        let selection = self.resolver.override_selection;
                        let version = plain_version(bound);
                        let below =
                            selection.enter_installed(rules, (name, section), version, above);
                        below.map(|below| self.reused_edge(name, edge, Some(below)))
                    }
                    None => self.reused_undeclared_edge(locked_pkg, name, edge, above),
                };
                Some((name, ReusedEdge { peer, ..edge? }))
            })
            .chain(missing)
            .collect()
    }

    /// Whether `task` looks for what npm's lockfile lacks ([`crate::missing_optionals`]). The
    /// install works without it as before, so one that is refused stays out of the lockfile.
    fn fills_gap(&self, task: &ResolveTask) -> bool {
        if task.dep_type != DepType::Optional || self.resolver.peer_hoisting != PeerHoisting::Npm {
            return false;
        }
        let parent = task.parent.as_ref();
        let locked = parent.and_then(|parent| self.existing?.packages.get(parent));
        locked.is_some_and(|locked| lacks_optional(locked, &task.name))
    }

    /// Whether `locked_pkg` is bound to a package that this resolve takes from
    /// another registry, which need not have that version.
    fn leads_to_abandoned(&self, locked_pkg: &LockedPackage) -> bool {
        let Some(existing) = self.existing.filter(|_| !self.abandoned.is_empty()) else {
            return false;
        };
        let mut edges = locked_pkg.dependencies.iter();
        edges.any(|(name, edge)| {
            let target = existing.edge_target(name, edge);
            target.is_some_and(|target| self.abandoned.contains(target.as_str()))
        })
    }

    /// How a reused package's edge is a peer for this resolve to bind again, or
    /// `None` for an edge that stays as it is.
    ///
    /// A pnpm-style lockfile writes a resolved peer among the dependencies, and each
    /// variant of a package holds what it found around itself. Reuse takes one
    /// variant for every importer, so `vite` beside `esbuild` 0.25 in one member
    /// would bind 0.25 in the others, outside the range it declares. pnpm drops all
    /// these edges (`getInfoFromLockfile`). One in range that every variant shares
    /// stays here, since binding from nothing does not always give what pnpm wrote,
    /// and so does a required one with nothing locked in range, which would
    /// otherwise be fetched, on an unrelated edit. An optional one nobody fetches, and
    /// the one variant left can be the copy others gave way to, for paths that hold no
    /// such peer. npm, bun and yarn lockfiles hold one copy's edges, which place the
    /// peer. One that a copy of the package's own satisfies is a dependency.
    fn recorded_binding(
        &self,
        locked_pkg: &LockedPackage,
        name: &str,
        edge: &str,
    ) -> Option<RecordedBinding> {
        if locked_pkg.declared_dependencies_known {
            return None;
        }
        let range = peer_version_range(locked_pkg.peer_dependencies.get(name)?);
        if self.keeps_own_copy(locked_pkg, name) {
            return None;
        }
        let version = locked_version(edge);
        let shared = self.locked_index.variants(locked_pkg).all(|variant| {
            variant.dependencies.get(name).map(|e| locked_version(e)) == Some(version)
        });
        if shared && version_satisfies(plain_version(version), &range) {
            return Some(RecordedBinding::InRange);
        }
        // A workspace link or local path has no version to judge.
        if shared && node_semver::Version::parse(plain_version(version)).is_err() {
            return Some(RecordedBinding::Linked);
        }
        match self.locked_peer(name, &range) {
            Some(provider) => {
                let version = provider.version_in_key();
                Some(RecordedBinding::Replace(version.into_owned()))
            }
            None if !peer_is_optional(locked_pkg, name) => Some(RecordedBinding::OutOfRange),
            None => Some(RecordedBinding::PathOnly),
        }
    }

    /// Park a recorded peer until the main tree is resolved. One to bind again may turn
    /// on what its package declares, so the manifest is on its way before then.
    fn defer_peer(&mut self, peer: RecordedPeer) {
        if !peer.binding.is_kept()
            && self.may_be_own_dependency(&peer.edge)
            && let Some((package, version)) = self.published_parent(&peer.edge)
        {
            self.ensure_manifest_fetch(&package, &version);
        }
        if self.choice.is_some() && self.parent_names_optional_peer(&peer.edge) {
            self.optional_peers.push(peer);
        } else {
            self.deferred_peers.push(peer);
        }
    }

    /// Whether a recorded peer could be a dependency its package declares under the same
    /// name, which outranks the peer. A lockfile records an optional peer as an optional
    /// dependency, so only the manifest tells it from one of the package's own, which
    /// pnpm never replaces. pnpm 11 records any other dependency under its own section
    /// for as long as no optional peer took its place.
    fn may_be_own_dependency(&self, edge: &ResolveTask) -> bool {
        edge.dep_type == DepType::Optional
            || (self.resolver.peer_hoisting != PeerHoisting::Pnpm10
                && self.parent_names_optional_peer(edge))
    }

    /// Queue a recorded peer at the version it has. One that nothing else brings is there for
    /// the lockfile alone.
    fn keep_recorded_peer(&mut self, edge: ResolveTask) {
        if !self.tree_holds(&edge, |version| version == edge.range) {
            let versions = self.lockfile_only_versions.entry(edge.name.clone());
            versions.or_default().insert(edge.range.clone());
        }
        self.queue.push_back(edge);
    }

    /// Whether [`Self::settle_recorded_peer`] binds a recorded peer in range again: a project
    /// has a version out of range, or the rest of the tree has a better one.
    fn is_outranked(&self, edge: &ResolveTask, range: &str, optional: bool) -> bool {
        let own = self.importer_versions.as_ref();
        let mut own = own.and_then(|it| it.get(&edge.name)).into_iter().flatten();
        own.any(|version| !version_satisfies(version, range))
            || self.leaves_recorded_peer(edge, range, optional)
    }

    /// The recorded peers that are settled now, one after the other.
    fn waiting_peers(&self) -> &[RecordedPeer] {
        match self.deferred_peers.as_slice() {
            [] => &self.optional_peers,
            peers => peers,
        }
    }

    /// [`Self::own_dependency`] of a recorded peer. The manifests that the other waiting
    /// peers take are asked for along with it, or each would be waited for in its turn.
    async fn own_dependency_of_peer(&mut self, edge: &ResolveTask) -> Result<OwnDependency, Error> {
        if let Some((package, version)) = self.published_parent(edge)
            && self.ensure_manifest_fetch(&package, &version)
        {
            let waiting = self.waiting_peers().iter();
            let waiting = waiting.filter(|peer| self.takes_manifest(peer));
            let packages = waiting.filter_map(|peer| self.published_parent(&peer.edge));
            let packages = packages.collect();
            self.fetch_manifests_ahead(packages);
        }
        self.own_dependency(edge).await
    }

    /// Whether [`Self::settle_recorded_peer`] reads the manifest of `peer`'s package, going
    /// by the tree as it is and by what other peers have found out about it.
    fn takes_manifest(&self, peer: &RecordedPeer) -> bool {
        let RecordedPeer {
            edge,
            range,
            binding,
        } = peer;
        let optional = self.parent_names_optional_peer(edge);
        let is_bound_again = match binding {
            RecordedBinding::PathOnly => return true,
            RecordedBinding::InRange => self.is_outranked(edge, range, optional),
            RecordedBinding::Replace(_) => true,
            RecordedBinding::Linked | RecordedBinding::OutOfRange => false,
        };
        if is_bound_again && self.may_be_own_dependency(edge) {
            return true;
        }
        let restores = match binding {
            RecordedBinding::Linked => !self.installs_peer_instead(optional),
            _ => self.resolver.restores_dependency(optional),
        };
        let left = || {
            let parent = edge.parent.clone().unwrap_or_default();
            self.left_scope.get(&(parent, edge.name.clone()))
        };
        restores
            && (self.dropped.get(&edge.name) == Some(&true) && !self.holds_recorded_peer(edge)
                || left() == Some(&true))
    }

    /// Queue what is left of a recorded peer for the peer pass to bind.
    async fn settle_recorded_peer(&mut self, peer: RecordedPeer) -> Result<(), Error> {
        let RecordedPeer {
            edge,
            range,
            binding,
        } = peer;
        // The peer can have replaced a dependency of the package's own, which is back once
        // nothing provides the peer. As that depends on where the package is, it goes to
        // the peer pass, as on a fresh resolve. A peer alone is bound again.
        let optional = self.parent_names_optional_peer(&edge);
        let is_linked = matches!(binding, RecordedBinding::Linked);
        let restores = is_linked || self.resolver.restores_dependency(optional);
        if restores && self.lost_provider(&edge) {
            if is_linked && self.installs_peer_instead(optional) {
                self.park_lost_peer(edge, range);
                return Ok(());
            }
            match self.own_dependency_of_peer(&edge).await? {
                OwnDependency::Range(dep_type, range) => {
                    self.queue_own_dependency(edge, dep_type, range);
                    return Ok(());
                }
                // No project that is left has the folder for others to share.
                OwnDependency::No if is_linked => return Ok(()),
                // pnpm installs nothing for such a peer, whether the lockfile has it or not.
                OwnDependency::No if !self.resolver.auto_install_peers => return Ok(()),
                OwnDependency::No if binding.is_kept() => {
                    let binding = RecordedBinding::Replace(edge.range.clone());
                    self.defer_peer(RecordedPeer {
                        edge,
                        range,
                        binding,
                    });
                    return Ok(());
                }
                _ => {}
            }
        }
        match binding {
            RecordedBinding::Linked => self.queue.push_back(edge),
            // An edge in range outranks an importer's own version out of range, which
            // pnpm binds, so it goes when an importer has one, or by what the rest of the
            // tree has.
            RecordedBinding::InRange => {
                self.importer_versions();
                let is_one_version = node_semver::Version::parse(&range).is_ok();
                if !self.is_outranked(&edge, &range, optional) {
                    self.keep_recorded_peer(edge);
                } else if is_one_version
                    && !optional
                    && self.resolver.peer_hoisting == PeerHoisting::Pnpm10
                {
                    // Such a range takes no other version (`isExactVersion` in pnpm's
                    // `hoistPeers`), so the peer is looked for as on a fresh resolve. The peer
                    // pass would bind the highest there is, and the next resolve undo it.
                    self.park_lost_peer(edge, range);
                } else {
                    let binding = RecordedBinding::Replace(edge.range.clone());
                    self.defer_peer(RecordedPeer {
                        edge,
                        range,
                        binding,
                    });
                }
            }
            RecordedBinding::OutOfRange => self.keep_recorded_peer(edge),
            // pnpm hoists a missing peer from the versions its lockfile holds, later
            // releases only when none they resolved is in range. With no parent, one
            // that nothing hoists is unreachable and goes with the peer pass.
            RecordedBinding::Replace(version) => {
                if self.may_be_own_dependency(&edge) {
                    let recorded_as_own = edge.dep_type != DepType::Optional;
                    match self.own_dependency_of_peer(&edge).await? {
                        OwnDependency::Range(dep_type, range)
                            if recorded_as_own || dep_type == DepType::Optional =>
                        {
                            self.queue_own_dependency(edge, dep_type, range);
                            return Ok(());
                        }
                        // The section is all there is to go by.
                        OwnDependency::Unknown if recorded_as_own => {
                            self.queue.push_back(edge);
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                // pnpm hoists what only the lockfile has only where it installs peers. The
                // version choice leaves an optional one to `queue_locked_peers`.
                if !self.resolver.auto_install_peers || self.choice.is_some() && optional {
                    return Ok(());
                }
                let highest = match self.locked_providers() {
                    LockedProviders::Last => None,
                    _ => self.highest_locked(&edge.name, &range),
                };
                let version = highest.unwrap_or(version);
                let settles = |held: &str| {
                    version_satisfies(plain_version(held), &range)
                        && self.provides_before(held, &version)
                };
                let aliased = self.highest_aliased(&edge.name, &range);
                if let Some(aliased) = aliased.filter(|held| settles(held)) {
                    self.queue_detached(edge, aliased);
                } else if !self.tree_holds(&edge, settles) {
                    self.lockfile_only_versions
                        .entry(edge.name.clone())
                        .or_default()
                        .insert(version.clone());
                    self.queue_detached(edge, version);
                }
            }
            // Nothing in range can stand in for a dependency the package declares
            // under the same name.
            RecordedBinding::PathOnly => match self.own_dependency_of_peer(&edge).await? {
                OwnDependency::Range(dep_type, range) => {
                    self.queue_own_dependency(edge, dep_type, range);
                }
                OwnDependency::Unknown => self.queue.push_back(edge),
                OwnDependency::No => {}
            },
        }
        Ok(())
    }

    /// Queue `edge` as the dependency its package declares, at the recorded version when
    /// that is in range. The variant it was read from can hold another package's copy.
    fn queue_own_dependency(&mut self, mut edge: ResolveTask, dep_type: DepType, range: String) {
        if let Some(parent) = edge.parent.as_ref().and_then(|p| self.resolved.get_mut(p)) {
            if dep_type == DepType::Optional {
                parent.peer_dependencies.remove(&edge.name);
                parent.peer_dependencies_meta.remove(&edge.name);
            }
            // Beside a required peer, only the declaration tells the peer pass what this is.
            let declared = &mut parent.declared_dependencies;
            declared.insert(edge.name.clone(), range.clone());
        }
        edge.dep_type = dep_type;
        if !version_satisfies(plain_version(&edge.range), &range) {
            edge.range = range;
            edge.override_decided = false;
        }
        self.queue.push_back(edge);
    }

    /// Whether the tree has a version of `edge`'s package that `is_wanted`. Those that only
    /// the lockfile has don't count, or the order members settle in would pick the version
    /// (`lockfileOnlyVersions` in pnpm).
    fn tree_holds(&self, edge: &ResolveTask, is_wanted: impl Fn(&str) -> bool) -> bool {
        let resolved = self.resolved_versions.get(&edge.name);
        let from_lockfile = self.lockfile_only_versions.get(&edge.name);
        resolved.into_iter().flatten().any(|version| {
            is_wanted(version)
                && !from_lockfile.is_some_and(|versions| versions.contains(version))
                && self.is_settled_package(edge, version)
        }) || self.aliased_versions(&edge.name).any(is_wanted)
    }

    /// Queue [`Self::locked_peers`], and say whether there were any. Nothing asks for them,
    /// so one that is refused stays out.
    fn queue_locked_peers(&mut self) -> bool {
        let size = self.resolved.len();
        if self.locked_peers_checked.replace(size) == Some(size) {
            return false;
        }
        let locked = self.locked_peers();
        let project = self.importers.keys().next().cloned().unwrap_or_default();
        for (peer, version) in &locked {
            let versions = self.lockfile_only_versions.entry(peer.clone()).or_default();
            versions.insert(version.clone());
            let mut task = ResolveTask::transitive(
                peer.clone(),
                version.clone(),
                DepType::Optional,
                String::new(),
                project.clone(),
                Arc::from([]),
                Blocks::default(),
            );
            task.parent = None;
            task.override_decided = true;
            self.queue.push_back(task);
        }
        !locked.is_empty()
    }

    fn queue_detached(&mut self, mut edge: ResolveTask, version: String) {
        edge.parent = None;
        edge.range = version;
        self.queue.push_back(edge);
    }

    fn parent_names_optional_peer(&self, edge: &ResolveTask) -> bool {
        edge.parent
            .as_ref()
            .and_then(|parent| self.resolved.get(parent))
            .is_some_and(|parent| peer_is_optional(parent, &edge.name))
    }

    /// Whether what provided the peer `edge` in the lockfile can be gone.
    fn lost_provider(&mut self, edge: &ResolveTask) -> bool {
        self.is_dropped(&edge.name) && !self.holds_recorded_peer(edge) || self.has_left_scope(edge)
    }

    /// Whether a project or a package that depends on `name` in the lockfile no longer does.
    fn is_dropped(&mut self, name: &str) -> bool {
        if let Some(dropped) = self.dropped.get(name) {
            return *dropped;
        }
        let dropped = self.existing.is_some_and(|locked| {
            let mut projects = locked.importers.iter();
            let mut packages = locked.packages.values();
            projects.any(|(path, deps)| {
                let declared = self.importer_declared_dep_names.get(path);
                deps.iter().any(|dep| dep.name == name)
                    && !declared.is_some_and(|names| names.contains(name))
            }) || packages.any(|locked| {
                let now = self.resolved.get(without_peers(&locked.dep_path));
                locked.is_own_dependency(name)
                    && !now.is_some_and(|package| package.dependencies.contains_key(name))
            })
        });
        self.dropped.insert(name.to_string(), dropped);
        dropped
    }

    /// Whether the tree still has a version that the package of the peer `edge` had for it in
    /// the lockfile, in any project.
    fn holds_recorded_peer(&self, edge: &ResolveTask) -> bool {
        let (Some(parent), Some(locked)) = (edge.parent.as_deref(), self.existing) else {
            return false;
        };
        let copies = locked.packages.range(parent.to_string()..);
        let copies = copies.take_while(|(key, _)| key.starts_with(parent));
        let mut copies = copies.filter(|(key, _)| without_peers(key) == parent);
        copies.any(|(_, copy)| {
            let recorded = copy.dependencies.get(&edge.name);
            recorded.is_some_and(|tail| self.tree_holds(edge, |held| held == without_peers(tail)))
        })
    }

    /// Whether the package of the peer `edge` has [the peer in scope](peers_in_scope) in the
    /// lockfile and no longer does, for it is reached another way now.
    fn has_left_scope(&mut self, edge: &ResolveTask) -> bool {
        let (Some(parent), Some(locked)) = (&edge.parent, self.existing) else {
            return false;
        };
        let peer = (parent.clone(), edge.name.clone());
        if let Some(left) = self.left_scope.get(&peer) {
            return *left;
        }
        // All that wait at once, since each look walks both trees.
        let mut peers: FxHashMap<&str, Vec<&str>> = FxHashMap::default();
        let waiting = self.waiting_peers().iter();
        for edge in waiting.map(|peer| &peer.edge).chain([edge]) {
            let parent = edge.parent.as_deref().unwrap_or_default();
            peers.entry(parent).or_default().push(&edge.name);
        }
        let of_locked = locked.packages.keys().map(String::as_str);
        let of_locked = of_locked.filter_map(|key| Some((key, peers.get(without_peers(key))?)));
        let of_locked = of_locked.map(|(key, names)| (key, names.clone())).collect();

        let options = self.resolver.peer_options();
        let installed = crate::AutoInstalledPeers::new();
        let (projects, packages) = (&locked.importers, &locked.packages);
        let before = peers_in_scope(projects, packages, &of_locked, &installed, &options);
        let before = before.into_iter();
        let before = before.map(|(key, name)| (without_peers(key), name));
        let before: FxHashSet<_> = before.collect();
        let (projects, packages) = (&self.importers, &self.resolved);
        let now = peers_in_scope(projects, packages, &peers, &installed, &options);

        let peers = peers.iter();
        let peers =
            peers.flat_map(|(parent, names)| names.iter().map(move |name| (*parent, *name)));
        let left = peers.map(|peer| {
            let left = before.contains(&peer) && !now.contains(&peer);
            ((peer.0.to_string(), peer.1.to_string()), left)
        });
        let left: Vec<_> = left.collect();
        self.left_scope.extend(left);
        self.left_scope[&peer]
    }

    fn importer_versions(&mut self) -> &FxHashMap<String, Vec<String>> {
        self.importer_versions.get_or_insert_with(|| {
            let mut versions: FxHashMap<String, Vec<String>> = FxHashMap::default();
            for dep in self.importers.values().flatten() {
                if let Some(pkg) = self.resolved.get(&dep.dep_path) {
                    let held = versions.entry(dep.name.clone()).or_default();
                    if !held.contains(&pkg.version) {
                        held.push(pkg.version.clone());
                    }
                }
            }
            versions
        })
    }

    /// Whether the project's pnpm can install without a dependency of which the trust policy
    /// refuses every version: an optional one, or one of a package that may itself be left
    /// out. It still stops where the lockfile has a version that fits, which other machines
    /// install.
    fn installs_without_refused(&self, task: &ResolveTask, rules: crate::TrustRules) -> bool {
        let pnpm = aube_util::engine_context();
        let parent = task.parent.as_ref().and_then(|key| self.resolved.get(key));
        let may_lack = if task.dep_type == DepType::Optional {
            pnpm.lacks_refused_optional(parent.is_none_or(crate::trust::is_local))
        } else {
            parent.is_some() && pnpm.lacks_what_needs_missing()
        };
        rules == crate::TrustRules::Pnpm11 && may_lack && !task.auto_peer && !self.is_locked(task)
    }

    /// The highest locked version of a peer in the range its package declares.
    fn locked_peer(&self, name: &str, range: &str) -> Option<&'a LockedPackage> {
        let vulnerable = &self.resolver.vulnerable_ranges;
        let is_wanted = |locked: &LockedPackage| locked.registry_name() == name;
        if self.choice.is_some() {
            return self
                .locked_index
                .find_highest_of_package(name, range, |locked| {
                    is_wanted(locked) && !is_vulnerable(name, &locked.version, vulnerable)
                });
        }
        self.locked_index
            .find_highest_satisfying(name, range, is_wanted, vulnerable)
    }

    /// Whether the lockfile may hold the dependency `name` of `locked_pkg` as a
    /// nested override gave it. Where the package was reached from then can have
    /// changed with every override as it was.
    fn held_nested_override(&self, locked_pkg: &LockedPackage, name: &str) -> bool {
        let held = without_peers(&locked_pkg.dep_path);
        self.previous_override_rules
            .iter()
            .filter(|rule| rule.target.names(name))
            .filter_map(|rule| self.previously_below.get(&rule.block.last()?.name))
            .any(|below| below.contains(held))
    }

    /// One of [`Self::reused_edges`] whose package's declarations the lockfile
    /// keeps. A peer is not one of them.
    fn reused_declared_edge(
        &self,
        locked_pkg: &LockedPackage,
        name: &str,
        edge: &str,
        above: Above<'_>,
    ) -> Option<ReusedEdge> {
        let foreign_source = edge_names_a_source(edge) && self.members.get(name).is_none();
        let section = Some(locked_pkg.section_of(name));
        let npm = self.resolver.peer_hoisting == PeerHoisting::Npm;
        let bun = self.resolver.peer_hoisting == PeerHoisting::Bun;
        let locked = |asked: Option<&str>, below| ReusedEdge {
            locked_for: asked.filter(|_| npm || bun).map(str::to_string),
            ..self.reused_edge(name, edge, below)
        };
        let Some(declared) = locked_pkg.declared_dependencies.get(name) else {
            let asked = Declared::new(name, edge, section);
            let is_overridden = self.enter_override(asked, above).0.is_some();
            let range = locked_pkg.peer_dependencies.get(name);
            let range = range.filter(|_| npm && !is_overridden);
            let range = range.map(String::as_str);
            return (!foreign_source || is_overridden).then(|| locked(range, None));
        };
        let asked = Declared::new(name, declared, section);
        let (picked, below) = self.enter_override(asked, above);
        let selection = self.resolver.override_selection;
        let previous = selection.pick(&self.previous_override_rules, asked, above);
        let package = self.locked_index.alias_target(name, edge).unwrap_or(name);
        let held = || self.existing?.dependency(locked_pkg, name);
        // npm's lockfile records no overrides, and npm leaves any version that the one in
        // effect can have picked. Bun does where that one hasn't changed. What a tag names now
        // says nothing about the version it was locked at.
        let stays = |value: &str| {
            let is_the_tag = self.resolver.locked_tags
                && aube_util::pkg::is_tag(value)
                && previous == Some(value);
            let held = held().filter(|it| it.local_source.is_none() && it.registry_name() == name);
            held.is_some_and(|held| match npm || bun && previous == Some(value) {
                true => self.has_what_is_asked(held, name, declared, above),
                false => is_the_tag,
            })
        };
        // Off a vulnerable version, the declared range is what leads to a patched one.
        // One with a package's workspace name is refused, whatever it is locked to.
        if picked.is_some_and(|value| !stays(value))
            || is_vulnerable(package, edge, &self.resolver.vulnerable_ranges)
            || aube_lockfile::git_workspace_name(declared).is_some()
        {
            return Some(ReusedEdge::declared(declared));
        }
        if picked.is_some() {
            return Some(locked(picked, Some(below)));
        }
        // As in [`Self::stays_beside`], a registry's package gives way only to what is new.
        let is_new = |given: &str| {
            let given = dep_path_for(name, given);
            let root = self
                .left_locked()
                .and_then(|locked| locked.importers.get("."));
            let mut rows = root.into_iter().flatten().filter(|row| row.name == name);
            held().is_none_or(|held| held.local_source.is_some())
                || !rows.any(|row| row.dep_path == given)
        };
        if self
            .given_by_root(name, declared)
            .is_some_and(|given| is_new(&given))
        {
            return Some(ReusedEdge::declared(declared));
        }
        // One that is gone shows in a package that the declared range can't have picked.
        if npm && held().is_some_and(|held| !can_stand_for(held, declared, None)) {
            return Some(ReusedEdge::declared(declared));
        }
        let was_overridden = previous.is_some() || self.held_nested_override(locked_pkg, name);
        // An npm or yarn lockfile records no overrides, so a source the package
        // does not declare is what tells that one put it there.
        let declares_the_source = || {
            self.locked_index
                .local_source(name, edge)
                .cloned()
                .or_else(|| LocalSource::parse(edge, std::path::Path::new("")))
                .is_some_and(|held| source_matches_declaration(&held, declared))
        };
        (!was_overridden && (!foreign_source || declares_the_source()))
            .then(|| locked(Some(declared.as_str()), Some(below)))
    }

    /// Whether npm leaves `held` for a dependency on `name` at `range`, as
    /// [`unasked_dependency`](crate::unasked_dependency) tells it of a whole lockfile.
    fn has_what_is_asked(
        &self,
        held: &LockedPackage,
        name: &str,
        range: &str,
        above: Above<'_>,
    ) -> bool {
        let declared = asked::Declared {
            name,
            range,
            is_peer: false,
        };
        let overrides = self.overrides_in_effect();
        overrides.wanted(declared, held, above).0.is_none()
    }

    /// One of [`Self::reused_edges`] from a pnpm-style lockfile, which keeps no
    /// declarations, under the overrides that lockfile recorded.
    fn reused_undeclared_edge(
        &self,
        locked_pkg: &LockedPackage,
        name: &str,
        edge: &str,
        above: Above<'_>,
    ) -> Option<ReusedEdge> {
        let alias = split_registry_version(edge).map(|(alias, _)| alias);
        let version = plain_version(edge);
        let section = Some(locked_pkg.section_of(name));
        let below = self.resolver.override_selection.enter_installed(
            &self.resolver.override_rules,
            (name, section),
            version,
            above,
        )?;
        let frames = override_rule::ancestor_frames(above.parents);
        let mut claiming = self
            .recorded_override_rules
            .iter()
            .filter(|rule| rule.claims(name, section, &frames, above.blocks))
            .filter_map(|rule| rule.replacement.as_deref())
            .peekable();
        if edge_names_a_source(edge) {
            if self.members.get(name).is_some() {
                return Some(self.reused_edge(name, edge, Some(below)));
            }
            let from_override = claiming.any(is_non_registry_specifier);
            // A peer's source is the one some other declaration bound it to.
            return (from_override || locked_pkg.is_own_dependency(name)).then(|| ReusedEdge {
                range_from_override: from_override,
                ..self.reused_edge(name, edge, Some(below))
            });
        }
        // An update of an indirect dependency to a version it names drops that
        // package from the lockfile, and an audit passes over a vulnerable version.
        // An override that gives a range decides where such a dependency may go,
        // from what the package declares.
        let vulnerable = &self.resolver.vulnerable_ranges;
        let is_wanted = |locked: &LockedPackage| locked.named_registry() == alias;
        let unlocked = claiming.peek().is_some()
            && self
                .locked_index
                .find_satisfying(name, version, is_wanted, vulnerable)
                .is_none();
        let gives_it = |value: &str| {
            let (package, range) = self.named_request(name, value).unwrap_or_else(|| {
                let range = strip_alias_prefix(value).to_string();
                (self.plain_package(name), range)
            });
            let registry = package.registry().map(|it| it.alias.as_str());
            registry == alias && version_satisfies(version, &range)
        };
        if unlocked && claiming.any(gives_it) {
            return None;
        }
        Some(self.reused_edge(name, edge, (!unlocked).then_some(below)))
    }

    /// An edge as the lockfile holds it.
    fn reused_edge(&self, name: &str, edge: &str, decided: Option<Blocks>) -> ReusedEdge {
        ReusedEdge {
            range: self
                .locked_index
                .local_specifier(name, edge)
                .unwrap_or_else(|| edge.to_string()),
            real_name: self
                .locked_index
                .alias_target(name, edge)
                .map(str::to_string),
            decided,
            range_from_override: false,
            locked_for: None,
            peer: None,
        }
    }

    /// The value the override that applies to `declared` gives it, a catalog's range in place
    /// of a reference to it, and the nested ones in force below; see
    /// [`override_rule::OverrideSelection::enter`].
    fn enter_override(&self, declared: Declared<'_>, above: Above<'_>) -> (Option<&str>, Blocks) {
        let selection = self.resolver.override_selection;
        selection.enter(&self.recorded_override_rules, declared, above)
    }

    fn overrides_in_effect(&self) -> Overrides<'_> {
        Overrides {
            rules: &self.recorded_override_rules,
            selection: self.resolver.override_selection,
            root: &self.resolver.project_root,
        }
    }

    /// The manifest that `package` published at `version`, as a fresh resolve rewrites it.
    /// `None` when the version cannot be had, which leaves what the lockfile records of it
    /// standing.
    async fn manifest_of(
        &mut self,
        package: &RegistryPackage,
        version: &str,
    ) -> Result<Option<aube_registry::VersionMetadata>, Error> {
        let id = (package.clone(), version.to_string());
        while self.ensure_manifest_fetch(package, version) {
            self.record_next_fetch(package).await?;
        }
        // The full fetch reads the disk cache first, as `--prefer-offline` expects; the
        // exact one is for a copy that lacks this version.
        if self.resolver.client.network_mode() != NetworkMode::Online {
            let full = FetchKey::Full(package.clone());
            while !self.resolver.cache.contains_key(package)
                && !self.failed_fetches.contains_key(&full)
            {
                self.ensure_fetch(package);
                self.record_next_fetch(package).await?;
            }
            let key = FetchKey::Exact(package.clone(), version.to_string());
            while !self.cache_satisfies(package, Some(version))
                && !self.failed_fetches.contains_key(&key)
            {
                self.ensure_exact_optional_fetch(package, version);
                self.record_next_fetch(package).await?;
            }
        }
        let Some(mut meta) = self
            .resolver
            .cache
            .get(package)
            .and_then(|packument| packument.versions.get(version))
            .or_else(|| self.manifests.get(&id))
            .cloned()
        else {
            return Ok(None);
        };
        if let Some(rules) = &self.resolver.dependency_policy.recorded_extensions {
            rules.extend(&mut meta, None)?;
        }
        let hook = self.resolver.read_package_hook.as_mut();
        let meta = rewrite_dependency(meta, &self.resolver.dependency_policy, hook).await?;
        Ok(Some(meta))
    }

    /// The package the existing lockfile binds this dependency of a project, or of a package
    /// with a source of its own, to, when it still satisfies the range. An edit elsewhere in
    /// the manifest leaves that binding where it was, as pnpm and Bun do;
    /// without it a direct dependency would take whichever locked version of
    /// its name a lookup by range finds, which can be a copy another importer
    /// pinned.
    fn importer_pin(&self, task: &ResolveTask) -> Option<&'a LockedPackage> {
        if self.leaves_locked(task) {
            return None;
        }
        let graph = self.existing?;
        let (key, specifier) = self.locked_row(graph, task)?;
        if task.is_root && self.forgets_respecified(task, specifier) {
            return None;
        }
        let pkg = self.moved_by_override(task);
        let pkg = pkg.or_else(|| graph.packages.get(&key))?;
        if self.follows_catalog(task, pkg) {
            return None;
        }
        // The version alone does not identify the package: a retargeted alias
        // (`x` from `npm:old@1` to `npm:new@1`) can keep a satisfying version. npm and
        // Bun can have bound another project's alias, which holds until the manifest or
        // an override asks for something else.
        let declared = task.original_specifier.as_deref();
        let asked_alike = |without_override: Option<&str>| {
            let given = |rules| self.override_in(rules, task).or(without_override);
            // pnpm's lockfile has what an override gives, and the others what is declared.
            let is_recorded = specifier == declared
                || specifier.is_some() && specifier == task.lockfile_specifier().as_deref();
            task.is_root
                && is_recorded
                && self.catalog_entry_stands(graph, task)
                && given(&self.previous_override_rules) == given(&self.recorded_override_rules)
        };
        let hoisting = self.resolver.peer_hoisting;
        let shares_alias =
            matches!(hoisting, PeerHoisting::Npm | PeerHoisting::Bun) && asked_alike(None);
        // What a tag names now says nothing about the version it was locked at, and neither
        // does `*` about a prerelease. pnpm looks a `*` up again. An override that gives the
        // declared one changes nothing.
        let holds_any = || {
            let is_tag = self.resolver.locked_tags && aube_util::pkg::is_tag(&task.range);
            let is_star = self.resolver.member_pick == MemberPick::Member
                && normalize_range(&task.range) == "*";
            (is_tag || is_star) && asked_alike(declared)
        };
        (!pkg.in_bundle
            && pkg.local_source.is_none()
            && is_from(&self.resolver.client, pkg, task.registry.as_deref())
            && (shares_alias || pkg.registry_name() == task.registry_name())
            && (version_satisfies(&pkg.version, &task.range) || holds_any())
            && !is_vulnerable(
                pkg.registry_name(),
                &pkg.version,
                &self.resolver.vulnerable_ranges,
            ))
        .then_some(pkg)
    }

    /// Whether a project's dependency on a catalog's entry finds there what `graph` records
    /// of it. One that names no catalog does.
    fn catalog_entry_stands(&self, graph: &LockfileGraph, task: &ResolveTask) -> bool {
        let Some(declared) = task.original_specifier.as_deref() else {
            return true;
        };
        match self.resolver.resolve_catalog_spec(&task.name, declared) {
            Ok(None) => true,
            Ok(Some((catalog, range))) => (graph.catalogs.get(&catalog))
                .and_then(|entries| entries.get(&task.name))
                .is_some_and(|entry| entry.specifier == range),
            Err(_) => false,
        }
    }

    /// What the override among `rules` that applies to a project's own dependency gives it.
    fn override_in<'r>(
        &self,
        rules: &'r [override_rule::OverrideRule],
        task: &ResolveTask,
    ) -> Option<&'r str> {
        let declared = task.original_specifier.as_deref()?;
        let catalog = self.resolver.resolve_catalog_spec(&task.name, declared);
        let catalog = catalog.ok().flatten();
        let range = catalog.as_ref().map_or(declared, |(_, range)| range);
        let above = Above {
            parents: &self.parents_in_selectors(task),
            blocks: &task.blocks,
        };
        let selection = self.resolver.override_selection;
        let declared = Declared::new(&task.name, declared, Some(task.section()));
        selection.pick(rules, declared.with_range(range), above)
    }

    /// Whether a locked package is the one that `task` asks for, and from the registry it
    /// asks. An alias has the name of another package. For npm that is one, as it goes by the
    /// folder in `node_modules`. What a project itself asks for is never another package.
    fn is_wanted(&self, task: &ResolveTask, locked: &LockedPackage) -> bool {
        let stated = task.is_root || task.real_name.is_some();
        let by_name = !stated && self.resolver.peer_hoisting == PeerHoisting::Npm;
        (by_name || locked.registry_name() == task.registry_name())
            && is_from(&self.resolver.client, locked, task.registry.as_deref())
    }

    /// What `graph` has for a dependency that a project declares, or a package with a source
    /// of its own: the package's key, and what a project's row says was asked for. npm links
    /// a `file:` folder and lists what it depends on as a project's, and the others copy it
    /// as a package, so a switch finds the one where it looks for the other.
    fn locked_row<'g>(
        &self,
        graph: &'g LockfileGraph,
        task: &ResolveTask,
    ) -> Option<(String, Option<&'g str>)> {
        let (source, path) = match &task.parent {
            None => (
                LocalSource::Directory((&task.importer).into()),
                task.importer.clone(),
            ),
            Some(parent) => {
                let source = self.resolved.get(parent)?.local_source.clone()?;
                let path = source.pnpm_path();
                (source, path)
            }
        };
        let as_project = || {
            let mut rows = graph.importers.get(&path)?.iter();
            let row = rows.find(|row| row.name == task.name)?;
            Some((row.dep_path.clone(), row.specifier.as_deref()))
        };
        let as_package = || {
            let from_there = |at_any_commit| {
                let is_it = |held: &LocalSource| is_same_source(held, &source, at_any_commit);
                let mut packages = graph.packages.values();
                packages.find(|pkg| pkg.local_source.as_ref().is_some_and(is_it))
            };
            // npm leaves what a git package brings alone when the package moves.
            let pkg = from_there(false).or_else(|| from_there(self.resolver.npm_links))?;
            let key = graph.edge_target(&task.name, pkg.dependencies.get(&task.name)?)?;
            Some((key, None))
        };
        if task.parent.is_some() {
            as_package().or_else(as_project)
        } else {
            as_project().or_else(as_package)
        }
    }

    /// The name before the colon in `task`'s range, if it can only be that of a registry
    /// and the project declares none of that name.
    fn undeclared_registry<'t>(&self, task: &'t ResolveTask) -> Option<&'t str> {
        let (alias, _) = task.range.split_once(':')?;
        let registries = self.resolver.client.named_registries();
        let undeclared = is_registry_alias(alias) && registries.get(alias).is_none();
        (undeclared && !registries.is_empty()).then_some(alias)
    }

    /// The version of `package`, which `task` installs, as its key and the edges to it have
    /// it: [`ResolveTask::keyed`], unless another package is behind that.
    fn keyed(&self, task: &ResolveTask, package: &str, version: &str) -> String {
        let plain = task.keyed(version);
        let told_apart = aliased_version(package, &plain);
        let at = |keyed: &str| {
            let key = dep_path_for(&task.name, keyed);
            let settled = self.resolved.get(&key);
            settled.or_else(|| self.existing?.packages.get(&key))
        };
        let is_another = at(&plain).is_some_and(|it| it.registry_name() != package);
        match is_another || at(&told_apart).is_some() {
            true => told_apart,
            false => plain,
        }
    }

    /// The version another task already settled on this run that `task` can
    /// share, as the package's key has it.
    ///
    /// In the wave-based code this was a post-fetch check; in the
    /// pipelined loop it runs up-front so dedupable tasks never block
    /// on a fetch or a lockfile scan.
    fn settled_version(&self, task: &ResolveTask) -> Option<String> {
        let pin = self.importer_pin(task);
        let unlocked = self.leaves_locked(task);
        let settled = self
            .resolved_versions
            .get(&task.name)?
            .iter()
            .filter(|keyed| !unlocked || self.shares_unlocked(task, keyed))
            .find(|keyed| {
                let version = self.settled_for(task, keyed);
                version.is_some_and(|version| pin.is_none_or(|pin| pin.version == version))
            })?;
        let version = plain_version(settled);
        // The highest version the lockfile holds for the range outranks
        // whichever one this resolve settled first, so the lockfile reuse that
        // follows binds the task to it. Under a Yarn dedupe the highest version
        // the lockfile held does, for the pick.
        if pin.is_none() {
            if self.resolver.highest_locked_version
                && self
                    .locked_for_range(task)
                    .is_some_and(|locked| locked.version != version)
            {
                return None;
            }
            let registry_name = task.registry_name();
            if self.resolver.highest_preferred_version
                && self
                    .resolver
                    .preferred_versions(task)
                    .first()
                    .is_some_and(|preferred| {
                        *preferred != version
                            && !is_vulnerable(
                                registry_name,
                                preferred,
                                &self.resolver.vulnerable_ranges,
                            )
                    })
            {
                return None;
            }
        }
        Some(settled.clone())
    }

    /// The highest version this resolve took from another registry under the same name,
    /// if `offered` has it too: pnpm prefers versions by the package's name alone.
    fn settled_elsewhere(
        &self,
        task: &ResolveTask,
        offered: &aube_registry::Packument,
    ) -> Option<String> {
        let unlocked = self.leaves_locked(task);
        let settled = self.resolved_versions.get(&task.name)?.iter();
        settled
            .filter(|keyed| task.version_of(keyed).is_none())
            .filter(|keyed| self.is_settled_package(task, keyed))
            .filter(|keyed| !unlocked || self.shares_unlocked(task, keyed))
            .map(|keyed| plain_version(keyed))
            .filter(|version| offered.versions.contains_key(*version))
            .filter(|version| version_satisfies(version, &task.range))
            .max_by_key(|version| node_semver::Version::parse(version).ok())
            .map(str::to_string)
    }

    /// What the lockfile has for the version that `task` asks for, if that is installed under
    /// another name there. pnpm has one entry for both.
    fn locked_under_another_name(&self, task: &ResolveTask) -> Option<&'a LockedPackage> {
        if self.choice.is_none() || self.leaves_locked(task) {
            return None;
        }
        let package = task.registry_name();
        let mut entries = self.locked_index.of_package(package);
        entries.find(|locked| {
            locked.version == task.range
                && self.is_wanted(task, locked)
                && !is_vulnerable(package, &locked.version, &self.resolver.vulnerable_ranges)
        })
    }

    /// The locked package a task without an importer pin reuses: the first
    /// satisfying one in dep-path order, or the highest under
    /// [`Resolver::with_highest_locked_version`](crate::Resolver::with_highest_locked_version).
    fn locked_for_range(&self, task: &ResolveTask) -> Option<&'a LockedPackage> {
        if self.leaves_locked(task) {
            return None;
        }
        let is_wanted = |locked: &LockedPackage| self.is_wanted(task, locked);
        let (name, range, vulnerable) = (&task.name, &task.range, &self.resolver.vulnerable_ranges);
        if self.resolver.highest_locked_version {
            self.locked_index
                .find_highest_satisfying(name, range, is_wanted, vulnerable)
        } else {
            self.locked_index
                .find_satisfying(name, range, is_wanted, vulnerable)
        }
    }

    /// The version in `keyed`, which is settled under the task's name, if the task can have
    /// that package. An alias is judged by the advisories of what it installs.
    fn settled_for<'v>(&self, task: &ResolveTask, keyed: &'v str) -> Option<&'v str> {
        let version = task.version_of(keyed)?;
        if !version_satisfies(version, &task.range) || !self.is_settled_package(task, keyed) {
            return None;
        }
        let settled = self.resolved.get(&dep_path_for(&task.name, keyed));
        let package = settled.map_or(task.registry_name(), LockedPackage::registry_name);
        let vulnerable = is_vulnerable(package, version, &self.resolver.vulnerable_ranges);
        (!vulnerable).then_some(version)
    }

    /// Whether what is settled as `keyed` under the task's name is the package it asks for,
    /// and not another one behind an alias. npm takes that too if it's at the root, where the
    /// first to settle is, other than for the peers of a project's own dependencies, which it
    /// places first. So does Bun, unless the task is an alias itself: any alias as long as it
    /// has no lockfile, and then the one of a project ([`Self::follows_projects`]).
    fn is_settled_package(&self, task: &ResolveTask, keyed: &str) -> bool {
        let package = task.registry_name();
        let key = dep_path_for(&task.name, keyed);
        let settled = self.resolved.get(&key);
        if settled.is_none_or(|settled| settled.registry_name() == package) {
            return true;
        }
        let first = || self.resolved_versions.get(&task.name)?.first();
        match self.resolver.peer_hoisting {
            PeerHoisting::Npm => {
                (!task.auto_peer || task.ancestors.len() > 1)
                    && first().is_some_and(|it| it == keyed)
            }
            PeerHoisting::Bun => {
                let mut direct = self.importers.values().flatten();
                package == task.name
                    && (self.existing.is_none()
                        || direct.any(|dep| dep.dep_path == key) && self.follows_projects(task))
            }
            _ => false,
        }
    }

    /// Whether an alias that one of the projects has counts for `task` under Bun's rules, beside
    /// a lockfile. It doesn't where an override names the package, or if the lockfile has the
    /// package for the task. Nor does it for what the root depends on, which settles first.
    fn follows_projects(&self, task: &ResolveTask) -> bool {
        let mut rules = self.resolver.override_rules.iter();
        let is_locked = || {
            let (key, _) = self.locked_row(self.existing?, task)?;
            let locked = self.existing?.packages.get(&key)?;
            let fits = version_satisfies(&locked.version, &task.range);
            Some(fits && self.is_wanted(task, locked))
        };
        !rules.any(|rule| rule.target.names(&task.name))
            && !task.is_locked
            && is_locked() != Some(true)
    }

    /// The peers of `locked_pkg` to supply again, as a fresh package's are, whatever the
    /// lockfile has for them. An alias answers for the name only below the package that has
    /// it and is no candidate elsewhere, so that is one it provided. npm, Bun and Yarn
    /// lockfiles place the peer instead, but one that npm made with `legacy-peer-deps` has
    /// it by chance or not at all. What the root has from a path may have another version now,
    /// or the lockfile leads to that path.
    fn unlocked_peers<'l>(&self, locked_pkg: &'l LockedPackage) -> Vec<&'l String> {
        let peers = locked_pkg.peer_dependencies.keys();
        if self.resolver.peers_unlocked {
            let its_own = |name: &str| {
                locked_pkg.is_own_dependency(name) || locked_pkg.lists_as_bundled(name)
            };
            return peers.filter(|name| !its_own(name)).collect();
        }
        if locked_pkg.declared_dependencies_known {
            return Vec::new();
        }
        let resupplied = peers.filter(|name| {
            let edge = locked_pkg.dependencies.get(*name);
            let is_aliased = edge.is_some_and(|edge| {
                self.locked_index
                    .alias_target(name, locked_version(edge))
                    .is_some()
            });
            (is_aliased || self.root_paths.contains(*name))
                && !self.keeps_own_copy(locked_pkg, name)
        });
        resupplied.collect()
    }

    /// Bind a missing peer to a version that is there, or queue it. An override for its name
    /// alone has the say before that, as in pnpm since 11.18.
    async fn settle_parked_peer(&mut self, mut task: ResolveTask) -> Result<(), Error> {
        self.parked_peers_checked = None;
        if self.try_root_peer(&task) {
            return Ok(());
        }
        let is_overridden = self.is_overridden(&task.name, &task.range, &task.blocks);
        let picked = self.highest_picked(&task).filter(|_| !is_overridden);
        if let Some(provider) = picked {
            self.link_to_existing_version(&task, &provider);
            return Ok(());
        }
        if !is_overridden && self.try_peer_reuse(&mut task) {
            return Ok(());
        }
        let named = (!is_overridden).then(|| self.named_member(&task)).flatten();
        if let Some(member) = named {
            return self.link_member(task, &member).await;
        }
        self.queue.push_back(task);
        Ok(())
    }

    /// Move the parked peers that are missing to [`Self::deferred_auto_peers`]: those of
    /// a package that some path from a project leads to with nothing above it that
    /// provides the peer.
    ///
    /// The path that reached the package first can't tell, since all projects share the
    /// one package here, and the next project may lack what the first one has. Under
    /// pnpm's rules a provider counts whatever its version. npm and Bun give the package
    /// a copy of its own then, but one from git, a tarball or a directory counts there
    /// too, as `resolved_versions` holds registry versions only.
    fn take_missing_peers(&mut self) {
        let size = self.resolved.len();
        if self.parked_peers.is_empty() || self.parked_peers_checked == Some(size) {
            return;
        }
        self.parked_peers_checked = Some(size);
        let packages: Vec<&LockedPackage> = self.resolved.values().collect();
        let tree = self.tree();
        let root = self.root_provided_peers();
        let root_paths = self.resolved_root_paths();
        // The packages some project reaches with nothing on the way that provides `peer`.
        let reached_without = |peer: Option<&str>| {
            let importers = self.importers.iter().filter(|(importer, _)| {
                let own = self.importer_declared_dep_names.get(*importer);
                !peer.is_some_and(|peer| {
                    root.contains(peer) && !root_paths.contains_key(peer)
                        || own.is_some_and(|names| names.contains(peer))
                })
            });
            let deps = importers.flat_map(|(_, deps)| deps);
            let deps = deps.filter_map(|dep| tree.ids.get(&dep.dep_path).copied());
            let provides = |id: usize, peer| self.provides_to_its_own(packages[id], peer);
            tree.rounds_from(deps, |id| peer.is_some_and(|peer| provides(id, peer)), true)
        };
        // A version only the lockfile holds is in no tree yet, so nothing provides its
        // peers. The peer pass may still hoist it.
        let in_tree = reached_without(None);
        let mut by_name: BTreeMap<&str, Vec<Option<usize>>> = BTreeMap::new();
        let missing: Vec<bool> = self
            .parked_peers
            .iter()
            .map(|task| {
                let Some(id) = task.parent.as_deref().and_then(|key| tree.ids.get(key)) else {
                    return true;
                };
                let reached = by_name
                    .entry(&task.name)
                    .or_insert_with(|| reached_without(Some(&task.name)));
                reached[*id].is_some() || in_tree[*id].is_none()
            })
            .collect();
        let parked = std::mem::take(&mut self.parked_peers);
        for (task, missing) in parked.into_iter().zip(missing) {
            match missing {
                true => {
                    let task = self.take_parked(task, &root_paths);
                    self.deferred_auto_peers.extend(task);
                }
                false => self.parked_peers.push(task),
            }
        }
    }

    /// The parked peer as it is asked for, unless nothing is to be installed for it.
    fn take_parked(
        &mut self,
        mut task: ResolveTask,
        root_paths: &BTreeMap<String, (String, OwnPath)>,
    ) -> Option<ResolveTask> {
        let rule = self.resolver.root_path_peers;
        let root_path = root_paths.get(&task.name);
        if let Some((version, path)) =
            root_path.and_then(|(path, own)| Some((own.version_for(&task.range, rule)?, path)))
        {
            task.range = version.to_string();
            let version = (task.range.clone(), path.clone());
            self.root_path_versions.insert(task.name.clone(), version);
        } else if !self.resolver.auto_install_peers {
            return None;
        }
        if self.is_exotic(&task.range) {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_EXOTIC_SUBDEP_SKIPPED,
                "skipping peer dependency {} of {} — exotic specifier \"{}\" blocked \
                         by blockExoticSubdeps",
                task.name,
                task.parent.as_deref().unwrap_or_default(),
                task.range
            );
            return None;
        }
        Some(task)
    }

    /// Whether what `package` depends on finds the `peer` at it.
    fn provides_to_its_own(&self, package: &LockedPackage, peer: &str) -> bool {
        let Some(tail) = package.dependencies.get(peer) else {
            return package.name == peer;
        };
        let depends_on_it = package.is_own_dependency(peer) && !self.asks_project(package, peer);
        let target = self.resolved.get(&dep_path_for(peer, tail));
        package.name == peer
            || self.resolver.peer_hoisting.is_pnpm() && depends_on_it && target.is_some()
            || target.is_some_and(|target| target.local_source.is_some())
    }

    /// The highest version in the tree that `task` can have.
    fn highest_settled(&self, task: &ResolveTask) -> Option<String> {
        self.highest_of_tree(task, |_| true)
    }

    /// The same, but for what only the lockfile has, and for the `late` ones.
    fn highest_brought(&self, task: &ResolveTask, late: &BTreeSet<String>) -> Option<String> {
        let from_lockfile = self.lockfile_only_versions.get(&task.name);
        self.highest_of_tree(task, |keyed| {
            !late.contains(keyed) && !from_lockfile.is_some_and(|it| it.contains(keyed))
        })
    }

    fn highest_of_tree(
        &self,
        task: &ResolveTask,
        is_wanted: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let versions = self.resolved_versions.get(&task.name).into_iter();
        let versions = versions.flatten().map(String::as_str);
        let versions = versions.filter(|keyed| is_wanted(keyed));
        let versions =
            versions.filter_map(|keyed| Some((self.settled_for(task, keyed)?, Some(keyed))));
        let package = task.registry_name();
        let aliased = self.aliased_versions(package).filter_map(|keyed| {
            let version = task.version_of(keyed)?;
            let vulnerable = &self.resolver.vulnerable_ranges;
            let suits = version_satisfies(version, &task.range)
                && !is_vulnerable(package, version, vulnerable);
            suits.then_some((version, None))
        });
        let (version, keyed) = versions.chain(aliased).max_by(|(a, _), (b, _)| {
            match (
                node_semver::Version::parse(a),
                node_semver::Version::parse(b),
            ) {
                (Ok(av), Ok(bv)) => av.cmp(&bv),
                _ => a.cmp(b),
            }
        })?;
        Some(
            match keyed.filter(|keyed| self.is_installed(&task.name, keyed)) {
                Some(keyed) => keyed.to_string(),
                None => self.keyed(task, package, version),
            },
        )
    }

    /// Whether the tree has the version `keyed` under `name` itself.
    fn is_installed(&self, name: &str, keyed: &str) -> bool {
        self.resolved.contains_key(&dep_path_for(name, keyed))
    }

    /// Bind a parked auto-installed peer to the HIGHEST already-resolved
    /// version satisfying its range — pnpm's `maxSatisfying(preferredVersions,
    /// range)` for a hoisted missing peer. Distinct from `settled_version`
    /// (first-satisfying): a `*` peer must pick the tallest resolved major the
    /// graph actually settled on, matching what pnpm hoists, rather than
    /// whichever happened to resolve first. Runs only in the drain phase, when
    /// `resolved_versions` holds the full preferred pool, which for older releases of
    /// pnpm has a higher version of the lockfile, too. Returns false for that one, and when
    /// nothing resolved satisfies the range — a genuinely missing peer the
    /// caller then routes to the registry fetch path.
    fn try_peer_reuse(&mut self, task: &mut ResolveTask) -> bool {
        let Some(best) = self.highest_settled(task) else {
            return false;
        };
        let locked = self.highest_locked(&task.name, &task.range);
        if let Some(locked) = locked.filter(|it| !self.provides_before(&best, it)) {
            task.stand_in(locked);
            return false;
        }
        // The tree can have it under another name only.
        if !self.is_installed(&task.name, &best) {
            task.stand_in(unaliased_version(&best).to_string());
            return false;
        }
        self.link_to_existing_version(task, &best);
        true
    }
}

/// The names that the workspace's root may have from a path which is its own alone. An
/// override for one dependent can give the root a path too.
fn root_path_names(resolver: &Resolver, manifests: &[(String, PackageJson)]) -> BTreeSet<String> {
    if resolver.root_path_peers == RootPathPeers::Copy
        || !resolver.resolve_peers_from_workspace_root
    {
        return BTreeSet::new();
    }
    let paths =
        |rule: &&override_rule::OverrideRule| rule.replacement.as_deref().is_some_and(names_a_path);
    let paths: Vec<_> = resolver.override_rules.iter().filter(paths).collect();
    let is_overridden = |name: &str| paths.iter().any(|rule| rule.target.names(name));
    let is_everyones = |name: &str| {
        let mut paths = paths.iter();
        paths.any(|rule| rule.gives_everywhere() && rule.target.names(name))
    };
    let root = manifests.iter().filter(|(path, _)| path == ".");
    root.flat_map(|(_, root)| {
        let sections = [
            &root.dependencies,
            &root.dev_dependencies,
            &root.optional_dependencies,
        ];
        sections.into_iter().flatten()
    })
    .filter(|(name, declared)| names_a_path(declared) || is_overridden(name))
    .map(|(name, _)| name)
    .filter(|name| !is_everyones(name.as_str()))
    .cloned()
    .collect()
}

/// Whether pnpm takes an override's value for the range of a peer (`isValidPeerRange`).
fn gives_peer_range(value: &str) -> bool {
    is_semver_range(value) || value.contains("workspace:") || value.contains("catalog:")
}

/// See [`ResolveDriver::listed_peers`].
struct ListedPeers {
    ranges: BTreeMap<String, String>,
    meta: BTreeMap<String, aube_lockfile::PeerDepMeta>,
    meta_only: BTreeSet<String>,
}

/// A peer edge of a reused package, held until the main tree is resolved.
struct RecordedPeer {
    edge: ResolveTask,
    /// The versions that the package takes for it.
    range: String,
    binding: RecordedBinding,
}

/// See [`ResolveDriver::own_dependency`].
#[derive(PartialEq)]
enum OwnDependency {
    Range(DepType, String),
    No,
    /// The package's manifest cannot be read.
    Unknown,
}

/// See [`ResolveDriver::recorded_binding`].
enum RecordedBinding {
    /// Every variant recorded this version, and it is in range.
    InRange,
    /// Every variant recorded this workspace link or local path.
    Linked,
    /// The peer is required, and the lockfile holds nothing in range.
    OutOfRange,
    /// The variants differ or the version is out of range, and the lockfile holds
    /// this one in range.
    Replace(String),
    /// Only the path can provide the peer: it is optional and the lockfile holds
    /// nothing in range, or pnpm 9 and 10 never hoist it.
    PathOnly,
}

impl RecordedBinding {
    fn is_kept(&self) -> bool {
        matches!(self, Self::InRange | Self::Linked)
    }
}

/// Whether the package is the first of its key and integrity to go down the stream.
fn first_sent(
    sent: &mut FxHashSet<(String, Option<String>)>,
    dep_path: &str,
    integrity: Option<&str>,
) -> bool {
    sent.insert((dep_path.to_string(), integrity.map(str::to_string)))
}

/// The version a pnpm-style lockfile edge names, without its peer suffix.
fn locked_version(edge: &str) -> &str {
    edge.split('(').next().unwrap_or(edge)
}

fn workspace_version_mismatch(
    task: &ResolveTask,
    target: &str,
    range: &str,
    local_version: &str,
) -> Error {
    let spec = task.original_specifier.as_ref().unwrap_or(&task.range);
    Error::WorkspaceVersionMismatch(Box::new(WorkspaceVersionMismatchDetails {
        dep_name: task.name.clone(),
        spec: spec.clone(),
        target: target.to_string(),
        range: range.to_string(),
        local_version: local_version.to_string(),
        importer: task.importer.clone(),
    }))
}

/// The path of a `link:` or `portal:` range.
fn linked_path(range: &str) -> Option<&str> {
    let mut protocols = ["link:", "portal:"].iter();
    protocols.find_map(|protocol| range.strip_prefix(protocol))
}

/// Whether a package from npm's lockfile has no edge to its optional dependency `name`.
fn lacks_optional(locked: &LockedPackage, name: &String) -> bool {
    locked.declared_optional.contains(name) && !locked.dependencies.contains_key(name)
}

fn peer_is_optional(pkg: &LockedPackage, peer: &str) -> bool {
    pkg.peer_dependencies_meta
        .get(peer)
        .is_some_and(|meta| meta.optional)
}

fn merge_fetch_result(
    cache: &mut FxHashMap<RegistryPackage, aube_registry::Packument>,
    trust_histories: &mut FxHashMap<RegistryPackage, TrustHistory>,
    package: RegistryPackage,
    mut packument: aube_registry::Packument,
    trust_history: Option<TrustHistory>,
) {
    let Some(history) = trust_history else {
        if trust_histories.contains_key(&package)
            && let Some(existing) = cache.get(&package)
        {
            let missing_versions = existing
                .versions
                .iter()
                .filter(|(version, _)| !packument.versions.contains_key(*version))
                .map(|(version, metadata)| (version.clone(), metadata.clone()))
                .collect::<Vec<_>>();
            if !missing_versions.is_empty() {
                for (version, metadata) in missing_versions {
                    packument.versions.insert(version, metadata);
                }
                // Compact history contains publish times for every historical
                // release used by no-downgrade checks, not only the selected
                // version retained in `versions`.
                for (version, time) in &existing.time {
                    packument
                        .time
                        .entry(version.clone())
                        .or_insert_with(|| time.clone());
                }
                cache.insert(package, packument);
                return;
            }
        }
        cache.insert(package.clone(), packument);
        trust_histories.remove(&package);
        return;
    };

    // A full result is normally authoritative. It can be stale, though: a
    // later exact endpoint response may contain a newly published version
    // that the cached full packument lacks. Preserve the full data while
    // merging that missing exact version and its fresher compact history.
    if !trust_histories.contains_key(&package)
        && let Some(existing) = cache.get_mut(&package)
    {
        let has_missing_version = packument
            .versions
            .keys()
            .any(|version| !existing.versions.contains_key(version));
        if !has_missing_version {
            return;
        }
        existing.versions.append(&mut packument.versions);
        existing.time.append(&mut packument.time);
        trust_histories.insert(package, history);
        return;
    }

    if let Some(existing) = cache.get_mut(&package) {
        existing.versions.append(&mut packument.versions);
        existing.time.append(&mut packument.time);
    } else {
        cache.insert(package.clone(), packument);
    }
    trust_histories.entry(package).or_default().extend(history);
}

pub(crate) fn attach_integrity_to_git_source(local: &mut LocalSource, integrity: Option<&str>) {
    if let LocalSource::Git(git) = local
        && git.integrity.is_none()
    {
        git.integrity = integrity.map(str::to_string);
    }
}

/// What a package's lockfile entry takes from its manifest besides the
/// dependencies and peers, which resolution reads and shapes itself: the
/// same for a registry version and for a git, tarball or directory
/// package's `package.json` read as one ([`LocalManifest`]). Every source
/// builds its package on top of this, so a field cannot reach one kind of
/// package and miss another. `bin_name` names a bare-path `bin`: the real
/// package's name, never an alias.
fn manifest_fields(meta: &aube_registry::VersionMetadata, bin_name: &str) -> LockedPackage {
    let mut package = LockedPackage::default();
    set_manifest_fields(&mut package, meta, bin_name);
    package
}

/// Sets on `package` what an entry takes from its manifest besides the dependencies and
/// peers, for a lockfile that doesn't have it. `bin_name` as in a fresh resolve: the real
/// package's name.
///
/// What npm's abbreviated packument leaves out is unknown if `meta` doesn't have it, so
/// `package` keeps its own.
pub fn set_manifest_fields(
    package: &mut LockedPackage,
    meta: &aube_registry::VersionMetadata,
    bin_name: &str,
) {
    package.os = meta.os.clone();
    package.cpu = meta.cpu.clone();
    if !meta.libc.is_unset() {
        package.libc = meta.libc.clone();
    }
    package.bundled_dependencies = meta.bundled_names();
    package.bundled_dependencies_declared =
        aube_lockfile::BundledDeclaration::of(meta.bundled_dependencies.as_ref());
    package.engines = meta.engines.clone();
    package.bin = meta.bin.commands(bin_name).into_iter().collect();
    if !meta.license.is_unset() {
        package.license = meta.license.clone();
    }
    package.funding = meta.funding.clone();
    if !meta.npm_only.is_unset() {
        package.npm_only = meta.npm_only.clone();
    }
    // The slots a bun.lock read fills, so the bun and pnpm writers copy
    // the manifest's shape: `deprecated` (the raw message: the
    // `allowedDeprecatedVersions` gate only silences the install
    // warning, and pnpm still records it), `bin` as declared, or
    // `directories.bin` as bun's `binDir` where there is no `bin`.
    package.extra_meta = meta
        .deprecated
        .as_deref()
        .map(|msg| ("deprecated", serde_json::Value::String(msg.to_string())))
        .into_iter()
        .chain(meta.bin.declared().map(|bin| ("bin", bin)))
        .chain(
            meta.bin_dir
                .clone()
                .filter(|_| meta.bin.is_unset())
                .map(|dir| ("binDir", serde_json::Value::String(dir))),
        )
        .map(|(key, value)| (key.to_string(), value))
        .collect();
    package.has_install_script = meta.has_install_script;
    package.has_prepare_script = meta.has_prepare_script;
    package.deprecated = meta.deprecated.clone();
}

/// A registry `peerDependenciesMeta` in the lockfile's type.
fn lockfile_peer_meta(
    meta: &BTreeMap<String, aube_registry::PeerDepMeta>,
) -> BTreeMap<String, aube_lockfile::PeerDepMeta> {
    meta.iter()
        .map(|(name, meta)| {
            let optional = meta.optional;
            (name.clone(), aube_lockfile::PeerDepMeta { optional })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::GitSource;

    fn test_packument(versions: &[&str]) -> aube_registry::Packument {
        aube_registry::Packument {
            name: "shared".to_string(),
            modified: None,
            versions: versions
                .iter()
                .map(|version| {
                    (
                        (*version).to_string(),
                        serde_json::from_value(serde_json::json!({
                            "name": "shared",
                            "version": version,
                        }))
                        .unwrap(),
                    )
                })
                .collect(),
            dist_tags: BTreeMap::new(),
            time: versions
                .iter()
                .map(|version| {
                    (
                        (*version).to_string(),
                        "2024-01-01T00:00:00.000Z".to_string(),
                    )
                })
                .collect(),
        }
    }

    fn shared() -> RegistryPackage {
        RegistryPackage::configured("shared")
    }

    fn test_history() -> TrustHistory {
        [(
            "0.9.0".to_string(),
            aube_registry::VersionTrustMetadata {
                npm_user: None,
                dist: None,
            },
        )]
        .into_iter()
        .collect()
    }

    /// npm's abbreviated packument leaves these out.
    #[test]
    fn a_manifest_without_libc_and_license_leaves_the_lockfiles_own() {
        let manifest = |own: serde_json::Value| {
            serde_json::from_value::<aube_registry::VersionMetadata>(own).unwrap()
        };
        let full = manifest(serde_json::json!({
            "name": "tool", "version": "1.0.0", "os": ["linux"], "libc": ["musl"],
            "license": "MIT", "workspaces": ["packages/*"],
        }));
        let short = manifest(serde_json::json!({
            "name": "tool", "version": "1.0.0", "os": ["linux"], "engines": {"node": ">=20"},
        }));
        let mut package = manifest_fields(&full, "tool");
        set_manifest_fields(&mut package, &short, "tool");
        assert_eq!(package.engines, short.engines);
        assert_eq!(package.libc, full.libc);
        assert_eq!(package.license, full.license);
        assert_eq!(package.npm_only, full.npm_only);
    }

    #[test]
    fn full_fetch_remains_authoritative_when_it_finishes_first() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            test_packument(&["1.0.0", "2.0.0"]),
            None,
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            test_packument(&["1.0.0"]),
            Some(test_history()),
        );

        assert_eq!(cache[&shared()].versions.len(), 2);
        assert!(!histories.contains_key(&shared()));
    }

    #[test]
    fn full_fetch_replaces_compact_result_when_it_finishes_last() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            test_packument(&["1.0.0"]),
            Some(test_history()),
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            test_packument(&["1.0.0", "2.0.0"]),
            None,
        );

        assert_eq!(cache[&shared()].versions.len(), 2);
        assert!(!histories.contains_key(&shared()));
    }

    #[test]
    fn stale_full_fetch_preserves_compact_version_when_it_finishes_last() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        let mut compact = test_packument(&["2.0.0"]);
        compact
            .time
            .insert("0.9.0".to_string(), "2023-01-01T00:00:00.000Z".to_string());
        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            compact,
            Some(test_history()),
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            test_packument(&["1.0.0"]),
            None,
        );

        assert_eq!(
            cache[&shared()]
                .versions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["1.0.0", "2.0.0"]
        );
        assert!(histories.contains_key(&shared()));
        assert_eq!(cache[&shared()].time["0.9.0"], "2023-01-01T00:00:00.000Z");
    }

    #[test]
    fn compact_fetch_adds_exact_version_missing_from_stale_full_result() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            test_packument(&["1.0.0"]),
            None,
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            shared(),
            test_packument(&["2.0.0"]),
            Some(test_history()),
        );

        assert_eq!(
            cache[&shared()]
                .versions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["1.0.0", "2.0.0"]
        );
        assert!(histories.contains_key(&shared()));
    }

    #[test]
    fn attach_integrity_to_git_source_fills_missing_git_integrity() {
        let mut source = LocalSource::Git(GitSource {
            url: "https://github.com/acme/dep.git".to_string(),
            committish: Some("main".to_string()),
            resolved: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            integrity: None,
            subpath: None,
        });

        attach_integrity_to_git_source(&mut source, Some("sha512-old"));

        let LocalSource::Git(git) = source else {
            unreachable!();
        };
        assert_eq!(git.integrity.as_deref(), Some("sha512-old"));
    }

    /// bun records a workspace member's resolution as
    /// `<name>@workspace:<dir>`, so the tail is a DIRECTORY. Read as a semver
    /// range it satisfies nothing, and every dependency on that member becomes
    /// unresolvable — measured on opencode, where a registry package depending
    /// on a workspace member failed the whole install.
    ///
    /// `plugin` is the case a lexical path test (leading `.`, leading `/`,
    /// contains `/`) gets wrong: a member at a top-level directory has no
    /// separator in its tail, yet real bun and real pnpm both resolve it.
    #[test]
    fn a_workspace_tail_that_is_a_path_is_not_a_version_range() {
        for path in [
            "packages/plugin",
            "packages/console/app",
            "./packages/plugin",
            "/abs/packages/plugin",
            "plugin",
            "ms",
        ] {
            assert!(
                !is_semver_range(path),
                "{path} names a directory, not a version"
            );
        }
        for range in ["1.2.3", "^1.0.0", "~2", ">=1 <2", "1.x", "*", ""] {
            assert!(
                is_semver_range(range),
                "{range} is a version range and must still be checked against the member"
            );
        }
    }
}
