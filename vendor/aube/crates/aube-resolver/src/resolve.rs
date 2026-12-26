mod driver;
mod fetch;
mod seed;
pub(crate) mod vulnerable;

pub(crate) use driver::attach_integrity_to_git_source;
pub use driver::set_manifest_fields;

use crate::asked::Overrides;
use crate::local_source::{importer_specifier, is_non_registry_specifier};
use crate::manifest_rewrite::rewrite_projects;
use crate::peer_context::{
    PickedPeers, ProjectCopies, follow_renames, hoist_missing_peers, hoist_picked_peers,
    hoist_required_peers,
};
use crate::semver_util::version_satisfies;
use crate::{Error, FxHashMap, FxHashSet, PeerContextOptions, Resolver, catalog};
use aube_lockfile::npm::JudgedFinds;
use aube_lockfile::{
    DirectDep, LocalSource, LockedPackage, LockfileGraph, ProjectFold, SectionPrecedence,
    without_peers,
};
use aube_manifest::PackageJson;
use aube_util::overrides::{Above, Blocks, Declared, OverrideMap, Section};
use aube_util::pkg::MemberPick;
use aube_util::{CandidatePeers, PeerHoisting};
use aube_workspace::{Member, Members};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::pin::Pin;

impl Resolver {
    /// Whether pnpm leaves a dependency that its package also declares as an optional peer
    /// to the peer, provided or not. 11.28 and 12.7 stopped that.
    fn optional_peer_replaces_dependency(&self) -> bool {
        self.peer_hoisting == PeerHoisting::Pnpm10
            || aube_util::engine_context().optional_peer_replaces_dependency()
    }

    /// Whether pnpm goes back to a dependency that a peer of its package has replaced once
    /// nothing provides the peer.
    pub(crate) fn restores_dependency(&self, optional: bool) -> bool {
        !self.auto_install_peers || (optional && !self.optional_peer_replaces_dependency())
    }

    pub(crate) fn peer_options(&self) -> PeerContextOptions {
        PeerContextOptions {
            dedupe_peer_dependents: self.dedupe_peer_dependents,
            dedupe_peers: self.dedupe_peers,
            resolve_from_workspace_root: self.resolve_peers_from_workspace_root,
            peers_suffix_max_length: self.peers_suffix_max_length,
            hoisting: self.peer_hoisting,
            root_path_peers: self.root_path_peers,
            auto_install_peers: self.auto_install_peers,
            optional_peer_replaces_dependency: self.optional_peer_replaces_dependency(),
            parent_replaces_dependency: false,
            candidate_peers: match self.peer_hoisting {
                PeerHoisting::Pnpm11 | PeerHoisting::EarlyPnpm11 => {
                    aube_util::engine_context().candidate_peers()
                }
                PeerHoisting::Pnpm10 => CandidatePeers::Unchecked,
                PeerHoisting::Npm | PeerHoisting::Bun | PeerHoisting::Placed => {
                    CandidatePeers::Needed
                }
            },
        }
    }

    /// Resolve all dependencies from a package.json.
    ///
    /// Uses batch-parallel BFS: each "wave" drains the queue, identifies
    /// uncached package names, fetches their packuments concurrently, then
    /// processes the entire batch before starting the next wave.
    pub async fn resolve(
        &mut self,
        manifest: &PackageJson,
        existing: Option<&LockfileGraph>,
    ) -> Result<LockfileGraph, Error> {
        let manifests = [(".".to_string(), manifest.clone())];
        self.resolve_workspace(&manifests, existing, &Members::default())
            .await
    }

