use crate::patch_groups::{PatchKeyForm, classify_patch_key};
use crate::{
    DepType, DirectDep, LocalSource, LockfileGraph, LockfileKind, Projects, SectionPrecedence,
    dep_type_label,
};
use aube_manifest::catalogs::{CatalogMap, catalog_range};
use aube_util::name_match::NamePatternSet;
use aube_util::overrides::{
    Above, Blocks, Declared, OverrideMap, OverrideRule, Section, Segment, target,
};
use aube_util::pkg::{NpmSpec, catalog_name, is_catalog_spec, is_path_spec, parse_npm_spec};
use std::collections::{BTreeMap, BTreeSet};

/// What the check of one project takes from the workspace around it.
struct Workspace<'a> {
    /// The overrides in effect, compiled once for every project.
    overrides: Vec<OverrideRule>,
    /// What a `catalog:` dependency takes its range from.
    catalogs: &'a BTreeMap<String, BTreeMap<String, String>>,
    link_names: std::collections::HashSet<&'a str>,
    /// See [`crate::project_blocks`].
    blocks: BTreeMap<String, Blocks>,
}

impl<'a> Workspace<'a> {
    fn new(
        overrides: &OverrideMap,
        catalogs: &'a BTreeMap<String, BTreeMap<String, String>>,
        projects: Projects<'_>,
        precedence: SectionPrecedence,
    ) -> Self {
        let overrides = aube_util::overrides::compile(overrides);
        let selection = aube_util::engine_context().override_selections[0];
        let blocks = crate::project_blocks(&overrides, selection, projects, precedence);
        Self {
            overrides,
            catalogs,
            link_names: Default::default(),
            blocks,
        }
    }
}

/// Record that `name` is declared in `dep_type`'s section.
///
/// A name may appear in several sections at once — npm, pnpm and bun all accept
/// that, and bun's lockfile then carries one row per section — so this collects
/// every section rather than keeping only the highest-priority one. Collapsing
/// to one made the other rows unmatchable and reported a faithful lockfile as
/// drifted.
fn declare_dep_type<'a>(
    map: &mut BTreeMap<&'a str, Vec<DepType>>,
    name: &'a str,
    dep_type: DepType,
) {
    let entry = map.entry(name).or_default();
    if !entry.contains(&dep_type) {
        entry.push(dep_type);
    }
}

/// The dependencies `manifest`'s `bundleDependencies` names.
pub(crate) fn bundled_names(manifest: &aube_manifest::PackageJson) -> BTreeSet<String> {
    manifest
        .bundled_dependencies
        .as_ref()
        .map(|bundled| bundled.names(&manifest.dependencies))
        .unwrap_or_default()
        .into_iter()
        .map(str::to_string)
        .collect()
}

impl LockfileGraph {
    /// The importers a `file:` dependency links to. npm installs the
    /// dependencies of a linked directory inside the project, so its readers
    /// and its resolve record that directory as an importer, which no
    /// workspace lists. The root stays a project even when a member links
    /// back to it.
    pub fn file_link_importers(&self) -> BTreeSet<&str> {
        self.importers
            .values()
            .flatten()
            .filter(|dep| {
                dep.specifier
                    .as_deref()
                    .is_some_and(|spec| spec.starts_with("file:") || is_path_spec(spec))
            })
            .filter_map(|dep| self.link_importer(dep))
            .filter(|importer| *importer != ".")
            .collect()
    }

    /// What each of the [`Self::file_link_importers`] ships itself, by
    /// importer: the dependencies its `bundleDependencies` names. npm
    /// installs none of them for it, since Arborist takes bundled
    /// dependencies only from the root and the workspace members, so no row
    /// records one and an install leaves the directory's own copies alone.
    pub fn linked_directory_bundles(
        &self,
        project_root: &std::path::Path,
    ) -> BTreeMap<&str, BTreeSet<String>> {
        self.file_link_importers()
            .into_iter()
            .filter_map(|importer| {
                let manifest = aube_manifest::PackageJson::from_path(
                    &project_root.join(importer).join("package.json"),
                )
                .ok()?;
                let names = bundled_names(&manifest);
                (!names.is_empty()).then_some((importer, names))
            })
            .collect()
    }

    /// The importer `dep` links to, when it is a link to one.
    pub fn link_importer(&self, dep: &DirectDep) -> Option<&str> {
        self.linked_importer(self.packages.get(&dep.dep_path)?)
    }

    /// The importer `package` is a link to, when it is one.
    pub fn linked_importer(&self, package: &crate::LockedPackage) -> Option<&str> {
        match &package.local_source {
            Some(link @ LocalSource::Link(_)) => {
                let path = aube_util::path::normalize_dep_path(&link.path_posix());
                self.importers
                    .get_key_value(&path)
                    .map(|(importer, _)| importer.as_str())
            }
            _ => None,
        }
    }

    /// `projects`, and each importer of `linked` they still link to,
    /// followed through that importer's own links.
    pub fn reach_linked_importers(
        &self,
        projects: BTreeSet<String>,
        linked: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut reached = projects;
        let mut queue: Vec<String> = reached.iter().cloned().collect();
        while let Some(importer) = queue.pop() {
            for dep in self.importers.get(&importer).into_iter().flatten() {
                if let Some(target) = self.link_importer(dep)
                    && linked.contains(target)
                    && reached.insert(target.to_string())
                {
                    queue.push(target.to_string());
                }
            }
        }
        reached
    }

