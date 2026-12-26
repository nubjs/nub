//! Whether a lockfile keeps the links between the projects of a workspace, for a debug build.
//!
//! npm's and Bun's lockfiles say where each package goes, and a dependency leads to whatever is
//! next above it. So a copy from the registry in the wrong place takes the place of a project,
//! and no install says a word. The text is read back as the next install reads it, which takes
//! no rule of its own.

use crate::pnpm::linked_dir;
use crate::{DirectDep, LocalSource, LockfileGraph};
use aube_manifest::PackageJson;
use aube_util::path::normalize_dep_path;
use std::collections::{BTreeMap, BTreeSet};

/// The first dependency of a project that `graph` links to another project, and `locked`, the
/// same graph read back from its lockfile, doesn't. `manifest_of` reads the `package.json` of
/// an importer.
pub(crate) fn lost_link(
    graph: &LockfileGraph,
    locked: &LockfileGraph,
    manifest_of: impl Fn(&str) -> Option<PackageJson>,
) -> Option<String> {
    // Such a lockfile leaves them out.
    if graph.settings.exclude_links_from_lockfile {
        return None;
    }
    // A resolve leaves a link to a project as its `name@version`, without a package, and so
    // does the reader of Yarn 1's lockfile. A link to the root is skipped, as no reader has one.
    let mut projects: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for importer in graph.importers.keys().filter(|importer| *importer != ".") {
        let Some(manifest) = manifest_of(importer) else {
            continue;
        };
        if let Some(name) = &manifest.name {
            let version = manifest.version.as_deref().unwrap_or("0.0.0");
            let dirs = projects.entry(format!("{name}@{version}")).or_default();
            dirs.extend([importer.clone(), linked_dir(importer, &manifest)]);
        }
    }
    let linked = |graph: &LockfileGraph, row: &DirectDep| match graph.packages.get(&row.dep_path) {
        Some(package) => match &package.local_source {
            Some(link @ LocalSource::Link(_)) => {
                BTreeSet::from([normalize_dep_path(&link.path_posix())])
            }
            _ => BTreeSet::new(),
        },
        None => projects.get(&row.dep_path).cloned().unwrap_or_default(),
    };
    for (importer, rows) in &graph.importers {
        let Some(locked_rows) = locked.importers.get(importer) else {
            continue;
        };
        // npm's lockfile has a link to every project at the root, and those that the root
        // doesn't ask for are no loss.
        for row in rows.iter().filter(|row| row.specifier.is_some()) {
            let dirs = linked(graph, row);
            let mut same_name = locked_rows.iter().filter(|it| it.name == row.name);
            let is_kept = same_name.any(|it| !dirs.is_disjoint(&linked(locked, it)));
            if !(dirs.is_empty() || dirs.contains(".") || is_kept) {
                return Some(format!("{importer} loses its link to {}", row.dep_path));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DepType, LockedPackage};

    /// A graph in which `packages/app` depends on `lib`, which leads to `package`.
    fn graph(dep_path: &str, package: Option<LockedPackage>) -> LockfileGraph {
        let row = DirectDep {
            name: "lib".into(),
            dep_path: dep_path.into(),
            dep_type: DepType::Production,
            specifier: Some("^1.0.0".into()),
        };
        LockfileGraph {
            importers: BTreeMap::from([
                ("packages/app".into(), vec![row]),
                ("packages/lib".into(), Vec::new()),
            ]),
            packages: package
                .map(|it| (dep_path.into(), it))
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_registry_package_in_the_place_of_a_project_is_a_lost_link() {
        let package = |local_source| LockedPackage {
            name: "lib".into(),
            version: "1.0.0".into(),
            local_source,
            ..Default::default()
        };
        let resolved = graph("lib@1.0.0", None);
        let link = LocalSource::Link("packages/lib".into());
        let kept = graph(&link.dep_path("lib"), Some(package(Some(link.clone()))));
        let lost = graph("lib@1.0.0", Some(package(None)));
        let manifest_of = |importer: &str| {
            let (_, name) = importer.split_once('/')?;
            let (name, version) = (Some(name.into()), Some("1.0.0".into()));
            Some(PackageJson {
                name,
                version,
                ..Default::default()
            })
        };
        assert_eq!(lost_link(&resolved, &kept, manifest_of), None);
        let message = "packages/app loses its link to lib@1.0.0";
        assert_eq!(
            lost_link(&resolved, &lost, manifest_of).as_deref(),
            Some(message)
        );
    }
}