    /// Resolve all dependencies for a workspace (multiple importers).
    ///
    /// `manifests` is a list of (importer_path, PackageJson) — e.g. (".", root), ("packages/app", app).
    /// `members` are the projects of the whole workspace, also where `manifests` are a part of
    /// it, as in an update of one project. A `workspace:` range leads to those, and a bare semver
    /// range that one meets, where [`Self::with_plain_ranges`] links it.
    ///
    /// On the heap: a build without optimizations keeps room for the whole future in the frame
    /// of whoever awaits it, often several times.
    pub fn resolve_workspace<'a>(
        &'a mut self,
        manifests: &'a [(String, PackageJson)],
        existing: Option<&'a LockfileGraph>,
        members: &'a Members,
    ) -> Pin<Box<dyn Future<Output = Result<LockfileGraph, Error>> + Send + 'a>> {
        Box::pin(self.resolve_projects(manifests, existing, members))
    }

    async fn resolve_projects(
        &mut self,
        manifests: &[(String, PackageJson)],
        existing: Option<&LockfileGraph>,
        members: &Members,
    ) -> Result<LockfileGraph, Error> {
        let with_linked;
        let manifests = if self.npm_links {
            let found = crate::npm_linked_directories(
                &self.project_root,
                manifests,
                members,
                self.linked_manifest_reader(),
            );
            self.linked_directories = found.links;
            if found.importers.is_empty() {
                manifests
            } else {
                with_linked = [manifests, &found.importers].concat();
                &with_linked
            }
        } else {
            manifests
        };
        // A dependency that a rewrite adds here gets its own manifest rewritten in turn,
        // when the driver reaches it.
        let as_written = manifests;
        let hook = self.read_package_hook.as_mut();
        let rewritten = rewrite_projects(manifests, &self.dependency_policy, hook).await?;
        let manifests = rewritten.as_deref().unwrap_or(manifests);
        let respelled = existing.and_then(|it| crate::named_registry::by_address(it, &self.client));
        let existing = respelled.as_ref().or(existing);
        let others = self.projects_to_copy(manifests, members);
        let with_others;
        let around = if others.is_empty() {
            as_written
        } else {
            with_others = [as_written, &others].concat();
            &with_others
        };
        let workspace = driver::Workspace {
            manifests: around,
            locked: existing,
            members,
        };
        if let Some(locked) = existing
            && self.lockfile_per_project
            && locked.projects_disagree()
        {
            return self
                .resolve_projects_alone(manifests, locked, workspace)
                .await;
        }
        let mut graph = driver::ResolveDriver::new(self, manifests, existing, workspace)
            .run()
            .await?;
        if self.section_precedence == SectionPrecedence::Bun {
            graph.required_peers = aube_lockfile::required_peers(manifests);
        }
        Ok(graph)
    }

    /// The workspace projects beside `resolved`, where one of those can have a copy of
    /// them: an update hands over only the projects it changes.
    fn projects_to_copy(
        &self,
        resolved: &[(String, PackageJson)],
        members: &Members,
    ) -> Vec<(String, PackageJson)> {
        let asks = |manifest: &PackageJson| {
            let optional = manifest.optional_dependencies.values().map(String::as_str);
            let mut specs = manifest
                .all_dependencies()
                .map(|(_, spec)| spec)
                .chain(optional);
            !manifest.dependencies_meta_injected().is_empty()
                || specs.any(|spec| spec.starts_with("file:"))
        };
        let copies = self.injected_projects.is_some_and(|injected| {
            injected.all || resolved.iter().any(|(_, manifest)| asks(manifest))
        });
        if !copies {
            return Vec::new();
        }
        let paths = members.iter().map(|(_, member)| &member.importer);
        paths
            .filter(|path| resolved.iter().all(|(known, _)| known != *path))
            .filter_map(|path| {
                let manifest = self.project_root.join(path).join("package.json");
                Some((path.clone(), PackageJson::from_path(&manifest).ok()?))
            })
            .collect()
    }

    /// `spec`, with `link:` or `file:` in front when it is a bare path.
    pub(crate) fn with_path_protocol(&self, spec: String) -> String {
        if !aube_util::pkg::is_path_spec(&spec) || aube_lockfile::parse_git_spec(&spec).is_some() {
            return spec;
        }
        aube_util::pkg::path_protocol(&spec, self.linked_paths).to_string() + &spec
    }

    /// Resolve each project against its own lockfile, where `locked`, all of them in one
    /// graph, has a package version with different dependencies in two. One resolution
    /// holds one set for a version, so it would move a project to what another one locked.
    async fn resolve_projects_alone(
        &mut self,
        projects: &[(String, PackageJson)],
        locked: &LockfileGraph,
        workspace: driver::Workspace<'_>,
    ) -> Result<LockfileGraph, Error> {
        let mut together: Option<ProjectFold> = None;
        for project in projects {
            let own = locked.project(&project.0);
            let project = std::slice::from_ref(project);
            let graph = driver::ResolveDriver::new(self, project, own.as_ref(), workspace)
                .run()
                .await?;
            match &mut together {
                None => together = Some(ProjectFold::onto(graph)),
                Some(together) => together.add(graph),
            }
        }
        Ok(together.map(ProjectFold::finish).unwrap_or_default())
    }

    /// Is `(name, range)` safe to speculatively prefetch against the
    /// registry?
    ///
    /// Returns false for any spec that won't go through the configured
    /// registry at all — workspace/catalog/npm-alias/jsr ranges, one that
    /// names another registry, local (`file:`/`link:`/`git:`) specifiers,
    /// and bare ranges that match a workspace package. Also false for any
    /// name that `pnpm.overrides` targets, wherever, since the override may
    /// rewrite the spec into one of the above and we can't cheaply tell
    /// ahead of time.
    fn is_prefetchable(&self, name: &str, range: &str, members: &Members) -> bool {
        let workspace_hit = (self.member_pick == MemberPick::Member || self.prefer_members)
            && members.get(name).is_some_and(|member| {
                self.links_plain_range(member) && version_satisfies(&member.version, range)
            });
        !range.contains(':')
            && !is_non_registry_specifier(range)
            && !self.override_rules.iter().any(|it| it.target.names(name))
            && !workspace_hit
    }

    /// Whether a plain range that `member` meets links it.
    pub(crate) fn links_plain_range(&self, member: &Member) -> bool {
        self.plain_ranges.link(member.is_root)
    }

    /// Whether an override decides `name`, for which the project at `path` asks
    /// for `spec`, in the workspace of `members`.
    pub fn override_decides(
        &self,
        members: &Members,
        path: &str,
        manifest: &PackageJson,
        name: &str,
        spec: &str,
    ) -> bool {
        let project = [(path.to_string(), manifest.clone())];
        let mut blocks = self.project_blocks(&project, members);
        let blocks = blocks.remove(path).unwrap_or_default();
        self.override_of((path, manifest), &blocks, name, spec)
            .is_some()
    }

    /// The override that decides `name`, for which `project` asks for `spec` with
    /// `blocks` in force there.
    pub(crate) fn override_of(
        &self,
        (path, manifest): (&str, &PackageJson),
        blocks: &Blocks,
        name: &str,
        spec: &str,
    ) -> Option<&str> {
        if !self.overrides_projects {
            return None;
        }
        let catalog = self.resolve_catalog_spec(name, spec).ok().flatten();
        let range = catalog.as_ref().map_or(spec, |(_, range)| range);
        let importer = aube_lockfile::project_ident(path, manifest, self.override_selection);
        let parents = importer.as_slice();
        let above = Above { parents, blocks };
        let sections = [
            Section::Optional,
            Section::Prod,
            Section::Dev,
            Section::Peer,
        ];
        let section = manifest.first_with(name, sections);
        let declared = Declared::new(name, spec, section).with_range(range);
        self.override_selection
            .pick(&self.override_rules, declared, above)
    }

    pub(crate) fn overrides_in_effect(&self) -> Overrides<'_> {
        Overrides {
            rules: &self.override_rules,
            selection: self.override_selection,
            root: &self.project_root,
        }
    }

    /// What pnpm records as the specifier of a dependency of the project at
    /// `importer` that an override gave `range`.
    pub(crate) fn override_specifier(&self, range: &str, importer: &str) -> String {
        match self.override_selection.starts_at_root(range) {
            true => importer_specifier(range, importer),
            false => range.to_string(),
        }
    }

    fn linked_manifest_reader(&self) -> &(dyn Fn(&Path) -> Option<PackageJson> + Sync) {
        self.linked_manifest_reader
            .as_deref()
            .unwrap_or(&|path| PackageJson::from_path(path).ok())
    }

    /// The nested overrides in force in each of `projects`, a linked directory
    /// among them. An update hands over the projects it resolves, so the rest of
    /// the workspace is read.
    pub(crate) fn project_blocks(
        &self,
        projects: &[(String, PackageJson)],
        members: &Members,
    ) -> BTreeMap<String, Blocks> {
        if self.override_rules.iter().all(|rule| rule.block.is_empty()) {
            return BTreeMap::new();
        }
        let members: BTreeSet<&String> = members.iter().map(|(_, it)| &it.importer).collect();
        // A linked directory is no member, which a range could stand for.
        let mut manifests: Vec<_> = projects
            .iter()
            .filter(|(path, _)| !self.linked_directories.contains(path) || members.contains(path))
            .cloned()
            .collect();
        for path in members {
            if manifests.iter().any(|(known, _)| known == path) {
                continue;
            }
            let manifest = self.project_root.join(path).join("package.json");
            if let Ok(manifest) = PackageJson::from_path(&manifest) {
                manifests.push((path.clone(), manifest));
            }
        }
        let projects = aube_lockfile::Projects {
            root: &self.project_root,
            manifests: &manifests,
            read: self.linked_manifest_reader(),
        };
        aube_lockfile::project_blocks(
            &self.override_rules,
            self.override_selection,
            projects,
            self.section_precedence,
        )
    }

    /// The overrides as a lockfile records them.
    pub(crate) fn recorded_overrides(&self) -> OverrideMap {
        aube_lockfile::overrides_with_catalogs(&self.overrides, &self.catalogs)
    }

    /// Build the final `LockfileGraph` from accumulated resolver state.
    ///
    /// Runs the catalog-pick materialization, temporarily hoists
    /// auto-installed peers when `auto_install_peers` is on, applies
    /// peer-context suffixes, then strips the hoisted importer entries
    /// again. Returns the post-peer-context graph ready for lockfile
    /// emission, with `importers` mirroring the manifests.
    #[allow(clippy::too_many_arguments)]
    fn finalize_resolved_graph(
        &self,
        importers: BTreeMap<String, Vec<DirectDep>>,
        resolved: BTreeMap<String, LockedPackage>,
        resolved_versions: &FxHashMap<String, Vec<String>>,
        resolved_times: BTreeMap<String, String>,
        skipped_optional_dependencies: BTreeMap<String, BTreeMap<String, String>>,
        catalog_picks: BTreeMap<String, BTreeMap<String, String>>,
        importer_member_links: &ImporterMemberLinks,
        copies: Option<&ProjectCopies<'_>>,
        picked_peers: &PickedPeers,
        registries_in_keys: bool,
        existing: Option<&LockfileGraph>,
        judged: &JudgedFinds<'_>,
    ) -> Result<LockfileGraph, Error> {
        let registries = self.client.named_registries();
        let by_address = aube_lockfile::keys_go_by_address(registries_in_keys);
        let resolved_catalogs =
            catalog::materialize_catalog_picks(catalog_picks, resolved_versions, |name, spec| {
                let named = self.named_request(name, spec, by_address);
                named.unwrap_or_else(|| (self.plain_package(name, by_address), spec.to_string()))
            });
        let mut canonical = LockfileGraph {
            importers,
            packages: resolved,
            unlinked_members: Default::default(),
            nested_peers: Default::default(),
            settings: aube_lockfile::LockfileSettings {
                auto_install_peers: self.auto_install_peers,
                exclude_links_from_lockfile: self.exclude_links_from_lockfile,
                dedupe_peers: self.dedupe_peers,
                peers_suffix_max_length: self.peers_suffix_max_length as u64,
                // Tarball-URL recording is a lockfile-writer concern; the
                // resolver never populates URLs itself. Install flips this
                // on after the graph is built when the setting is active.
                lockfile_include_tarball_url: false,
                ..self.recorded_settings.clone()
            },
            // Stamp the pnpm-canonical override values into the output graph so
            // the writer and the next install's drift check see the same shape.
            overrides: self.recorded_overrides(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.clone(),
            times: resolved_times,
            skipped_optional_dependencies,
            recorded_projects: BTreeMap::new(),
            npm_tree: BTreeMap::new(),
            npm_header: aube_lockfile::NpmHeader {
                package_extensions_hash: (self.dependency_policy.recorded_extensions.as_ref())
                    .and_then(|rules| rules.hash())
                    .map(str::to_string),
                ..Default::default()
            },
            kept_npm_copies: BTreeMap::new(),
            bun_file: Default::default(),
            catalogs: resolved_catalogs,
            // Resolver output is format-agnostic; the bun writer layer
            // defaults `configVersion` to 1 when emitting a fresh
            // lockfile.
            bun_config_version: None,
            bun_lockfile_version: None,
            // Fresh resolves don't carry over unknown blocks; the
            // install-side merge (`overlay_metadata_from`) copies
            // them back from the prior lockfile when round-tripping.
            patched_dependencies: BTreeMap::new(),
            patched_dependency_hashes: self.patch_hashes.clone(),
            stacked_patches: BTreeMap::new(),
            unlocked_resolutions: Vec::new(),
            trusted_dependencies: None,
            runtimes: BTreeMap::new(),
            extra_fields: BTreeMap::new(),
            workspace_extra_fields: BTreeMap::new(),
            // `resolve_workspace` fills it in from the manifests.
            required_peers: BTreeMap::new(),
            // pnpm config checksums are an install-flow concern, stamped
            // onto the graph just before a pnpm-lock.yaml is written.
            // A fresh resolve leaves them unset.
            package_extensions_checksum: None,
            pnpmfile_checksum: None,
            registries_in_keys,
            is_unfinished: false,
        };
        // Before the peers bind, so that the tree is what the lockfile can say.
        if !canonical.names_registries() {
            canonical.merge_registries();
        }
        let before = existing.or(self.recorded_lockfile.as_deref());
        let renames = canonical.tell_aliases_apart_beside(before);
        let picked_peers = &follow_renames(picked_peers, &renames);
        if let Some(existing) = existing.filter(|_| !self.lockfile_per_project) {
            canonical.keep_tree(existing, judged, |package, name| {
                let above = [(package.name.clone(), package.version.clone())];
                let mut unlocked = self.unlocked.values();
                let is_peer = !package.is_own_dependency(name);
                !package.ships(name)
                    && (is_peer && self.peers_unlocked
                        || unlocked.any(|unlocked| unlocked(name, &[]) || unlocked(name, &above)))
            });
        }

        let peer_options = self.peer_options();

        // Second pass: temporarily hoist every auto-installed peer to its
        // importer's direct deps so the peer-context pass below resolves
        // direct deps' peers from the importer scope — the same view
        // pnpm's `auto-install-peers=true` resolution has. The additions
        // are stripped again after `apply_peer_contexts`: pnpm keeps
        // auto-installed peers in the resolved graph/snapshots but never
        // writes them as importer specifiers or links them at the top
        // level of `node_modules/`. Skipped entirely when the setting is
        // off — matches pnpm, which leaves the importer's `dependencies`
        // untouched in that mode.
        //
        // Over the whole workspace even with a lockfile per project: a peer is
        // installed for the first project that misses it, and the rest take it
        // from the graph.
        let recorded = self.recorded_peers(existing);
        let recorded = recorded.map(|recorded| recorded.beside(picked_peers));
        let recorded = recorded.as_ref();
        let picked = hoist_picked_peers(&mut canonical, picked_peers);
        let (hoisted, auto_installed_peers) = if self.auto_install_peers {
            hoist_required_peers(canonical, picked, &peer_options)
        } else {
            (canonical, picked)
        };

        // Third pass: compute peer-context suffixes for every reachable
        // package. See `apply_peer_contexts` for the details.
        let _diag_peer =
            aube_util::diag::Span::new(aube_util::diag::Category::Resolver, "peer_context_apply");
        let mut member_links = BTreeMap::new();
        let mut bind_peers = |mut graph: LockfileGraph| {
            let mut auto_installed_peers = auto_installed_peers.clone();
            let own_peers = crate::peer_context::take_own_peers(
                &mut graph,
                &auto_installed_peers,
                &peer_options,
            );
            // Gated as pnpm gates it (`hoistPeers`): either setting asks for it.
            let mut hoisted = if self.auto_install_peers || self.dedupe_peer_dependents {
                hoist_missing_peers(
                    graph,
                    &mut auto_installed_peers,
                    &own_peers,
                    recorded,
                    &peer_options,
                )
            } else {
                graph
            };
            member_links.extend(link_workspace_members(&mut hoisted, importer_member_links));
            let mut contextualized = crate::peer_context::apply_hoisted_peer_contexts(
                hoisted,
                &auto_installed_peers,
                recorded,
                &peer_options,
                copies,
            );
            crate::remove_auto_installed_peers(&mut contextualized, &auto_installed_peers);
            crate::peer_context::restore_own_peers(&mut contextualized, &own_peers);
            contextualized
        };
        let mut contextualized = if aube_util::engine_context().legacy_peer_deps {
            // Nothing to bind. What the passes below also do is leave out a package
            // nothing reaches, and lead a project to a member rather than to the
            // registry's copy of the same version.
            let mut graph = hoisted;
            member_links = link_workspace_members(&mut graph, importer_member_links);
            graph.retain_reached();
            graph
        } else if self.lockfile_per_project {
            let mut unlinked = self.unlinked_in_projects(&hoisted, existing);
            hoisted.map_projects(|mut project| {
                let importer = project.importers.keys().next();
                let unlinked = importer.and_then(|importer| unlinked.remove(importer));
                project.packages.extend(unlinked.into_iter().flatten());
                bind_peers(project)
            })
        } else {
            bind_peers(hoisted)
        };
        contextualized.tell_aliases_apart();
        unlink_workspace_members(&mut contextualized, &member_links);
        drop(_diag_peer);
        tracing::debug!(
            "peer-context pass produced {} contextualized packages",
            contextualized.packages.len()
        );

        // A package keeps the address of its archive where the lockfile can't tell
        // by its key which registry has it: from a named registry in the lockfile of
        // an older pnpm, and from outside the configured registry in any.
        if !registries.is_empty() {
            for pkg in contextualized.packages.values_mut() {
                if pkg.local_source.is_some() {
                    continue;
                }
                let named = pkg.named_registry().and_then(|it| registries.get(it));
                if let Some(registry) = named
                    && pkg.tarball_url.is_none()
                {
                    let address = registry.address_of(pkg.registry_name(), &pkg.version);
                    pkg.tarball_url = Some(address);
                }
                pkg.force_tarball_url |= named.is_some()
                    || self
                        .client
                        .is_pinned_elsewhere(pkg.registry_name(), pkg.tarball_url.as_deref());
            }
        }

        Ok(contextualized)
    }

    /// Project -> the packages of `graph` that nothing depends on and that its own lockfile
    /// has: until the peer pass, a peer that only the lockfile still has is one of them.
    fn unlinked_in_projects(
        &self,
        graph: &LockfileGraph,
        existing: Option<&LockfileGraph>,
    ) -> BTreeMap<String, Vec<(String, LockedPackage)>> {
        let mut of_projects = BTreeMap::new();
        let reached = graph.reached_keys();
        let packages = graph.packages.iter();
        let unlinked: Vec<_> = packages
            .filter(|(key, _)| !reached.contains(*key))
            .collect();
        let Some(locked) = existing.or(self.recorded_lockfile.as_deref()) else {
            return of_projects;
        };
        if unlinked.is_empty() {
            return of_projects;
        }
        for importer in graph.importers.keys() {
            let own = locked.project(importer).unwrap_or_default();
            let own: FxHashSet<_> = own
                .packages
                .values()
                .map(|it| (it.name.as_str(), it.version_in_key()))
                .collect();
            let unlinked = unlinked.iter().copied();
            let kept =
                unlinked.filter(|(_, it)| own.contains(&(it.name.as_str(), it.version_in_key())));
            let kept = kept.map(|(key, it)| (key.clone(), it.clone())).collect();
            of_projects.insert(importer.clone(), kept);
        }
        of_projects
    }
}

