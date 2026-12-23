//! `excludeLinksFromLockfile`: which links a lockfile leaves out, and how a reader
//! gets them back.

use crate::{
    DirectDep, LocalSource, LockedPackage, LockfileGraph, PlainRangeLinks, Projects,
    SectionPrecedence,
};
use aube_manifest::PackageJson;
use aube_util::overrides::{Above, Blocks};
use aube_util::path::normalize_lexical;
use std::path::{Path, PathBuf};

/// Whether pnpm records a linked dependency declared as `specifier`
/// (`shouldLockDirectDependency`). A `workspace:` one stays, since its target is in
/// the lockfile too.
pub(super) fn is_recorded(specifier: &str) -> bool {
    specifier.starts_with("workspace:")
}

/// Adds the links the lockfile leaves out, from the manifests of the projects under
/// `lockfile_dir`, as if it had recorded them. pnpm adds them to a frozen install the
/// same way (`addLinkedDependenciesToLockfile`).
pub(super) fn restore(
    graph: &mut LockfileGraph,
    lockfile_dir: &Path,
    plain_range_links: PlainRangeLinks,
) {
    if !graph.settings.exclude_links_from_lockfile {
        return;
    }
    let manifests: Vec<(String, PackageJson)> = graph
        .importers
        .keys()
        .filter_map(|importer| {
            let path = lockfile_dir.join(importer).join("package.json");
            Some((importer.clone(), PackageJson::from_path(&path).ok()?))
        })
        .collect();
    let overrides = aube_util::overrides::compile(&graph.overrides);
    let selections = aube_util::engine_context().override_selections;
    let projects = Projects {
        root: lockfile_dir,
        manifests: &manifests,
        read: &|path| PackageJson::from_path(path).ok(),
    };
    let precedence = SectionPrecedence::Pnpm;
    let blocks = crate::project_blocks(&overrides, selections[0], projects, precedence);
    let outside = Blocks::default();
    // The project a plain range was linked to: a published package has a row.
    let linked = |name: &str, range: &str| {
        let (dir, project) = manifests.iter().find(|(dir, it)| {
            let links = match plain_range_links {
                PlainRangeLinks::Never => false,
                PlainRangeLinks::Members => dir != ".",
                PlainRangeLinks::Every => true,
            };
            links && it.name.as_deref() == Some(name)
        })?;
        let version = project.version.as_deref().unwrap_or("0.0.0");
        (range.is_empty() || range == "*" || crate::yarn::version_satisfies(version, range))
            .then(|| PathBuf::from(dir))
    };

    for (importer, manifest) in &manifests {
        let project = crate::project_ident(importer, manifest, selections[0]);
        let above = Above {
            parents: project.as_slice(),
            blocks: blocks.get(importer).unwrap_or(&outside),
        };
        let declared = crate::declared_dependencies(
            manifest,
            &graph.ignored_optional_dependencies,
            precedence,
            |_| false,
        );
        let deps = graph.importers.get_mut(importer).expect("an importer");
        for (name, specifier, dep_type) in declared {
            if deps.iter().any(|dep| dep.name == *name) {
                continue;
            }
            let replacement = selections
                .iter()
                .find_map(|it| it.pick(&overrides, name, specifier, specifier, above));
            // An override's path starts at the root, a manifest's at its project.
            let (target, specifier) = if let Some(value) = replacement {
                let Some(path) = value.strip_prefix("link:") else {
                    continue;
                };
                let target = aube_util::path::normalize_dep_path(path);
                let link = crate::link_from_importer(importer, &target);
                (target.into(), format!("link:{link}"))
            } else if let Some(path) = specifier.strip_prefix("link:") {
                (Path::new(importer).join(path), specifier.clone())
            } else if let Some(dir) = linked(name, specifier) {
                (dir, specifier.clone())
            } else {
                continue;
            };
            let link = LocalSource::Link(normalize_lexical(&target));
            let dep_path = link.dep_path(name);
            deps.push(DirectDep {
                name: name.clone(),
                dep_path: dep_path.clone(),
                dep_type,
                specifier: Some(specifier),
            });
            graph
                .packages
                .entry(dep_path.clone())
                .or_insert_with(|| LockedPackage {
                    name: name.clone(),
                    version: "0.0.0".to_string(),
                    dep_path,
                    local_source: Some(link),
                    ..Default::default()
                });
        }
    }
}
