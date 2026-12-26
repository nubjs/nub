mod driver;
mod fetch;
mod seed;
pub(crate) mod vulnerable;

use crate::local_source::{importer_specifier, is_non_registry_specifier};
use crate::peer_context::ProjectCopies;
use crate::semver_util::version_satisfies;
use crate::{
    Error, FxHashMap, PeerContextOptions, ReadPackageHook, Resolver, catalog,
    hoist_auto_installed_peers,
};
use aube_lockfile::{
    DirectDep, LocalSource, LockedPackage, LockfileGraph, ProjectFold, SectionPrecedence,
    without_peers,
};
use aube_manifest::PackageJson;
use aube_registry::VersionMetadata;
use aube_util::PeerHoisting;
use aube_util::overrides::{Above, Blocks, OverrideMap};
use aube_util::pkg::MemberPick;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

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
            auto_install_peers: self.auto_install_peers,
            optional_peer_replaces_dependency: self.optional_peer_replaces_dependency(),
            parent_replaces_dependency: false,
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
        self.resolve_workspace(
            &[(".".to_string(), manifest.clone())],
            existing,
            &HashMap::new(),
        )
        .await
    }

    /// Resolve all dependencies for a workspace (multiple importers).
    ///
    /// `manifests` is a list of (importer_path, PackageJson) — e.g. (".", root), ("packages/app", app).
    /// `workspace_packages` maps package name → version. Used both for
    /// explicit `workspace:` protocol resolution and for a bare semver range
    /// that a member meets, where [`Self::with_plain_ranges`] links those.
    pub async fn resolve_workspace(
        &mut self,
        manifests: &[(String, PackageJson)],
        existing: Option<&LockfileGraph>,
        workspace_packages: &HashMap<String, String>,
    ) -> Result<LockfileGraph, Error> {
        // The `file:` directories found below are linked where they are
        // declared, so only the caller's importers are members.
        self.workspace_members = self
            .workspace_member_importers
            .iter()
            .map(|(name, path)| (name.clone(), path.clone()))
            .chain(
                manifests
                    .iter()
                    .filter_map(|(path, manifest)| Some((manifest.name.clone()?, path.clone()))),
            )
            .filter(|(_, path)| path != ".")
            .collect();
        let with_linked;
        let manifests = if self.npm_links {
            let found = crate::npm_linked_directories(
                &self.project_root,
                manifests,
                &self.workspace_members,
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
        // Run `readPackage` over each importer's own manifest before
        // seeding, matching pnpm — which fires the hook on workspace
        // project manifests, not just resolved registry packages. This
        // lets a pnpmfile rewrite an importer's own `dependencies` /
        // `devDependencies` / `optionalDependencies` / `peerDependencies`
        // (e.g. local `link:` wiring of monorepo packages) before the
        // resolver walks them. The registry-package hook still runs in
        // the BFS loop, so a dep *added* by the importer hook is itself
        // hooked when resolved, just like pnpm.
        let hooked_manifests = if let Some(hook) = self.read_package_hook.as_deref_mut() {
            let mut owned = manifests.to_vec();
            apply_read_package_to_importers(hook, &mut owned).await?;
            Some(owned)
        } else {
            None
        };
        let manifests = hooked_manifests.as_deref().unwrap_or(manifests);
        let respelled = existing.and_then(|it| crate::named_registry::by_address(it, &self.client));
        let existing = respelled.as_ref().or(existing);
        let others = self.projects_to_copy(manifests).await?;
        let with_others;
        let around = if others.is_empty() {
            manifests
        } else {
            with_others = [manifests, &others].concat();
            &with_others
        };
        let workspace = driver::Workspace {
            manifests: around,
            locked: existing,
            packages: workspace_packages,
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
    async fn projects_to_copy(
        &mut self,
        resolved: &[(String, PackageJson)],
    ) -> Result<Vec<(String, PackageJson)>, Error> {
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
            return Ok(Vec::new());
        }
        let mut others: Vec<_> = self
            .workspace_member_importers
            .values()
            .filter(|path| resolved.iter().all(|(known, _)| known != *path))
            .filter_map(|path| {
                let manifest = self.project_root.join(path).join("package.json");
                Some((path.clone(), PackageJson::from_path(&manifest).ok()?))
            })
            .collect();
        if let Some(hook) = self.read_package_hook.as_deref_mut() {
            apply_read_package_to_importers(hook, &mut others).await?;
        }
        Ok(others)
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
    fn is_prefetchable(
        &self,
        name: &str,
        range: &str,
        workspace_packages: &HashMap<String, String>,
    ) -> bool {
        let workspace_hit = (self.member_pick == MemberPick::Member || self.prefer_members)
            && self.links_plain_range(name)
            && workspace_packages
                .get(name)
                .is_some_and(|ws_v| version_satisfies(ws_v, range));
        !range.contains(':')
            && !is_non_registry_specifier(range)
            && !self.override_rules.iter().any(|it| it.target.name == name)
            && !workspace_hit
    }

    /// Whether a plain range that the project `name` meets links it.
    pub(crate) fn links_plain_range(&self, name: &str) -> bool {
        // The root is often named as the package that the workspace is for.
        let root = self.workspace_root_name.as_deref() == Some(name)
            && !self.workspace_members.contains_key(name);
        self.plain_ranges.link(root)
    }

    /// Whether an override decides `name`, for which the project at `path` asks
    /// for `spec`.
    pub fn override_decides(
        &self,
        path: &str,
        manifest: &PackageJson,
        name: &str,
        spec: &str,
    ) -> bool {
        let mut blocks = self.project_blocks(&[(path.to_string(), manifest.clone())]);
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
        let catalog = self.resolve_catalog_spec(name, spec).ok().flatten();
        let range = catalog.as_ref().map_or(spec, |(_, range)| range);
        let importer = aube_lockfile::project_ident(path, manifest, self.override_selection);
        let parents = importer.as_slice();
        let above = Above { parents, blocks };
        self.override_selection
            .pick(&self.override_rules, name, spec, range, above)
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
    ) -> BTreeMap<String, Blocks> {
        if self.override_rules.iter().all(|rule| rule.block.is_empty()) {
            return BTreeMap::new();
        }
        let members: BTreeSet<&String> = self.workspace_members.values().collect();
        // A linked directory is no member, which a range could stand for.
        let mut manifests: Vec<_> = projects
            .iter()
            .filter(|(path, _)| !self.linked_directories.contains(path) || members.contains(path))
            .cloned()
            .collect();
        for path in self.workspace_member_importers.values() {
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

    /// The overrides a lockfile records: pnpm stores catalog-expanded values in
    /// its header, not the raw `catalog:` references. Every valid selector is
    /// resolved, so even an override that matched nothing in this graph is
    /// serialized in the same canonical form. Invalid or missing catalog
    /// references stay raw; a matching task reports the catalog diagnostic
    /// during resolve.
    pub(crate) fn recorded_overrides(&self) -> OverrideMap {
        let mut recorded = self.overrides.clone();
        for rule in &self.override_rules {
            let Some(catalog_name) = rule
                .replacement
                .as_deref()
                .and_then(|value| value.strip_prefix("catalog:"))
                .map(|name| if name.is_empty() { "default" } else { name })
            else {
                continue;
            };
            let Some(real_range) = self
                .catalogs
                .get(catalog_name)
                .and_then(|catalog| catalog.get(&rule.target.name))
                .filter(|range| !aube_util::pkg::is_catalog_spec(range))
            else {
                continue;
            };
            recorded.insert(rule.raw_key.clone(), real_range.clone());
        }
        recorded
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
        registries_in_keys: bool,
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
            recorded_declarations: BTreeMap::new(),
            npm_tree: BTreeMap::new(),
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
        };
        // Before the peers bind, so that the tree is what the lockfile can say.
        if !canonical.names_registries() {
            canonical.merge_registries();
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
        let (hoisted, auto_installed_peers) = if self.auto_install_peers {
            hoist_auto_installed_peers(canonical, &peer_options)
        } else {
            (canonical, crate::AutoInstalledPeers::new())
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
                crate::hoist_missing_peers(graph, &mut auto_installed_peers, &peer_options)
            } else {
                graph
            };
            member_links.extend(link_workspace_members(&mut hoisted, importer_member_links));
            let mut contextualized = crate::peer_context::apply_hoisted_peer_contexts(
                hoisted,
                &auto_installed_peers,
                &peer_options,
                copies,
            );
            crate::remove_auto_installed_peers(&mut contextualized, &auto_installed_peers);
            crate::peer_context::restore_own_peers(&mut contextualized, &own_peers);
            contextualized
        };
        let mut contextualized = if self.lockfile_per_project {
            hoisted.map_projects(bind_peers)
        } else {
            bind_peers(hoisted)
        };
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

/// Apply the project's `readPackage` hook to each importer manifest in
/// place. Mirrors pnpm, which fires the hook on workspace-project
/// manifests, not just resolved registry packages. Honored edits are the
/// dependency maps (`dependencies`, `devDependencies`,
/// `optionalDependencies`, `peerDependencies`, and `peerDependenciesMeta`);
/// identity (`name`/`version`) edits are ignored — and, like the
/// registry-package path in the BFS loop, an identity rewrite emits a
/// `WARN_AUBE_HOOK_IDENTITY_REWRITTEN` warning so the discarded edit isn't
/// silent.
pub async fn apply_read_package_to_importers(
    hook: &mut dyn ReadPackageHook,
    manifests: &mut [(String, PackageJson)],
) -> Result<(), Error> {
    for (importer_path, manifest) in manifests.iter_mut() {
        let input = importer_to_version_metadata(manifest, importer_path)?;
        // Capture the (possibly synthesized) identity we hand the hook so an
        // attempted rewrite can be reported rather than dropped silently.
        let before_name = input.name.clone();
        let before_version = input.version.clone();
        let after = hook.read_package(input).await.map_err(|e| {
            Error::Registry(
                importer_label(importer_path, manifest),
                format!("readPackage hook: {e}"),
            )
        })?;
        if after.name != before_name || after.version != before_version {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_HOOK_IDENTITY_REWRITTEN,
                "[pnpmfile] readPackage rewrote importer {}@{} identity to {}@{}; \
                         aube ignores identity edits",
                before_name,
                before_version,
                after.name,
                after.version,
            );
        }
        apply_version_metadata_to_importer(manifest, after);
    }
    Ok(())
}

/// Build the `readPackage` hook input for an importer manifest. The hook
/// wire is [`VersionMetadata`] (the same shape the resolver hands the hook
/// for registry packages), so the manifest is round-tripped through JSON.
/// `name`/`version` are required by `VersionMetadata` yet optional on a
/// manifest (workspace roots routinely omit both) — inject inert defaults
/// so the conversion can't fail on a nameless root.
fn importer_to_version_metadata(
    manifest: &PackageJson,
    importer_path: &str,
) -> Result<VersionMetadata, Error> {
    let mut value = serde_json::to_value(manifest).map_err(|e| {
        Error::Registry(
            importer_path.to_string(),
            format!("readPackage hook: failed to serialize importer manifest: {e}"),
        )
    })?;
    if !value.get("name").is_some_and(serde_json::Value::is_string) {
        value["name"] = serde_json::Value::String(String::new());
    }
    if !value
        .get("version")
        .is_some_and(serde_json::Value::is_string)
    {
        value["version"] = serde_json::Value::String("0.0.0".to_string());
    }
    serde_json::from_value(value).map_err(|e| {
        Error::Registry(
            importer_path.to_string(),
            format!("readPackage hook: failed to build hook input from importer manifest: {e}"),
        )
    })
}

/// Copy the honored dependency-map edits from the hook's returned manifest
/// back onto the importer. Identity and registry-only fields are ignored.
fn apply_version_metadata_to_importer(manifest: &mut PackageJson, after: VersionMetadata) {
    manifest.dependencies = after.dependencies;
    manifest.dev_dependencies = after.dev_dependencies;
    manifest.optional_dependencies = after.optional_dependencies;
    manifest.peer_dependencies = after.peer_dependencies;
    // `peerDependenciesMeta` has no typed slot on `PackageJson`; it lives
    // in the flattened `extra` map. Reflect hook edits there so downstream
    // peer handling sees them, and drop the key when the hook cleared it so
    // a removal round-trips.
    if after.peer_dependencies_meta.is_empty() {
        manifest.extra.remove("peerDependenciesMeta");
    } else if let Ok(v) = serde_json::to_value(&after.peer_dependencies_meta) {
        manifest.extra.insert("peerDependenciesMeta".to_string(), v);
    }
}

/// Human-readable label for an importer in hook error messages: its
/// package name when present, else the importer path (`.` for the root).
fn importer_label(importer_path: &str, manifest: &PackageJson) -> String {
    match manifest.name.as_deref() {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => importer_path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;

    /// Minimal in-process `readPackage` hook driven by a closure, so the
    /// importer-hook plumbing can be exercised without spawning a `node`
    /// child (the real host).
    struct MockHook<F>(F);

    impl<F> ReadPackageHook for MockHook<F>
    where
        F: FnMut(VersionMetadata) -> Result<VersionMetadata, String> + Send,
    {
        fn read_package<'a>(
            &'a mut self,
            pkg: VersionMetadata,
        ) -> Pin<Box<dyn Future<Output = Result<VersionMetadata, String>> + Send + 'a>> {
            let out = (self.0)(pkg);
            Box::pin(async move { out })
        }
    }

    fn manifest(name: Option<&str>) -> PackageJson {
        PackageJson {
            name: name.map(str::to_string),
            ..PackageJson::default()
        }
    }

    #[tokio::test]
    async fn applies_hook_edits_to_importer_self_manifest() {
        let mut manifests = vec![(".".to_string(), manifest(Some("root-pkg")))];
        let mut hook = MockHook(|mut pkg: VersionMetadata| {
            if pkg.name == "root-pkg" {
                pkg.dependencies
                    .insert("is-odd".to_string(), "3.0.1".to_string());
            }
            Ok(pkg)
        });
        apply_read_package_to_importers(&mut hook, &mut manifests)
            .await
            .unwrap();
        assert_eq!(
            manifests[0]
                .1
                .dependencies
                .get("is-odd")
                .map(String::as_str),
            Some("3.0.1")
        );
    }

    #[tokio::test]
    async fn applies_hook_per_importer_in_a_workspace() {
        // Each workspace member's own manifest is hooked independently —
        // the rewrite is keyed on the package name the hook is called with.
        let mut manifests = vec![
            (".".to_string(), manifest(Some("root"))),
            ("packages/app".to_string(), manifest(Some("app"))),
            ("packages/lib".to_string(), manifest(Some("lib"))),
        ];
        let mut hook = MockHook(|mut pkg: VersionMetadata| {
            // Only `app` links a local dep; the others are untouched.
            if pkg.name == "app" {
                pkg.dependencies
                    .insert("@scope/lib".to_string(), "link:../lib".to_string());
            }
            Ok(pkg)
        });
        apply_read_package_to_importers(&mut hook, &mut manifests)
            .await
            .unwrap();
        assert_eq!(
            manifests[1]
                .1
                .dependencies
                .get("@scope/lib")
                .map(String::as_str),
            Some("link:../lib")
        );
        assert!(manifests[0].1.dependencies.is_empty());
        assert!(manifests[2].1.dependencies.is_empty());
    }

    #[tokio::test]
    async fn nameless_root_is_still_passed_to_hook() {
        // Workspace roots routinely omit `name`/`version`; the hook must
        // still see (and be able to mutate) the manifest.
        let mut manifests = vec![(".".to_string(), manifest(None))];
        let mut hook = MockHook(|mut pkg: VersionMetadata| {
            pkg.dependencies
                .insert("marker".to_string(), "1.0.0".to_string());
            Ok(pkg)
        });
        apply_read_package_to_importers(&mut hook, &mut manifests)
            .await
            .unwrap();
        assert!(manifests[0].1.dependencies.contains_key("marker"));
    }

    #[tokio::test]
    async fn hook_error_surfaces_as_registry_error() {
        let mut manifests = vec![(".".to_string(), manifest(Some("x")))];
        let mut hook = MockHook(|_pkg: VersionMetadata| Err("boom".to_string()));
        let err = apply_read_package_to_importers(&mut hook, &mut manifests)
            .await
            .unwrap_err();
        match err {
            Error::Registry(name, msg) => {
                assert_eq!(name, "x");
                assert!(msg.contains("readPackage hook"), "got: {msg}");
                assert!(msg.contains("boom"), "got: {msg}");
            }
            other => panic!("expected Registry error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn importer_identity_rewrite_is_ignored_but_deps_apply() {
        // A hook that rewrites the importer's identity (name/version) while
        // also editing deps: the identity edit is discarded (and warned
        // about, mirroring the registry path), but the dep edit still lands.
        let mut manifests = vec![(".".to_string(), manifest(Some("orig")))];
        let mut hook = MockHook(|mut pkg: VersionMetadata| {
            pkg.name = format!("{}-local", pkg.name);
            pkg.version = "9.9.9".to_string();
            pkg.dependencies
                .insert("is-odd".to_string(), "3.0.1".to_string());
            Ok(pkg)
        });
        apply_read_package_to_importers(&mut hook, &mut manifests)
            .await
            .unwrap();
        // Identity rewrite is ignored — the importer keeps its own name.
        assert_eq!(manifests[0].1.name.as_deref(), Some("orig"));
        // The dependency edit is still honored.
        assert_eq!(
            manifests[0]
                .1
                .dependencies
                .get("is-odd")
                .map(String::as_str),
            Some("3.0.1")
        );
    }

    #[test]
    fn importer_to_version_metadata_injects_defaults_for_nameless_root() {
        let vm = importer_to_version_metadata(&manifest(None), ".").unwrap();
        assert_eq!(vm.name, "");
        assert_eq!(vm.version, "0.0.0");
    }

    #[test]
    fn importer_to_version_metadata_carries_all_dep_maps() {
        let mut m = manifest(Some("p"));
        m.dependencies.insert("a".into(), "1.0.0".into());
        m.dev_dependencies.insert("b".into(), "^2".into());
        m.optional_dependencies.insert("c".into(), "*".into());
        m.peer_dependencies.insert("d".into(), ">=3".into());
        let vm = importer_to_version_metadata(&m, ".").unwrap();
        assert_eq!(vm.dependencies.get("a").map(String::as_str), Some("1.0.0"));
        assert_eq!(vm.dev_dependencies.get("b").map(String::as_str), Some("^2"));
        assert_eq!(
            vm.optional_dependencies.get("c").map(String::as_str),
            Some("*")
        );
        assert_eq!(
            vm.peer_dependencies.get("d").map(String::as_str),
            Some(">=3")
        );
    }

    #[test]
    fn apply_version_metadata_keeps_dep_edits_and_ignores_identity() {
        let mut m = manifest(Some("orig"));
        let mut after = importer_to_version_metadata(&m, ".").unwrap();
        after.name = "changed".into();
        after.version = "9.9.9".into();
        after.dependencies.insert("x".into(), "1".into());
        apply_version_metadata_to_importer(&mut m, after);
        // We never copy identity back, so the importer keeps its own name.
        assert_eq!(m.name.as_deref(), Some("orig"));
        assert_eq!(m.dependencies.get("x").map(String::as_str), Some("1"));
    }
}