/// Importer -> dependency name -> (member directory, member version), for each
/// importer dependency the resolver bound to a workspace member.
pub(crate) type ImporterMemberLinks = BTreeMap<String, BTreeMap<String, (String, String)>>;

/// A workspace member is an importer, not a package, so an importer's
/// dependency on one (`name@version`) has no graph entry. The peer pass then
/// found nothing to link for a registry package whose peer the member
/// satisfies, and that package could not load it. pnpm links it
/// (`react: link:packages/react`). For the pass, each such dependency points at
/// the linked package the member is. Returns `link key -> name@version`.
pub(crate) fn link_workspace_members(
    graph: &mut LockfileGraph,
    importer_member_links: &ImporterMemberLinks,
) -> BTreeMap<String, String> {
    let LockfileGraph {
        importers,
        packages,
        ..
    } = graph;
    let mut links = BTreeMap::new();
    for (importer, dep) in importers
        .iter_mut()
        .flat_map(|(importer, deps)| deps.iter_mut().map(move |dep| (importer, dep)))
    {
        let Some((dir, version)) = importer_member_links
            .get(importer)
            .and_then(|deps| deps.get(&dep.name))
        else {
            continue;
        };
        if dep.dep_path != format!("{}@{version}", dep.name) {
            continue;
        }
        let local = LocalSource::Link(dir.into());
        let key = local.dep_path(&dep.name);
        packages
            .entry(key.clone())
            .or_insert_with(|| LockedPackage {
                name: dep.name.clone(),
                version: version.clone(),
                dep_path: key.clone(),
                local_source: Some(local),
                ..Default::default()
            });
        links.insert(key.clone(), dep.dep_path.clone());
        dep.dep_path = key;
    }
    links
}

