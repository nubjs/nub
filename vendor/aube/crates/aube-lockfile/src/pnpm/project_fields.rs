//! What a pnpm lockfile records of a project beside its dependencies: the project's
//! `dependenciesMeta`, and the directory it is published and linked from. pnpm's
//! frozen install compares each with the project's `package.json`.

use crate::{LockfileGraph, LockfileKind};
use aube_manifest::PackageJson;
use aube_util::path::normalize_dep_path;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const DEPENDENCIES_META: &str = "dependenciesMeta";
pub(super) const LINK_DIRECTORY: &str = "linkDirectory";
pub(super) const PUBLISH_DIRECTORY: &str = "publishDirectory";
/// All of them. No other lockfile has them.
pub(crate) const PROJECT_FIELDS: [&str; 3] = [DEPENDENCIES_META, LINK_DIRECTORY, PUBLISH_DIRECTORY];

/// Where a link to the project at `importer` leads. pnpm links the directory a project
/// is published from, whether it is there yet or not.
pub fn linked_dir(importer: &str, manifest: &PackageJson) -> String {
    match manifest.linked_directory() {
        Some(directory) if aube_util::engine_context().read_branded_pnpm_config => {
            normalize_dep_path(&format!("{importer}/{directory}"))
        }
        _ => importer.to_string(),
    }
}

/// The fields that a lockfile of `kind` has for a project with this `package.json`, by
/// the lockfile's names. Nub's own has only what decides how a project is resolved: the
/// dependencies it asks for a copy of.
fn fields_of(manifest: &PackageJson, kind: LockfileKind) -> BTreeMap<String, Value> {
    if kind != LockfileKind::Pnpm {
        return injected_only(manifest.dependencies_meta_injected());
    }
    let mut fields = BTreeMap::new();
    if let Some(meta) = manifest.dependencies_meta().filter(|it| !it.is_empty()) {
        let meta = Value::Object(meta.clone());
        fields.insert(DEPENDENCIES_META.to_string(), sorted(meta));
    }
    if let Some(directory) = manifest.publish_directory() {
        fields.insert(PUBLISH_DIRECTORY.to_string(), directory.into());
        // pnpm 10 goes by the setting too, but doesn't record it.
        if manifest.linked_directory().is_none()
            && aube_util::engine_context().pnpm_reaches((11, 0, 0))
        {
            fields.insert(LINK_DIRECTORY.to_string(), false.into());
        }
    }
    fields
}

/// The fields that Nub's own lockfile has for a project that asks for a copy of `names`.
fn injected_only(names: impl IntoIterator<Item = String>) -> BTreeMap<String, Value> {
    let copies = names
        .into_iter()
        .map(|name| (name, json!({ "injected": true })));
    let copies: serde_json::Map<_, _> = copies.collect();
    let fields = (!copies.is_empty()).then(|| (DEPENDENCIES_META.to_string(), copies.into()));
    fields.into_iter().collect()
}

/// What Nub's own lockfile would have of the `recorded` fields of a project.
fn own_fields(recorded: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let meta = recorded.get(DEPENDENCIES_META).and_then(Value::as_object);
    let copies = meta.into_iter().flatten();
    let copies = copies.filter(|(_, it)| it.get("injected") == Some(&Value::Bool(true)));
    injected_only(copies.map(|(name, _)| name.clone()))
}

/// `value` with the keys of every object in order, as pnpm writes them.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let map: BTreeMap<String, Value> =
                map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            Value::Object(map.into_iter().collect())
        }
        Value::Array(items) => items.into_iter().map(sorted).collect(),
        other => other,
    }
}

impl LockfileGraph {
    /// The project that a link to `dir`, or a copy of it, is of.
    pub fn project_at(&self, dir: &str) -> Option<&str> {
        let own = self.importers.get_key_value(dir);
        own.map(|(importer, _)| importer.as_str()).or_else(|| {
            let mut projects = self.workspace_extra_fields.iter();
            projects.find_map(|(importer, fields)| {
                let directory = fields.get(PUBLISH_DIRECTORY)?.as_str()?;
                let published = normalize_dep_path(&format!("{importer}/{directory}"));
                (published == dir).then_some(importer.as_str())
            })
        })
    }