    /// Compare each importer a `file:` dependency links to against the
    /// `package.json` in its directory, the way a workspace member is
    /// compared against its own. No workspace lists these, so
    /// [`check_drift_workspace`](Self::check_drift_workspace) never reaches
    /// them. Overrides are the root's, as for a member.
    pub fn check_file_link_drift(
        &self,
        projects: Projects<'_>,
        root_manifest: &aube_manifest::PackageJson,
        workspace_overrides: &OverrideMap,
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> DriftStatus {
        let file_links = self.file_link_importers();
        if file_links.is_empty() {
            return DriftStatus::Fresh;
        }
        let effective = effective_overrides(root_manifest, workspace_overrides, workspace_catalogs);
        let mut linked = Vec::with_capacity(file_links.len());
        for importer in file_links {
            let path = projects.root.join(importer).join("package.json");
            let Some(manifest) = (projects.read)(&path) else {
                return DriftStatus::Stale {
                    reason: format!("{importer}/package.json can no longer be read"),
                };
            };
            linked.push((importer.to_string(), manifest));
        }
        let precedence = SectionPrecedence::Npm;
        let workspace = Workspace::new(&effective, workspace_catalogs, projects, precedence);
        for (importer, manifest) in &linked {
            match self.check_drift_for_importer(
                importer,
                manifest,
                &workspace,
                &bundled_names(manifest),
                Some(LockfileKind::Npm),
            ) {
                DriftStatus::Fresh => continue,
                stale => return stale,
            }
        }
        DriftStatus::Fresh
    }

    /// Whether npm's lockfile has each folder that a project depends on as npm would install
    /// it now. A link and a copy are locked differently, and `install-links` picks.
    pub fn check_npm_folders(&self, projects: Projects<'_>) -> DriftStatus {
        let is_project = |path: &str| projects.manifests.iter().any(|(dir, _)| dir == path);
        let rows = self.importers.values().flatten();
        let reason = rows.into_iter().find_map(|row| {
            let spec = row.specifier.as_deref()?;
            let source = self.packages.get(&row.dep_path)?.local_source.as_ref()?;
            let is_link = match source {
                LocalSource::Link(_) => true,
                LocalSource::Directory(_) => false,
                _ => return None,
            };
            let path = source.pnpm_path();
            if !(spec.starts_with("file:") || is_path_spec(spec)) {
                return None;
            }
            let links = is_project(&path) || crate::npm::links_folder(spec, &path);
            let name = &row.name;
            match (is_link, links) {
                (true, false) => Some(format!(
                    "{name}: the lockfile links {path}, and npm's install-links copies it"
                )),
                (false, true) => Some(format!(
                    "{name}: the lockfile has a copy of {path}, and npm links it"
                )),
                _ => None,
            }
        });
        reason.map_or(DriftStatus::Fresh, |reason| DriftStatus::Stale { reason })
    }

    /// Compare this lockfile's root importer against a single manifest.
    ///
    /// Mirrors pnpm's `prefer-frozen-lockfile` check: a lockfile is "fresh" iff
    /// every direct dep specifier in `package.json` exactly matches the specifier
    /// recorded in the lockfile (string compare, not semver). Used to decide
    /// whether to skip resolution and trust the lockfile (`Fresh`) or fall back
    /// to a full re-resolve (`Stale { reason }`).
    ///
    /// For workspace projects, use [`check_drift_workspace`] instead — this
    /// method only inspects the root importer.
    ///
    /// `workspace_overrides` is the `overrides:` block from
    /// `pnpm-workspace.yaml` (pnpm v10 moved overrides there). Pass an
    /// empty map when the project has no workspace-yaml overrides. Keys
    /// are merged on top of `manifest.overrides_map()` before the drift
    /// comparison, matching the resolver's effective-override set —
    /// otherwise a lockfile written with a workspace override
    /// immediately looks stale on the next `--frozen-lockfile` run.
    ///
    /// `workspace_ignored_optional` is the same idea for
    /// `pnpm-workspace.yaml`'s `ignoredOptionalDependencies` block:
    /// the resolver unions it with the manifest's list, so the drift
    /// check has to see the same union or a freshly-written lockfile
    /// immediately reads as stale.
    ///
    /// `workspace_catalogs` is the `catalog:` / `catalogs:` block from
    /// `pnpm-workspace.yaml`. pnpm resolves `catalog:` references in
    /// override values against this map before writing the lockfile
    /// and before comparing on re-install, so both sides of the drift
    /// check have to see the catalog-resolved form — otherwise a
    /// `"lodash": "catalog:"` override reads as stale against a
    /// lockfile that recorded the resolved `"lodash": "4.17.21"`.
    ///
    /// Importers that don't record specifiers return `Fresh` since we have no
    /// way to detect manifest drift without re-resolving.
    ///
    /// [`check_drift_workspace`]: Self::check_drift_workspace
    pub fn check_drift(
        &self,
        manifest: &aube_manifest::PackageJson,
        workspace_overrides: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> DriftStatus {
        self.check_drift_with_options(
            manifest,
            workspace_overrides,
            workspace_ignored_optional,
            workspace_catalogs,
            None,
        )
    }

    pub fn check_drift_for_kind(
        &self,
        manifest: &aube_manifest::PackageJson,
        workspace_overrides: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        kind: LockfileKind,
    ) -> DriftStatus {
        self.check_drift_with_options(
            manifest,
            workspace_overrides,
            workspace_ignored_optional,
            workspace_catalogs,
            Some(kind),
        )
    }

    /// Workspace-aware drift check.
    ///
    /// Each entry in `manifests` is `(importer_path, manifest)` — for example
    /// `(".", root_manifest), ("packages/app", app_manifest), ...`. Every
    /// importer is checked against its own manifest; the first stale importer
    /// determines the result.
    ///
    /// See [`check_drift`] for the `workspace_overrides` contract.
    ///
    /// [`check_drift`]: Self::check_drift
    pub fn check_drift_workspace(
        &self,
        manifests: &[(String, aube_manifest::PackageJson)],
        workspace_overrides: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        is_workspace_install: bool,
    ) -> DriftStatus {
        self.check_drift_workspace_with_options(
            Projects::unlinked(manifests),
            workspace_overrides,
            workspace_ignored_optional,
            workspace_catalogs,
            is_workspace_install,
            None,
        )
    }

    pub fn check_drift_workspace_for_kind(
        &self,
        projects: Projects<'_>,
        workspace_overrides: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        is_workspace_install: bool,
        kind: LockfileKind,
    ) -> DriftStatus {
        self.check_drift_workspace_with_options(
            projects,
            workspace_overrides,
            workspace_ignored_optional,
            workspace_catalogs,
            is_workspace_install,
            Some(kind),
        )
    }

    fn check_drift_with_options(
        &self,
        manifest: &aube_manifest::PackageJson,
        workspace_overrides: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        kind: Option<LockfileKind>,
    ) -> DriftStatus {
        let effective = effective_overrides(manifest, workspace_overrides, workspace_catalogs);
        if kind.is_none_or(kind_records_resolution_metadata)
            && let Some(reason) = self.resolution_metadata_drift_reason(
                manifest,
                &effective,
                workspace_ignored_optional,
                workspace_catalogs,
            )
        {
            return DriftStatus::Stale { reason };
        }
        let precedence = kind.map(SectionPrecedence::of).unwrap_or_default();
        let alone = Projects::unlinked(&[]);
        let workspace = Workspace::new(&effective, workspace_catalogs, alone, precedence);
        self.check_drift_for_importer(".", manifest, &workspace, &BTreeSet::new(), kind)
    }

    fn check_drift_workspace_with_options(
        &self,
        projects: Projects<'_>,
        workspace_overrides: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        is_workspace_install: bool,
        kind: Option<LockfileKind>,
    ) -> DriftStatus {
        let manifests = projects.manifests;
        // Override drift is checked once at the workspace level, against
        // the root manifest. Workspace-package manifests may declare
        // their own `overrides` blocks but pnpm only honors the root's,
        // so we mirror that here.
        let effective_overrides = match manifests.iter().find(|(p, _)| p == ".") {
            Some((_, root_manifest)) => {
                let effective =
                    effective_overrides(root_manifest, workspace_overrides, workspace_catalogs);
                if kind.is_none_or(kind_records_resolution_metadata)
                    && let Some(reason) = self.resolution_metadata_drift_reason(
                        root_manifest,
                        &effective,
                        workspace_ignored_optional,
                        workspace_catalogs,
                    )
                {
                    return DriftStatus::Stale { reason };
                }
                effective
            }
            None => OverrideMap::new(),
        };
        let precedence = kind.map(SectionPrecedence::of).unwrap_or_default();
        let workspace = Workspace {
            link_names: manifests
                .iter()
                .filter(|(path, _)| path != ".")
                .filter_map(|(_, manifest)| manifest.name.as_deref())
                .collect(),
            ..Workspace::new(
                &effective_overrides,
                workspace_catalogs,
                projects,
                precedence,
            )
        };
        for (importer_path, manifest) in manifests {
            match self.check_drift_for_importer(
                importer_path,
                manifest,
                &workspace,
                &BTreeSet::new(),
                kind,
            ) {
                DriftStatus::Fresh => continue,
                stale => return stale,
            }
        }
        if kind == Some(LockfileKind::Bun)
            && let Some(reason) =
                self.wrongly_locked(manifests, &effective_overrides, workspace_catalogs)
        {
            return DriftStatus::Stale { reason };
        }
        // Stale-importer pass: in a workspace install, lockfile
        // importer entries for workspace projects that no longer
        // exist on disk must invalidate the lockfile. Without this
        // guard, the warm-path short-circuit and drift check both
        // report fresh and the next install carries the orphan
        // importer/snapshot pair forward in the shared lockfile
        // until a user explicitly runs `--no-frozen-lockfile`.
        //
        // Gated on the caller-supplied `is_workspace_install` flag
        // (true when `pnpm-workspace.yaml` exists or `package.json`
        // declares `workspaces`) — the manifests array can collapse
        // to `[(".", root)]` even in a workspace install when the
        // last sub-package is removed, so a manifest-shape check
        // would miss the all-packages-gone case. The flag is also
        // what tells us we're not in the npm `package-lock.json`
        // path, where the parser synthesizes importer entries for
        // every `file:` link and a manifest-shape gate would
        // false-positive on legitimate single-package installs.
        if is_workspace_install {
            let current_importers: std::collections::HashSet<&str> =
                manifests.iter().map(|(p, _)| p.as_str()).collect();
            let file_links = self.file_link_importers();
            for importer_path in self.importers.keys() {
                if !current_importers.contains(importer_path.as_str())
                    && !file_links.contains(importer_path.as_str())
                {
                    return DriftStatus::Stale {
                        reason: format!(
                            "workspace importer {importer_path} is in the lockfile but not in the workspace"
                        ),
                    };
                }
            }
        }
        DriftStatus::Fresh
    }

    /// Compare the overrides and the ignored optional dependencies the lockfile
    /// records against what the root `manifest` and the workspace give now. A format
    /// that records neither is never stale here.
    pub fn check_resolution_metadata_drift(
        &self,
        manifest: &aube_manifest::PackageJson,
        workspace_overrides: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        kind: LockfileKind,
    ) -> DriftStatus {
        let reason = kind_records_resolution_metadata(kind).then(|| {
            self.resolution_metadata_drift_reason(
                manifest,
                &effective_overrides(manifest, workspace_overrides, workspace_catalogs),
                workspace_ignored_optional,
                workspace_catalogs,
            )
        });
        match reason.flatten() {
            Some(reason) => DriftStatus::Stale { reason },
            None => DriftStatus::Fresh,
        }
    }

    /// The importers that are no longer one of `projects`, nor a directory a `file:`
    /// dependency links to.
    pub(crate) fn gone_projects(
        &self,
        projects: &[(String, aube_manifest::PackageJson)],
    ) -> BTreeSet<String> {
        let current: BTreeSet<&str> = projects.iter().map(|(path, _)| path.as_str()).collect();
        let links = self.file_link_importers();
        let kept = |path: &str| current.contains(path) || links.contains(path);
        let importers = self.importers.keys().filter(|path| !kept(path));
        importers.cloned().collect()
    }

    /// Drop each importer that is no longer one of `projects`, nor a directory a
    /// `file:` dependency links to, with the packages only it reached and the link
    /// that npm makes to every project at the root. Returns whether there was one.
    /// pnpm compares the projects it has and installs nothing for the rest, while a
    /// plain install rewrites the lockfile without them.
    pub fn retain_projects(&mut self, projects: &[(String, aube_manifest::PackageJson)]) -> bool {
        let gone = self.gone_projects(projects);
        let leads_there = |dep: &DirectDep| {
            let path = self.link_importer(dep).filter(|_| dep.specifier.is_none());
            path.is_some_and(|path| gone.contains(path))
        };
        let rows = self.importers.get(".").into_iter().flatten();
        let kept: Vec<DirectDep> = rows.filter(|dep| !leads_there(dep)).cloned().collect();
        if let Some(rows) = self.importers.get_mut(".") {
            *rows = kept;
        }
        for path in &gone {
            self.importers.remove(path);
            self.skipped_optional_dependencies.remove(path);
            self.runtimes.remove(path);
            self.workspace_extra_fields.remove(path);
            self.recorded_projects.remove(path);
        }
        if !gone.is_empty() {
            self.retain_reached();
        }
        !gone.is_empty()
    }

    /// Record each optional dependency that its project has no row for as one the
    /// lockfile's own install could not resolve, where `was_skipped` says so of the
    /// project and the specifier. Returns whether there was one.
    pub fn skip_unresolved_optionals(
        &mut self,
        projects: &[(String, aube_manifest::PackageJson)],
        was_skipped: impl Fn(&str, &str) -> bool,
    ) -> bool {
        let mut any = false;
        for (importer, manifest) in projects {
            let rows = self.importers.get(importer).map_or(&[][..], Vec::as_slice);
            for (name, spec) in &manifest.optional_dependencies {
                if rows.iter().any(|row| row.name == *name)
                    || self.ignored_optional_dependencies.matches_name(name)
                    || !was_skipped(importer, spec)
                {
                    continue;
                }
                self.skipped_optional_dependencies
                    .entry(importer.clone())
                    .or_default()
                    .insert(name.clone(), spec.clone());
                any = true;
            }
        }
        any
    }

    fn resolution_metadata_drift_reason(
        &self,
        manifest: &aube_manifest::PackageJson,
        effective: &OverrideMap,
        workspace_ignored_optional: &[String],
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Option<String> {
        let locked = overrides_with_catalogs(&self.overrides, workspace_catalogs);
        overrides_drift_reason(&locked, effective).or_else(|| {
            let mut effective_ignored = manifest.pnpm_ignored_optional_dependencies();
            effective_ignored.extend(workspace_ignored_optional.iter().cloned());
            ignored_optional_drift_reason(&self.ignored_optional_dependencies, &effective_ignored)
        })
    }

    /// Compare this lockfile's recorded patch config against the
    /// manifest/workspace-declared one. `effective_paths` is the
    /// merged `patchedDependencies` map (bun top-level +
    /// `pnpm.patchedDependencies` + workspace yaml, selector → rel
    /// path); `effective_hashes` is the sha256 hex of each patch
    /// file's *current* contents. Mirrors pnpm's config-mismatch rule
    /// (`ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`): a declared patch the
    /// lockfile doesn't record, a moved patch path, or an edited
    /// patch file (hash mismatch) all mean the lockfile is stale.
    ///
    /// Skipped for npm, whose lockfile records a patch with the package
    /// ([`crate::LockedPackage::npm_patch`]), and for yarn, whose
    /// lockfile Nub doesn't write. Hash comparison
    /// is also skipped for lockfile entries that never recorded a
    /// hash (bun.lock, pnpm v8's bare-path form) — those formats
    /// carry no hash to compare against.
    pub fn check_patched_dependencies_drift(
        &self,
        kind: LockfileKind,
        effective_paths: &BTreeMap<String, String>,
        effective_hashes: &BTreeMap<String, crate::pnpm::RecordedHash>,
    ) -> DriftStatus {
        if !matches!(
            kind,
            LockfileKind::Aube | LockfileKind::Pnpm | LockfileKind::Bun
        ) {
            return DriftStatus::Fresh;
        }
        // pnpm records the patch's per-file *hash* as the lockfile value
        // (no path), so drift is a pure hash-against-hash comparison —
        // exactly pnpm's own `getOutdatedLockfileSetting` rule, which
        // diffs `lockfile.patchedDependencies` (selector → hash) against
        // the freshly computed `calcPatchHashes`. aube's own lock.yaml
        // shares pnpm's `{ hash, path }` block and the same reader (which
        // keeps only the hash, leaving the path map empty), so its drift
        // is hash-against-hash too. The path-against-path comparison below
        // is only meaningful for bun, whose reader stores a real path.
        if matches!(kind, LockfileKind::Pnpm | LockfileKind::Aube) {
            return self.check_patched_dependency_hashes_drift(effective_paths, effective_hashes);
        }
        // Both directions matter, exactly like pnpm: a lockfile entry
        // whose selector the project no longer declares is as stale as
        // a declared patch the lockfile doesn't record (`patch-remove`
        // relies on this firing to drop the entry on the next write).
        for selector in self.patched_dependencies.keys() {
            if !effective_paths.contains_key(selector) {
                return DriftStatus::Stale {
                    reason: format!(
                        "patchedDependencies.{selector}: recorded in the lockfile but no longer declared in the project"
                    ),
                };
            }
        }
        // Bun records only the patches that match an installed package.
        let selectors = effective_paths.keys().map(String::as_str);
        let unused = crate::patch_groups::unused_patch_keys(
            selectors,
            &self.packages,
            crate::patch_groups::PatchNames::Registry,
        )
        .unwrap_or_default();
        for (selector, path) in effective_paths {
            match self.patched_dependencies.get(selector) {
                None if unused.iter().any(|key| key.source_key == selector) => {}
                None => {
                    return DriftStatus::Stale {
                        reason: format!(
                            "patchedDependencies.{selector}: declared in the project but missing from the lockfile"
                        ),
                    };
                }
                Some(locked_path) if locked_path != path => {
                    return DriftStatus::Stale {
                        reason: format!(
                            "patchedDependencies.{selector}: project says {path}, lockfile says {locked_path}"
                        ),
                    };
                }
                Some(_) => {}
            }
            if let (Some(effective_hash), Some(locked_hash)) = (
                effective_hashes.get(selector),
                self.patched_dependency_hashes.get(selector),
            ) && !effective_hash.matches(locked_hash)
            {
                return DriftStatus::Stale {
                    reason: format!(
                        "patchedDependencies.{selector}: patch file contents changed (hash mismatch)"
                    ),
                };
            }
        }
        DriftStatus::Fresh
    }

    /// Hash-first patched-dependency drift, for pnpm lockfiles whose
    /// `patchedDependencies` value is the patch's per-file hash. Fires in
    /// both directions: a selector the lockfile records but the project
    /// no longer declares, a declared selector the lockfile is missing,
    /// or a hash mismatch (the patch file's contents changed). Mirrors
    /// pnpm's `getOutdatedLockfileSetting` `patchedDependencies` check.
    ///
    /// The reader keeps an entry that carries no hash (the legacy
    /// `{ path }` shape) in the path map only, so such a selector is judged
    /// on its path instead: there is no hash to compare, and treating it
    /// as unrecorded would re-resolve a lockfile that still names the patch.
    fn check_patched_dependency_hashes_drift(
        &self,
        effective_paths: &BTreeMap<String, String>,
        effective_hashes: &BTreeMap<String, crate::pnpm::RecordedHash>,
    ) -> DriftStatus {
        for selector in self
            .patched_dependency_hashes
            .keys()
            .chain(self.patched_dependencies.keys())
        {
            if !effective_hashes.contains_key(selector) && !effective_paths.contains_key(selector) {
                return DriftStatus::Stale {
                    reason: format!(
                        "patchedDependencies.{selector}: recorded in the lockfile but no longer declared in the project"
                    ),
                };
            }
        }
        for (selector, effective_hash) in effective_hashes {
            match self.patched_dependency_hashes.get(selector) {
                None => match (
                    self.patched_dependencies.get(selector),
                    effective_paths.get(selector),
                ) {
                    (Some(locked_path), Some(path)) if locked_path == path => {}
                    (Some(locked_path), Some(path)) => {
                        return DriftStatus::Stale {
                            reason: format!(
                                "patchedDependencies.{selector}: project says {path}, lockfile says {locked_path}"
                            ),
                        };
                    }
                    _ => {
                        return DriftStatus::Stale {
                            reason: format!(
                                "patchedDependencies.{selector}: declared in the project but missing from the lockfile"
                            ),
                        };
                    }
                },
                Some(locked_hash) if !effective_hash.matches(locked_hash) => {
                    return DriftStatus::Stale {
                        reason: format!(
                            "patchedDependencies.{selector}: patch file contents changed (hash mismatch)"
                        ),
                    };
                }
                Some(_) => {}
            }
        }
        // Earlier versions of this tool wrote a git package without its version, and the
        // patch wouldn't find it.
        for pkg in self.packages.values() {
            if !matches!(pkg.local_source, Some(LocalSource::Git(_))) || !pkg.version_unrecorded {
                continue;
            }
            let name = pkg.registry_name();
            let goes_by_version = |selector: &&String| match classify_patch_key(selector) {
                Ok(PatchKeyForm::Exact { name: of, .. } | PatchKeyForm::Range { name: of, .. }) => {
                    of == name
                }
                _ => false,
            };
            if let Some(selector) = effective_hashes.keys().find(goes_by_version) {
                return DriftStatus::Stale {
                    reason: format!(
                        "patchedDependencies.{selector}: the lockfile lacks the version of {name}, \
                         which comes from a git repository"
                    ),
                };
            }
        }
        DriftStatus::Fresh
    }

    /// Stale when a package the install needs has a required dependency with no
    /// entry of its own, which leaves a tree that cannot load (a mis-resolved git
    /// conflict, a hand edit). The manifest checks cannot see it, since they compare
    /// importers and specifiers. pnpm raises `ERR_PNPM_LOCKFILE_MISSING_DEPENDENCY`
    /// at the same point: a frozen install fails and any other re-resolves.
    ///
    /// Every reader keeps an edge it cannot resolve, pointing at nothing, rather
    /// than dropping it: this is the only place that sees one.
    ///
    /// The walk starts at required direct dependencies and follows required edges,
    /// so a broken optional subtree cannot fail an install: a false positive here
    /// rejects a valid frozen install, which costs more than a miss.
    ///
    /// An npm lockfile or shrinkwrap is walked from the root package only. `npm ci`
    /// refuses a missing entry anywhere beneath the root but installs a workspace
    /// member's subtree without it, and `npm install` leaves that one unrepaired
    /// too (measured on npm 10.8, 10.9 and 11.21). Real lockfiles carry such holes:
    /// usebruno/bruno's has no `csstype` for a member's `@types/react`.
    ///
    /// What [`Self::unlocked_resolutions`] has comes first: it says which entry of
    /// `resolutions` the missing one is for.
    pub fn check_required_entries(&self, kind: LockfileKind) -> DriftStatus {
        if let Some(unlocked) = self.unlocked_resolutions.first() {
            let reason = unlocked.reason();
            return DriftStatus::Stale { reason };
        }
        let missing = self.required_edges_without_entry(kind.is_npm(), |_, _| true);
        match missing.first() {
            Some((dep_path, name, tail)) => DriftStatus::Stale {
                reason: format!(
                    "{} depends on {name}@{tail}, which has no entry in the lockfile",
                    self.packages[dep_path].spec_key()
                ),
            },
            None => DriftStatus::Fresh,
        }
    }

    /// The required edges that name no package, as [`Self::edges_without_entry`] has
    /// them, below the root alone if `from_root`. `has_entry` can turn down an edge that
    /// does lead to a package.
    pub fn required_edges_without_entry(
        &self,
        from_root: bool,
        has_entry: impl Fn(&str, &str) -> bool,
    ) -> Vec<(String, String, String)> {
        let mut queue: Vec<&str> = self
            .importers
            .iter()
            .filter(|(path, _)| !from_root || path.as_str() == ".")
            .flat_map(|(_, deps)| deps)
            .filter(|dep| dep.dep_type != DepType::Optional)
            .filter_map(|dep| self.packages.get_key_value(&dep.dep_path))
            .map(|(key, _)| key.as_str())
            .collect();
        let mut seen: BTreeSet<&str> = queue.iter().copied().collect();
        let mut out = Vec::new();
        while let Some(dep_path) = queue.pop() {
            let Some(pkg) = self.packages.get(dep_path) else {
                continue;
            };
            if !locks_its_dependencies(pkg) {
                continue;
            }
            for (name, tail) in &pkg.dependencies {
                if pkg.optional_dependencies.contains_key(name) || !locks_edge(pkg, name, tail) {
                    continue;
                }
                let child = self.edge_target(name, tail);
                let child = child.and_then(|key| self.packages.get_key_value(&key));
                let Some((key, _)) = child.filter(|_| has_entry(name, tail)) else {
                    out.push((dep_path.to_string(), name.clone(), tail.clone()));
                    continue;
                };
                if seen.insert(key.as_str()) {
                    queue.push(key.as_str());
                }
            }
        }
        out.sort();
        out
    }

    /// Every dependency edge, required or optional, that names no package in the
    /// lockfile, as `(declaring dep_path, name, the edge's text)`: what a reader
    /// keeps when it cannot resolve an edge. Only packages some importer reaches
    /// count, through any section: Yarn 1 requests every section of every
    /// workspace, `--production` included, and never looks at an entry nothing
    /// requests, so a leftover entry's broken edge cannot fail its install.
    pub fn edges_without_entry(&self) -> Vec<(String, String, String)> {
        let mut queue: Vec<&str> = self
            .importers
            .values()
            .flatten()
            .filter_map(|dep| self.packages.get_key_value(&dep.dep_path))
            .map(|(key, _)| key.as_str())
            .collect();
        let mut seen: BTreeSet<&str> = queue.iter().copied().collect();
        let mut out = Vec::new();
        while let Some(dep_path) = queue.pop() {
            let pkg = &self.packages[dep_path];
            if !locks_its_dependencies(pkg) {
                continue;
            }
            for (name, tail) in &pkg.dependencies {
                if !locks_edge(pkg, name, tail) {
                    continue;
                }
                match crate::resolve_dep_edge(name, tail, |k| self.packages.contains_key(k)) {
                    None => out.push((dep_path.to_string(), name.clone(), tail.clone())),
                    Some(child) => {
                        if let Some((key, _)) = self.packages.get_key_value(&child)
                            && seen.insert(key.as_str())
                        {
                            queue.push(key.as_str());
                        }
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// Compare this lockfile's catalog snapshot against the current
    /// `pnpm-workspace.yaml` catalogs.
    ///
    /// pnpm only writes catalog entries that at least one importer
    /// references — unused entries are absent from the lockfile. So
    /// "missing from lockfile" doesn't mean "added by the user", it
    /// means "declared but unreferenced", which is not drift. The
    /// transition from unused → used is caught by the importer-level
    /// drift check, since a fresh `catalog:` reference shows up as a
    /// new dep in some `package.json`.
    ///
    /// We fire on two cases only:
    /// - the spec changed for an entry the lockfile already records
    ///   (the entry is in use, and re-resolution must rerun);
    /// - the workspace removed an entry that the lockfile records
    ///   (the importer using `catalog:` now points at nothing).
    ///
    /// Resolved versions are deliberately not part of the comparison —
    /// the version is an *output* of resolution, so a stale lockfile
    /// version is what re-resolution is supposed to fix. Drift only
    /// fires on user intent (the specifier).
    pub fn check_catalogs_drift(
        &self,
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> DriftStatus {
        for (cat_name, cat) in workspace_catalogs {
            let Some(locked) = self.catalogs.get(cat_name) else {
                continue;
            };
            for (pkg, spec) in cat {
                if let Some(entry) = locked.get(pkg)
                    && entry.specifier != *spec
                {
                    return DriftStatus::Stale {
                        reason: format!(
                            "catalogs.{cat_name}.{pkg}: workspace says {spec}, lockfile says {}",
                            entry.specifier
                        ),
                    };
                }
            }
        }
        for (cat_name, cat) in &self.catalogs {
            let workspace_cat = workspace_catalogs.get(cat_name);
            for pkg in cat.keys() {
                if workspace_cat.map(|c| c.contains_key(pkg)) != Some(true) {
                    return DriftStatus::Stale {
                        reason: format!("catalogs.{cat_name}: workspace removed {pkg}"),
                    };
                }
            }
        }
        DriftStatus::Fresh
    }

    /// Compare the runtime pins a per-project lockfile records against that
    /// project's own `manifest`.
    pub fn check_runtimes_drift(&self, manifest: &aube_manifest::PackageJson) -> DriftStatus {
        let own = self.runtimes.get(".");
        match own.and_then(|pins| runtime_drift_reason(pins, manifest)) {
            Some(reason) => DriftStatus::Stale { reason },
            None => DriftStatus::Fresh,
        }
    }

    /// Compare the lockfile's recorded `packageExtensionsChecksum` against the
    /// project's freshly-computed effective checksum. A mismatch means the
    /// packageExtensions config changed since the lockfile was written — the
    /// resolved graph is stale, since an extension adds/relaxes deps and can
    /// alter resolution. Mirrors pnpm's `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`
    /// `packageExtensionsChecksum` rule.
    ///
    /// `effective_checksum` is the caller-computed hash of the effective
    /// packageExtensions (`None` when there are none). A stale
    /// checksum carried over from a renamed pnpm-lock.yaml is validated here,
    /// not trusted — a divergence re-resolves (or frozen-fails) and the write
    /// path restamps the current value.
    ///
    /// Meaningful only for a lockfile in the pnpm format, the one that records the
    /// checksum, under an embedder that stamps it on each one it writes
    /// (`EngineContext::enforce_package_extensions_checksum`); the caller gates
    /// on both.
    pub fn check_package_extensions_drift(
        &self,
        effective_checksum: Option<&crate::pnpm::RecordedHash>,
    ) -> DriftStatus {
        if records_hash(&self.package_extensions_checksum, effective_checksum) {
            DriftStatus::Fresh
        } else {
            DriftStatus::Stale {
                reason: "packageExtensions changed since the lockfile was written".to_string(),
            }
        }
    }

    /// Compare the lockfile's recorded `pnpmfileChecksum` against the one the
    /// project's pnpmfiles give now (`None` when none exports hooks): pnpm's
    /// `pnpmfileChecksum` lockfile setting. Only pnpm lockfiles record it.
    pub fn check_pnpmfile_drift(
        &self,
        expected: Option<&crate::pnpm::RecordedHash>,
    ) -> DriftStatus {
        if records_hash(&self.pnpmfile_checksum, expected) {
            DriftStatus::Fresh
        } else {
            DriftStatus::Stale {
                reason: "the pnpmfile changed since the lockfile was written".to_string(),
            }
        }
    }

    /// Compare a single importer's `DirectDep` list against the corresponding
    /// `package.json`. Used by both [`check_drift`] and [`check_drift_workspace`].
    /// `ships` names the dependencies the importer ships itself, which no row
    /// records ([`Self::linked_directory_bundles`]).
    ///
    /// [`check_drift`]: Self::check_drift
    /// [`check_drift_workspace`]: Self::check_drift_workspace
    fn check_drift_for_importer(
        &self,
        importer_path: &str,
        manifest: &aube_manifest::PackageJson,
        workspace: &Workspace<'_>,
        ships: &BTreeSet<String>,
        kind: Option<LockfileKind>,
    ) -> DriftStatus {
        let specifies_every_declaration = kind_specifies_every_declaration(kind);
        let label = if importer_path == "." {
            String::new()
        } else {
            format!("{importer_path}: ")
        };

        if let Some(pins) = self.runtimes.get(importer_path)
            && let Some(reason) = runtime_drift_reason(pins, manifest)
        {
            return DriftStatus::Stale {
                reason: format!("{label}{reason}"),
            };
        }

        let importer_deps: &[DirectDep] = self
            .importers
            .get(importer_path)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        // Skip the check entirely if the importer's recorded deps carry no
        // specifier (a non-pnpm lockfile format that doesn't record them —
        // yarn berry is the one that reaches here). Guard on the importer
        // having at least one dep: `all(specifier.is_none())` is vacuously
        // true for an empty list, so an importer that recorded *nothing*
        // would skip the check and report Fresh no matter what the manifest
        // declares. That covers two distinct holes — a brand-new workspace
        // member absent from the lockfile (nubjs/nub#441) and a lockfile
        // whose importer parsed to zero direct deps while the manifest
        // declares some (nubjs/nub#657: a package-lock.json missing the
        // `node_modules/<name>` package node, or a pnpm-lock.yaml with an
        // empty `importers: { .: {} }`). Falling through instead makes each
        // manifest dep read as added against the empty locked specs (Stale),
        // while a depless importer still reads Fresh (nothing to add —
        // matches a `workspace:*` link with no deps).
        //
        // A format that specifies every declaration never takes the skip: a
        // row without a specifier there records no declaration at all (npm's
        // reader adds one for each member npm hoists to the root), so it says
        // nothing about what the manifest gained.
        if !specifies_every_declaration
            && !importer_deps.is_empty()
            && importer_deps.iter().all(|d| d.specifier.is_none())
        {
            return DriftStatus::Fresh;
        }
        let lockfile_specs: BTreeMap<&str, &str> = importer_deps
            .iter()
            .filter_map(|d| d.specifier.as_deref().map(|s| (d.name.as_str(), s)))
            .collect();
        // Keyed by section as well, because a name declared in two sections has
        // two rows and `lockfile_specs` keeps only whichever collected last. A
        // faithful lockfile for `dependencies.foo = "^1"` plus
        // `devDependencies.foo = "^2"` otherwise reads as a specifier mismatch.
        // Only the specifier comparison consults this; the missing-dep and
        // extraneous-row paths keep using the by-name map so their diagnostics
        // are unchanged.
        let lockfile_specs_by_section: BTreeMap<(&str, DepType), &str> = importer_deps
            .iter()
            .filter_map(|d| {
                d.specifier
                    .as_deref()
                    .map(|s| ((d.name.as_str(), d.dep_type), s))
            })
            .collect();

        let override_rules = &workspace.overrides;
        let selections = aube_util::engine_context().override_selections;
        let importer = crate::project_ident(importer_path, manifest, selections[0]);
        let outside = Blocks::default();
        let above = Above {
            parents: importer.as_slice(),
            blocks: workspace.blocks.get(importer_path).unwrap_or(&outside),
        };
        // pnpm applies overrides to a project's own peers too. A version range
        // replaces the peer's, and any other value, such as a `link:`, becomes one
        // of its `dependencies` whatever section declares the name already.
        let records_peer_override = |name: &str, recorded: &str| {
            matches!(kind, Some(LockfileKind::Aube | LockfileKind::Pnpm))
                && manifest.peer_dependencies.get(name).is_some_and(|range| {
                    let declared = Declared::new(name, range, Some(Section::Peer));
                    selections.iter().any(|selection| {
                        selection
                            .pick(override_rules, declared, above)
                            .is_some_and(|value| selection.records(recorded, value, importer_path))
                    })
                })
        };

        // Optionals the previous resolve recorded as intentionally
        // skipped on this importer's platform — keyed by name, value
        // is the specifier captured at that time. Distinct from
        // `ignored_optional_dependencies`, which is the user's static
        // ignore list; this map captures *runtime* platform skips.
        let skipped_optionals: BTreeMap<&str, &str> = self
            .skipped_optional_dependencies
            .get(importer_path)
            .map(|m| m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect())
            .unwrap_or_default();

        // Iterate prod / dev / optional with a flag so the
        // skipped-optional exemption only applies to deps that came
        // from `optional_dependencies`. Without the flag, moving a
        // previously-skipped optional into `dependencies` with the same
        // specifier would silently report Fresh and the dep would
        // never install as a required dep.
        //
        // Optionals named in `ignored_optional_dependencies` are
        // dropped from the manifest-side scan: the resolver never
        // enqueues them, so the lockfile importer never has them
        // either, and the loop would otherwise report drift on every
        // install. (Their *spec* is still verified separately by the
        // round-tripped `ignored_optional_dependencies` block below.)
        let ignored = &self.ignored_optional_dependencies;
        let manifest_deps = manifest
            .dependencies
            .iter()
            .map(|(k, v)| (k, v, false, DepType::Production))
            .chain(
                manifest
                    .dev_dependencies
                    .iter()
                    .map(|(k, v)| (k, v, false, DepType::Dev)),
            )
            .chain(
                manifest
                    .optional_dependencies
                    .iter()
                    .filter(|(name, _)| !ignored.matches_name(name.as_str()))
                    .map(|(k, v)| (k, v, true, DepType::Optional)),
            )
            // Yarn never installs an importer's own peers, so a yarn.lock has
            // no row for one to be missing from. A missing optional one is no
            // drift either: older versions of this tool wrote no row for it.
            .chain(
                (self.settings.auto_install_peers
                    && kind.is_none_or(LockfileKind::records_importer_peers))
                .then_some(&manifest.peer_dependencies)
                .into_iter()
                .flatten()
                .filter(|(name, _)| !manifest.peer_dependency_is_optional(name))
                .filter(|(name, _)| {
                    !manifest.dependencies.contains_key(*name)
                        && !manifest.dev_dependencies.contains_key(*name)
                        && !manifest.optional_dependencies.contains_key(*name)
                })
                .map(|(k, v)| (k, v, false, DepType::Production)),
            );

        // The declaration each name is installed from. One another section
        // replaces resolves nothing, and the formats that leave it out record
        // no row for it: their one row per name is the installed declaration's,
        // under the section it is installed as, which for npm's root link to a
        // member is production whatever section declares it.
        let precedence = kind.map(SectionPrecedence::of).unwrap_or_default();
        let precedence = precedence.for_importer(importer_path);
        let root = importer_path == ".";
        let installed: BTreeMap<&str, crate::Declaration<'_>> =
            crate::declared_dependencies(manifest, ignored, precedence, |name| {
                root && workspace.link_names.contains(name)
            })
            .map(|dep| (dep.name.as_str(), dep))
            .collect();
        let omits_replaced = kind_omits_replaced_declarations(kind);
        let bun = kind == Some(LockfileKind::Bun);
        for (name, spec, is_optional, section) in manifest_deps {
            // The installed declaration's row, under the range it installs
            // under, which Yarn 1 may take from another section. Bun does too,
            // but has a row for each.
            let (row_section, spec) = match installed.get(name.as_str()) {
                Some(dep) if dep.section == section && !bun => (dep.dep_type, dep.range.as_str()),
                _ if omits_replaced
                    && (manifest.dependencies.contains_key(name)
                        || manifest.dev_dependencies.contains_key(name)
                        || manifest.optional_dependencies.contains_key(name)) =>
                {
                    continue;
                }
                _ => (section, spec.as_str()),
            };
            // What the project's pnpm records for this dependency when an
            // override replaces it, for each way it may have selected one.
            let range = catalog_range(spec, name, workspace.catalogs).unwrap_or(spec);
            let declared_in = match installed.contains_key(name.as_str()) {
                true => Section::from(section),
                false => Section::Peer,
            };
            let declared = Declared::new(name, spec, Some(declared_in)).with_range(range);
            let mut overridden = selections.iter().map(|selection| {
                let value = selection.pick(override_rules, declared, above);
                (selection, value)
            });
            // A lockfile written under another selection may keep a declaration
            // that every way this project selects one replaces or removes.
            if matches!(kind, Some(LockfileKind::Aube | LockfileKind::Pnpm))
                && installed.contains_key(name.as_str())
                && lockfile_specs_by_section.get(&(name.as_str(), row_section)) == Some(&spec)
                && overridden.clone().all(|(selection, value)| {
                    value.is_some_and(|value| !selection.records(spec, value, importer_path))
                })
            {
                return DriftStatus::Stale {
                    reason: format!(
                        "{label}{name}: an override replaces {spec}, lockfile keeps it"
                    ),
                };
            }
            // A name declared in several sections has a row per section; match
            // this declaration against ITS row before falling back.
            if lockfile_specs_by_section.get(&(name.as_str(), row_section)) == Some(&spec) {
                continue;
            }
            if bun && root && crate::replaced_by_optional(manifest, name, section) {
                continue;
            }
            match lockfile_specs.get(name.as_str()) {
                None => {
                    // An override of `-` removes the dependency.
                    if overridden.any(|(_, value)| value == Some("-")) {
                        continue;
                    }
                    // A *missing* optional dep is only "fresh" if the
                    // previous resolve recorded it as intentionally
                    // skipped (platform mismatch or
                    // `pnpm.ignoredOptionalDependencies`) AND the
                    // recorded specifier still matches what's in the
                    // manifest. A genuinely *new* optional that the
                    // resolver has never seen is real drift — without
                    // that branch, adding `fsevents` to a fresh manifest
                    // would silently never get installed.
                    if is_optional && let Some(locked_spec) = skipped_optionals.get(name.as_str()) {
                        if *locked_spec == spec {
                            continue;
                        }
                        return DriftStatus::Stale {
                            reason: format!(
                                "{label}{name}: manifest says {spec}, lockfile (skipped) says {locked_spec}"
                            ),
                        };
                    }
                    if ships.contains(name.as_str()) {
                        continue;
                    }
                    return DriftStatus::Stale {
                        reason: format!("{label}manifest adds {name}@{spec}"),
                    };
                }
                Some(locked_spec) if *locked_spec != spec => {
                    let importer_peer_only = !manifest.dependencies.contains_key(name)
                        && !manifest.dev_dependencies.contains_key(name)
                        && !manifest.optional_dependencies.contains_key(name);
                    if importer_peer_only && retained_peer_spec_is_compatible(spec, locked_spec) {
                        continue;
                    }
                    // pnpm rewrites the importer specifier to the
                    // override-applied value when an override fires on
                    // a direct dep, so a pnpm-generated lockfile shows
                    // `specifier: ">=3.0.5"` even though `package.json`
                    // still reads `^3.0.4`. Accept that as fresh when
                    // the recorded spec is what resolution or pnpm writes
                    // for this dependency under these overrides —
                    // otherwise any lockfile with overrides reads stale
                    // on every frozen install.
                    if overridden.any(|(selection, value)| {
                        value.is_some_and(|value| {
                            selection.records(locked_spec, value, importer_path)
                        })
                    }) {
                        continue;
                    }
                    return DriftStatus::Stale {
                        reason: format!(
                            "{label}{name}: manifest says {spec}, lockfile says {locked_spec}"
                        ),
                    };
                }
                Some(_) => {}
            }
        }

        // Detect dep-type drift: a name kept in the manifest but moved
        // between sections (e.g. `dependencies` → `devDependencies`)
        // keeps the same specifier, so the spec-only checks above
        // report Fresh and the warm path short-circuits without
        // rewriting the lockfile. The resolver's priority is
        // `dependencies` > `devDependencies` > `optionalDependencies`,
        // matching `seed_direct_deps` in aube-resolver.
        // A name may be declared in SEVERAL sections at once, and npm, pnpm and
        // bun all accept that — bun records such a dep under every section it
        // was declared in, so a lockfile with two rows for one name is correct
        // rather than drifted. Collect every section the manifest declares, not
        // just the highest-priority one: collapsing to one made the other rows
        // unmatchable and reported a faithful lockfile as stale.
        let mut manifest_dep_types: BTreeMap<&str, Vec<DepType>> = BTreeMap::new();
        for name in manifest.dependencies.keys() {
            declare_dep_type(&mut manifest_dep_types, name.as_str(), DepType::Production);
        }
        for name in manifest.dev_dependencies.keys() {
            declare_dep_type(&mut manifest_dep_types, name.as_str(), DepType::Dev);
        }
        for name in manifest.optional_dependencies.keys() {
            if ignored.matches_name(name.as_str()) {
                continue;
            }
            declare_dep_type(&mut manifest_dep_types, name.as_str(), DepType::Optional);
        }
        if self.settings.auto_install_peers {
            // Both required AND optional peers can be auto-installed by
            // pnpm `auto-install-peers=true` and recorded under the
            // importer's lockfile `dependencies`. An optional peer that
            // resolves in scope (e.g. `typescript` declared
            // `peerDependenciesMeta.optional` by `packages/vue`, present
            // as a root devDep) lands there too — so classify both as
            // Production for the dep-type drift check, or a valid pnpm 11
            // lockfile reads stale on the optional-peer row. Upstream
            // classifies only the non-optional half.
            //
            // Bun's reader gives an optional peer that its lockfile holds a row of its
            // own among the optional dependencies.
            for name in manifest.peer_dependencies.keys() {
                if manifest.dependencies.contains_key(name)
                    || manifest.dev_dependencies.contains_key(name)
                    || manifest.optional_dependencies.contains_key(name)
                {
                    continue;
                }
                let section = match manifest.own_optional_peer(name) {
                    Some(_) if bun => DepType::Optional,
                    _ => DepType::Production,
                };
                declare_dep_type(&mut manifest_dep_types, name.as_str(), section);
            }
        }
        for dep in importer_deps {
            let Some(expected) = manifest_dep_types.get(dep.name.as_str()) else {
                continue;
            };
            // A format with one row per name records it under the section the
            // name is installed from, which decides whether `--prod` keeps it.
            let installed_from = installed
                .get(dep.name.as_str())
                .filter(|_| omits_replaced)
                .map(|kept| std::slice::from_ref(&kept.dep_type));
            let expected = installed_from.unwrap_or(expected.as_slice());
            let is_overridden_peer = dep.dep_type == DepType::Production
                && dep
                    .specifier
                    .as_deref()
                    .is_some_and(|spec| records_peer_override(&dep.name, spec));
            if !expected.contains(&dep.dep_type) && !is_overridden_peer {
                let declared = expected
                    .iter()
                    .map(|t| dep_type_label(*t))
                    .collect::<Vec<_>>()
                    .join(" and ");
                return DriftStatus::Stale {
                    reason: format!(
                        "{label}{}: manifest section is {}, lockfile section is {}",
                        dep.name,
                        declared,
                        dep_type_label(dep.dep_type),
                    ),
                };
            }
        }

        // Anything in the lockfile but missing from the manifest's owned
        // dependency sections is stale unless it is retained for an
        // importer-owned peer. Required importer peers are included in
        // `manifest_names` when autoInstallPeers is enabled; an optional
        // one is not, and is instead accepted below only when its
        // retained specifier still satisfies the declared peer range.
        let manifest_names: std::collections::HashSet<&str> = manifest
            .dependencies
            .keys()
            .chain(manifest.dev_dependencies.keys())
            .chain(
                manifest
                    .optional_dependencies
                    .keys()
                    .filter(|name| !ignored.matches_name(name.as_str())),
            )
            .chain(
                self.settings
                    .auto_install_peers
                    .then_some(&manifest.peer_dependencies)
                    .into_iter()
                    .flatten()
                    .filter(|(name, _)| !manifest.peer_dependency_is_optional(name))
                    .map(|(name, _)| name),
            )
            .map(|s| s.as_str())
            .collect();
        for (locked_name, locked_spec) in &lockfile_specs {
            if manifest_names.contains(locked_name) {
                continue;
            }
            // pnpm retains importer entries when an owned dependency is
            // removed but a peer declaration for the same package remains.
            // It may preserve the old exact dependency specifier (for
            // example `5.3.4` for a `^5` peer), so accept either an exact
            // peer-spec match or an exact locked version satisfying the
            // importer's declared peer range.
            //
            // Gated on `auto_install_peers`: with it off nothing puts a
            // peer into the importer's `dependencies`, so a row the
            // manifest doesn't otherwise declare is genuinely extraneous
            // and must drift rather than be retained.
            if self.settings.auto_install_peers
                && manifest
                    .peer_dependencies
                    .get(*locked_name)
                    .is_some_and(|peer_range| {
                        retained_peer_spec_is_compatible(peer_range, locked_spec)
                    })
            {
                continue;
            }
            if records_peer_override(locked_name, locked_spec) {
                continue;
            }
            if bun && manifest.own_optional_peer(locked_name) == Some(*locked_spec) {
                continue;
            }
            let workspace_link = importer_path == "."
                && workspace.link_names.contains(locked_name)
                && importer_deps
                    .iter()
                    .find(|dep| dep.name == *locked_name)
                    .and_then(|dep| self.packages.get(&dep.dep_path))
                    .is_some_and(|pkg| matches!(pkg.local_source, Some(LocalSource::Link(_))));
            if workspace_link {
                continue;
            }
            return DriftStatus::Stale {
                reason: format!("{label}manifest removed {locked_name}"),
            };
        }

        DriftStatus::Fresh
    }
}

fn records_hash(recorded: &Option<String>, expected: Option<&crate::pnpm::RecordedHash>) -> bool {
    match (recorded, expected) {
        (Some(recorded), Some(expected)) => expected.matches(recorded),
        (recorded, expected) => recorded.is_none() && expected.is_none(),
    }
}

fn retained_peer_spec_is_compatible(peer_range: &str, locked_spec: &str) -> bool {
    if peer_range == locked_spec {
        return true;
    }
    let normalized_range = if peer_range.trim().is_empty() {
        "*"
    } else {
        peer_range
    };
    node_semver::Version::parse(locked_spec)
        .ok()
        .zip(aube_semver::parse_range(normalized_range).ok())
        .is_some_and(|(version, range)| range.satisfies_node(&version))
}

impl LockfileGraph {
    /// Whether `package` is one of the workspace's own projects.
    pub(crate) fn is_project(&self, package: &crate::LockedPackage) -> bool {
        matches!(&package.local_source, Some(link @ crate::LocalSource::Link(_))
            if self.importers.contains_key(&aube_util::path::normalize_dep_path(&link.path_posix())))
    }

    /// What `package` has for its dependency on `name`.
    pub fn dependency(
        &self,
        package: &crate::LockedPackage,
        name: &str,
    ) -> Option<&crate::LockedPackage> {
        let edges = [&package.dependencies, &package.optional_dependencies];
        let tail = edges.iter().find_map(|edges| edges.get(name))?;
        let key = crate::resolve_dep_edge(name, tail, |key| self.packages.contains_key(key))?;
        self.packages.get(&key)
    }

    /// Whether `range` could have picked `package`. What names no version, a tag or a
    /// path, could have picked anything.
    pub fn may_be_pick(&self, package: &crate::LockedPackage, range: &str) -> bool {
        let (real, range) = match parse_npm_spec(range) {
            Some(NpmSpec::Alias { name, range }) => (name, range),
            Some(NpmSpec::Range(range)) => (package.name.as_str(), Some(range)),
            None => (package.name.as_str(), Some(range)),
        };
        if package.local_source.is_some() && !self.is_project(package) {
            return range.is_some_and(|range| aube_semver::parse_range(range).is_err());
        }
        real == package.registry_name()
            && range.is_none_or(|range| may_admit(range, &package.version))
    }

    /// Give each dependency of a package that is locked outside the range it is declared
    /// with that very version for its range. An override put it there, and a tool
    /// without that override takes nothing the range excludes. One that `overrides`
    /// still names keeps its range.
    pub fn pin_excluded_versions(&mut self) {
        let overridden: Vec<Segment> = self
            .overrides
            .keys()
            .filter_map(|key| target(key))
            .collect();
        let mut pins = Vec::new();
        for (key, package) in &self.packages {
            for (name, range) in &package.declared_dependencies {
                if overridden.iter().any(|target| target.names(name)) {
                    continue;
                }
                let locked = self.dependency(package, name);
                if let Some(locked) = locked.filter(|locked| !self.may_be_pick(locked, range)) {
                    pins.push((key.clone(), name.clone(), locked.exact_range()));
                }
            }
        }
        for (key, name, range) in pins {
            if let Some(package) = self.packages.get_mut(&key) {
                package.declared_dependencies.insert(name, range);
            }
        }
    }

    /// The first dependency locked to a version that no declaration of its project
    /// asks for.
    ///
    /// Nub used to write a workspace's `bun.lock` with one version of each package for
    /// all its projects, which bun refuses. Only a declared range can say so: a tag,
    /// a URL or a path names no version. A package that any override names is let
    /// through, as by bun, whatever the override's parent, range and version are.
    fn unasked_version(
        &self,
        manifests: &[(String, aube_manifest::PackageJson)],
        overrides: &OverrideMap,
        catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Option<String> {
        let rules = aube_util::overrides::compile(overrides);
        let overridden = |name: &str| rules.iter().any(|rule| rule.target.names(name));
        let mut rows = manifests.iter().flat_map(|(path, manifest)| {
            let deps = self.importers.get(path).into_iter().flatten();
            deps.map(move |dep| (path, manifest, dep))
        });
        rows.find_map(|(path, manifest, dep)| {
            let locked = self.packages.get(&dep.dep_path)?;
            let (name, version) = (&dep.name, &locked.version);
            let real_name = locked.registry_name();
            if locked.local_source.is_some() || overridden(name) || overridden(real_name) {
                return None;
            }
            let sections = [
                &manifest.dependencies,
                &manifest.dev_dependencies,
                &manifest.optional_dependencies,
            ];
            let mut declared = sections.iter().filter_map(|section| section.get(name));
            let spec = declared.next()?;
            let asks_for_it = |spec: &String| {
                let spec = catalog_range(spec, name, catalogs).unwrap_or(spec);
                match parse_npm_spec(spec) {
                    // The resolver can give an alias the package of its own name.
                    Some(NpmSpec::Alias { name, range }) => {
                        name != real_name || range.is_none_or(|range| may_admit(range, version))
                    }
                    Some(NpmSpec::Range(range)) => may_admit(range, version),
                    None => may_admit(spec, version),
                }
            };
            if asks_for_it(spec) || declared.any(asks_for_it) {
                return None;
            }
            let project = match path.as_str() {
                "." => String::new(),
                path => format!("{path}: "),
            };
            Some(format!(
                "{project}{name}: manifest says {spec}, lockfile has {real_name}@{version}"
            ))
        })
    }
}

impl LockfileGraph {
    /// What an older Nub wrote to `bun.lock` that Bun refuses.
    pub(crate) fn wrongly_locked(
        &self,
        manifests: &[(String, aube_manifest::PackageJson)],
        overrides: &OverrideMap,
        catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Option<String> {
        let selection = aube_util::engine_context().override_selections[0];
        self.unasked_version(manifests, overrides, catalogs)
            .or_else(|| self.registry_copy_of_a_url(manifests, overrides, catalogs, selection))
    }

    /// The first dependency on a tarball URL that is locked to the registry's package
    /// of its name, as Nub used to write it to `bun.lock`. The registry has another
    /// package there, or none.
    fn registry_copy_of_a_url(
        &self,
        manifests: &[(String, aube_manifest::PackageJson)],
        overrides: &OverrideMap,
        catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        selection: aube_util::overrides::OverrideSelection,
    ) -> Option<String> {
        let rules = aube_util::overrides::compile(overrides);
        let url_of = |owner: (&str, &str), name: &str, spec: &str| {
            let range = catalog_range(spec, name, catalogs).unwrap_or(spec);
            url_of_dependency(&rules, selection, owner, name, spec, range).map(str::to_string)
        };
        let locked_version = |dep_path: &str| {
            let locked = self.packages.get(dep_path)?;
            // A plain override leaves an alias alone.
            let from_registry = locked.local_source.is_none() && locked.alias_of.is_none();
            from_registry.then_some(&locked.version)
        };
        let projects = manifests.iter().find_map(|(path, manifest)| {
            let version = manifest.version.as_deref().unwrap_or_default();
            let owner = (manifest.name.as_deref().unwrap_or_default(), version);
            self.importers.get(path)?.iter().find_map(|dep| {
                let name = &dep.name;
                let sections = [
                    &manifest.dependencies,
                    &manifest.dev_dependencies,
                    &manifest.optional_dependencies,
                ];
                // The lockfile can have the package of any section with the name.
                let urls: Option<Vec<String>> = sections
                    .iter()
                    .filter_map(|section| section.get(name))
                    .map(|spec| url_of(owner, name, spec))
                    .collect();
                let urls = urls?;
                let (url, version) = (urls.first()?, locked_version(&dep.dep_path)?);
                let project = match path.as_str() {
                    "." => String::new(),
                    path => format!("{path}: "),
                };
                Some(format!(
                    "{project}{name} comes from {url}, lockfile has {name}@{version}"
                ))
            })
        });
        projects.or_else(|| {
            self.packages.values().find_map(|pkg| {
                pkg.dependencies.iter().find_map(|(name, tail)| {
                    if pkg.ships(name) {
                        return None;
                    }
                    let spec = pkg.declared_dependencies.get(name);
                    let spec = spec.or_else(|| pkg.peer_dependencies.get(name))?;
                    let url = url_of((pkg.registry_name(), &pkg.version), name, spec)?;
                    let version = locked_version(&format!("{name}@{tail}"))?;
                    let parent = &pkg.name;
                    Some(format!(
                        "{parent}: {name} comes from {url}, lockfile has {name}@{version}"
                    ))
                })
            })
        })
    }
}

/// The `http(s)` URL that `owner`'s dependency on `name` comes from: by the override
/// that applies, or else by its own `range`: `spec`, or for a `catalog:` reference the
/// catalog's range. `None` as well where a rule names more parents than the one known
/// here.
fn url_of_dependency<'a>(
    rules: &'a [aube_util::overrides::OverrideRule],
    selection: aube_util::overrides::OverrideSelection,
    owner: (&str, &str),
    name: &str,
    spec: &str,
    range: &'a str,
) -> Option<&'a str> {
    let mut about_name = rules
        .iter()
        .filter(|rule| rule.target.names(name))
        .peekable();
    let source = if about_name.peek().is_none() {
        range
    } else if about_name.any(|rule| rule.parents.len() > 1 || !rule.block.is_empty()) {
        return None;
    } else {
        let above = Above {
            parents: &[(owner.0.to_string(), owner.1.to_string())],
            blocks: &Blocks::default(),
        };
        let declared = Declared::new(name, spec, None).with_range(range);
        selection.pick(rules, declared, above).unwrap_or(range)
    };
    LocalSource::looks_like_remote_tarball_url(source).then_some(source)
}

/// Whether `range` could have picked `version`. A range no release is in takes a
/// prerelease, and what is no range at all could have picked anything.
pub fn may_admit(range: &str, version: &str) -> bool {
    let release = version.split(['-', '+']).next().unwrap_or(version);
    aube_semver::parse_range(range).map_or(true, |range| {
        range.satisfies_str(version) || range.satisfies_str(release)
    })
}

/// The override map the resolver used: `manifest`'s with that of
/// `pnpm-workspace.yaml` on top, whose entries win on key conflict as in
/// pnpm v10, where the workspace yaml is the canonical home for overrides.
/// `$name` comes before `catalog:`, because the range it stands for can be one.
pub fn effective_overrides(
    manifest: &aube_manifest::PackageJson,
    workspace_overrides: &OverrideMap,
    workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
) -> OverrideMap {
    let mut overrides = manifest.overrides_map();
    for (k, v) in workspace_overrides {
        overrides.insert(k.clone(), v.clone());
    }
    manifest.resolve_override_refs(&mut overrides);
    let overrides = spell_out_overrides(overrides, workspace_catalogs);
    overrides_with_catalogs(&overrides, workspace_catalogs)
}

/// `overrides` with one for each package in a catalog in place of a pattern that takes its
/// versions from there, such as `"@acme/*": "catalog:"`, as pnpm records them. One that
/// is declared by its name stands, and so does a pattern that finds none. A key that ends in
/// an `@` gets the version itself, for that decides what it applies to.
pub fn spell_out_overrides(overrides: OverrideMap, catalogs: &CatalogMap) -> OverrideMap {
    let mut spelled_out = OverrideMap::new();
    for (key, value) in overrides {
        let entries = catalog_name(&value).and_then(|catalog| catalogs.get(catalog));
        let target = entries.and_then(|_| target(&key));
        let converges = target.as_ref().filter(|target| target.converges());
        let version = converges.and_then(|target| entries?.get(&target.name));
        let value = version.cloned().unwrap_or(value);
        let pattern = target.filter(Segment::is_pattern);
        let at = (pattern.as_ref()).and_then(|pattern| key.rfind(&pattern.to_string()));
        let mut found = Vec::new();
        if let Some(((entries, pattern), at)) = entries.zip(pattern).zip(at) {
            let (before, after) = (&key[..at], &key[at + pattern.name.len()..]);
            let names = entries.keys().filter(|name| pattern.names(name));
            found.extend(names.map(|name| format!("{before}{name}{after}")));
        }
        if found.is_empty() {
            spelled_out.insert(key, value);
            continue;
        }
        for key in found {
            spelled_out.entry(key).or_insert_with(|| value.clone());
        }
    }
    spelled_out
}

/// `overrides` with what the catalogs have in place of each `catalog:` value, which is how
/// a lockfile records them, also one that no dependency meets. A reference that leads
/// nowhere, or to another one, stays: the resolve of a dependency that needs it says so.
pub fn overrides_with_catalogs(overrides: &OverrideMap, catalogs: &CatalogMap) -> OverrideMap {
    let with_catalogs = overrides.iter().map(|(key, value)| {
        let entry = target(key).and_then(|it| catalog_range(value, &it.name, catalogs));
        let entry = entry.filter(|range| !is_catalog_spec(range));
        (key.clone(), entry.unwrap_or(value).to_string())
    });
    with_catalogs.collect()
}

/// Compare two override maps and return a human-readable reason
/// describing the first difference, or `None` if they're identical.
/// Drift messages cite the offending key by name so users can act on
/// them — `(lockfile: N entries, manifest: M entries)` is useless
/// when N == M but a value changed.
fn overrides_drift_reason(lockfile: &OverrideMap, manifest: &OverrideMap) -> Option<String> {
    for (k, v) in manifest {
        match lockfile.get(k) {
            None => return Some(format!("overrides: manifest adds {k}@{v}")),
            Some(locked) if locked != v => {
                return Some(format!("overrides: {k} changed ({locked} → {v})"));
            }
            Some(_) => {}
        }
    }
    for k in lockfile.keys() {
        if !manifest.contains_key(k) {
            return Some(format!("overrides: manifest removes {k}"));
        }
    }
    None
}

/// Compare two `ignoredOptionalDependencies` sets and return a drift
/// reason string for the first difference, or `None` if identical.
fn ignored_optional_drift_reason(
    lockfile: &BTreeSet<String>,
    manifest: &BTreeSet<String>,
) -> Option<String> {
    for name in manifest {
        if !lockfile.contains(name) {
            return Some(format!("ignoredOptionalDependencies: manifest adds {name}"));
        }
    }
    for name in lockfile {
        if !manifest.contains(name) {
            return Some(format!(
                "ignoredOptionalDependencies: manifest removes {name}"
            ));
        }
    }
    None
}

/// Compare recorded runtime pins against the manifest's
/// `devEngines.runtime` and `engines.runtime` declarations.
///
/// Only an *existing* pin can drift here: the requested range changed,
/// or the manifest has no entry left that pnpm would record. The
/// inverse case — an entry present but no pin recorded yet — is
/// deliberately not drift, because formats that can't record runtime
/// pins (npm/yarn/bun) would read as permanently stale. The install
/// driver adds the missing pin on formats that support it.
fn runtime_drift_reason(
    runtimes: &BTreeMap<String, crate::RuntimePin>,
    manifest: &aube_manifest::PackageJson,
) -> Option<String> {
    for (name, pin) in runtimes {
        let field = if pin.dev { "devEngines" } else { "engines" };
        match manifest.recorded_runtime(name, pin.dev) {
            None => {
                return Some(format!(
                    "{field}.runtime: manifest no longer has {name} downloaded (lockfile records {})",
                    pin.version
                ));
            }
            Some(range) if range != pin.specifier => {
                return Some(format!(
                    "{field}.runtime: {name} changed ({} → {range})",
                    pin.specifier
                ));
            }
            Some(_) => {}
        }
    }
    None
}

/// Result of comparing a lockfile against a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftStatus {
    /// The lockfile is in sync with the manifest. Safe to use without re-resolving.
    Fresh,
    /// The lockfile is out of date. The reason describes the first mismatch found.
    Stale { reason: String },
}

fn kind_records_resolution_metadata(kind: LockfileKind) -> bool {
    matches!(
        kind,
        LockfileKind::Aube | LockfileKind::Pnpm | LockfileKind::Bun
    )
}

/// pnpm and aube record a name declared in several sections only under the one
/// it is installed from, and so do the npm and Yarn 1 readers, one row per name;
/// bun records every declaration, except one of the root's that
/// `replaced_by_optional` names.
fn kind_omits_replaced_declarations(kind: Option<LockfileKind>) -> bool {
    matches!(
        kind,
        Some(
            LockfileKind::Aube
                | LockfileKind::Pnpm
                | LockfileKind::Npm
                | LockfileKind::NpmShrinkwrap
                | LockfileKind::Yarn
        )
    )
}

/// npm records the specifier of every dependency a project declares, so a row
/// its reader leaves without one is no declaration.
fn kind_specifies_every_declaration(kind: Option<LockfileKind>) -> bool {
    kind.is_some_and(LockfileKind::is_npm)
}

impl crate::UnlockedResolution {
    pub fn reason(&self) -> String {
        let Self { name, range, .. } = self;
        match &self.entry {
            Some(entry) => format!(
                "`resolutions` in package.json has {range} for {entry}, and the lockfile has no entry for {name}@{range}"
            ),
            None => format!("{name}@{range} is locked to a version that isn't in the range"),
        }
    }
}

/// True for importer specifiers that point at a local on-disk source
/// (`link:` / `file:` / `portal:` / `exec:`) rather than a registry range
/// or workspace alias — the same set `LocalSource::parse` recognizes. The
/// drift check uses this to recognize pnpmfile-`readPackage`-rewritten
/// importer deps, where the hook turns a plain range into a local link
/// (e.g. `"*"` → `link:../pkg/dist`).
/// A link target's dependencies are installed in the target, not here: npm
/// records them on the entry and locks none of them. A bundled package ships its
/// own.
fn locks_its_dependencies(pkg: &crate::LockedPackage) -> bool {
    !pkg.in_bundle && !matches!(pkg.local_source, Some(LocalSource::Link(_)))
}

/// Whether a lockfile has to hold an entry for this edge of `pkg`. A peer is
/// provided from outside, a bundled dependency ships inside, and a local path
/// names a folder.
fn locks_edge(pkg: &crate::LockedPackage, name: &str, tail: &str) -> bool {
    !pkg.peer_dependencies.contains_key(name) && !pkg.ships(name) && !is_local_source_spec(tail)
}

fn is_local_source_spec(spec: &str) -> bool {
    spec.starts_with("link:")
        || spec.starts_with("file:")
        || spec.starts_with("portal:")
        || spec.starts_with("exec:")
        || is_path_spec(spec)
}

#[cfg(test)]
mod drift_tests {
    use super::*;
    use crate::{CatalogEntry, LockedPackage, LockfileSettings};
    use aube_manifest::PackageJson;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn make_manifest(deps: &[(&str, &str)]) -> PackageJson {
        let mut m = PackageJson {
            name: Some("test".into()),
            version: Some("1.0.0".into()),
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            update_config: None,
            scripts: BTreeMap::new(),
            engines: Default::default(),
            dev_engines: None,
            workspaces: None,
            bundled_dependencies: None,
            extra: BTreeMap::new(),
        };
        for (name, spec) in deps {
            m.dependencies.insert((*name).into(), (*spec).into());
        }
        m
    }

    fn make_graph(deps: &[(&str, &str, &str)]) -> LockfileGraph {
        // (name, specifier, dep_path)
        let direct: Vec<DirectDep> = deps
            .iter()
            .map(|(name, spec, dep_path)| DirectDep {
                name: (*name).into(),
                dep_path: (*dep_path).into(),
                dep_type: DepType::Production,
                specifier: Some((*spec).into()),
            })
            .collect();
        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), direct);
        LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        }
    }

    #[test]
    fn stale_when_dep_moves_between_sections() {
        // Discussion #602: moving a dep between `dependencies` and
        // `devDependencies` keeps the same specifier, so the spec-only
        // checks reported Fresh and the warm path short-circuited
        // without rewriting the lockfile.
        let mut manifest = make_manifest(&[]);
        manifest
            .dev_dependencies
            .insert("msw".into(), "catalog:".into());
        let mut graph = make_graph(&[("msw", "catalog:", "msw@2.14.4")]);
        graph
            .importers
            .get_mut(".")
            .unwrap()
            .iter_mut()
            .for_each(|d| d.dep_type = DepType::Production);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => {
                assert!(reason.contains("msw"), "reason: {reason}");
                assert!(reason.contains("devDependencies"), "reason: {reason}");
            }
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn fresh_when_specifiers_match() {
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn package_extensions_drift_fires_on_checksum_mismatch() {
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        let [extensions, edited] = ["1.0.0", "2.0.0"].map(|version| {
            let extension = serde_json::json!({ "dependencies": { "b": version } });
            crate::pnpm::package_extensions_checksum(
                &[("a".to_string(), extension)].into_iter().collect(),
            )
        });
        graph.package_extensions_checksum = extensions.as_ref().map(|h| h.written().to_string());

        // Match → Fresh; both-absent → Fresh; any divergence → Stale.
        assert_eq!(
            graph.check_package_extensions_drift(extensions.as_ref()),
            DriftStatus::Fresh
        );
        assert!(matches!(
            graph.check_package_extensions_drift(edited.as_ref()),
            DriftStatus::Stale { .. }
        ));
        // Extensions removed from the project (effective None) drifts a
        // lockfile that still records a checksum.
        assert!(matches!(
            graph.check_package_extensions_drift(None),
            DriftStatus::Stale { .. }
        ));

        // No checksum stored (a lockfile written before extensions existed):
        // absent-vs-absent is Fresh, absent-vs-present drifts.
        graph.package_extensions_checksum = None;
        assert_eq!(
            graph.check_package_extensions_drift(None),
            DriftStatus::Fresh
        );
        assert!(matches!(
            graph.check_package_extensions_drift(extensions.as_ref()),
            DriftStatus::Stale { .. }
        ));
    }

    #[test]
    fn stale_when_specifier_changes() {
        let manifest = make_manifest(&[("lodash", "^4.18.0")]);
        let graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("lodash")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn stale_when_manifest_adds_dep() {
        let manifest = make_manifest(&[("lodash", "^4.17.0"), ("express", "^4.18.0")]);
        let graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("express")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn stale_when_manifest_removes_dep() {
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let graph = make_graph(&[
            ("lodash", "^4.17.0", "lodash@4.17.21"),
            ("express", "^4.18.0", "express@4.18.0"),
        ]);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("express")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn fresh_when_importer_peer_dependency_is_recorded_as_dependency() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("zod".into(), "^3.22.0".into());
        let graph = make_graph(&[("zod", "^3.22.0", "zod@3.22.0")]);

        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    /// Yarn installs no project's own peers, so a yarn.lock lists none and
    /// their absence is not drift. Every other format lists them.
    #[test]
    fn only_formats_that_list_importer_peers_require_them() {
        let mut manifest = make_manifest(&[("left-pad", "^1.0.0")]);
        manifest
            .peer_dependencies
            .insert("zod".into(), "^3.22.0".into());
        let graph = make_graph(&[("left-pad", "^1.0.0", "left-pad@1.3.0")]);
        let check = |kind| {
            graph.check_drift_for_kind(&manifest, &OverrideMap::new(), &[], &BTreeMap::new(), kind)
        };
        assert_eq!(check(LockfileKind::Yarn), DriftStatus::Fresh);
        assert_eq!(check(LockfileKind::YarnBerry), DriftStatus::Fresh);
        for kind in [LockfileKind::Pnpm, LockfileKind::Npm, LockfileKind::Bun] {
            assert_eq!(
                check(kind),
                DriftStatus::Stale {
                    reason: "manifest adds zod@^3.22.0".to_string()
                },
                "{kind:?}"
            );
        }
    }

    #[test]
    fn stale_when_importer_peer_dependency_row_exists_with_auto_install_peers_false() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("zod".into(), "^3.22.0".into());
        let mut graph = make_graph(&[("zod", "^3.22.0", "zod@3.22.0")]);
        graph.settings.auto_install_peers = false;

        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("zod")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    // pnpm 11 with `auto-install-peers=true` auto-installs an OPTIONAL
    // importer peer that resolves in scope and records it under the
    // importer's lockfile `dependencies` (real-world: `typescript`,
    // declared `peerDependenciesMeta.optional` by vuejs/core's
    // `packages/vue`, present as a root devDep, lands in the importer
    // deps with version 5.6.3). That is a VALID lockfile — the drift
    // check must read it Fresh, not "manifest removed".
    #[test]
    fn fresh_when_optional_importer_peer_dependency_is_recorded_as_dependency() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("zod".into(), "^3.22.0".into());
        manifest.extra.insert(
            "peerDependenciesMeta".into(),
            serde_json::json!({"zod": {"optional": true}}),
        );
        let graph = make_graph(&[("zod", "^3.22.0", "zod@3.22.0")]);

        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    // The importer's OWN optional peer that resolves in scope is
    // re-auto-installed by pnpm on every install, so a lockfile row for
    // it is valid derived state even after the user removes any direct
    // pin of the same name — drift must stay Fresh. (The shared-name
    // protection that DOES fire is for a peer declared by some OTHER
    // package, covered by `stale_when_user_removes_pinned_dep_that_shares_name_with_a_peer`.)
    #[test]
    fn fresh_when_user_removes_dep_sharing_name_with_own_optional_peer() {
        // Manifest declares `zod` ONLY as an optional peer (the direct
        // dependency the user once had is gone). Lockfile still records
        // `zod` in the importer deps — pnpm re-auto-installs it.
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("zod".into(), "^3.22.0".into());
        manifest.extra.insert(
            "peerDependenciesMeta".into(),
            serde_json::json!({"zod": {"optional": true}}),
        );
        let graph = make_graph(&[("zod", "^3.22.0", "zod@3.22.0")]);

        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    // With `auto-install-peers=false` no peer (optional or required) is
    // auto-installed, so an optional-peer row in the lockfile that the
    // manifest doesn't otherwise declare is genuinely extraneous → stale.
    #[test]
    fn stale_when_optional_importer_peer_recorded_with_auto_install_peers_false() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("zod".into(), "^3.22.0".into());
        manifest.extra.insert(
            "peerDependenciesMeta".into(),
            serde_json::json!({"zod": {"optional": true}}),
        );
        let mut graph = make_graph(&[("zod", "^3.22.0", "zod@3.22.0")]);
        graph.settings.auto_install_peers = false;

        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("zod")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    // Dependency peers belong to the package's peer context, not the
    // importer. A legacy aube lockfile containing the synthetic importer
    // row must re-resolve so it converges on pnpm's shape.
    #[test]
    fn stale_when_dependency_peer_was_hoisted_into_importer() {
        let manifest = make_manifest(&[("use-sync-external-store", "1.2.0")]);
        let mut graph = make_graph(&[
            (
                "use-sync-external-store",
                "1.2.0",
                "use-sync-external-store@1.2.0",
            ),
            // Incorrectly hoisted peer — in the lockfile importer but not
            // in the user's package.json.
            ("react", "^16.8.0 || ^17.0.0 || ^18.0.0", "react@18.3.1"),
        ]);
        let mut declaring_pkg = LockedPackage {
            name: "use-sync-external-store".into(),
            version: "1.2.0".into(),
            dep_path: "use-sync-external-store@1.2.0".into(),
            ..Default::default()
        };
        declaring_pkg
            .peer_dependencies
            .insert("react".into(), "^16.8.0 || ^17.0.0 || ^18.0.0".into());
        graph
            .packages
            .insert("use-sync-external-store@1.2.0".into(), declaring_pkg);

        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("react")),
            DriftStatus::Fresh => panic!("dependency peer must not remain in the importer"),
        }
    }

    #[test]
    fn fresh_when_importers_own_peer_is_auto_installed() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("react".into(), "19.2.0".into());
        let graph = make_graph(&[("react", "19.2.0", "react@19.2.0")]);

        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn fresh_when_lockfile_retains_importer_peer_with_matching_range() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("@tanstack/react-table".into(), "^8".into());
        let graph = make_graph(&[(
            "@tanstack/react-table",
            "^8",
            "@tanstack/react-table@8.21.3",
        )]);

        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn fresh_when_lockfile_retains_importer_peer_with_satisfying_exact_version() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("react-router-dom".into(), "^5".into());
        let graph = make_graph(&[("react-router-dom", "5.3.4", "react-router-dom@5.3.4")]);

        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn fresh_when_retained_importer_peer_range_is_empty() {
        for peer_range in ["", "  \t"] {
            let mut manifest = make_manifest(&[]);
            manifest
                .peer_dependencies
                .insert("react-router-dom".into(), peer_range.into());
            let graph = make_graph(&[("react-router-dom", "5.3.4", "react-router-dom@5.3.4")]);

            assert_eq!(
                graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
                DriftStatus::Fresh
            );
        }
    }

    #[test]
    fn stale_when_retained_importer_peer_version_does_not_satisfy_range() {
        let mut manifest = make_manifest(&[]);
        manifest
            .peer_dependencies
            .insert("react-router-dom".into(), "^6".into());
        let graph = make_graph(&[("react-router-dom", "5.3.4", "react-router-dom@5.3.4")]);

        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("react-router-dom")),
            DriftStatus::Fresh => panic!("an incompatible retained peer must be stale"),
        }
    }

    /// The two projects of a pnpm workspace whose member `editor` depends on
    /// `rows`, each `(name, specifier)` of its `dependencies`.
    fn pnpm_workspace(rows: &[(&str, &str)]) -> LockfileGraph {
        let mut graph = make_graph(&[]);
        let rows = rows.iter().map(|(name, spec)| DirectDep {
            name: (*name).into(),
            dep_path: format!("{name}@1.0.0"),
            dep_type: DepType::Production,
            specifier: Some((*spec).into()),
        });
        graph.importers.insert("editor".into(), rows.collect());
        graph
    }

    fn pnpm_drift(graph: &LockfileGraph, member: &PackageJson) -> DriftStatus {
        let projects = [
            (".".to_string(), make_manifest(&[])),
            ("editor".to_string(), member.clone()),
        ];
        graph.check_drift_workspace_for_kind(
            Projects::unlinked(&projects),
            &graph.overrides,
            &[],
            &BTreeMap::new(),
            true,
            LockfileKind::Pnpm,
        )
    }

    /// pnpm replaces the range of a project's own peer with an override's, and
    /// turns one that is no range into a dependency, over the project's
    /// `devDependencies`. It installs an optional own peer as well.
    #[test]
    fn a_projects_own_peer_is_recorded_as_its_override_says() {
        let mut member = make_manifest(&[]);
        for name in ["ranged", "linked"] {
            member.peer_dependencies.insert(name.into(), "*".into());
        }
        member.dev_dependencies.insert("linked".into(), "^1".into());
        let optional = serde_json::json!({ "ranged": { "optional": true } });
        member.extra.insert("peerDependenciesMeta".into(), optional);
        let rows = [("linked", "link:../vendor/linked"), ("ranged", "^1.2.0")];
        let mut graph = pnpm_workspace(&rows);
        graph.overrides.insert("ranged".into(), "^1.2.0".into());
        let linked = "link:vendor/linked";
        graph.overrides.insert("linked".into(), linked.into());
        assert_eq!(pnpm_drift(&graph, &member), DriftStatus::Fresh);

        member.peer_dependencies.remove("ranged");
        let DriftStatus::Stale { reason } = pnpm_drift(&graph, &member) else {
            panic!("a row no declaration explains must be stale");
        };
        assert_eq!(reason, "editor: manifest removed ranged");
    }

    #[test]
    fn an_optional_dependency_without_a_row_can_count_as_unresolved() {
        let mut member = make_manifest(&[("kept", "^1.0.0")]);
        member
            .optional_dependencies
            .insert("private".into(), "^1".into());
        let mut graph = pnpm_workspace(&[("kept", "^1.0.0")]);
        assert_ne!(pnpm_drift(&graph, &member), DriftStatus::Fresh);

        let projects = [("editor".to_string(), member.clone())];
        assert!(graph.skip_unresolved_optionals(&projects, |_, _| true));
        assert_eq!(pnpm_drift(&graph, &member), DriftStatus::Fresh);

        member.dependencies.insert("added".into(), "^1".into());
        assert_ne!(pnpm_drift(&graph, &member), DriftStatus::Fresh);
    }

    #[test]
    fn retaining_the_projects_drops_one_that_is_gone() {
        let mut graph = pnpm_workspace(&[]);
        let projects = [(".".to_string(), make_manifest(&[]))];
        assert!(graph.retain_projects(&projects));
        assert_eq!(graph.importers.keys().collect::<Vec<_>>(), ["."]);
        assert!(!graph.retain_projects(&projects));
    }

    // Regression: when a user explicitly pinned a dep that also happens
    // to share its name with a peer declaration elsewhere in the graph,
    // removing that pin from package.json must still be flagged as
    // stale — otherwise the old pinned version gets locked forever.
    // The check must key on (name, specifier), not name alone.
    #[test]
    fn stale_when_user_removes_pinned_dep_that_shares_name_with_a_peer() {
        // Manifest after the user removed react entirely. Only
        // use-sync-external-store remains.
        let manifest = make_manifest(&[("use-sync-external-store", "1.2.0")]);

        // Lockfile still has the user's old `react: 17.0.2` pin alongside
        // use-sync-external-store. Pre-removal state.
        let mut graph = make_graph(&[
            (
                "use-sync-external-store",
                "1.2.0",
                "use-sync-external-store@1.2.0",
            ),
            ("react", "17.0.2", "react@17.0.2"),
        ]);
        // Add the peer declaration on the consumer package. This is
        // the case that previously defeated the name-only check:
        // react's specifier "17.0.2" doesn't match the declared peer
        // range, so the hoist recognizer must reject it.
        let mut consumer = LockedPackage {
            name: "use-sync-external-store".into(),
            version: "1.2.0".into(),
            dep_path: "use-sync-external-store@1.2.0".into(),
            ..Default::default()
        };
        consumer
            .peer_dependencies
            .insert("react".into(), "^16.8.0 || ^17.0.0 || ^18.0.0".into());
        graph
            .packages
            .insert("use-sync-external-store@1.2.0".into(), consumer);

        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("react")),
            DriftStatus::Fresh => panic!(
                "drift check should flag a removed user-pinned dep as stale, \
                 even when its name matches a peer declaration"
            ),
        }
    }

    // But if the lockfile has a user-removed dep that ISN'T declared as a
    // peer anywhere, we still need to flag it as stale.
    #[test]
    fn stale_when_lockfile_has_removed_non_peer_dep() {
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let graph = make_graph(&[
            ("lodash", "^4.17.0", "lodash@4.17.21"),
            ("chalk", "^5.0.0", "chalk@5.0.0"),
        ]);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("chalk")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn workspace_drift_allows_root_links_for_workspace_packages() {
        let root_manifest = make_manifest(&[]);
        let mut app_manifest = make_manifest(&[]);
        app_manifest.name = Some("@scope/app".to_string());

        let link = LocalSource::Link(PathBuf::from("packages/app"));
        let dep_path = link.dep_path("@scope/app");
        let mut graph = make_graph(&[("@scope/app", "*", &dep_path)]);
        graph.packages.insert(
            dep_path.clone(),
            LockedPackage {
                name: "@scope/app".to_string(),
                version: "1.0.0".to_string(),
                dep_path,
                local_source: Some(link),
                ..Default::default()
            },
        );

        assert_eq!(
            graph.check_drift_workspace(
                &[
                    (".".to_string(), root_manifest),
                    ("packages/app".to_string(), app_manifest),
                ],
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn stale_when_root_importer_is_empty_but_manifest_declares_deps() {
        // nubjs/nub#657. A lockfile that records the root importer with zero
        // direct deps — a package-lock.json whose root entry declares a dep
        // with no matching `node_modules/<name>` package node, or a
        // pnpm-lock.yaml written as `importers: { .: {} }` — used to satisfy
        // `all(specifier.is_none())` vacuously and report Fresh, so
        // `nub install` linked nothing and printed "Already up to date" while
        // `nub ci` exited 0 with an empty tree. Both npm and pnpm treat this
        // as drift.
        let graph = LockfileGraph {
            importers: {
                let mut m = BTreeMap::new();
                m.insert(".".to_string(), Vec::<DirectDep>::new());
                m
            },
            packages: BTreeMap::new(),
            ..Default::default()
        };
        assert_eq!(
            graph.check_drift(
                &make_manifest(&[("is-odd", "3.0.1")]),
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
            ),
            DriftStatus::Stale {
                reason: "manifest adds is-odd@3.0.1".to_string()
            }
        );
        // An empty importer against a depless manifest is still Fresh —
        // there is nothing to add, so this must not force a re-resolve on
        // every install of a dependency-free project.
        assert_eq!(
            graph.check_drift(
                &make_manifest(&[]),
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
            ),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn fresh_when_no_specifiers_recorded() {
        // Some lockfile importers don't store specifiers, so we can't detect
        // drift — we treat them as fresh and let the resolver decide.
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let graph = LockfileGraph {
            importers: {
                let mut m = BTreeMap::new();
                m.insert(
                    ".".to_string(),
                    vec![DirectDep {
                        name: "lodash".into(),
                        dep_path: "lodash@4.17.21".into(),
                        dep_type: DepType::Production,
                        specifier: None,
                    }],
                );
                m
            },
            packages: BTreeMap::new(),
            ..Default::default()
        };
        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn stale_when_manifest_adds_override() {
        // Lockfile recorded no overrides; manifest now has one. Drift
        // must fire so the next install re-runs the resolver and bakes
        // the override into the graph.
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .extra
            .insert("overrides".into(), serde_json::json!({"lodash": "4.17.21"}));
        let graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("overrides")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn fresh_when_npm_lockfile_cannot_record_overrides() {
        // package-lock.json has no top-level override snapshot. Treating
        // that absence as drift makes aube re-resolve and rewrite npm's
        // lockfile graph even when the override is unrelated to the
        // existing packages.
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .extra
            .insert("overrides".into(), serde_json::json!({"left-pad": "1.3.0"}));
        let graph = LockfileGraph {
            importers: {
                let mut m = BTreeMap::new();
                m.insert(
                    ".".to_string(),
                    vec![DirectDep {
                        name: "lodash".into(),
                        dep_path: "lodash@4.17.21".into(),
                        dep_type: DepType::Production,
                        specifier: Some("^4.17.0".into()),
                    }],
                );
                m
            },
            packages: BTreeMap::new(),
            ..Default::default()
        };
        assert_eq!(
            graph.check_drift_for_kind(
                &manifest,
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                LockfileKind::Npm,
            ),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn stale_when_bun_lockfile_can_record_overrides() {
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .extra
            .insert("overrides".into(), serde_json::json!({"left-pad": "1.3.0"}));
        let graph = LockfileGraph {
            importers: {
                let mut m = BTreeMap::new();
                m.insert(
                    ".".to_string(),
                    vec![DirectDep {
                        name: "lodash".into(),
                        dep_path: "lodash@4.17.21".into(),
                        dep_type: DepType::Production,
                        specifier: None,
                    }],
                );
                m
            },
            packages: BTreeMap::new(),
            ..Default::default()
        };
        match graph.check_drift_for_kind(
            &manifest,
            &OverrideMap::new(),
            &[],
            &BTreeMap::new(),
            LockfileKind::Bun,
        ) {
            DriftStatus::Stale { reason } => assert!(reason.contains("overrides")),
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn stale_drift_message_names_changed_override_key() {
        // Both sides have one entry, but the value differs. The reason
        // should name the key — the previous "lockfile: 1 entries,
        // manifest: 1 entries" message looked like nothing changed.
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .extra
            .insert("overrides".into(), serde_json::json!({"lodash": "5.0.0"}));
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph.overrides.insert("lodash".into(), "4.17.21".into());
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => {
                assert!(reason.contains("lodash"), "expected key in: {reason}");
                assert!(
                    reason.contains("4.17.21"),
                    "expected old value in: {reason}"
                );
                assert!(reason.contains("5.0.0"), "expected new value in: {reason}");
            }
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn stale_when_manifest_removes_override() {
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph.overrides.insert("lodash".into(), "4.17.21".into());
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => {
                assert!(reason.contains("removes"));
                assert!(reason.contains("lodash"));
            }
            DriftStatus::Fresh => panic!("expected Stale"),
        }
    }

    #[test]
    fn fresh_when_overrides_match() {
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .extra
            .insert("overrides".into(), serde_json::json!({"lodash": "4.17.21"}));
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph.overrides.insert("lodash".into(), "4.17.21".into());
        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn fresh_when_workspace_yaml_overrides_match_lockfile() {
        // pnpm v10 moved `overrides` to pnpm-workspace.yaml. When the
        // resolver wrote them into `self.overrides`, the drift check
        // must see the same map — otherwise the second install run
        // rejects the lockfile as stale with "manifest removes ..."
        // (reported in discussion #174).
        let manifest = make_manifest(&[("semver", "^7.5.0")]);
        let mut graph = make_graph(&[("semver", "^7.5.0", "semver@7.7.1")]);
        graph.overrides.insert("semver".into(), "7.7.1".into());
        let mut ws_overrides = OverrideMap::new();
        ws_overrides.insert("semver".into(), "7.7.1".into());
        assert_eq!(
            graph.check_drift(&manifest, &ws_overrides, &[], &BTreeMap::new()),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn workspace_yaml_overrides_win_over_package_json() {
        // When both pnpm-workspace.yaml and package.json declare an
        // override for the same key, the workspace yaml wins — pnpm
        // v10's precedence. The drift check must apply the merged
        // effective map.
        let mut manifest = make_manifest(&[("semver", "^7.5.0")]);
        manifest
            .extra
            .insert("overrides".into(), serde_json::json!({"semver": "7.0.0"}));
        let mut graph = make_graph(&[("semver", "^7.5.0", "semver@7.7.1")]);
        graph.overrides.insert("semver".into(), "7.7.1".into());
        let mut ws_overrides = OverrideMap::new();
        ws_overrides.insert("semver".into(), "7.7.1".into());
        assert_eq!(
            graph.check_drift(&manifest, &ws_overrides, &[], &BTreeMap::new()),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn fresh_when_override_catalog_ref_matches_lockfile_resolved() {
        // pnpm-workspace.yaml: `overrides: { lodash: "catalog:" }` with
        // `catalog: { lodash: 4.17.21 }`. pnpm writes the lockfile with
        // the resolved override value (`lodash: 4.17.21`), so a frozen
        // install comparing the raw `catalog:` string against the
        // resolved form would always read stale (discussion #174).
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph.overrides.insert("lodash".into(), "4.17.21".into());
        let mut ws_overrides = OverrideMap::new();
        ws_overrides.insert("lodash".into(), "catalog:".into());
        let mut catalogs = BTreeMap::new();
        let mut default_cat = BTreeMap::new();
        default_cat.insert("lodash".into(), "4.17.21".into());
        catalogs.insert("default".into(), default_cat);
        assert_eq!(
            graph.check_drift(&manifest, &ws_overrides, &[], &catalogs),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn fresh_when_override_named_catalog_ref_matches_lockfile_resolved() {
        // Named catalog variant: `overrides: { lodash: "catalog:evens" }`
        // resolves against `catalogs.evens.lodash`.
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph.overrides.insert("lodash".into(), "4.17.21".into());
        let mut ws_overrides = OverrideMap::new();
        ws_overrides.insert("lodash".into(), "catalog:evens".into());
        let mut catalogs = BTreeMap::new();
        let mut evens = BTreeMap::new();
        evens.insert("lodash".into(), "4.17.21".into());
        catalogs.insert("evens".into(), evens);
        assert_eq!(
            graph.check_drift(&manifest, &ws_overrides, &[], &catalogs),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn fresh_when_yarn_ancestor_override_catalog_ref_matches_lockfile() {
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph
            .overrides
            .insert("parent/lodash".into(), "4.17.21".into());
        let ws_overrides =
            OverrideMap::from([("parent/lodash".to_string(), "catalog:".to_string())]);
        let catalogs = BTreeMap::from([(
            "default".to_string(),
            BTreeMap::from([("lodash".to_string(), "4.17.21".to_string())]),
        )]);

        assert_eq!(
            graph.check_drift(&manifest, &ws_overrides, &[], &catalogs),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn catalog_overrides_resolve_slash_targets_with_comparators() {
        let overrides = OverrideMap::from([
            ("parent/lodash@>=4.0.0".to_string(), "catalog:".to_string()),
            (
                "parent/@scope/pkg@>1.0.0".to_string(),
                "catalog:".to_string(),
            ),
            ("parent@^1>123numeric".to_string(), "catalog:".to_string()),
        ]);
        let catalogs = BTreeMap::from([(
            "default".to_string(),
            BTreeMap::from([
                ("lodash".to_string(), "4.17.21".to_string()),
                ("@scope/pkg".to_string(), "2.0.0".to_string()),
                ("123numeric".to_string(), "1.0.0".to_string()),
            ]),
        )]);

        assert_eq!(
            overrides_with_catalogs(&overrides, &catalogs),
            OverrideMap::from([
                ("parent/lodash@>=4.0.0".to_string(), "4.17.21".to_string(),),
                ("parent/@scope/pkg@>1.0.0".to_string(), "2.0.0".to_string(),),
                ("parent@^1>123numeric".to_string(), "1.0.0".to_string()),
            ])
        );
    }

    #[test]
    fn stale_when_override_catalog_ref_diverges_from_lockfile() {
        // If the catalog moves to a new version, the resolved override
        // no longer matches the lockfile — drift must fire, not silently
        // accept.
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph.overrides.insert("lodash".into(), "4.17.21".into());
        let mut ws_overrides = OverrideMap::new();
        ws_overrides.insert("lodash".into(), "catalog:".into());
        let mut catalogs = BTreeMap::new();
        let mut default_cat = BTreeMap::new();
        default_cat.insert("lodash".into(), "4.17.22".into());
        catalogs.insert("default".into(), default_cat);
        match graph.check_drift(&manifest, &ws_overrides, &[], &catalogs) {
            DriftStatus::Stale { reason } => assert!(reason.contains("lodash")),
            other => panic!("expected stale, got {other:?}"),
        }
    }

    #[test]
    fn fresh_when_override_dollar_ref_matches_lockfile_resolved() {
        // pnpm's `$pkg` sibling-reference syntax: `overrides: { foo: "$zod" }`
        // resolves to the root's declared `zod` range and pnpm writes the
        // *resolved* value into the lockfile. A frozen install comparing the
        // raw `$zod` literal against the resolved `^4.3.5` would read stale
        // (issue #16). Drift must resolve the `$`-ref the same way the
        // install path does.
        let mut manifest = make_manifest(&[("zod", "^4.3.5")]);
        manifest.extra.insert(
            "overrides".into(),
            serde_json::json!({ "some-dep": "$zod" }),
        );
        let mut graph = make_graph(&[("zod", "^4.3.5", "zod@4.3.5")]);
        graph.overrides.insert("some-dep".into(), "^4.3.5".into());
        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh,
        );

        // The range it stands for can come from a catalog in its turn.
        let mut manifest = make_manifest(&[("zod", "catalog:")]);
        manifest.extra.insert(
            "overrides".into(),
            serde_json::json!({ "some-dep>zod": "$zod" }),
        );
        let catalog = BTreeMap::from([("zod".to_string(), "4.3.5".to_string())]);
        let catalogs = BTreeMap::from([("default".to_string(), catalog)]);
        for recorded in ["4.3.5", "catalog:"] {
            let mut graph = make_graph(&[("zod", "catalog:", "zod@4.3.5")]);
            graph
                .overrides
                .insert("some-dep>zod".into(), recorded.into());
            assert_eq!(
                graph.check_drift(&manifest, &OverrideMap::new(), &[], &catalogs),
                DriftStatus::Fresh,
                "{recorded}"
            );
        }
    }

    #[test]
    fn stale_when_override_dollar_ref_target_version_changes() {
        // The `$`-ref target moved (`zod` bumped to `^4.4.0`) but the
        // lockfile still records the old resolved override (`^4.3.5`).
        // Resolving the ref surfaces the divergence as drift.
        let mut manifest = make_manifest(&[("zod", "^4.4.0")]);
        manifest.extra.insert(
            "overrides".into(),
            serde_json::json!({ "some-dep": "$zod" }),
        );
        let mut graph = make_graph(&[("zod", "^4.4.0", "zod@4.4.0")]);
        graph.overrides.insert("some-dep".into(), "^4.3.5".into());
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => {
                assert!(reason.contains("some-dep"), "reason: {reason}")
            }
            other => panic!("expected stale, got {other:?}"),
        }
    }

    #[test]
    fn fresh_when_pnpm_wrote_override_rewritten_importer_spec() {
        // pnpm rewrites the importer `specifier:` to the post-override
        // value when a bare-name override applies, so a pnpm-generated
        // lockfile records `specifier: 4.17.21` even though
        // `package.json` still reads `^4.17.0`. Without override-aware
        // drift, every frozen install against a pnpm lockfile with
        // overrides reads stale (discussion #174).
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "lodash".into(),
                dep_path: "lodash@4.17.21".into(),
                dep_type: DepType::Production,
                specifier: Some("4.17.21".into()),
            }],
        );
        let mut graph = LockfileGraph {
            importers,
            ..Default::default()
        };
        graph.overrides.insert("lodash".into(), "4.17.21".into());
        let mut ws_overrides = OverrideMap::new();
        ws_overrides.insert("lodash".into(), "4.17.21".into());
        assert_eq!(
            graph.check_drift(&manifest, &ws_overrides, &[], &BTreeMap::new()),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn fresh_when_version_keyed_override_rewrites_importer_spec() {
        // Discussion #352: an override keyed by name+range
        // (`plist@<3.0.5` → `>=3.0.5`) rewrites the importer specifier
        // the same way bare-name overrides do. The drift check has to
        // parse the key and compare-by-rule, not by raw map lookup,
        // otherwise pnpm-written lockfiles read stale on every frozen
        // install when version-conditional overrides are in play.
        let manifest = make_manifest(&[("plist", "^3.0.4")]);
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "plist".into(),
                dep_path: "plist@3.0.6".into(),
                dep_type: DepType::Production,
                specifier: Some(">=3.0.5".into()),
            }],
        );
        let mut graph = LockfileGraph {
            importers,
            ..Default::default()
        };
        graph
            .overrides
            .insert("plist@<3.0.5".into(), ">=3.0.5".into());
        let mut ws_overrides = OverrideMap::new();
        ws_overrides.insert("plist@<3.0.5".into(), ">=3.0.5".into());
        assert_eq!(
            graph.check_drift(&manifest, &ws_overrides, &[], &BTreeMap::new()),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn override_rewritten_spec_reads_fresh_only_where_a_pnpm_writes_it() {
        let no_catalogs = BTreeMap::new();
        let drift = |overrides: &[(&str, &str)],
                     locked: &str,
                     declared: &str,
                     catalogs: &BTreeMap<String, BTreeMap<String, String>>| {
            let mut graph = make_graph(&[("semver", locked, &format!("semver@{locked}"))]);
            for (k, v) in overrides {
                graph.overrides.insert((*k).into(), (*v).into());
            }
            let overrides = graph.overrides.clone();
            graph.check_drift_for_kind(
                &make_manifest(&[("semver", declared)]),
                &overrides,
                &[],
                catalogs,
                LockfileKind::Pnpm,
            )
        };
        let stale = |status: DriftStatus| matches!(status, DriftStatus::Stale { .. });
        // Resolution applies `semver@>=7.5.0` to `^7.0.0`, which it
        // intersects, and records `7.6.0`; moving the manifest to `<7`
        // takes the override off, so that pin is stale.
        let one = [("semver@>=7.5.0", "7.6.0")];
        assert_eq!(
            drift(&one, "7.6.0", "^7.0.0", &no_catalogs),
            DriftStatus::Fresh
        );
        assert!(stale(drift(&one, "7.6.0", "<7", &no_catalogs)));
        // A range-keyed rule declared after a bare one outranks it in every
        // pnpm, so the bare rule's pin from before the manifest moved to
        // `^7.0.0` is stale.
        let bare = [("semver", "6.3.1"), ("semver@^7", "7.7.0")];
        assert_eq!(
            drift(&bare, "7.7.0", "^7.0.0", &no_catalogs),
            DriftStatus::Fresh
        );
        assert!(stale(drift(&bare, "6.3.1", "^7.0.0", &no_catalogs)));
        // Declared before it, pnpm through 11.28.12 takes the bare rule.
        assert_eq!(
            drift(&[bare[1], bare[0]], "6.3.1", "^7.0.0", &no_catalogs),
            DriftStatus::Fresh
        );
        // An override applies once, so one that matches only the value
        // another wrote never comes into it.
        let chain = [("semver@^7", "6.3.1"), ("semver@^6", "6.3.2")];
        assert_eq!(
            drift(&chain, "6.3.1", "^7.0.0", &no_catalogs),
            DriftStatus::Fresh
        );
        assert!(stale(drift(&chain, "6.3.2", "^7.0.0", &no_catalogs)));
        // Nor does a declaration that every pnpm removes stay. One taking the
        // bare rule, declared last, keeps this one.
        let gone = [("semver@^7", "-"), ("semver", "^7.0.0")];
        assert!(stale(drift(&gone[..1], "^7.0.0", "^7.0.0", &no_catalogs)));
        assert_eq!(
            drift(&gone, "^7.0.0", "^7.0.0", &no_catalogs),
            DriftStatus::Fresh
        );
        // pnpm applies `test>semver` to the project `test`.
        let scoped = [("semver", "6.3.1"), ("test>semver", "7.7.0")];
        assert_eq!(
            drift(&scoped, "7.7.0", "^7.0.0", &no_catalogs),
            DriftStatus::Fresh
        );
        assert!(stale(drift(&scoped, "6.3.1", "^7.0.0", &no_catalogs)));
        // For a `catalog:` dependency, pnpm through 11.28.11 takes the bare
        // rule's `6.3.1`. From 11.28.12 it matches `semver@^6` to the catalog's
        // own `6.3.1`, and writes `6.3.0`.
        let catalogs = BTreeMap::from([(
            "default".to_string(),
            BTreeMap::from([("semver".to_string(), "6.3.1".to_string())]),
        )]);
        let catalog = [("semver", "6.3.1"), ("semver@^6", "6.3.0")];
        assert_eq!(
            drift(&catalog, "6.3.1", "catalog:", &catalogs),
            DriftStatus::Fresh
        );
        assert_eq!(
            drift(&catalog, "6.3.0", "catalog:", &catalogs),
            DriftStatus::Fresh
        );
        // Every pnpm applies a bare rule to the reference. A range-keyed one
        // leaves it to pnpm through 11.28.11.
        assert!(stale(drift(&catalog, "catalog:", "catalog:", &catalogs)));
        assert_eq!(
            drift(&catalog[1..], "catalog:", "catalog:", &catalogs),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn a_dependency_an_override_removes_is_not_missing() {
        for (key, removes) in [("test>semver", true), ("semver@^6", false)] {
            let mut graph = make_graph(&[]);
            graph.overrides.insert(key.into(), "-".into());
            let status = graph.check_drift_for_kind(
                &make_manifest(&[("semver", "^7.0.0")]),
                &graph.overrides.clone(),
                &[],
                &BTreeMap::new(),
                LockfileKind::Pnpm,
            );
            assert_eq!(status == DriftStatus::Fresh, removes, "{key}: {status:?}");
        }
    }

    #[test]
    fn a_nested_override_decides_the_dependencies_of_a_linked_project() {
        let project = |name: &str, dependencies: &[(&str, &str)]| PackageJson {
            name: Some(name.to_string()),
            ..make_manifest(dependencies)
        };
        let manifests = [
            (".".to_string(), project("app", &[])),
            ("outer".to_string(), project("outer", &[("inner", "*")])),
            (
                "inner".to_string(),
                project("inner", &[("semver", "^7.0.0")]),
            ),
        ];
        for (locked, fresh) in [("7.6.0", true), ("^7.0.0", false), ("7.7.0", false)] {
            let mut graph = make_graph(&[]);
            let link = make_graph(&[("inner", "*", "inner@link:inner")]);
            let held = make_graph(&[("semver", locked, "semver@7.6.0")]);
            for (path, one) in [("outer", link), ("inner", held)] {
                graph
                    .importers
                    .extend(one.importers.into_values().map(|deps| (path.into(), deps)));
            }
            graph
                .overrides
                .insert("outer>**>semver".into(), "7.6.0".into());
            let status = graph.check_drift_workspace_for_kind(
                Projects::unlinked(&manifests),
                &graph.overrides.clone(),
                &[],
                &BTreeMap::new(),
                true,
                LockfileKind::Aube,
            );
            assert_eq!(status == DriftStatus::Fresh, fresh, "{locked}: {status:?}");
        }
    }

    #[test]
    fn fresh_when_workspace_yaml_ignored_optional_matches_lockfile() {
        // Same drift-shaped bug as overrides: the resolver unions
        // `ignoredOptionalDependencies` from package.json and
        // pnpm-workspace.yaml, so the lockfile's
        // `ignored_optional_dependencies` carries the union, and the
        // drift check has to see the same union or the next
        // `--frozen-lockfile` run fails with "manifest removes".
        let manifest = make_manifest(&[("lodash", "^4.17.0")]);
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        graph
            .ignored_optional_dependencies
            .insert("fsevents".to_string());
        let ws_ignored = vec!["fsevents".to_string()];
        assert_eq!(
            graph.check_drift(
                &manifest,
                &OverrideMap::new(),
                &ws_ignored,
                &BTreeMap::new()
            ),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn fresh_when_optional_dep_was_recorded_as_skipped() {
        // Regression: a platform-skipped optional dep would otherwise
        // loop forever as "manifest adds X". When the previous
        // resolve recorded it under skipped_optional_dependencies with
        // a matching specifier, drift must report Fresh.
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .optional_dependencies
            .insert("fsevents".into(), "^2.3.0".into());
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        let mut inner = BTreeMap::new();
        inner.insert("fsevents".to_string(), "^2.3.0".to_string());
        graph
            .skipped_optional_dependencies
            .insert(".".to_string(), inner);
        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn stale_when_new_optional_dep_was_never_seen() {
        // Cursor Bugbot regression: a brand-new optional dep that the
        // previous resolve never saw must trigger drift, otherwise it
        // would silently never get installed. Distinct from a
        // platform-skipped optional, which has an entry in
        // `skipped_optional_dependencies`.
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .optional_dependencies
            .insert("fsevents".into(), "^2.3.0".into());
        let graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("fsevents"), "{reason}"),
            DriftStatus::Fresh => panic!("expected Stale on new optional dep"),
        }
    }

    #[test]
    fn stale_when_skipped_optional_dep_specifier_changes() {
        // The user bumped the range on a previously-skipped optional;
        // the recorded specifier no longer matches the manifest, so we
        // need to re-resolve.
        let mut manifest = make_manifest(&[("lodash", "^4.17.0")]);
        manifest
            .optional_dependencies
            .insert("fsevents".into(), "^2.4.0".into());
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        let mut inner = BTreeMap::new();
        inner.insert("fsevents".to_string(), "^2.3.0".to_string());
        graph
            .skipped_optional_dependencies
            .insert(".".to_string(), inner);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("fsevents"), "{reason}"),
            DriftStatus::Fresh => panic!("expected Stale on skipped optional spec change"),
        }
    }

    #[test]
    fn stale_when_skipped_optional_is_promoted_to_required() {
        // Cursor Bugbot regression: if the user moves a previously-
        // skipped optional into `dependencies` (same specifier), the
        // skipped-list exemption must NOT fire — the dep is now
        // required and the lockfile genuinely doesn't include it.
        let mut manifest = make_manifest(&[("lodash", "^4.17.0"), ("fsevents", "^2.3.0")]);
        // Note: fsevents lives in `dependencies`, not
        // `optional_dependencies`, even though the lockfile recorded
        // it under skipped optionals from a previous resolve.
        manifest.optional_dependencies.clear();
        let mut graph = make_graph(&[("lodash", "^4.17.0", "lodash@4.17.21")]);
        let mut inner = BTreeMap::new();
        inner.insert("fsevents".to_string(), "^2.3.0".to_string());
        graph
            .skipped_optional_dependencies
            .insert(".".to_string(), inner);
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("fsevents"), "{reason}"),
            DriftStatus::Fresh => {
                panic!("expected Stale: skipped-optional exemption must not apply to required deps")
            }
        }
    }

    #[test]
    fn stale_when_optional_dep_specifier_changes_in_lockfile() {
        // Spec changes on optionals that *are* present must still
        // drift, so the resolver re-runs when the user bumps a range.
        let mut manifest = make_manifest(&[]);
        manifest
            .optional_dependencies
            .insert("fsevents".into(), "^2.4.0".into());
        let mut graph = make_graph(&[]);
        graph.importers.get_mut(".").unwrap().push(DirectDep {
            name: "fsevents".into(),
            dep_path: "fsevents@2.3.0".into(),
            dep_type: DepType::Optional,
            specifier: Some("^2.3.0".into()),
        });
        match graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()) {
            DriftStatus::Stale { reason } => assert!(reason.contains("fsevents"), "{reason}"),
            DriftStatus::Fresh => panic!("expected Stale on optional spec change"),
        }
    }

    #[test]
    fn fresh_for_empty_manifest_and_lockfile() {
        let manifest = make_manifest(&[]);
        let graph = make_graph(&[]);
        assert_eq!(
            graph.check_drift(&manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn workspace_drift_detects_change_in_non_root_importer() {
        // Build a graph with two importers: root and packages/app.
        let root_dep = DirectDep {
            name: "lodash".into(),
            dep_path: "lodash@4.17.21".into(),
            dep_type: DepType::Production,
            specifier: Some("^4.17.0".into()),
        };
        let app_dep = DirectDep {
            name: "express".into(),
            dep_path: "express@4.18.0".into(),
            dep_type: DepType::Production,
            specifier: Some("^4.18.0".into()),
        };
        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), vec![root_dep]);
        importers.insert("packages/app".to_string(), vec![app_dep]);
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        };

        let root_manifest = make_manifest(&[("lodash", "^4.17.0")]);
        // App manifest changed express to ^5.0.0 — should be detected as stale.
        let app_manifest = make_manifest(&[("express", "^5.0.0")]);

        let workspace_manifests = vec![
            (".".to_string(), root_manifest.clone()),
            ("packages/app".to_string(), app_manifest),
        ];
        match graph.check_drift_workspace(
            &workspace_manifests,
            &OverrideMap::new(),
            &[],
            &BTreeMap::new(),
            true,
        ) {
            DriftStatus::Stale { reason } => {
                assert!(reason.contains("packages/app"));
                assert!(reason.contains("express"));
            }
            DriftStatus::Fresh => panic!("expected Stale"),
        }

        // Single-importer check_drift on root only would say Fresh.
        assert_eq!(
            graph.check_drift(&root_manifest, &OverrideMap::new(), &[], &BTreeMap::new()),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn filter_deps_prunes_dev_only_subtree() {
        // Graph: prod-root (foo) + dev-root (jest) with transitive chains.
        // After filtering out Dev, jest + its transitives should be pruned,
        // foo + its transitives should remain.
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "foo".into(),
                    dep_path: "foo@1.0.0".into(),
                    dep_type: DepType::Production,
                    specifier: Some("^1.0.0".into()),
                },
                DirectDep {
                    name: "jest".into(),
                    dep_path: "jest@29.0.0".into(),
                    dep_type: DepType::Dev,
                    specifier: Some("^29.0.0".into()),
                },
            ],
        );

        let mut packages = BTreeMap::new();
        let mut foo_deps = BTreeMap::new();
        foo_deps.insert("bar".to_string(), "2.0.0".to_string());
        packages.insert(
            "foo@1.0.0".to_string(),
            LockedPackage {
                name: "foo".into(),
                version: "1.0.0".into(),
                integrity: None,
                dependencies: foo_deps,
                dep_path: "foo@1.0.0".into(),
                ..Default::default()
            },
        );
        packages.insert(
            "bar@2.0.0".to_string(),
            LockedPackage {
                name: "bar".into(),
                version: "2.0.0".into(),
                integrity: None,
                dependencies: BTreeMap::new(),
                dep_path: "bar@2.0.0".into(),
                ..Default::default()
            },
        );
        let mut jest_deps = BTreeMap::new();
        jest_deps.insert("jest-core".to_string(), "29.0.0".to_string());
        packages.insert(
            "jest@29.0.0".to_string(),
            LockedPackage {
                name: "jest".into(),
                version: "29.0.0".into(),
                integrity: None,
                dependencies: jest_deps,
                dep_path: "jest@29.0.0".into(),
                ..Default::default()
            },
        );
        packages.insert(
            "jest-core@29.0.0".to_string(),
            LockedPackage {
                name: "jest-core".into(),
                version: "29.0.0".into(),
                integrity: None,
                dependencies: BTreeMap::new(),
                dep_path: "jest-core@29.0.0".into(),
                ..Default::default()
            },
        );

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };

        let prod = graph.filter_deps(|d| d.dep_type != DepType::Dev);

        // Direct deps: only foo, jest dropped
        let roots = prod.root_deps();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].name, "foo");

        // Reachable packages: foo + bar (transitive), NOT jest or jest-core
        assert!(prod.packages.contains_key("foo@1.0.0"));
        assert!(prod.packages.contains_key("bar@2.0.0"));
        assert!(!prod.packages.contains_key("jest@29.0.0"));
        assert!(!prod.packages.contains_key("jest-core@29.0.0"));
    }

    // Regression for #50 feedback: `filter_deps` is a structural
    // operation and must preserve the source graph's `settings:`
    // metadata. A filtered graph that's handed to the lockfile writer
    // (as `aube prune` does today) would otherwise reset
    // `autoInstallPeers` to its default and silently flip the user's
    // choice on the next install.
    #[test]
    fn filter_deps_preserves_lockfile_settings() {
        let graph = LockfileGraph {
            importers: BTreeMap::new(),
            packages: BTreeMap::new(),
            settings: LockfileSettings {
                auto_install_peers: false,
                exclude_links_from_lockfile: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let filtered = graph.filter_deps(|_| true);
        assert!(!filtered.settings.auto_install_peers);
        assert!(filtered.settings.exclude_links_from_lockfile);
    }

    #[test]
    fn filter_deps_keeps_shared_transitive_reachable_via_prod() {
        // Graph: prod foo → shared, dev jest → shared
        // Filtering out Dev should still keep `shared` because foo → shared
        // keeps it reachable.
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "foo".into(),
                    dep_path: "foo@1.0.0".into(),
                    dep_type: DepType::Production,
                    specifier: Some("^1.0.0".into()),
                },
                DirectDep {
                    name: "jest".into(),
                    dep_path: "jest@29.0.0".into(),
                    dep_type: DepType::Dev,
                    specifier: Some("^29.0.0".into()),
                },
            ],
        );

        let mut packages = BTreeMap::new();
        for (name, ver, deps) in [
            ("foo", "1.0.0", vec![("shared", "1.0.0")]),
            ("jest", "29.0.0", vec![("shared", "1.0.0")]),
            ("shared", "1.0.0", vec![]),
        ] {
            let mut dep_map = BTreeMap::new();
            for (n, v) in deps {
                dep_map.insert(n.to_string(), v.to_string());
            }
            packages.insert(
                format!("{name}@{ver}"),
                LockedPackage {
                    name: name.into(),
                    version: ver.into(),
                    integrity: None,
                    dependencies: dep_map,
                    dep_path: format!("{name}@{ver}"),
                    ..Default::default()
                },
            );
        }

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let prod = graph.filter_deps(|d| d.dep_type != DepType::Dev);

        assert!(prod.packages.contains_key("foo@1.0.0"));
        assert!(prod.packages.contains_key("shared@1.0.0"));
        assert!(!prod.packages.contains_key("jest@29.0.0"));
    }

    #[test]
    fn subset_to_importer_returns_none_for_missing_importer() {
        let graph = LockfileGraph {
            importers: BTreeMap::new(),
            packages: BTreeMap::new(),
            ..Default::default()
        };
        assert!(graph.subset_to_importer("packages/lib", |_| true).is_none());
    }

    #[test]
    fn subset_to_importer_keeps_only_requested_importer_transitive_closure() {
        // Workspace graph with two importers that own independent
        // subtrees: packages/lib pulls is-odd → is-number, packages/app
        // pulls express. Subsetting to packages/lib must yield a graph
        // rooted at `.` containing only is-odd + is-number, with
        // express pruned. Matches what `aube deploy --filter @test/lib`
        // should write into the target.
        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), vec![]);
        importers.insert(
            "packages/lib".to_string(),
            vec![DirectDep {
                name: "is-odd".into(),
                dep_path: "is-odd@3.0.1".into(),
                dep_type: DepType::Production,
                specifier: Some("^3.0.1".into()),
            }],
        );
        importers.insert(
            "packages/app".to_string(),
            vec![DirectDep {
                name: "express".into(),
                dep_path: "express@4.18.0".into(),
                dep_type: DepType::Production,
                specifier: Some("^4.18.0".into()),
            }],
        );

        let mut packages = BTreeMap::new();
        let mut is_odd_deps = BTreeMap::new();
        is_odd_deps.insert("is-number".to_string(), "6.0.0".to_string());
        packages.insert(
            "is-odd@3.0.1".to_string(),
            LockedPackage {
                name: "is-odd".into(),
                version: "3.0.1".into(),
                dependencies: is_odd_deps,
                dep_path: "is-odd@3.0.1".into(),
                ..Default::default()
            },
        );
        packages.insert(
            "is-number@6.0.0".to_string(),
            LockedPackage {
                name: "is-number".into(),
                version: "6.0.0".into(),
                dep_path: "is-number@6.0.0".into(),
                ..Default::default()
            },
        );
        packages.insert(
            "express@4.18.0".to_string(),
            LockedPackage {
                name: "express".into(),
                version: "4.18.0".into(),
                dep_path: "express@4.18.0".into(),
                ..Default::default()
            },
        );

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let subset = graph
            .subset_to_importer("packages/lib", |_| true)
            .expect("packages/lib importer present");

        assert_eq!(subset.importers.len(), 1);
        let roots = subset.root_deps();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].name, "is-odd");

        assert!(subset.packages.contains_key("is-odd@3.0.1"));
        assert!(subset.packages.contains_key("is-number@6.0.0"));
        assert!(!subset.packages.contains_key("express@4.18.0"));
    }

    #[test]
    fn subset_to_importer_honors_keep_predicate_for_prod_deploys() {
        // packages/lib has both prod (is-odd) and dev (jest) deps.
        // `aube deploy --prod` should pass `|d| d.dep_type != Dev` as
        // the keep filter; the resulting subset retains only is-odd
        // so drift against the target's dev-stripped manifest stays
        // clean.
        let mut importers = BTreeMap::new();
        importers.insert(
            "packages/lib".to_string(),
            vec![
                DirectDep {
                    name: "is-odd".into(),
                    dep_path: "is-odd@3.0.1".into(),
                    dep_type: DepType::Production,
                    specifier: Some("^3.0.1".into()),
                },
                DirectDep {
                    name: "jest".into(),
                    dep_path: "jest@29.0.0".into(),
                    dep_type: DepType::Dev,
                    specifier: Some("^29.0.0".into()),
                },
            ],
        );
        let mut packages = BTreeMap::new();
        packages.insert(
            "is-odd@3.0.1".to_string(),
            LockedPackage {
                name: "is-odd".into(),
                version: "3.0.1".into(),
                dep_path: "is-odd@3.0.1".into(),
                ..Default::default()
            },
        );
        packages.insert(
            "jest@29.0.0".to_string(),
            LockedPackage {
                name: "jest".into(),
                version: "29.0.0".into(),
                dep_path: "jest@29.0.0".into(),
                ..Default::default()
            },
        );
        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };

        let prod = graph
            .subset_to_importer("packages/lib", |d| d.dep_type != DepType::Dev)
            .expect("importer present");
        let roots = prod.root_deps();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].name, "is-odd");
        assert!(prod.packages.contains_key("is-odd@3.0.1"));
        assert!(!prod.packages.contains_key("jest@29.0.0"));
    }

    #[test]
    fn subset_to_importer_preserves_graph_settings() {
        // Structural pruning, not a resolution-mode reset: a deploy
        // into a target that uses the source workspace's settings
        // header (autoInstallPeers / lockfileIncludeTarballUrl)
        // should write them through unchanged so a frozen install in
        // the target sees the same resolution-mode state.
        let mut importers = BTreeMap::new();
        importers.insert("packages/lib".to_string(), vec![]);
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            settings: LockfileSettings {
                auto_install_peers: false,
                exclude_links_from_lockfile: true,
                lockfile_include_tarball_url: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let subset = graph.subset_to_importer("packages/lib", |_| true).unwrap();
        assert!(!subset.settings.auto_install_peers);
        assert!(subset.settings.exclude_links_from_lockfile);
        assert!(subset.settings.lockfile_include_tarball_url);
    }

    #[test]
    fn subset_to_importer_rekeys_skipped_optionals_to_root() {
        // `skipped_optional_dependencies` is per-importer. After
        // subsetting, only the retained importer's entry should
        // survive — rekeyed to `.` so a frozen install in the target
        // (which has exactly one importer) doesn't see ghost entries.
        let mut importers = BTreeMap::new();
        importers.insert("packages/lib".to_string(), vec![]);
        importers.insert("packages/app".to_string(), vec![]);
        let mut skipped = BTreeMap::new();
        let mut lib_skip = BTreeMap::new();
        lib_skip.insert("fsevents".to_string(), "^2".to_string());
        skipped.insert("packages/lib".to_string(), lib_skip);
        let mut app_skip = BTreeMap::new();
        app_skip.insert("ghost".to_string(), "*".to_string());
        skipped.insert("packages/app".to_string(), app_skip);
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            skipped_optional_dependencies: skipped,
            ..Default::default()
        };
        let subset = graph.subset_to_importer("packages/lib", |_| true).unwrap();
        assert_eq!(subset.skipped_optional_dependencies.len(), 1);
        let root = subset.skipped_optional_dependencies.get(".").unwrap();
        assert!(root.contains_key("fsevents"));
        assert!(!root.contains_key("ghost"));
    }

    #[test]
    fn drift_fresh_when_two_sections_carry_different_specs() {
        // The dual-section case with a DIFFERENT specifier per section. The
        // by-name specifier map keeps only whichever row collected last, so
        // one of the two declarations was always compared against the other's
        // specifier and a faithful lockfile reported "manifest says ^1,
        // lockfile says ^2".
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "foo".into(),
                    dep_path: "foo@1.0.0".into(),
                    dep_type: DepType::Production,
                    specifier: Some("^1".into()),
                },
                DirectDep {
                    name: "foo".into(),
                    dep_path: "foo@2.0.0".into(),
                    dep_type: DepType::Dev,
                    specifier: Some("^2".into()),
                },
            ],
        );
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        };
        let mut manifest = make_manifest(&[("foo", "^1")]);
        manifest.dev_dependencies.insert("foo".into(), "^2".into());

        assert_eq!(
            graph.check_drift_workspace(
                &[(".".to_string(), manifest)],
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn drift_stale_when_a_sectioned_spec_really_does_differ() {
        // Guards the lookup above from degenerating into "accept anything with
        // the right section": the manifest's dev spec disagrees with the dev
        // row, and that is still drift.
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "foo".into(),
                dep_path: "foo@2.0.0".into(),
                dep_type: DepType::Dev,
                specifier: Some("^2".into()),
            }],
        );
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        };
        let mut manifest = make_manifest(&[]);
        manifest.dev_dependencies.insert("foo".into(), "^3".into());

        assert!(matches!(
            graph.check_drift_workspace(
                &[(".".to_string(), manifest)],
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Stale { .. }
        ));
    }

    #[test]
    fn drift_checks_only_the_section_that_replaces_the_others() {
        // A name declared in several sections is installed from one of them,
        // and pnpm's lockfile and npm's reader record only that row.
        let graph = |section: DepType, spec: &str| {
            let mut importers = BTreeMap::new();
            importers.insert(
                ".".to_string(),
                vec![DirectDep {
                    name: "foo".into(),
                    dep_path: "foo@2.0.0".into(),
                    dep_type: section,
                    specifier: Some(spec.into()),
                }],
            );
            LockfileGraph {
                importers,
                packages: BTreeMap::new(),
                ..Default::default()
            }
        };
        let check = |graph: &LockfileGraph, other: (&str, &str), kind: LockfileKind| {
            let mut manifest = make_manifest(&[("foo", "^1")]);
            let (section, spec) = other;
            let into = match section {
                "dev" => &mut manifest.dev_dependencies,
                _ => &mut manifest.optional_dependencies,
            };
            into.insert("foo".into(), spec.into());
            graph.check_drift_workspace_for_kind(
                Projects::unlinked(&[(".".to_string(), manifest)]),
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
                kind,
            )
        };

        // pnpm installs the optional one.
        let pnpm = graph(DepType::Optional, "^2");
        assert_eq!(
            check(&pnpm, ("optional", "^2"), LockfileKind::Pnpm),
            DriftStatus::Fresh
        );
        assert!(matches!(
            check(&pnpm, ("optional", "^3"), LockfileKind::Pnpm),
            DriftStatus::Stale { .. }
        ));
        // npm installs the dev one.
        let npm = graph(DepType::Dev, "^2");
        assert_eq!(
            check(&npm, ("dev", "^2"), LockfileKind::Npm),
            DriftStatus::Fresh
        );
        assert!(matches!(
            check(&npm, ("dev", "^3"), LockfileKind::Npm),
            DriftStatus::Stale { .. }
        ));
        // bun records every declaration, so one it lacks was added since, unless
        // the root's optional one replaces it.
        let bun = graph(DepType::Production, "^1");
        assert!(matches!(
            check(&bun, ("dev", "^2"), LockfileKind::Bun),
            DriftStatus::Stale { .. }
        ));
        assert_eq!(
            check(&pnpm, ("optional", "^2"), LockfileKind::Bun),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn drift_stale_when_only_the_section_installed_from_moves() {
        // Declaring `foo` in `devDependencies` too moves npm's install of it
        // there, so `--prod` must leave it out, though no specifier changed.
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "foo".into(),
                dep_path: "foo@1.0.0".into(),
                dep_type: DepType::Production,
                specifier: Some("^1".into()),
            }],
        );
        let graph = LockfileGraph {
            importers,
            ..Default::default()
        };
        let mut manifest = make_manifest(&[("foo", "^1")]);
        manifest.dev_dependencies.insert("foo".into(), "^1".into());
        let check = |manifests: &[(String, PackageJson)]| {
            graph.check_drift_workspace_for_kind(
                Projects::unlinked(manifests),
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
                LockfileKind::Npm,
            )
        };
        assert!(matches!(
            check(&[(".".to_string(), manifest.clone())]),
            DriftStatus::Stale { .. }
        ));

        // Unless `foo` is a member, which npm's root links in every mode.
        let mut member = make_manifest(&[]);
        member.name = Some("foo".into());
        let mut graph = graph.clone();
        graph.importers.insert("packages/foo".into(), Vec::new());
        assert_eq!(
            graph.check_drift_workspace_for_kind(
                Projects::unlinked(&[
                    (".".to_string(), manifest),
                    ("packages/foo".to_string(), member)
                ]),
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
                LockfileKind::Npm,
            ),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn drift_reads_an_npm_member_link_from_the_declaration_npm_keeps() {
        // npm never reads a `dependencies` entry that `optionalDependencies`
        // also names, so its lockfile records the root's link to member `a`
        // from the optional declaration, as a production row.
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "a".into(),
                dep_path: "a@1.0.0".into(),
                dep_type: DepType::Production,
                specifier: Some("file:./packages/a".into()),
            }],
        );
        importers.insert("packages/a".into(), Vec::new());
        let graph = LockfileGraph {
            importers,
            ..Default::default()
        };
        let mut member = make_manifest(&[]);
        member.name = Some("a".into());
        let check = |dependency: &str, optional: Option<&str>| {
            let mut root = make_manifest(&[("a", dependency)]);
            root.optional_dependencies
                .extend(optional.map(|spec| ("a".to_string(), spec.to_string())));
            graph.check_drift_workspace_for_kind(
                Projects::unlinked(&[
                    (".".to_string(), root),
                    ("packages/a".to_string(), member.clone()),
                ]),
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
                LockfileKind::Npm,
            )
        };
        assert_eq!(
            check("file:./other", Some("file:./packages/a")),
            DriftStatus::Fresh
        );
        for (dependency, optional) in [("file:./other", Some("*")), ("file:./other", None)] {
            assert!(
                matches!(check(dependency, optional), DriftStatus::Stale { .. }),
                "dependencies.a = {dependency}, optionalDependencies.a = {optional:?}"
            );
        }
    }

    #[test]
    fn a_change_to_any_declaration_npm_records_is_drift_of_its_own() {
        // npm records every section that declares a name. `npm install`
        // rewrites its lockfile when one changes, and `npm ci` goes by
        // `devDependencies`, the one it installs from.
        use DepType::{Dev, Production};
        let declaring = |declared: &[(DepType, &str)]| {
            let mut manifest = make_manifest(&[]);
            for (section, spec) in declared {
                let into = match section {
                    Dev => &mut manifest.dev_dependencies,
                    _ => &mut manifest.dependencies,
                };
                into.insert("foo".into(), spec.to_string());
            }
            manifest
        };
        let check = |recorded: &[(DepType, &str)], declared: &[(DepType, &str)]| {
            let entry = crate::npm::project_fields(".", &declaring(recorded));
            let graph = LockfileGraph {
                importers: [(
                    ".".to_string(),
                    vec![DirectDep {
                        name: "foo".into(),
                        dep_path: "foo@2.0.0".into(),
                        dep_type: Dev,
                        specifier: Some("^2".into()),
                    }],
                )]
                .into(),
                recorded_projects: [(".".to_string(), entry)].into(),
                ..Default::default()
            };
            let manifest = declaring(declared);
            let manifests = [(".".to_string(), manifest)];
            let projects = Projects::unlinked(&manifests);
            let installed = graph.check_drift_workspace_for_kind(
                projects,
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
                LockfileKind::Npm,
            );
            assert_eq!(installed, DriftStatus::Fresh, "{recorded:?}, {declared:?}");
            graph.check_projects_drift(LockfileKind::Npm, projects, false)
        };
        let both = [(Production, "^1"), (Dev, "^2")];
        assert_eq!(check(&both[..], &both[..]), DriftStatus::Fresh);
        for (recorded, declared) in [
            (&both[..], &[(Production, "^3"), (Dev, "^2")][..]),
            (&both[..], &[(Dev, "^2")][..]),
            (&[(Dev, "^2")][..], &both[..]),
        ] {
            assert!(
                matches!(check(recorded, declared), DriftStatus::Stale { .. }),
                "recorded {recorded:?}, declared {declared:?}"
            );
        }
    }

    /// Whatever a lockfile copies from a `package.json`, a change to it is noticed twice:
    /// by the comparison with the lockfile, which is up to date after a write, and
    /// before that by the digest that lets an install end early.
    #[test]
    fn a_change_to_any_field_a_lockfile_copies_from_a_project_is_noticed() {
        use serde_json::{Value, json};
        let full = json!({
            "name": "@acme/app",
            "version": "1.2.3",
            "license": { "type": "MIT" },
            "engines": ["node >= 20"],
            "os": "linux",
            "cpu": ["x64"],
            "libc": "glibc",
            "funding": "https://example.com/fund",
            "deprecated": "use another one",
            "bin": "cli.js",
            "scripts": { "install": "node install.js" },
            "workspaces": ["packages/*"],
            "dependencies": { "a": "1.0.0" },
            "devDependencies": { "b": "1.0.0" },
            "optionalDependencies": { "c": "1.0.0" },
            "peerDependencies": { "d": "1.0.0", "e": "1.0.0" },
            "peerDependenciesMeta": { "d": {}, "e": { "optional": true } },
            "bundleDependencies": true,
            "acceptDependencies": { "a": "2.0.0" },
        });
        let mut folder = full.clone();
        folder.as_object_mut().unwrap().shift_remove("bin");
        folder["directories"] = json!({ "bin": "bin" });
        let bun = [
            "name",
            "version",
            "bin",
            "peerDependencies",
            "peerDependenciesMeta",
        ];
        let bun_folder = ["directories"];
        let all: Vec<&str> = full
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for (kind, importer, package, copied) in [
            (LockfileKind::Npm, ".", &full, &all[..]),
            (LockfileKind::Npm, "packages/app", &full, &all[..]),
            (LockfileKind::Bun, ".", &full, &bun[3..]),
            (LockfileKind::Bun, "packages/app", &full, &bun[..]),
            (LockfileKind::Bun, "packages/app", &folder, &bun_folder[..]),
        ] {
            let project = tempfile::TempDir::new().unwrap();
            let parsed = |package: &Value| -> aube_manifest::PackageJson {
                serde_json::from_value(package.clone()).unwrap()
            };
            let mut packages = BTreeMap::from([(".", json!({ "name": "root" }))]);
            packages.insert(importer, package.clone());
            for (dir, package) in &packages {
                let dir = project.path().join(dir);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("package.json"), package.to_string()).unwrap();
            }
            let importers = packages.keys().map(|dir| (dir.to_string(), Vec::new()));
            let graph = LockfileGraph {
                importers: importers.collect(),
                packages: member_link(importer, "@acme/app"),
                ..Default::default()
            };
            let root = parsed(&packages["."]);
            crate::write_lockfile_as(project.path(), &graph, &root, kind).unwrap();
            let written = crate::parse_lockfile(project.path(), &root).unwrap();
            let check = |package: &Value| {
                let manifests = [(importer.to_string(), parsed(package))];
                let read = |path: &Path| aube_manifest::PackageJson::from_path(path).ok();
                let projects = Projects {
                    root: project.path(),
                    manifests: &manifests,
                    read: &read,
                };
                assert_eq!(written.unlisted_project(&manifests), None);
                written.check_projects_drift(kind, projects, false)
            };
            assert_eq!(check(package), DriftStatus::Fresh, "{kind:?} {importer}");
            for field in package.as_object().unwrap().keys() {
                let mut changed = package.clone();
                changed.as_object_mut().unwrap().shift_remove(field);
                let stale = check(&changed) != DriftStatus::Fresh;
                let expected = copied.contains(&field.as_str());
                assert!(stale || !expected, "{kind:?} {importer}: {field}");
                let digest = aube_util::hash::manifest_install_shape_digest;
                assert!(
                    !stale || digest(package) != digest(&changed),
                    "{kind:?} {importer}: {field} is not in the digest"
                );
            }
        }
    }

    #[test]
    fn what_npm_records_in_another_form_has_not_changed() {
        let project = tempfile::TempDir::new().unwrap();
        // npm lists the commands in the folder, and `lib` is a submodule nobody checked out.
        let lock = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "app",
      "dependencies": { "lib": "file:lib" },
      "devDependencies": {},
      "bin": { "tool": "commands/tool" }
    },
    "lib": { "version": "1.0.0", "license": "MIT" },
    "node_modules/lib": { "resolved": "lib", "link": true }
  }
}"#;
        std::fs::write(project.path().join("package-lock.json"), lock).unwrap();
        let root: aube_manifest::PackageJson = serde_json::from_value(serde_json::json!({
            "name": "app",
            "version": "",
            "dependencies": { "lib": "file:lib" },
            "devDependencies": {},
            "directories": { "bin": "commands" },
        }))
        .unwrap();
        let graph = crate::parse_lockfile(project.path(), &root).unwrap();
        assert!(graph.recorded_projects.contains_key("lib"));
        let manifests = [(".".to_string(), root)];
        let projects = Projects::unlinked(&manifests);
        let found = graph.check_projects_drift(LockfileKind::Npm, projects, false);
        assert_eq!(found, DriftStatus::Fresh);
    }

