use crate::{
    DependencyPolicy, InjectedProjects, LinkedManifestReader, LockedReads, MinimumReleaseAge,
    Picks, ReadPackageHook, ResolutionMode, ResolvedPackage, Resolver, SupportedArchitectures,
    Unlocked, locked_commits, override_rule,
};
use crate::{FxHashMap, FxHashSet};
use aube_registry::client::RegistryClient;
use aube_util::PeerHoisting;
use aube_util::overrides::OverrideMap;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

impl Resolver {
    /// Stream-channel capacity between resolver and fetch coordinator.
    ///
    /// Was 64 (matched fetch concurrency). Bumped to 1024 because the
    /// channel is just a backpressure-bounded mpsc — its job is to
    /// absorb resolver bursts so the BFS loop never blocks on
    /// `send().await` while the fetch coordinator is mid-tarball. Each
    /// `ResolvedPackage` is ~200 bytes, so 1024 = ~200 KiB worst-case.
    /// Real install graphs sustain 5–10 in-flight packages per fetch
    /// permit, so 1024 covers ~20 000-pkg installs without backpressure
    /// while still bounding heap on a runaway producer.
    const DEFAULT_STREAM_CAPACITY: usize = 1024;

    pub fn new(client: Arc<RegistryClient>) -> Self {
        Self {
            client,
            // 1024 covers typical monorepo without rehash. 5000-pkg tail pays one grow.
            cache: FxHashMap::with_capacity_and_hasher(1024, Default::default()),
            resolved_tx: None,
            streamed: FxHashSet::default(),
            packument_cache_dir: None,
            packument_full_cache_dir: None,
            auto_install_peers: true,
            exclude_links_from_lockfile: false,
            supported_architectures: SupportedArchitectures::default(),
            overrides: OverrideMap::new(),
            override_rules: Vec::new(),
            override_selection: override_rule::OverrideSelection::CURRENT,
            ignored_optional_dependencies: BTreeSet::new(),
            plain_ranges: Default::default(),
            member_pick: Default::default(),
            prefer_members: false,
            resolution_mode: ResolutionMode::Highest,
            project_root: PathBuf::from("."),
            workspace_member_importers: BTreeMap::new(),
            workspace_root_name: None,
            ignore_scripts: false,
            minimum_release_age: None,
            catalogs: BTreeMap::new(),
            read_package_hook: None,
            dependency_policy: DependencyPolicy::default(),
            highest_locked_version: false,
            archives_by_version: false,
            locked_tags: false,
            locked_reads: LockedReads::None,
            peers_unlocked: false,
            preferred_versions: BTreeMap::new(),
            registries_in_keys: false,
            recorded_lockfile: None,
            kept_versions: BTreeMap::new(),
            manifest_specifiers: BTreeMap::new(),
            highest_preferred_version: false,
            version_weights: aube_util::engine_context().install_weights(),
            locked_commits: Default::default(),
            npm_links: false,
            linked_paths: false,
            section_precedence: aube_lockfile::SectionPrecedence::default(),
            linked_directories: BTreeSet::new(),
            linked_manifest_reader: None,
            unlocked: BTreeMap::new(),
            workspace_members: BTreeMap::new(),
            vulnerable_ranges: BTreeMap::new(),
            picks: Picks::default(),
            git_shallow_hosts: Vec::new(),
            store: None,
            optional_importer_peers: false,
            peers_suffix_max_length: 1000,
            patch_hashes: Default::default(),
            dedupe_peer_dependents: true,
            dedupe_peers: false,
            recorded_settings: Default::default(),
            injected_projects: None,
            peer_hoisting: aube_util::engine_context().peer_hoisting,
            root_path_peers: aube_util::engine_context().root_path_peers,
            resolve_peers_from_workspace_root: true,
            lockfile_per_project: false,
            registry_supports_time_field: false,
            full_metadata: false,
            force_metadata_primer: false,
            packument_network_concurrency: None,
        }
    }