    /// Record what the `package.json` of each project says now, for a lockfile of `kind`.
    pub fn record_project_fields(
        &mut self,
        manifests: &[(String, PackageJson)],
        kind: LockfileKind,
    ) {
        if !kind.records_peer_contexts() {
            return;
        }
        let fields = manifests.iter().map(|(importer, manifest)| {
            let fields = fields_of(manifest, kind);
            (importer.clone(), fields)
        });
        self.workspace_extra_fields.extend(fields);
        let importers = &self.importers;
        self.workspace_extra_fields
            .retain(|importer, fields| importers.contains_key(importer) && !fields.is_empty());
    }

    /// Make this lockfile say of the projects what one of `kind` does in the package manager
    /// they have now, and return whether it said something else: their fields, and where a
    /// link to one leads or a copy of it comes from ([`linked_dir`]). A dependency that names
    /// the folder keeps it.
    pub fn adapt_projects(
        &mut self,
        manifests: &[(String, PackageJson)],
        kind: LockfileKind,
    ) -> bool {
        let folder = |graph: &Self, key: &str| {
            let source = graph.packages.get(key)?.local_source.as_ref()?;
            Some(normalize_dep_path(&source.path_posix()))
        };
        let names_folder = |dep: &&crate::DirectDep| {
            let spec = dep.specifier.as_deref();
            spec.is_some_and(|spec| self.asked_project(&dep.name, spec).is_none())
        };
        let named: BTreeSet<String> = (self.importers.values().flatten())
            .filter(names_folder)
            .filter_map(|dep| folder(self, &dep.dep_path))
            .collect();
        let mut moved = BTreeMap::new();
        for (importer, manifest) in manifests {
            let Some(directory) = manifest.publish_directory() else {
                continue;
            };
            let published = normalize_dep_path(&format!("{importer}/{directory}"));
            let now = linked_dir(importer, manifest);
            let before = match now == published {
                true => importer.clone(),
                false => published,
            };
            if !named.contains(&before) {
                moved.insert(before, now);
            }
        }
        let moves = |key: &String| folder(self, key).is_some_and(|dir| moved.contains_key(&dir));
        let relinks = self.packages.keys().any(moves);
        if relinks {
            self.rebase_local_paths(|path| {
                let now = moved.get(&normalize_dep_path(&path.to_string_lossy()));
                now.map_or_else(|| path.to_path_buf(), Into::into)
            });
        }
        let recorded = self.workspace_extra_fields.clone();
        self.record_project_fields(manifests, kind);
        relinks || self.workspace_extra_fields != recorded
    }

    /// Record what the `package.json` of a project says that a pnpm lockfile didn't have.
    pub(crate) fn record_fields_of(&mut self, importer: &str, manifest: &PackageJson) {
        let fields = fields_of(manifest, LockfileKind::Pnpm);
        if !fields.is_empty() {
            self.workspace_extra_fields
                .insert(importer.to_string(), fields);
        }
    }

    /// Why the lockfile no longer says what the `package.json` of its projects do.
    ///
    /// Earlier versions wrote none of these fields, so a `frozen` install goes on
    /// installing a lockfile that has none. A `nub.lock` that they converted from pnpm's
    /// has all of pnpm's, and it takes that one too.
    pub(crate) fn check_project_fields_drift(
        &self,
        manifests: &[(String, PackageJson)],
        kind: LockfileKind,
        frozen: bool,
    ) -> crate::DriftStatus {
        if frozen && self.workspace_extra_fields.is_empty() {
            return crate::DriftStatus::Fresh;
        }
        let none = BTreeMap::new();
        for (importer, manifest) in manifests {
            if !self.importers.contains_key(importer) {
                continue;
            }
            let recorded = self.workspace_extra_fields.get(importer).unwrap_or(&none);
            let own = (frozen && kind != LockfileKind::Pnpm).then(|| own_fields(recorded));
            let recorded = own.as_ref().unwrap_or(recorded);
            let now = fields_of(manifest, kind);
            let mut fields = PROJECT_FIELDS.into_iter();
            let changed = fields.find(|name| now.get(*name) != recorded.get(*name));
            if let Some(name) = changed {
                return crate::DriftStatus::Stale {
                    reason: format!("{importer}: its {name} changed"),
                };
            }
        }
        crate::DriftStatus::Fresh
    }
}