    /// The link a lockfile has for the workspace's member `name` at `dir`.
    fn member_link(dir: &str, name: &str) -> BTreeMap<String, LockedPackage> {
        let link = LocalSource::Link(dir.into());
        let dep_path = link.dep_path(name);
        let package = LockedPackage {
            name: name.to_string(),
            version: "1.2.3".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(link),
            ..Default::default()
        };
        let package = (dir != ".").then_some((dep_path, package));
        package.into_iter().collect()
    }

    #[test]
    fn drift_fresh_when_a_dep_is_declared_in_two_sections() {
        // npm, pnpm and bun all accept a name in several sections at once, and
        // bun's lockfile then carries one row per section. Real case: opencode's
        // packages/console/resource declares @cloudflare/workers-types in both
        // dependencies and devDependencies, and bun.lock records it twice, which
        // made `--frozen-lockfile` fail with ERR_NUB_OUTDATED_LOCKFILE on a
        // lockfile that faithfully matched its manifest.
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "workers-types".into(),
                    dep_path: "workers-types@4.0.0".into(),
                    dep_type: DepType::Production,
                    specifier: Some("^4.0.0".into()),
                },
                DirectDep {
                    name: "workers-types".into(),
                    dep_path: "workers-types@4.0.0".into(),
                    dep_type: DepType::Dev,
                    specifier: Some("^4.0.0".into()),
                },
            ],
        );
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        };

        let mut manifest = make_manifest(&[("workers-types", "^4.0.0")]);
        manifest
            .dev_dependencies
            .insert("workers-types".into(), "^4.0.0".into());

        assert_eq!(
            graph.check_drift_workspace(
                &[(".".to_string(), manifest)],
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn drift_stale_when_a_lockfile_row_names_an_undeclared_section() {
        // The counterpart, so the fix above cannot pass by accepting anything:
        // a dep declared ONLY in dependencies, with an optionalDependencies row
        // in the lockfile, is still drift.
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "workers-types".into(),
                dep_path: "workers-types@4.0.0".into(),
                dep_type: DepType::Optional,
                specifier: Some("^4.0.0".into()),
            }],
        );
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        };

        assert!(matches!(
            graph.check_drift_workspace(
                &[(
                    ".".to_string(),
                    make_manifest(&[("workers-types", "^4.0.0")])
                )],
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Stale { .. }
        ));
    }

    #[test]
    fn workspace_drift_fresh_when_all_importers_match() {
        let root_dep = DirectDep {
            name: "lodash".into(),
            dep_path: "lodash@4.17.21".into(),
            dep_type: DepType::Production,
            specifier: Some("^4.17.0".into()),
        };
        let app_dep = DirectDep {
            name: "express".into(),
            dep_path: "express@4.18.0".into(),
            dep_type: DepType::Production,
            specifier: Some("^4.18.0".into()),
        };
        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), vec![root_dep]);
        importers.insert("packages/app".to_string(), vec![app_dep]);
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        };

        let workspace_manifests = vec![
            (".".to_string(), make_manifest(&[("lodash", "^4.17.0")])),
            (
                "packages/app".to_string(),
                make_manifest(&[("express", "^4.18.0")]),
            ),
        ];
        assert_eq!(
            graph.check_drift_workspace(
                &workspace_manifests,
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Fresh
        );
    }

    #[test]
    fn workspace_drift_stale_when_member_added_with_deps_but_absent_from_lockfile() {
        // A newly-added workspace member with deps (present in the manifests,
        // absent from the lockfile importers) must invalidate the lockfile so
        // its deps get resolved — the `Prefer`-mode counterpart to the
        // warm-path new-member check (nubjs/nub#441). The per-importer loop's
        // `all(specifier.is_none())` early-return is vacuously true for the
        // empty lockfile entry, so without the presence guard the member reads
        // Fresh and its deps silently never resolve. A depless new member,
        // however, legitimately has no importer entry and stays Fresh (see
        // `workspace_drift_allows_root_links_for_workspace_packages`).
        let root_dep = DirectDep {
            name: "lodash".into(),
            dep_path: "lodash@4.17.21".into(),
            dep_type: DepType::Production,
            specifier: Some("^4.17.0".into()),
        };
        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), vec![root_dep]);
        let graph = LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        };
        let root = (".".to_string(), make_manifest(&[("lodash", "^4.17.0")]));

        // New member WITH deps → stale (its react dep can't be satisfied by a
        // non-existent importer entry).
        assert_eq!(
            graph.check_drift_workspace(
                &[
                    root.clone(),
                    (
                        "packages/web".to_string(),
                        make_manifest(&[("react", "^19.0.0")]),
                    ),
                ],
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Stale {
                reason: "packages/web: manifest adds react@^19.0.0".to_string()
            }
        );

        // New member with NO deps → fresh (nothing to install; matches the
        // depless `workspace:*` link invariant).
        assert_eq!(
            graph.check_drift_workspace(
                &[root, ("packages/web".to_string(), make_manifest(&[]))],
                &OverrideMap::new(),
                &[],
                &BTreeMap::new(),
                true,
            ),
            DriftStatus::Fresh
        );
    }

    #[allow(clippy::type_complexity)]
    fn mk_catalogs(
        entries: &[(&str, &[(&str, &str, &str)])],
    ) -> BTreeMap<String, BTreeMap<String, CatalogEntry>> {
        let mut out: BTreeMap<String, BTreeMap<String, CatalogEntry>> = BTreeMap::new();
        for (cat, pkgs) in entries {
            let mut inner = BTreeMap::new();
            for (pkg, spec, ver) in *pkgs {
                inner.insert(
                    (*pkg).to_string(),
                    CatalogEntry {
                        specifier: (*spec).to_string(),
                        version: (*ver).to_string(),
                    },
                );
            }
            out.insert((*cat).to_string(), inner);
        }
        out
    }

    fn mk_workspace_catalogs(
        entries: &[(&str, &[(&str, &str)])],
    ) -> BTreeMap<String, BTreeMap<String, String>> {
        entries
            .iter()
            .map(|(cat, pkgs)| {
                (
                    (*cat).to_string(),
                    pkgs.iter()
                        .map(|(p, s)| ((*p).to_string(), (*s).to_string()))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn catalog_drift_fresh_when_specifiers_match() {
        let graph = LockfileGraph {
            catalogs: mk_catalogs(&[("default", &[("react", "^18.0.0", "18.2.0")])]),
            ..Default::default()
        };
        let ws = mk_workspace_catalogs(&[("default", &[("react", "^18.0.0")])]);
        assert_eq!(graph.check_catalogs_drift(&ws), DriftStatus::Fresh);
    }

    #[test]
    fn catalog_drift_stale_on_changed_specifier() {
        let graph = LockfileGraph {
            catalogs: mk_catalogs(&[("default", &[("react", "^18.0.0", "18.2.0")])]),
            ..Default::default()
        };
        let ws = mk_workspace_catalogs(&[("default", &[("react", "^19.0.0")])]);
        match graph.check_catalogs_drift(&ws) {
            DriftStatus::Stale { reason } => assert!(reason.contains("react")),
            other => panic!("expected stale, got {other:?}"),
        }
    }

    #[test]
    fn catalog_drift_fresh_when_workspace_adds_unused_entry() {
        // pnpm only writes referenced entries — an unreferenced
        // workspace entry is not drift. The "newly used" transition
        // is caught by the importer-level drift check.
        let graph = LockfileGraph::default();
        let ws = mk_workspace_catalogs(&[("default", &[("react", "^18")])]);
        assert_eq!(graph.check_catalogs_drift(&ws), DriftStatus::Fresh);
    }

    #[test]
    fn catalog_drift_stale_on_removed_workspace_entry() {
        let graph = LockfileGraph {
            catalogs: mk_catalogs(&[("default", &[("react", "^18", "18.2.0")])]),
            ..Default::default()
        };
        let ws = mk_workspace_catalogs(&[]);
        assert!(matches!(
            graph.check_catalogs_drift(&ws),
            DriftStatus::Stale { .. }
        ));
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Each patch's hash, from its text.
    fn hashes(patches: &[(&str, &str)]) -> BTreeMap<String, crate::pnpm::RecordedHash> {
        patches
            .iter()
            .map(|(key, text)| (key.to_string(), crate::pnpm::patch_hash(text)))
            .collect()
    }

    fn recorded(patches: &[(&str, &str)]) -> BTreeMap<String, String> {
        hashes(patches)
            .into_iter()
            .map(|(key, hash)| (key, hash.written().to_string()))
            .collect()
    }

    // --- patched-dependency drift (issue #15) ---
    //
    // A pnpm lockfile records the patch's per-file *hash* as the
    // `patchedDependencies` value (no path), so drift for pnpm is a pure
    // hash-against-hash comparison. The path map is empty for a pnpm
    // lockfile; comparing it against the manifest-derived paths used to
    // report every declared patch as "missing from the lockfile".

    #[test]
    fn pnpm_patched_dep_fresh_when_hash_matches() {
        let graph = LockfileGraph {
            patched_dependency_hashes: recorded(&[("ms@2.1.3", "abc123")]),
            ..Default::default()
        };
        // The project declares the patch (path + freshly computed hash).
        let effective_paths = map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]);
        let effective_hashes = hashes(&[("ms@2.1.3", "abc123")]);
        assert_eq!(
            graph.check_patched_dependencies_drift(
                LockfileKind::Pnpm,
                &effective_paths,
                &effective_hashes
            ),
            DriftStatus::Fresh,
        );
    }

    #[test]
    fn pnpm_patched_dep_stale_when_hash_differs() {
        let graph = LockfileGraph {
            patched_dependency_hashes: recorded(&[("ms@2.1.3", "abc123")]),
            ..Default::default()
        };
        let effective_paths = map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]);
        let effective_hashes = hashes(&[("ms@2.1.3", "def456")]);
        match graph.check_patched_dependencies_drift(
            LockfileKind::Pnpm,
            &effective_paths,
            &effective_hashes,
        ) {
            DriftStatus::Stale { reason } => assert!(reason.contains("ms@2.1.3"), "{reason}"),
            other => panic!("expected stale, got {other:?}"),
        }
    }

    #[test]
    fn pnpm_patched_dep_stale_when_declared_but_lockfile_missing() {
        let graph = LockfileGraph::default();
        let effective_paths = map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]);
        let effective_hashes = hashes(&[("ms@2.1.3", "abc123")]);
        assert!(matches!(
            graph.check_patched_dependencies_drift(
                LockfileKind::Pnpm,
                &effective_paths,
                &effective_hashes
            ),
            DriftStatus::Stale { .. }
        ));
    }

    #[test]
    fn pnpm_patched_dep_without_recorded_hash_is_judged_on_its_path() {
        // The legacy `{ path }` entry carries no hash, and the reader keeps
        // it in the path map only. A matching declared path is Fresh, a
        // moved one is Stale, and neither reads as "missing from the
        // lockfile".
        let graph = LockfileGraph {
            patched_dependencies: map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]),
            ..Default::default()
        };
        let effective_hashes = hashes(&[("ms@2.1.3", "abc123")]);
        assert_eq!(
            graph.check_patched_dependencies_drift(
                LockfileKind::Pnpm,
                &map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]),
                &effective_hashes
            ),
            DriftStatus::Fresh,
        );
        match graph.check_patched_dependencies_drift(
            LockfileKind::Pnpm,
            &map(&[("ms@2.1.3", "patches/moved.patch")]),
            &effective_hashes,
        ) {
            DriftStatus::Stale { reason } => assert!(reason.contains("moved.patch"), "{reason}"),
            other => panic!("expected stale on a moved path, got {other:?}"),
        }
        // A path-only entry the project no longer declares is stale too.
        assert!(matches!(
            graph.check_patched_dependencies_drift(LockfileKind::Pnpm, &map(&[]), &hashes(&[])),
            DriftStatus::Stale { .. }
        ));
    }

    /// pnpm writes the version of a git package beside its address. A folder has none there.
    #[test]
    fn a_patched_git_package_needs_its_version_in_the_lockfile() {
        let git = "git+ssh://git@git.example.com/acme/dep.git#abc";
        let git = LocalSource::parse(git, Path::new("")).unwrap();
        let folder = LocalSource::Directory("dep".into());
        for (source, is_recorded, selector, fresh) in [
            (&git, false, "dep@1.0.0", false),
            (&git, false, "dep@^1.0.0", false),
            (&git, false, "dep", true),
            (&git, false, "other@1.0.0", true),
            (&git, true, "dep@1.0.0", true),
            (&folder, false, "dep@1.0.0", true),
        ] {
            let mut dep = LockedPackage::without_version("dep", source.clone());
            dep.version_unrecorded = !is_recorded;
            let hashes = hashes(&[(selector, "abc123")]);
            let graph = LockfileGraph {
                patched_dependency_hashes: recorded(&[(selector, "abc123")]),
                packages: BTreeMap::from([(dep.dep_path.clone(), dep)]),
                ..Default::default()
            };
            let paths = map(&[(selector, "dep.patch")]);
            for kind in [LockfileKind::Pnpm, LockfileKind::Aube] {
                let status = graph.check_patched_dependencies_drift(kind, &paths, &hashes);
                assert_eq!(
                    status == DriftStatus::Fresh,
                    fresh,
                    "{selector}: {status:?}"
                );
            }
        }
    }

    #[test]
    fn aube_patched_dep_fresh_when_hash_matches_with_empty_path_map() {
        // aube's own lock.yaml shares pnpm's `{ hash, path }` block and is
        // read by the same parser, which keeps only the hash and leaves
        // `patched_dependencies` (the path map) empty. A frozen install
        // declaring the patch with a matching hash must read as Fresh, not
        // a false "declared in the project but missing from the lockfile"
        // (which is what the old path-against-empty-map comparison produced
        // for the Aube kind after a `nub pm use nub` conversion).
        let graph = LockfileGraph {
            patched_dependency_hashes: recorded(&[("ms@2.1.3", "abc123")]),
            ..Default::default()
        };
        let effective_paths = map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]);
        let effective_hashes = hashes(&[("ms@2.1.3", "abc123")]);
        assert_eq!(
            graph.check_patched_dependencies_drift(
                LockfileKind::Aube,
                &effective_paths,
                &effective_hashes
            ),
            DriftStatus::Fresh,
        );
        // And a changed hash is still Stale under the Aube kind.
        let stale = LockfileGraph {
            patched_dependency_hashes: recorded(&[("ms@2.1.3", "abc123")]),
            ..Default::default()
        };
        match stale.check_patched_dependencies_drift(
            LockfileKind::Aube,
            &effective_paths,
            &hashes(&[("ms@2.1.3", "def456")]),
        ) {
            DriftStatus::Stale { reason } => assert!(reason.contains("ms@2.1.3"), "{reason}"),
            other => panic!("expected stale on changed hash, got {other:?}"),
        }
    }

    #[test]
    fn bun_patched_dep_compares_path_not_hash() {
        // The kind-branch keeps bun on the PATH interpretation: bun's
        // lockfile carries a real patch path in `patched_dependencies`,
        // so a matching path is Fresh and a moved path is Stale —
        // independent of any recorded hash.
        let graph = LockfileGraph {
            patched_dependencies: map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]),
            ..Default::default()
        };
        let effective_hashes = hashes(&[("ms@2.1.3", "abc123")]);
        assert_eq!(
            graph.check_patched_dependencies_drift(
                LockfileKind::Bun,
                &map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]),
                &effective_hashes
            ),
            DriftStatus::Fresh,
        );
        match graph.check_patched_dependencies_drift(
            LockfileKind::Bun,
            &map(&[("ms@2.1.3", "patches/moved.patch")]),
            &effective_hashes,
        ) {
            DriftStatus::Stale { reason } => assert!(reason.contains("ms@2.1.3"), "{reason}"),
            other => panic!("expected stale on moved path, got {other:?}"),
        }
    }

    #[test]
    fn a_bun_lockfile_leaves_out_a_patch_that_matches_no_package() {
        let mut graph = LockfileGraph::default();
        let declares = |graph: &LockfileGraph| {
            graph.check_patched_dependencies_drift(
                LockfileKind::Bun,
                &map(&[("ms@2.1.3", "patches/ms@2.1.3.patch")]),
                &hashes(&[("ms@2.1.3", "abc123")]),
            )
        };
        assert_eq!(declares(&graph), DriftStatus::Fresh);
        graph.packages.insert(
            "ms@2.1.3".to_string(),
            LockedPackage {
                name: "ms".to_string(),
                version: "2.1.3".to_string(),
                ..Default::default()
            },
        );
        assert!(matches!(declares(&graph), DriftStatus::Stale { .. }));
    }
}

