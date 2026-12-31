//! Whether a resolve links each project of a workspace that the range of another one takes, for
//! a debug build.
//!
//! A resolve looks the projects up in maps of its own. Where one of those is wrong, the project
//! that asks gets the registry's package of that name, and no install says a word.
//! [`Siblings`] answers the same question from the list of the projects, for the commands that
//! don't resolve.

use super::{workspace_importer_path, workspace_linking};
use aube_lockfile::{
    DirectDep, LockfileGraph, LockfileKind, SectionPrecedence, declared_dependencies, without_peers,
};
use aube_manifest::PackageJson;
use aube_resolver::{Pick, Picks};
use aube_util::path::normalize_dep_path;
use aube_util::pkg::MemberPick;
use aube_workspace::graph::Siblings;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Stop a debug build whose resolve gave a project the registry's package instead. `asks` are
/// the projects it was for, with their ranges from before the command and without those that
/// the command names. That package is right where the command picked it (`picks`), or where the
/// lockfile that the resolve started from (`before`) had it for the project.
pub(crate) fn assert_members_linked(
    root: &Path,
    kind: LockfileKind,
    asks: &[(String, PackageJson)],
    graph: &LockfileGraph,
    before: Option<&LockfileGraph>,
    picks: &Picks,
) {
    // pnpm prefers a newer version of the registry's.
    let prefers_members = aube_util::engine_context().member_pick == MemberPick::Member;
    if cfg!(debug_assertions) && prefers_members {
        let found = unlinked_member(root, kind, asks, graph, before, picks);
        assert!(found.is_none(), "{}", found.unwrap_or_default());
    }
}