/// What [`link_workspace_members`] links in a graph read from a lockfile whose
/// reader leaves an importer's dependency on a member without a package (yarn's).
/// The members are the graph's own importers, under `project_dir`.
pub(crate) fn lockfile_member_links(
    graph: &LockfileGraph,
    project_dir: &Path,
    wanted: impl Fn(&str) -> bool,
) -> ImporterMemberLinks {
    let mut members: Option<BTreeMap<String, String>> = None;
    let mut importer_member_links = ImporterMemberLinks::new();
    for (importer, deps) in &graph.importers {
        for dep in deps.iter().filter(|dep| wanted(&dep.name)) {
            let Some(version) = dep
                .dep_path
                .strip_prefix(dep.name.as_str())
                .and_then(|rest| rest.strip_prefix('@'))
                .filter(|_| !graph.packages.contains_key(&dep.dep_path))
            else {
                continue;
            };
            let members = members.get_or_insert_with(|| {
                let dirs = graph.importers.keys().filter(|dir| *dir != ".");
                dirs.filter_map(|dir| {
                    let path = project_dir.join(dir).join("package.json");
                    let manifest = aube_manifest::PackageJson::from_path(&path).ok()?;
                    Some((manifest.name?, dir.replace('\\', "/")))
                })
                .collect()
            });
            if let Some(dir) = members.get(&dep.name) {
                importer_member_links
                    .entry(importer.clone())
                    .or_default()
                    .insert(dep.name.clone(), (dir.clone(), version.to_string()));
            }
        }
    }
    importer_member_links
}