#[cfg(test)]
mod required_entries_tests {
    use super::*;
    use crate::LockedPackage;

    fn package(name: &str, deps: &[(&str, &str)]) -> (String, LockedPackage) {
        let key = format!("{name}@1.0.0");
        let pkg = LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dep_path: key.clone(),
            dependencies: deps
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        (key, pkg)
    }

    fn graph(root_type: DepType, packages: Vec<(String, LockedPackage)>) -> LockfileGraph {
        LockfileGraph {
            importers: BTreeMap::from([(
                ".".to_string(),
                vec![DirectDep {
                    name: "root-dep".to_string(),
                    dep_path: "root-dep@1.0.0".to_string(),
                    dep_type: root_type,
                    specifier: None,
                }],
            )]),
            packages: packages.into_iter().collect(),
            ..Default::default()
        }
    }

    fn is_stale(graph: &LockfileGraph, kind: LockfileKind) -> bool {
        matches!(
            graph.check_required_entries(kind),
            DriftStatus::Stale { .. }
        )
    }

    #[test]
    fn a_required_edge_with_no_entry_is_stale_at_any_depth() {
        let g = graph(
            DepType::Dev,
            vec![
                package("root-dep", &[("mid", "1.0.0")]),
                package("mid", &[("gone", "^2.0.0")]),
            ],
        );
        assert!(is_stale(&g, LockfileKind::Npm));
        assert!(is_stale(&g, LockfileKind::Pnpm));
        assert!(is_stale(&g, LockfileKind::Bun));
        let DriftStatus::Stale { reason } = g.check_required_entries(LockfileKind::Pnpm) else {
            unreachable!()
        };
        assert!(
            reason.contains("gone@^2.0.0"),
            "reason must name it: {reason}"
        );
    }