    /// Create a resolver that streams resolved packages through a channel.
    /// Returns `(resolver, receiver)`. The receiver yields packages as they're
    /// discovered, allowing tarball fetches to start during resolution.
    pub fn with_stream(client: Arc<RegistryClient>) -> (Self, mpsc::Receiver<ResolvedPackage>) {
        Self::with_stream_capacity(client, Self::DEFAULT_STREAM_CAPACITY)
    }

    /// Create a streaming resolver with a bounded resolved-package buffer.
    pub fn with_stream_capacity(
        client: Arc<RegistryClient>,
        capacity: usize,
    ) -> (Self, mpsc::Receiver<ResolvedPackage>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            Self {
                client,
                // 1024 covers typical monorepo without rehash. 5000-pkg tail pays one grow.
                cache: FxHashMap::with_capacity_and_hasher(1024, Default::default()),
                resolved_tx: Some(tx),
                streamed: FxHashSet::default(),
                packument_cache_dir: None,
                packument_full_cache_dir: None,
                auto_install_peers: true,
                exclude_links_from_lockfile: false,
                supported_architectures: SupportedArchitectures::default(),
                overrides: OverrideMap::new(),
                override_rules: Vec::new(),
                override_selection: override_rule::OverrideSelection::CURRENT,
                ignored_optional_dependencies: BTreeSet::new(),
                plain_ranges: Default::default(),
                member_pick: Default::default(),
                prefer_members: false,
                resolution_mode: ResolutionMode::Highest,
                project_root: PathBuf::from("."),
                workspace_member_importers: BTreeMap::new(),
                workspace_root_name: None,
                ignore_scripts: false,
                minimum_release_age: None,
                catalogs: BTreeMap::new(),
                read_package_hook: None,
                dependency_policy: DependencyPolicy::default(),
                highest_locked_version: false,
                archives_by_version: false,
                locked_tags: false,
                locked_reads: LockedReads::None,
                peers_unlocked: false,
                preferred_versions: BTreeMap::new(),
                registries_in_keys: false,
                recorded_lockfile: None,
                kept_versions: BTreeMap::new(),
                manifest_specifiers: BTreeMap::new(),
                highest_preferred_version: false,
                version_weights: aube_util::engine_context().install_weights(),
                locked_commits: Default::default(),
                npm_links: false,
                linked_paths: false,
                section_precedence: aube_lockfile::SectionPrecedence::default(),
                linked_directories: BTreeSet::new(),
                linked_manifest_reader: None,
                unlocked: BTreeMap::new(),
                workspace_members: BTreeMap::new(),
                vulnerable_ranges: BTreeMap::new(),
                picks: Picks::default(),
                git_shallow_hosts: Vec::new(),
                store: None,
                optional_importer_peers: false,
                peers_suffix_max_length: 1000,
                patch_hashes: Default::default(),
                dedupe_peer_dependents: true,
                dedupe_peers: false,
                recorded_settings: Default::default(),
                injected_projects: None,
                peer_hoisting: aube_util::engine_context().peer_hoisting,
                root_path_peers: aube_util::engine_context().root_path_peers,
                resolve_peers_from_workspace_root: true,
                lockfile_per_project: false,
                registry_supports_time_field: false,
                full_metadata: false,
                force_metadata_primer: false,
                packument_network_concurrency: None,
            },
            rx,
        )
    }

    pub fn with_packument_network_concurrency(mut self, n: Option<usize>) -> Self {
        self.packument_network_concurrency = n.filter(|&n| n > 0);
        self
    }

    /// Enable disk-backed packument caching with ETag/Last-Modified revalidation.
    pub fn with_packument_cache(mut self, cache_dir: std::path::PathBuf) -> Self {
        self.packument_cache_dir = Some(cache_dir);
        self
    }

    /// Disk cache for full (non-corgi) packuments, used in
    /// `ResolutionMode::TimeBased` so we can read the `time:` map.
    pub fn with_packument_full_cache(mut self, cache_dir: std::path::PathBuf) -> Self {
        self.packument_full_cache_dir = Some(cache_dir);
        self
    }

    /// Set the resolution mode. Defaults to `Highest` (pnpm's classic
    /// behavior). `TimeBased` switches direct deps to lowest-satisfying
    /// and constrains transitives by a publish-date cutoff; `LowestDirect`
    /// switches only direct dependencies to lowest-satisfying.
    pub fn with_resolution_mode(mut self, mode: ResolutionMode) -> Self {
        self.resolution_mode = mode;
        self
    }

    /// Configure pnpm v11's `minimumReleaseAge` family of settings.
    /// Pass `None` (or a config whose limit is off) to disable.
    pub fn with_minimum_release_age(mut self, mra: Option<MinimumReleaseAge>) -> Self {
        self.minimum_release_age = mra.filter(|m| !m.limit.is_off());
        self
    }

    /// Let the versions `graph` holds pass the release-age limit, for a resolve that may
    /// leave them. npm moves a locked package up or not at all, so there a limit set later
    /// brings none down.
    pub fn with_kept_versions(mut self, graph: &aube_lockfile::LockfileGraph) -> Self {
        self.registries_in_keys |= graph.registries_in_keys;
        add_registry_versions(&mut self.kept_versions, graph, &self.client);
        self
    }

    /// Whether the resolver should keep the picked versions' publish
    /// times in the in-memory output graph (`graph.times`).
    ///
    /// This governs the *in-memory* map only. It is intentionally WIDER
    /// than the lockfile-`time:`-persistence gate: `minimumReleaseAge`
    /// and `trustPolicy=no-downgrade` both need the publish dates during
    /// the resolve, and the embedder's `defaultTrust` floor reads
    /// `graph.times` to enforce its cooling-window gate against
    /// allowlisted native packages. Dropping the times here (as a narrow
    /// `TimeBased`-only gate would) leaves `graph.times` empty under the
    /// default `resolution-mode=highest` + `minimumReleaseAge=1440`
    /// install, which fails the floor closed.
    ///
    /// pnpm writes `time:` to the *lockfile* only under
    /// `resolution-mode=time-based` — it enforces `minimumReleaseAge` /
    /// `trustPolicy` from a separate on-disk metadata cache, so its
    /// lockfiles stay `time:`-free even with both policies active. aube
    /// mirrors that, but the gate lives at the WRITE site (the
    /// `persist_times` flag threaded into the lockfile writers), NOT
    /// here: the in-memory times are always available to in-process
    /// consumers, and the writer independently decides whether to
    /// serialize a `time:` block.
    pub(crate) fn should_keep_in_memory_times(&self) -> bool {
        self.resolution_mode == ResolutionMode::TimeBased
            || self.minimum_release_age.is_some()
            || self.dependency_policy.trust_check.is_some()
    }

    /// Override the default `auto-install-peers=true` behavior. pnpm reads
    /// this from `.npmrc` or `pnpm-workspace.yaml`; aube's install command
    /// plumbs the resolved value through here before running resolution.
    pub fn with_auto_install_peers(mut self, auto_install_peers: bool) -> Self {
        self.auto_install_peers = auto_install_peers;
        self
    }

    /// Whether `auto-install-peers` also covers the peers a project declares
    /// optional, as pnpm's does. Off by default.
    pub fn with_optional_importer_peers(mut self, value: bool) -> Self {
        self.optional_importer_peers = value;
        self
    }

    /// Configure pnpm's `peersSuffixMaxLength`. When the peer suffix body
    /// on a `dep_path` would exceed this many bytes, the post-pass
    /// replaces the whole suffix with a parenthesized short hash
    /// `(<short-hash>)` (pnpm's `createPeerDepGraphHash`). Default 1000
    /// (pnpm's default).
    pub fn with_peers_suffix_max_length(mut self, max_length: usize) -> Self {
        self.peers_suffix_max_length = max_length;
        self
    }

    /// The hash of each patch the project declares, by its selector. pnpm's
    /// `peersSuffixMaxLength` counts them.
    pub fn with_patch_hashes(mut self, hashes: BTreeMap<String, String>) -> Self {
        self.patch_hashes = hashes;
        self
    }

    /// Override the default `dedupe-peer-dependents=true` behavior. When
    /// false, the peer-context pass keeps every distinct ancestor-scope
    /// variant of a package instead of collapsing peer-equivalent ones
    /// into a single dep_path. Plumbed from `.npmrc` /
    /// `pnpm-workspace.yaml` via the install command.
    pub fn with_dedupe_peer_dependents(mut self, value: bool) -> Self {
        self.dedupe_peer_dependents = value;
        self
    }

    /// Override the default `dedupe-peers=false` behavior. When true, a
    /// peer suffix names each peer without the peers that peer resolved
    /// itself: `(react-dom@18.2.0)`, not `(react-dom@18.2.0(react@18.2.0))`.
    /// Plumbed from `.npmrc` / `pnpm-workspace.yaml` via the install
    /// command.
    pub fn with_dedupe_peers(mut self, value: bool) -> Self {
        self.dedupe_peers = value;
        self
    }

    /// The lockfile's header as the project's settings make it, for the lines that
    /// change nothing about a resolve here.
    pub fn with_recorded_settings(mut self, value: aube_lockfile::LockfileSettings) -> Self {
        self.recorded_settings = value;
        self
    }

    /// Give projects copies of the workspace projects they depend on, as pnpm does for
    /// its `injected` dependencies. By default every such dependency is a link.
    pub fn with_injected_projects(mut self, value: Option<InjectedProjects>) -> Self {
        self.injected_projects = value;
        self
    }

    /// Whose rules a resolve hoists missing peers by. Defaults to the engine
    /// context's, which an embedder mirroring another package manager sets.
    pub fn with_peer_hoisting(mut self, value: PeerHoisting) -> Self {
        self.peer_hoisting = value;
        self
    }

    /// What a path that the workspace's root depends on is to the other projects.
    /// Defaults to the engine context's.
    pub fn with_root_path_peers(mut self, value: aube_util::RootPathPeers) -> Self {
        self.root_path_peers = value;
        self
    }

    /// Override the default `resolve-peers-from-workspace-root=true`
    /// behavior. When false, peer resolution stops at the importer's
    /// own scope + BFS-auto-installed transitives instead of consulting
    /// the workspace root's direct deps as a fallback tier. Plumbed
    /// from `.npmrc` / `pnpm-workspace.yaml` via the install command.
    pub fn with_resolve_peers_from_workspace_root(mut self, value: bool) -> Self {
        self.resolve_peers_from_workspace_root = value;
        self
    }

    /// Whether each project has a lockfile of its own.
    pub fn with_lockfile_per_project(mut self, value: bool) -> Self {
        self.lockfile_per_project = value;
        self
    }

    /// Configure pnpm's `registry-supports-time-field`. When true,
    /// the resolver keeps using the abbreviated (corgi) packument
    /// path even when `time:` is needed, saving one full-packument
    /// fetch per distinct package. Safe for registries that embed
    /// `time` in their abbreviated responses (Verdaccio 5.15.1+, JSR,
    /// most in-house mirrors); leave at the default `false` for
    /// npmjs.org.
    pub fn with_registry_supports_time_field(mut self, value: bool) -> Self {
        self.registry_supports_time_field = value;
        self
    }

    /// Resolve from full packuments even when no `time:` data is needed,
    /// as npm does (Arborist's `fullMetadata: true`): npm's lockfile
    /// records each package's `license`, which the abbreviated document
    /// leaves out.
    pub fn with_full_metadata(mut self, value: bool) -> Self {
        self.full_metadata = value;
        self
    }

    /// Force the bundled metadata primer on for npm-compatible
    /// mirrors. Normally the primer only seeds npmjs.org cache entries
    /// because it was generated from npmjs metadata.
    pub fn with_force_metadata_primer(mut self, value: bool) -> Self {
        self.force_metadata_primer = value;
        self
    }

    /// Configure pnpm's `exclude-links-from-lockfile` setting. Only
    /// affects lockfile serialization — the resolver still builds the
    /// same graph either way, but the value is stamped into
    /// `LockfileGraph::settings` so the pnpm writer can filter `link:`
    /// importer entries on write.
    pub fn with_exclude_links_from_lockfile(mut self, value: bool) -> Self {
        self.exclude_links_from_lockfile = value;
        self
    }

    /// Override the host platform triple used when filtering optional
    /// dependencies. See [`platform::SupportedArchitectures`].
    pub fn with_supported_architectures(mut self, value: SupportedArchitectures) -> Self {
        self.supported_architectures = value;
        self
    }

    /// Provide dependency overrides. The map's keys are selector
    /// strings — bare name, `parent>child`, `foo@<2`, `**/foo`, or any
    /// combination thereof — and values are version specifiers (or
    /// `npm:` aliases). Keys are compiled into `override_rule`
    /// structures; unparseable keys are dropped. Whenever the resolver
    /// encounters a task matching a rule (by name + ancestor chain +
    /// optional version constraints), the requested range is replaced
    /// with the rule's replacement before any packument fetch or
    /// version pick. Workspace + manifest sources are merged by the
    /// caller.
    pub fn with_overrides(mut self, overrides: OverrideMap) -> Self {
        self.override_rules = override_rule::compile(&overrides);
        self.overrides = overrides;
        self
    }

    /// Which override applies when several match a dependency, as the
    /// project's pnpm version decides it. Defaults to the current pnpm's.
    pub fn with_override_selection(mut self, selection: override_rule::OverrideSelection) -> Self {
        self.override_selection = selection;
        self
    }

    /// Provide workspace catalog ranges. Outer key is the catalog name
    /// (`default` for the unnamed `catalog:` field in
    /// `pnpm-workspace.yaml`); inner key is the package name. The
    /// resolver rewrites `catalog:` and `catalog:<name>` task ranges
    /// against this map before the override / npm-alias passes, and
    /// records the picks in the output graph's `catalogs` field.
    pub fn with_catalogs(mut self, catalogs: BTreeMap<String, BTreeMap<String, String>>) -> Self {
        self.catalogs = catalogs;
        self
    }

    /// Set the project root used to resolve `file:` / `link:` paths.
    /// `file:./vendor/foo` resolves against this directory, and a
    /// matching directory / tarball is read to drive resolution of the
    /// local package's transitive deps.
    pub fn with_project_root(mut self, project_root: PathBuf) -> Self {
        self.project_root = project_root;
        self
    }

    /// Seed the workspace member `name` → importer-path map for a
    /// caller that resolves only a subset of the workspace's
    /// manifests, so a `workspace:<name>@<range>` alias can still find
    /// a member the `manifests` slice omits. Paths are relative to the
    /// project root, matching the importer keys.
    pub fn with_workspace_member_importers(
        mut self,
        workspace_member_importers: BTreeMap<String, String>,
    ) -> Self {
        self.workspace_member_importers = workspace_member_importers;
        self
    }

    /// The name of the workspace root, which [`PlainRanges`](aube_util::pkg::PlainRanges)
    /// can tell from the other projects.
    pub fn with_workspace_root_name(mut self, name: Option<String>) -> Self {
        self.workspace_root_name = name;
        self
    }

    pub fn with_ignore_scripts(mut self, ignore_scripts: bool) -> Self {
        self.ignore_scripts = ignore_scripts;
        self
    }

    /// Names to strip from every `optionalDependencies` map before
    /// enqueueing (pnpm's `pnpm.ignoredOptionalDependencies`). Applied
    /// to both root and transitive optional deps. Empty by default.
    pub fn with_ignored_optional_dependencies(mut self, ignored: BTreeSet<String>) -> Self {
        self.ignored_optional_dependencies = ignored;
        self
    }

    /// What a plain range gets when a workspace member meets it: the project's
    /// `linkWorkspacePackages`.
    pub fn with_plain_ranges(mut self, value: aube_util::pkg::PlainRanges) -> Self {
        self.plain_ranges = value;
        self
    }

    /// Whose rule decides between a workspace member that a plain range links
    /// and a newer version in the registry. By default the member wins.
    pub fn with_member_pick(mut self, value: aube_util::pkg::MemberPick) -> Self {
        self.member_pick = value;
        self
    }

    /// Link the member whatever the registry has: `preferWorkspacePackages`.
    pub fn with_preferred_members(mut self, value: bool) -> Self {
        self.prefer_members = value;
        self
    }

    /// Install a `readPackage` hook. The resolver calls it once per
    /// version-picked packument before enqueueing transitives; see
    /// [`ReadPackageHook`] for what mutations are honored.
    pub fn with_read_package_hook(mut self, hook: Box<dyn ReadPackageHook>) -> Self {
        self.read_package_hook = Some(hook);
        self
    }

    /// Configure dependency resolution policy settings such as
    /// `packageExtensions`, `allowedDeprecatedVersions`, `trustPolicy*`,
    /// and `blockExoticSubdeps`.
    pub fn with_dependency_policy(mut self, policy: DependencyPolicy) -> Self {
        self.dependency_policy = policy;
        self
    }

    /// Bind a range the existing lockfile has no answer for to the highest
    /// version it locks that satisfies the range, as pnpm and Bun do. Without
    /// this, the first such version in dep-path order wins, and so does the
    /// first one settled earlier in the same resolve.
    pub fn with_highest_locked_version(mut self, value: bool) -> Self {
        self.highest_locked_version = value;
        self
    }

    /// Ask the registry for the package and version that a dependency names by the address of
    /// its archive there, so the lockfile has them under that version, as pnpm's does.
    pub fn with_archives_by_version(mut self, value: bool) -> Self {
        self.archives_by_version = value;
        self
    }

    /// Whether each locked package gets its peers as a fresh one does, for a lockfile that
    /// npm made with `legacy-peer-deps` once the setting is off.
    pub fn with_peers_unlocked(mut self, value: bool) -> Self {
        self.peers_unlocked = value;
        self
    }

    /// Keep the version that a dependency on a tag, such as `latest`, is locked at, although the
    /// tag may name another by now. An override can give one too. An update still moves it.
    pub fn with_locked_tags(mut self, value: bool) -> Self {
        self.locked_tags = value;
        self
    }

    /// Read some locked packages from the registry instead of reusing their entries.
    pub fn with_locked_reads(mut self, value: LockedReads) -> Self {
        self.locked_reads = value;
        self
    }

    /// Prefer the versions of `graph` for a range, as a dedupe does those of the
    /// lockfile. Unlike an existing lockfile, the graph is reused for nothing else:
    /// each package comes from its packument, with the dependencies it declares.
    pub fn with_preferred_versions(mut self, graph: &aube_lockfile::LockfileGraph) -> Self {
        self.registries_in_keys |= graph.registries_in_keys;
        add_registry_versions(&mut self.preferred_versions, graph, &self.client);
        self
    }

    /// Leave optional peers at the versions that `lockfile` has for them, where the weights of
    /// [`Self::with_version_weights`] do so, in a resolve that reuses nothing else of it. One
    /// with an existing lockfile does so anyway.
    pub fn with_recorded_peers(mut self, lockfile: Arc<aube_lockfile::LockfileGraph>) -> Self {
        self.recorded_lockfile = Some(lockfile);
        self
    }

    /// Let the highest preferred version within a range outrank a version this
    /// resolve already settled the name on, as Yarn's dedupe moves each range
    /// to the highest version its lockfile holds. Without this a range dedupes
    /// onto a settled version that satisfies it.
    pub fn with_highest_preferred_version(mut self, value: bool) -> Self {
        self.highest_preferred_version = value;
        self
    }

    /// Give each range the version that pnpm would, by what `weights` prefers. `None`
    /// puts it onto any version of the tree that it admits, as npm, Yarn and Bun do. The
    /// versions of [`Self::with_preferred_versions`] weigh as locked ones.
    pub fn with_version_weights(mut self, weights: Option<aube_util::VersionWeights>) -> Self {
        self.version_weights = weights;
        self
    }

    /// Weigh what every importer's manifest specifies above the versions of
    /// [`Self::with_preferred_versions`]. A range then dedupes onto a version another
    /// manifest names whichever importer the resolve reaches first, so a root `^1.0.0`
    /// locked to 1.1.1 moves onto a member's exact `1.0.0` just as a member's range moves
    /// onto the root's. Without effect beside [`Self::with_version_weights`].
    pub fn with_manifest_preferences<'m>(
        mut self,
        manifests: impl IntoIterator<Item = &'m aube_manifest::PackageJson>,
    ) -> Self {
        for manifest in manifests {
            let specs = manifest
                .dependencies
                .iter()
                .chain(&manifest.dev_dependencies)
                .chain(&manifest.optional_dependencies);
            for (name, spec) in specs {
                let (name, spec) = match parse_npm_spec(spec) {
                    Some(NpmSpec::Alias { name, range }) => (name, range.unwrap_or_default()),
                    Some(NpmSpec::Range(range)) => (name.as_str(), range),
                    None => (name.as_str(), spec.as_str()),
                };
                if crate::semver_util::is_semver_range(spec) {
                    self.manifest_specifiers
                        .entry(name.to_string())
                        .or_default()
                        .push(spec.to_string());
                }
            }
        }
        self
    }

    /// The versions to prefer for `task` where no [`aube_util::VersionWeights`] are set: each
    /// manifest specifier other than its range itself adds a million to every version
    /// it admits, a version the lockfile holds adds one, and the heaviest comes first,
    /// the higher on a tie. Without manifest preferences those are the versions the
    /// lockfile holds. A plain specifier says nothing of a named registry's versions.
    pub(crate) fn preferred_versions(&self, task: &crate::ResolveTask) -> Vec<String> {
        use crate::semver_util::version_satisfies;
        let (name, range) = (task.registry_name(), task.range.as_str());
        let locked = self.preferred_versions.get(name).into_iter().flatten();
        let locked: Vec<&str> = locked.filter_map(|it| task.version_of(it)).collect();
        let specifiers = self
            .manifest_specifiers
            .get(name)
            .filter(|_| !task.names_registry)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let named = specifiers.iter().map(String::as_str);
        let weight = |version: &str| {
            let admitting = specifiers
                .iter()
                .filter(|spec| spec.as_str() != range && version_satisfies(version, spec))
                .count() as u64;
            admitting * 1_000_000 + u64::from(locked.contains(&version))
        };
        let versions = locked.iter().copied().chain(named);
        let mut versions: Vec<_> = versions
            .filter_map(|version| Some((version, node_semver::Version::parse(version).ok()?)))
            .filter(|(version, _)| version_satisfies(version, range))
            .collect();
        versions.sort_by_cached_key(|(version, parsed)| {
            std::cmp::Reverse((weight(version), parsed.clone()))
        });
        versions.dedup();
        let versions = versions.into_iter();
        versions.map(|(version, _)| version.to_string()).collect()
    }

    /// Keep the git dependencies of `graph` at their commits, in a resolve without an
    /// existing lockfile. One with it keeps them anyway. Call after
    /// [`Self::with_npm_links`].
    pub fn with_locked_commits(mut self, graph: &aube_lockfile::LockfileGraph) -> Self {
        self.locked_commits = locked_commits::LockedCommits::new(graph, !self.npm_links);
        self
    }

    /// Link `file:` directories instead of copying them, and resolve each
    /// one inside the project as an importer, as npm installs them. Set for
    /// an npm lockfile. See [`crate::npm_linked_directories`].
    pub fn with_npm_links(mut self, value: bool) -> Self {
        self.npm_links = value;
        self
    }

    /// Read a directory given as a bare path (`"lib": "./lib"`) as `link:`, as
    /// pnpm does, not as `file:`, as npm, Yarn and Bun do.
    pub fn with_linked_paths(mut self, value: bool) -> Self {
        self.linked_paths = value;
        self
    }

    /// Read each linked directory's `package.json` with `read`, so the caller
    /// can record the manifests the resolve was made from.
    pub fn with_linked_manifest_reader(mut self, read: LinkedManifestReader) -> Self {
        self.linked_manifest_reader = Some(read);
        self
    }

    /// Let the dependencies `unlocked` accepts leave their locked version, in the
    /// tree of `importer` alone. Each then resolves from the range its dependent
    /// declares, as if the existing lockfile did not hold it.
    pub fn with_unlocked(mut self, importer: String, unlocked: Unlocked) -> Self {
        self.unlocked.insert(importer, unlocked);
        self
    }

    /// Install a name declared in several of an importer's sections from the
    /// section `precedence` picks: the package manager whose lockfile the
    /// resolve writes.
    pub fn with_section_precedence(mut self, precedence: aube_lockfile::SectionPrecedence) -> Self {
        self.section_precedence = precedence;
        self
    }

    /// Prefer non-vulnerable versions for the supplied audit ranges.
    /// Used by `audit --fix=update` to reuse the normal resolver while
    /// steering only vulnerable packages away from affected versions.
    pub fn with_vulnerable_ranges(mut self, ranges: BTreeMap<String, Vec<String>>) -> Self {
        self.vulnerable_ranges = ranges;
        self
    }

    /// Install these picks of direct dependencies. For a command that picked one and
    /// saved a range that may admit others. An override of the dependency, or a range
    /// that doesn't admit the version, has the last word.
    pub fn with_picks(mut self, picks: Picks) -> Self {
        self.picks = picks;
        self
    }

    /// Set the `git-shallow-hosts` list used when cloning git deps.
    /// When a git URL's host matches an entry here (exact match,
    /// same as pnpm), aube attempts a shallow fetch by SHA; other
    /// hosts get a plain `git fetch origin`. An empty list forces
    /// every git dep through the full-fetch path.
    pub fn with_git_shallow_hosts(mut self, hosts: Vec<String>) -> Self {
        self.git_shallow_hosts = hosts;
        self
    }

    /// Let a remote tarball the existing lockfile pins with an integrity
    /// resolve from this store's copy instead of the network.
    pub fn with_store(mut self, store: aube_store::Store) -> Self {
        self.store = Some(store);
        self
    }
}

/// Adds the versions of the registry packages in `graph` to `versions`, by name.
fn add_registry_versions(
    versions: &mut BTreeMap<String, Vec<String>>,
    graph: &aube_lockfile::LockfileGraph,
    client: &RegistryClient,
) {
    let respelled = crate::named_registry::by_address(graph, client);
    for pkg in respelled.as_ref().unwrap_or(graph).packages.values() {
        if pkg.local_source.is_none() && !pkg.in_bundle {
            let versions = versions.entry(pkg.registry_name().to_string()).or_default();
            let version = pkg.version_in_key();
            if !versions.iter().any(|it| *it == version) {
                versions.push(version.into_owned());
            }
        }
    }
}