/// Undoes [`link_workspace_members`] for the importers, which the workspace
/// linker links itself, and drops each linked member nothing else reaches.
///
/// An importer's `name@version` is read as the member only while no package has that
/// name and version. When a registry package does, because something else depends on
/// the registry copy at the member's own version, the importer keeps its link, or it
/// would load the registry copy. That goes for a copy whose key names its peers too:
/// `package-lock.json` leaves those out.
pub(crate) fn unlink_workspace_members(
    graph: &mut LockfileGraph,
    links: &BTreeMap<String, String>,
) {
    if links.is_empty() {
        return;
    }
    let LockfileGraph {
        importers,
        packages,
        ..
    } = graph;
    let copies: BTreeSet<&str> = packages.keys().map(|key| without_peers(key)).collect();
    for dep in importers.values_mut().flatten() {
        if let Some(original) = links.get(&dep.dep_path)
            && !copies.contains(original.as_str())
        {
            dep.dep_path = original.clone();
        }
    }
    let reached: std::collections::BTreeSet<String> = packages
        .values()
        .flat_map(|pkg| pkg.dependencies.iter())
        .map(|(name, tail)| format!("{name}@{tail}"))
        .chain(importers.values().flatten().map(|dep| dep.dep_path.clone()))
        .collect();
    for key in links.keys() {
        if !reached.contains(key) {
            packages.remove(key);
        }
    }
}