    /// Yarn 1 never requests an entry nothing reaches, so a leftover entry's
    /// missing child is no hole; one in a dev-only subtree still is.
    #[test]
    fn only_a_reached_package_has_holes() {
        let g = graph(
            DepType::Dev,
            vec![
                package("root-dep", &[("mid", "1.0.0")]),
                package("mid", &[("gone", "^2.0.0")]),
                package("leftover", &[("absent", "^3.0.0")]),
            ],
        );
        assert_eq!(
            g.edges_without_entry(),
            [(
                "mid@1.0.0".to_string(),
                "gone".to_string(),
                "^2.0.0".to_string()
            )]
        );
    }

    #[test]
    fn a_complete_graph_is_fresh() {
        let g = graph(
            DepType::Production,
            vec![
                package("root-dep", &[("mid", "1.0.0")]),
                package("mid", &[]),
            ],
        );
        assert!(!is_stale(&g, LockfileKind::Npm));
    }

    /// The legitimate absences. Each would reject a valid frozen install.
    #[test]
    fn an_absent_optional_peer_or_bundled_child_is_fresh() {
        let edge = [("gone", "^2.0.0")];
        let mut optional = package("root-dep", &edge);
        optional.1.optional_dependencies = BTreeMap::from([("gone".into(), "^2.0.0".into())]);
        let mut peer = package("root-dep", &edge);
        peer.1.peer_dependencies = BTreeMap::from([("gone".into(), "^2.0.0".into())]);
        let mut bundled = package("root-dep", &edge);
        bundled.1.bundled_dependencies = vec!["gone".into()];
        let mut in_bundle = package("root-dep", &edge);
        in_bundle.1.in_bundle = true;
        let mut link_target = package("root-dep", &edge);
        link_target.1.local_source = Some(LocalSource::Link("../root-dep".into()));
        for (label, pkg) in [
            ("optional", optional),
            ("peer", peer),
            ("bundled", bundled),
            ("in bundle", in_bundle),
            ("link target", link_target),
        ] {
            let g = graph(DepType::Production, vec![pkg]);
            assert!(
                !is_stale(&g, LockfileKind::Npm),
                "{label} must not be stale"
            );
        }
    }

