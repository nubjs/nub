//! What a pnpm lockfile records of a project beside its dependencies: the project's
//! `dependenciesMeta`, and the directory it is published and linked from. pnpm's
//! frozen install compares each with the project's `package.json`.

use crate::{DirectDep, LocalSource, LockfileGraph, Projects};
use aube_manifest::PackageJson;
use aube_util::path::normalize_dep_path;
use serde_json::Value;
use std::collections::BTreeMap;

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

/// The fields of a project with this `package.json`, by the lockfile's names.
fn fields_of(manifest: &PackageJson) -> BTreeMap<String, Value> {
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

    /// The dependencies `importer` asks for a copy of, with `dependenciesMeta`.
    fn injected<'a>(
        &'a self,
        importer: &str,
        manifest: &PackageJson,
    ) -> impl Iterator<Item = &'a DirectDep> {
        let injected = manifest.dependencies_meta_injected();
        let deps = self.importers.get(importer).into_iter().flatten();
        deps.filter(move |dep| injected.contains(&dep.name))
    }

    /// Whether `importer` asks for a copy of a project and has a link where pnpm has
    /// the copy: the project's peers may differ between the two, or it is published
    /// from another directory than its own.
    fn lacks_a_copy(&self, importer: &str, manifest: &PackageJson, projects: Projects<'_>) -> bool {
        self.injected(importer, manifest).any(|dep| {
            let has_peers = |it: &PackageJson| !it.peer_dependencies.is_empty();
            let mut all = projects.manifests.iter();
            match self.packages.get(&dep.dep_path).map(|it| &it.local_source) {
                // pnpm goes by the project's own `package.json`, not by the one in the
                // directory it is published from.
                Some(Some(LocalSource::Link(dir))) => {
                    match all.find(|(importer, it)| linked_dir(importer, it) == *dir) {
                        Some((importer, project)) => importer != dir || has_peers(project),
                        None => {
                            let path = projects.root.join(dir).join("package.json");
                            (projects.read)(&path).is_some_and(|it| has_peers(&it))
                        }
                    }
                }
                Some(_) => false,
                // A project the resolver linked has no package.
                None => all
                    .find(|(_, it)| it.name.as_ref() == Some(&dep.name))
                    .is_some_and(|(_, it)| has_peers(it)),
            }
        })
    }

    /// Record what the `package.json` of each project says now. `replaced` is the
    /// lockfile this graph goes over.
    ///
    /// With `dependenciesMeta` on record pnpm keeps a link that a resolve here put in
    /// place of a copy. Without it, its next install adds the copy, so it is left out
    /// there unless pnpm chose the link itself.
    pub(crate) fn record_project_fields(
        &mut self,
        projects: Projects<'_>,
        replaced: Option<&LockfileGraph>,
    ) {
        for (importer, manifest) in projects.manifests {
            let mut fields = fields_of(manifest);
            let linked_by_pnpm = || {
                let Some(replaced) = replaced else {
                    return false;
                };
                let recorded = replaced.workspace_extra_fields.get(importer);
                recorded.is_some_and(|it| it.contains_key(DEPENDENCIES_META))
                    && replaced.lacks_a_copy(importer, manifest, projects)
            };
            if fields.contains_key(DEPENDENCIES_META)
                && self.lacks_a_copy(importer, manifest, projects)
                && !linked_by_pnpm()
            {
                fields.remove(DEPENDENCIES_META);
            }
            self.workspace_extra_fields.insert(importer.clone(), fields);
        }
        let importers = &self.importers;
        self.workspace_extra_fields
            .retain(|importer, fields| importers.contains_key(importer) && !fields.is_empty());
    }

    /// Why the lockfile no longer says what the `package.json` of its projects do.
    ///
    /// Earlier versions wrote none of these fields, so a `frozen` install goes on
    /// installing a lockfile that has none.
    pub fn check_project_fields_drift(
        &self,
        projects: Projects<'_>,
        frozen: bool,
    ) -> crate::DriftStatus {
        if frozen && self.workspace_extra_fields.is_empty() {
            return crate::DriftStatus::Fresh;
        }
        let none = BTreeMap::new();
        for (importer, manifest) in projects.manifests {
            if !self.importers.contains_key(importer) {
                continue;
            }
            let recorded = self.workspace_extra_fields.get(importer).unwrap_or(&none);
            let now = fields_of(manifest);
            let changed = PROJECT_FIELDS.into_iter().find(|name| {
                now.get(*name) != recorded.get(*name)
                    && !(*name == DEPENDENCIES_META
                        && !recorded.contains_key(*name)
                        && self.lacks_a_copy(importer, manifest, projects))
            });
            if let Some(name) = changed {
                return crate::DriftStatus::Stale {
                    reason: format!("{importer}: its {name} changed"),
                };
            }
        }
        crate::DriftStatus::Fresh
    }
}