fn unlinked_member(
    root: &Path,
    kind: LockfileKind,
    asks: &[(String, PackageJson)],
    graph: &LockfileGraph,
    before: Option<&LockfileGraph>,
    picks: &Picks,
) -> Option<String> {
    let dirs = aube_workspace::find_workspace_packages(root).ok()?;
    let projects: BTreeMap<String, PackageJson> = dirs
        .into_iter()
        .chain([root.to_path_buf()])
        .filter_map(|dir| {
            let importer = workspace_importer_path(root, &dir).ok()?;
            let manifest = PackageJson::from_path(&dir.join("package.json")).ok()?;
            Some((importer, manifest))
        })
        .collect();
    let linking = workspace_linking(root, Path::new(".")).ok()?;
    let listed: Vec<_> = projects
        .iter()
        .map(|(dir, manifest)| (Path::new(dir), manifest))
        .collect();
    let siblings = Siblings::new(&listed, &linking);
    let peers = aube_lockfile::required_peers(asks);
    let no_ignored = BTreeSet::new();
    for (importer, manifest) in asks {
        let precedence = SectionPrecedence::of(kind).for_importer(importer);
        let own = declared_dependencies(manifest, &no_ignored, precedence, |_| false);
        let peers = peers.get(importer).into_iter().flatten();
        let mut ranges: BTreeMap<&str, &str> =
            peers.map(|(name, range)| (&**name, &**range)).collect();
        ranges.extend(own.map(|it| (it.name.as_str(), it.range.as_str())));
        for (name, range) in ranges {
            let dir = Path::new(importer);
            let range = siblings.peer_range(dir, manifest, name, range);
            let Some(member) = siblings.resolve(dir, manifest, name, range) else {
                continue;
            };
            // Each project of that name will do, as neither the graph nor a lockfile tells them
            // apart. The root is left out, as no lockfile has a path to it.
            let (_, member) = listed[member];
            let namesakes = projects.iter().filter(|(dir, project)| {
                *dir != "." && project.name.is_some() && project.name == member.name
            });
            let mut dirs = BTreeSet::new();
            let mut bare = BTreeSet::new();
            for (dir, project) in namesakes {
                dirs.extend([dir.clone(), aube_lockfile::pnpm::linked_dir(dir, project)]);
                let version = project.version.as_deref().unwrap_or("0.0.0");
                let names = project.name.as_deref().into_iter().chain([name]);
                bare.extend(names.map(|name| format!("{name}@{version}")));
            }
            let is_linked = |row: &DirectDep| match graph.packages.get(&row.dep_path) {
                Some(package) => package.local_source.as_ref().is_some_and(|source| {
                    source.path().is_some()
                        && dirs.contains(&normalize_dep_path(&source.path_posix()))
                }),
                None => bare.contains(without_peers(&row.dep_path)),
            };
            let was_there = |row: &DirectDep| {
                let package = without_peers(&row.dep_path);
                before.is_some_and(|graph| {
                    let mut rows = graph.importers.get(importer).into_iter().flatten();
                    rows.any(|it| {
                        it.name == name
                            && without_peers(&it.dep_path) == package
                            && graph.packages.contains_key(&it.dep_path)
                    })
                })
            };
            let was_picked = |row: &DirectDep| {
                let of_project = picks.projects.get(importer).into_iter();
                let mut picks = of_project.chain(picks.catalogs.values());
                picks.any(|picks| {
                    let picked = picks.get(name).and_then(Pick::version);
                    picked.is_some_and(|version| {
                        without_peers(&row.dep_path) == format!("{name}@{version}")
                    })
                })
            };
            let is_right = |row: &DirectDep| is_linked(row) || was_there(row) || was_picked(row);
            let rows = graph.importers.get(importer).into_iter().flatten();
            let mut rows = rows.filter(|row| row.name == name);
            if !dirs.is_empty()
                && let Some(row) = rows.find(|row| !is_right(row))
            {
                let package = &row.dep_path;
                return Some(format!(
                    "{importer} gets {package} for {name} {range}, which {dirs:?} is linked for"
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{DepType, LocalSource, LockedPackage};

    #[test]
    fn a_registry_package_that_nothing_picked_is_found() {
        let root = tempfile::tempdir().unwrap();
        let mut asks = Vec::new();
        for (importer, text) in [
            (".", r#"{ "name": "root", "workspaces": ["packages/*"] }"#),
            (
                "packages/app",
                r#"{ "name": "app", "dependencies": { "lib": "^1.0.0" } }"#,
            ),
            ("packages/lib", r#"{ "name": "lib", "version": "1.2.0" }"#),
        ] {
            let dir = root.path().join(importer);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), text).unwrap();
            let manifest = PackageJson::from_path(&dir.join("package.json")).unwrap();
            asks.push((importer.to_string(), manifest));
        }
        let graph = |local_source: Option<LocalSource>| {
            let package = LockedPackage {
                name: "lib".into(),
                version: "1.5.0".into(),
                local_source,
                ..Default::default()
            };
            let dep_path = match &package.local_source {
                Some(source) => source.dep_path("lib"),
                None => "lib@1.5.0".into(),
            };
            let row = DirectDep {
                name: "lib".into(),
                dep_path: dep_path.clone(),
                dep_type: DepType::Production,
                specifier: Some("^1.0.0".into()),
            };
            LockfileGraph {
                importers: BTreeMap::from([("packages/app".into(), vec![row])]),
                packages: BTreeMap::from([(dep_path, package)]),
                ..Default::default()
            }
        };
        let find = |graph: &LockfileGraph, before, picks: &Picks| {
            unlinked_member(root.path(), LockfileKind::Npm, &asks, graph, before, picks)
        };
        let copy = graph(None);
        let nothing = Picks::default();
        let found = find(&copy, None, &nothing).unwrap();
        assert!(
            found.starts_with("packages/app gets lib@1.5.0 for lib ^1.0.0"),
            "{found}"
        );
        let link = graph(Some(LocalSource::Link("packages/lib".into())));
        assert_eq!(find(&link, None, &nothing), None);
        assert_eq!(find(&copy, Some(&copy), &nothing), None);
        let lib = Pick::Version {
            version: "1.5.0".into(),
            asked: "*".into(),
        };
        let pick = BTreeMap::from([("lib".into(), lib)]);
        let picks = Picks {
            projects: BTreeMap::from([("packages/app".into(), pick)]),
            ..Default::default()
        };
        assert_eq!(find(&copy, None, &picks), None);
    }
}