    #[test]
    fn a_broken_optional_subtree_is_fresh() {
        let g = graph(
            DepType::Optional,
            vec![package("root-dep", &[("gone", "^2.0.0")])],
        );
        assert!(!is_stale(&g, LockfileKind::Npm));
    }

    #[test]
    fn an_npm_workspace_member_subtree_is_not_checked() {
        let mut g = graph(DepType::Production, vec![package("root-dep", &[])]);
        g.packages
            .extend([package("member-dep", &[("gone", "^2.0.0")])]);
        g.importers.insert(
            "packages/a".to_string(),
            vec![DirectDep {
                name: "member-dep".to_string(),
                dep_path: "member-dep@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            }],
        );
        assert!(!is_stale(&g, LockfileKind::Npm));
        assert!(!is_stale(&g, LockfileKind::NpmShrinkwrap));
        assert!(is_stale(&g, LockfileKind::Pnpm));
        assert!(is_stale(&g, LockfileKind::Bun));
    }

    #[test]
    fn yarn_lockfiles_are_checked_like_the_rest() {
        let g = graph(
            DepType::Production,
            vec![package("root-dep", &[("gone", "^2.0.0")])],
        );
        assert!(is_stale(&g, LockfileKind::Yarn));
        assert!(is_stale(&g, LockfileKind::YarnBerry));
    }

    /// Each reader has to keep the edge for the check to see it, and they build
    /// edges differently, so this goes through the real parsers.
    #[test]
    fn every_checked_format_reports_a_missing_entry_after_parsing() {
        const PNPM: &str = "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies:\n      parent:\n        specifier: 1.0.0\n        version: 1.0.0\n\npackages:\n  parent@1.0.0:\n    resolution: {integrity: sha512-p}\n\nsnapshots:\n  parent@1.0.0:\n    dependencies:\n      child: 2.0.0\n";
        const NPM: &str = r#"{"name":"fx","lockfileVersion":3,"packages":{"":{"name":"fx","dependencies":{"parent":"1.0.0"}},"node_modules/parent":{"version":"1.0.0","dependencies":{"child":"^2.0.0"}}}}"#;
        const BUN: &str = r#"{"lockfileVersion":1,"workspaces":{"":{"name":"fx","dependencies":{"parent":"1.0.0"}}},"packages":{"parent":["parent@1.0.0","",{"dependencies":{"child":"^2.0.0"}},"sha512-p"]}}"#;
        for (file, body) in [
            ("pnpm-lock.yaml", PNPM),
            ("package-lock.json", NPM),
            ("bun.lock", BUN),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(file), body).unwrap();
            let manifest = aube_manifest::PackageJson {
                name: Some("fx".to_string()),
                dependencies: [("parent".to_string(), "1.0.0".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            let (graph, kind) = crate::parse_lockfile_with_kind(dir.path(), &manifest).unwrap();
            assert!(
                is_stale(&graph, kind),
                "{file} must report child as missing"
            );
        }
    }
}

#[cfg(test)]
mod unasked_version_tests {
    use super::*;
    use crate::LockedPackage;
    use aube_util::overrides::OverrideSelection;

    /// Only an override locks a version outside its declared range, so that version is
    /// what the converted lockfile asks for. Anything the range could have picked stays.
    #[test]
    fn a_version_its_range_excludes_becomes_the_range() {
        let git = LocalSource::Git(crate::GitSource {
            url: "https://github.com/acme/leaf.git".to_string(),
            committish: None,
            resolved: "a".repeat(40),
            integrity: None,
            subpath: None,
        });
        let leaf = |real_name: &str, version: &str, source: Option<&LocalSource>| LockedPackage {
            name: "leaf".to_string(),
            version: version.to_string(),
            alias_of: (real_name != "leaf").then(|| real_name.to_string()),
            local_source: source.cloned(),
            ..Default::default()
        };
        let url = format!("git+https://github.com/acme/leaf.git#{}", "a".repeat(40));
        let project = LocalSource::Link("packages/leaf".into());
        let folder = LocalSource::Link("vendor/leaf".into());
        for (range, locked, expected) in [
            ("^1.0.0", leaf("leaf", "1.2.0", None), "^1.0.0"),
            ("^1.0.0", leaf("leaf", "2.0.0", None), "2.0.0"),
            ("latest", leaf("leaf", "2.0.0", None), "latest"),
            ("^1.0.0", leaf("fork", "1.2.0", None), "npm:fork@1.2.0"),
            (
                "npm:fork@^1.0.0",
                leaf("fork", "1.2.0", None),
                "npm:fork@^1.0.0",
            ),
            ("npm:fork@^1.0.0", leaf("leaf", "1.2.0", None), "1.2.0"),
            ("^1.0.0", leaf("leaf", "1.2.0", Some(&git)), url.as_str()),
            ("acme/leaf", leaf("leaf", "1.2.0", Some(&git)), "acme/leaf"),
            ("^1.0.0", leaf("leaf", "1.2.0", Some(&project)), "^1.0.0"),
            (
                "^1.0.0",
                leaf("leaf", "2.0.0", Some(&project)),
                "link:packages/leaf",
            ),
            (
                "^1.0.0",
                leaf("leaf", "1.2.0", Some(&folder)),
                "link:vendor/leaf",
            ),
        ] {
            let parent = LockedPackage {
                dependencies: BTreeMap::from([("leaf".to_string(), "locked".to_string())]),
                declared_dependencies: BTreeMap::from([("leaf".to_string(), range.to_string())]),
                ..Default::default()
            };
            let mut graph = LockfileGraph {
                packages: BTreeMap::from([
                    ("parent@1.0.0".to_string(), parent),
                    ("leaf@locked".to_string(), locked),
                ]),
                importers: BTreeMap::from([("packages/leaf".to_string(), Vec::new())]),
                overrides: OverrideMap::from([("parent>leaf".to_string(), "2".to_string())]),
                ..Default::default()
            };
            let pinned = |graph: &LockfileGraph| {
                graph.packages["parent@1.0.0"].declared_dependencies["leaf"].clone()
            };
            graph.pin_excluded_versions();
            assert_eq!(pinned(&graph), range, "an override explains it");
            graph.overrides.clear();
            graph.pin_excluded_versions();
            assert_eq!(pinned(&graph), expected, "{range}");
        }
    }

    /// As pnpm 12.30 records them. A pattern without an entry of its catalog stays.
    #[test]
    fn an_override_that_goes_by_a_catalog_is_spelled_out_where_its_key_needs_it() {
        let map = |entries: &[(&str, &str)]| -> BTreeMap<String, String> {
            let entries = entries.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            entries.collect()
        };
        let default = map(&[("@acme/ui", "1.0.0"), ("leaf", "1.1.0"), ("leap", "1.2.0")]);
        let catalogs = BTreeMap::from([
            ("default".to_string(), default),
            ("old".to_string(), map(&[("leaf", "1.0.0")])),
        ]);
        type Rules<'a> = &'a [(&'a str, &'a str)];
        let expected: &[(Rules, Rules)] = &[
            (
                &[("lea*", "catalog:")],
                &[("leaf", "catalog:"), ("leap", "catalog:")],
            ),
            (&[("lea*", "catalog:old")], &[("leaf", "catalog:old")]),
            (&[("@*/*", "catalog:")], &[("@acme/ui", "catalog:")]),
            (
                &[("mi*>*f@^1.0.0:prod", "catalog:")],
                &[("mi*>leaf@^1.0.0:prod", "catalog:")],
            ),
            (
                &[("leap", "1.0.0"), ("lea*", "catalog:")],
                &[("leap", "1.0.0"), ("leaf", "catalog:")],
            ),
            (
                &[("lea*", "catalog:"), ("leap", "1.0.0")],
                &[("leaf", "catalog:"), ("leap", "1.0.0")],
            ),
            (&[("none*", "catalog:")], &[("none*", "catalog:")]),
            (&[("lea*", "1.0.0")], &[("lea*", "1.0.0")]),
            (&[("mi*>leaf", "catalog:")], &[("mi*>leaf", "catalog:")]),
            (&[("leaf@", "catalog:")], &[("leaf@", "1.1.0")]),
        ];
        // An override that is declared before another one goes first.
        let ordered = |rules: Rules| -> OverrideMap {
            let rules = rules.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            rules.collect()
        };
        for (declared, recorded) in expected {
            let (declared, recorded) = (ordered(declared), ordered(recorded));
            let got = spell_out_overrides(declared.clone(), &catalogs);
            assert_eq!(got, recorded, "{declared:?}");
        }
    }

    /// Nub used to give every project of a `bun.lock` the root's version. A version is
    /// refused where the project's own range rules it out, and stands where something
    /// else may have picked it.
    #[test]
    fn a_bun_lockfile_has_a_version_each_project_asks_for() {
        let catalogs = BTreeMap::from([(
            "default".to_string(),
            BTreeMap::from([("leaf".to_string(), "^6.0.0".to_string())]),
        )]);
        let check = |spec: &str, locked: &str, override_key: &str, kind| {
            let (real_name, version) = locked.rsplit_once('@').unwrap();
            let dep_path = format!("leaf@{version}");
            let package = LockedPackage {
                name: "leaf".to_string(),
                version: version.to_string(),
                dep_path: dep_path.clone(),
                alias_of: (real_name != "leaf").then(|| real_name.to_string()),
                ..Default::default()
            };
            let overrides: OverrideMap = [(override_key.to_string(), "5.0.0".to_string())].into();
            let graph = LockfileGraph {
                importers: BTreeMap::from([(
                    "a".to_string(),
                    vec![DirectDep {
                        name: "leaf".to_string(),
                        dep_path: dep_path.clone(),
                        dep_type: DepType::Production,
                        specifier: Some(spec.to_string()),
                    }],
                )]),
                packages: BTreeMap::from([(dep_path, package)]),
                overrides: overrides.clone(),
                ..Default::default()
            };
            let manifest = aube_manifest::PackageJson {
                name: Some("a".to_string()),
                dependencies: [("leaf".to_string(), spec.to_string())].into(),
                ..Default::default()
            };
            let manifests = [
                (".".to_string(), aube_manifest::PackageJson::default()),
                ("a".to_string(), manifest),
            ];
            {
                let projects = Projects::unlinked(&manifests);
                graph.check_drift_workspace_for_kind(
                    projects,
                    &overrides,
                    &[],
                    &catalogs,
                    true,
                    kind,
                )
            }
        };

        for (spec, locked, refused) in [
            ("^6.0.0", "leaf@6.3.2", false),
            ("^6.0.0", "leaf@7.8.6", true),
            ("^7.0.0", "leaf@7.0.0-rc.1", false),
            ("latest", "leaf@7.8.6", false),
            ("github:acme/leaf", "leaf@7.8.6", false),
            ("catalog:", "leaf@6.3.2", false),
            ("catalog:", "leaf@7.8.6", true),
            ("npm:other@^6.0.0", "other@6.3.2", false),
            ("npm:other@^6.0.0", "other@7.8.6", true),
            // bun answers a plain range with whatever holds the name.
            ("^6.0.0", "other@6.3.2", false),
        ] {
            let status = check(spec, locked, "unrelated", LockfileKind::Bun);
            let expected = match refused {
                false => DriftStatus::Fresh,
                true => DriftStatus::Stale {
                    reason: format!("a: leaf: manifest says {spec}, lockfile has {locked}"),
                },
            };
            assert_eq!(status, expected, "{spec} with {locked}");
            // bun accepts it frozen even where the override asks for another version, or
            // reaches none of the project's own dependencies.
            for key in ["leaf", "a>leaf", "unrelated>leaf"] {
                assert_eq!(
                    check(spec, locked, key, LockfileKind::Bun),
                    DriftStatus::Fresh,
                    "{spec} with {locked} for {key}"
                );
            }
        }
        // npm keeps a version its range no longer admits, and accepts it.
        assert_eq!(
            check("^6.0.0", "leaf@7.8.6", "unrelated", LockfileKind::Npm),
            DriftStatus::Fresh
        );
    }

    /// Nub used to lock a package from a tarball URL as the registry's of that name.
    /// Reported only where the URL is what the dependency comes from.
    #[test]
    fn a_bun_lockfile_has_no_registry_copy_of_a_package_from_a_url() {
        const URL: &str = "https://acme.test/leaf.tgz";
        let map = |entries: &[(&str, &str)]| -> BTreeMap<String, String> {
            let entries = entries.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            entries.collect()
        };
        let leaf = LockedPackage {
            name: "leaf".to_string(),
            version: "7.8.6".to_string(),
            dep_path: "leaf@7.8.6".to_string(),
            ..Default::default()
        };
        // `below` puts the dependency in a package, and not in the project itself.
        let project = |below: bool, spec: &str, rules: &[(&str, &str)], leaf: &LockedPackage| {
            let (name, owner_deps) = match below {
                true => ("host", map(&[("host", "^1.0.0")])),
                false => ("leaf", map(&[("leaf", spec)])),
            };
            let host = LockedPackage {
                name: "host".to_string(),
                version: "1.2.0".to_string(),
                dep_path: "host@1.2.0".to_string(),
                dependencies: map(&[("leaf", "7.8.6")]),
                declared_dependencies: map(&[("leaf", spec)]),
                ..Default::default()
            };
            let packages = [below.then_some(host), Some(leaf.clone())];
            let packages: BTreeMap<_, _> = packages
                .into_iter()
                .flatten()
                .map(|pkg| (format!("{}@{}", pkg.name, pkg.version), pkg))
                .collect();
            let overrides: OverrideMap = map(rules).into_iter().collect();
            let graph = LockfileGraph {
                importers: BTreeMap::from([(
                    ".".to_string(),
                    vec![DirectDep {
                        name: name.to_string(),
                        dep_path: packages.keys().next().unwrap().clone(),
                        dep_type: DepType::Production,
                        specifier: owner_deps.get(name).cloned(),
                    }],
                )]),
                packages,
                overrides: overrides.clone(),
                ..Default::default()
            };
            let manifest = aube_manifest::PackageJson {
                name: Some("root".to_string()),
                dependencies: owner_deps,
                ..Default::default()
            };
            (graph, [(".".to_string(), manifest)], overrides)
        };
        let check = |below: bool, spec: &str, rules: &[(&str, &str)], leaf: &LockedPackage| {
            let (graph, manifests, overrides) = project(below, spec, rules, leaf);
            let (catalogs, kind) = (BTreeMap::new(), LockfileKind::Bun);
            let projects = Projects::unlinked(&manifests);
            graph.check_drift_workspace_for_kind(projects, &overrides, &[], &catalogs, true, kind)
        };

        let refused = |parent: &str| DriftStatus::Stale {
            reason: format!("{parent}leaf comes from {URL}, lockfile has leaf@7.8.6"),
        };
        assert_eq!(check(false, URL, &[], &leaf), refused(""));
        assert_eq!(check(true, URL, &[], &leaf), refused("host: "));
        for (below, spec, rules, expected) in [
            (false, "^7.0.0", &[("leaf", URL)][..], refused("")),
            (true, "^7.0.0", &[("leaf", URL)], refused("host: ")),
            (true, "^7.0.0", &[("leaf@7", URL)], refused("host: ")),
            (true, "^7.0.0", &[("host>leaf", URL)], refused("host: ")),
            (true, "^7.0.0", &[("leaf@6", URL)], DriftStatus::Fresh),
            (true, "^7.0.0", &[("other>leaf", URL)], DriftStatus::Fresh),
            (true, URL, &[("leaf", "7.8.6")], DriftStatus::Fresh),
            // The lockfile does not say what else is above `host`.
            (
                true,
                URL,
                &[("other>host>leaf", "7.8.6")],
                DriftStatus::Fresh,
            ),
        ] {
            assert_eq!(
                check(below, spec, rules, &leaf),
                expected,
                "{spec} {rules:?}"
            );
        }

        // Bun compares a ranged override with the reference, pnpm with the catalog's range.
        let catalogs = BTreeMap::from([
            ("default".to_string(), map(&[("leaf", "^7.0.0")])),
            ("tarballs".to_string(), map(&[("leaf", URL)])),
        ]);
        let stale = format!("leaf comes from {URL}, lockfile has leaf@7.8.6");
        let (bun, pnpm) = (OverrideSelection::BUN, OverrideSelection::CURRENT);
        for (spec, rules, selection, expected) in [
            ("catalog:", &[("leaf@^7.0.0", URL)][..], bun, None),
            ("catalog:", &[("leaf@^7.0.0", URL)], pnpm, Some(&stale)),
            ("catalog:", &[("leaf", URL)], bun, Some(&stale)),
            ("catalog:tarballs", &[], bun, Some(&stale)),
        ] {
            let (graph, manifests, overrides) = project(false, spec, rules, &leaf);
            let found = graph.registry_copy_of_a_url(&manifests, &overrides, &catalogs, selection);
            assert_eq!(found.as_ref(), expected, "{spec} {rules:?} {selection:?}");
        }

        let from_url = LockedPackage {
            local_source: LocalSource::parse(URL, std::path::Path::new(".")),
            ..leaf.clone()
        };
        let alias = LockedPackage {
            alias_of: Some("other".to_string()),
            ..leaf.clone()
        };
        for other in [from_url, alias] {
            let status = check(true, "^7.0.0", &[("leaf", URL)], &other);
            assert_eq!(status, DriftStatus::Fresh, "{other:?}");
        }
    }
}
