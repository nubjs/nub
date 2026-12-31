//! A workspace's projects as bun hoists them: packages the root depends on.
//!
//! A project holds the root's slot of its own name, `["app@workspace:packages/app"]`,
//! and what it declares is placed from there. A version other than the root's nests
//! under it, as `app/semver`.

use super::place::{Root, Section};
use crate::npm::{canonical_key_from_dep_path, dep_value_as_version};
use crate::{DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph};
use aube_manifest::PackageJson;
use aube_util::path::normalize_dep_path;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// What bun has for the version of the workspace's root, where a member depends on it.
pub(super) const ROOT: &str = "root:";

/// What the entries of the project `name` at `path` are listed under: its name, or
/// `./<name>` when the root's entry of that name is another package. bun refuses a
/// project without a name, which goes by its path here.
pub(super) fn scope(name: Option<&str>, path: &str, holds_its_name: bool) -> String {
    match name {
        Some(name) if holds_its_name => name.to_string(),
        name => format!("./{}", name.unwrap_or(path)),
    }
}

pub(super) struct Project<'a> {
    pub name: Option<&'a str>,
    pub path: &'a str,
    pub scope: String,
    manifest: &'a PackageJson,
    /// The project as a package of the hoist tree, with what it declares.
    node: LockedPackage,
    /// Its keys in the tree: one for each name something links it by.
    keys: BTreeSet<String>,
    sections: BTreeMap<String, Section>,
}

/// The `package.json` of each project but the root, by path. The caller only hands the
/// writer the root's, the one that may hold an unsaved edit. A project whose file cannot
/// be read is odd but not fatal, and counts as an empty one.
pub(super) fn read_manifests(graph: &LockfileGraph, root: &Path) -> BTreeMap<String, PackageJson> {
    let members = graph.importers.keys().filter(|path| *path != ".");
    members
        .map(|path| {
            let manifest = PackageJson::from_path(&root.join(path).join("package.json"));
            (path.clone(), manifest.unwrap_or_default())
        })
        .collect()
}

/// Every project but the root, by name.
pub(super) struct Projects<'a>(Vec<Project<'a>>);

impl<'a> Projects<'a> {
    /// The projects, and where the hoist tree starts, first come first: at each of them,
    /// then at what the root declares.
    pub(super) fn new(
        graph: &'a LockfileGraph,
        root_manifest: &PackageJson,
        member_manifests: &'a BTreeMap<String, PackageJson>,
    ) -> (Self, Vec<Root>) {
        let mut links: BTreeMap<String, Vec<&'a LockedPackage>> = BTreeMap::new();
        for pkg in graph.packages.values() {
            if let Some(link @ LocalSource::Link(_)) = &pkg.local_source {
                let path = normalize_dep_path(&link.path_posix());
                links.entry(path).or_default().push(pkg);
            }
        }
        let mut members: Vec<Project<'a>> = member_manifests
            .iter()
            .enumerate()
            .map(|(index, (path, manifest))| {
                let links = links.get(path).map_or(&[][..], Vec::as_slice);
                let recorded = || {
                    graph
                        .workspace_extra_fields
                        .get(path)?
                        .get("name")?
                        .as_str()
                };
                let name = manifest.name.as_deref().or_else(recorded);
                let name = name.or_else(|| links.first().map(|link| link.registry_name()));
                let known_as = name.unwrap_or_default();
                // A package's edge to the project goes by its link's key.
                let version = links.first().map_or_else(
                    || format!("workspace:{index}"),
                    |link| dep_value_as_version(&link.name, &link.dep_path).to_string(),
                );
                let names = links.iter().map(|link| link.name.as_str());
                Project {
                    name,
                    path,
                    scope: String::new(),
                    manifest,
                    sections: sections(graph, path, manifest),
                    keys: std::iter::once(known_as)
                        .chain(names)
                        .map(|name| format!("{name}@{version}"))
                        .collect(),
                    node: LockedPackage {
                        name: known_as.to_string(),
                        dep_path: format!("{known_as}@{version}"),
                        version,
                        local_source: Some(LocalSource::Link(path.into())),
                        ..Default::default()
                    },
                }
            })
            .collect();
        members.sort_by(|a, b| a.node.name.cmp(&b.node.name));

        let root = root_manifest.name.as_deref();
        let edges: Vec<BTreeMap<String, String>> = {
            let mut hoisted: BTreeMap<&str, &DirectDep> = BTreeMap::new();
            let placed = |member: &Project<'a>| {
                let deps = graph.importers.get(member.path).into_iter().flatten();
                let (peers, own): (Vec<&DirectDep>, Vec<&DirectDep>) =
                    deps.partition(|dep| is_only_a_peer(member.manifest, &dep.name));
                let mut edges = BTreeMap::new();
                for dep in own {
                    hoisted.entry(&dep.name).or_insert(dep);
                    edges.extend(edge(graph, &members, root, dep));
                }
                for peer in peers {
                    if !is_served(graph, &hoisted, peer) {
                        hoisted.entry(&peer.name).or_insert(peer);
                        edges.extend(edge(graph, &members, root, peer));
                    }
                }
                edges
            };
            members.iter().map(placed).collect()
        };
        let declared = graph.importers.get(".").map_or(&[][..], Vec::as_slice);
        let scopes: Vec<String> = members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let is_first = index == 0 || members[index - 1].name != member.name;
                let mut same = declared
                    .iter()
                    .filter(|dep| member.name == Some(dep.name.as_str()));
                let holds = is_first
                    && same.all(|dep| {
                        linked_member(graph, &members, dep).is_some_and(|it| it.path == member.path)
                    });
                scope(member.name, member.path, holds)
            })
            .collect();
        // After a switch from npm its link of the root is still there. bun makes none.
        let declared = declared
            .iter()
            .filter(|dep| !graph.is_link_npm_adds_to_root(dep));
        let mut declared: Vec<&DirectDep> = declared.collect();
        declared.sort_by_key(|dep| (section(root_manifest, dep), &dep.name));
        let declared: Vec<(String, String)> = declared
            .into_iter()
            .filter_map(|dep| edge(graph, &members, root, dep))
            .collect();
        for ((member, scope), edges) in members.iter_mut().zip(scopes).zip(edges) {
            member.scope = scope;
            member.node.dependencies = edges;
        }

        let mut names: BTreeSet<String> = BTreeSet::new();
        let roots = members
            .iter()
            .map(|member| (member.scope.clone(), member.node.dep_path.clone()))
            .chain(declared)
            .filter(|(name, _)| names.insert(name.clone()))
            .map(|(name, dep_path)| Root {
                name,
                key: canonical_key_from_dep_path(&dep_path),
            })
            .collect();
        (Self(members), roots)
    }

    /// The tree's packages that are projects, by key.
    pub(super) fn nodes(&self) -> impl Iterator<Item = (&String, &LockedPackage)> {
        self.0
            .iter()
            .flat_map(|member| member.keys.iter().map(move |key| (key, &member.node)))
    }

    pub(super) fn by_key(&self, key: &str) -> Option<&Project<'a>> {
        self.0.iter().find(|member| member.keys.contains(key))
    }

    /// The section in which the project `key` lists `name`.
    pub(super) fn section(&self, key: &str, name: &str) -> Option<Section> {
        self.by_key(key)?.sections.get(name).copied()
    }

    /// The scopes that aren't the name of their project.
    pub(super) fn path_scopes(&self) -> Vec<&str> {
        let scopes = self.0.iter().map(|member| member.scope.as_str());
        scopes.filter(|scope| scope.starts_with("./")).collect()
    }

    /// The manifests an entry at `segs` may have its spelling from, first the project
    /// it is nested under.
    pub(super) fn declaring(&self, segs: &[String]) -> Vec<(&'a str, &'a PackageJson)> {
        let nested_in = |member: &&Project<'a>| segs.len() > 1 && segs[0] == member.scope;
        let (owner, others): (Vec<&Project<'a>>, Vec<&Project<'a>>) =
            self.0.iter().partition(nested_in);
        let manifests = owner.into_iter().chain(others);
        manifests
            .map(|member| (member.path, member.manifest))
            .collect()
    }
}

fn sections(
    graph: &LockfileGraph,
    path: &str,
    manifest: &PackageJson,
) -> BTreeMap<String, Section> {
    let deps = graph.importers.get(path).into_iter().flatten();
    deps.map(|dep| (dep.name.clone(), section(manifest, dep)))
        .collect()
}

fn section(manifest: &PackageJson, dep: &DirectDep) -> Section {
    match dep.dep_type {
        _ if is_only_a_peer(manifest, &dep.name) => Section::Peer,
        DepType::Dev => Section::Dev,
        DepType::Optional => Section::Optional,
        DepType::Production => Section::Production,
    }
}

/// The member `dep` links. A fresh resolve leaves such a dependency without a package.
fn linked_member<'m, 'a>(
    graph: &LockfileGraph,
    members: &'m [Project<'a>],
    dep: &DirectDep,
) -> Option<&'m Project<'a>> {
    if graph.packages.contains_key(&dep.dep_path) {
        let path = graph.link_importer(dep)?;
        return members.iter().find(|member| member.path == path);
    }
    let by_name = |member: &&Project<'a>| member.name == Some(dep.name.as_str());
    members.iter().find(by_name)
}

/// `dep` as an edge of the tree: its name and what it resolves to. A fresh resolve
/// leaves one on the root, called `root`, without a package too.
fn edge(
    graph: &LockfileGraph,
    members: &[Project<'_>],
    root: Option<&str>,
    dep: &DirectDep,
) -> Option<(String, String)> {
    let target = match (
        linked_member(graph, members, dep),
        graph.packages.get(&dep.dep_path),
    ) {
        (Some(member), _) => format!("{}@{}", dep.name, member.node.version),
        (None, Some(package)) => package.dep_path.clone(),
        (None, None) if root == Some(dep.name.as_str()) => format!("{}@{ROOT}", dep.name),
        (None, None) => return None,
    };
    Some((dep.name.clone(), target))
}

/// Whether bun leaves `peer` to a copy the root already has: any version the root
/// declares, or one in range that an earlier project put there.
fn is_served(
    graph: &LockfileGraph,
    hoisted: &BTreeMap<&str, &DirectDep>,
    peer: &DirectDep,
) -> bool {
    let mut root = graph.importers.get(".").into_iter().flatten();
    if root.any(|dep| dep.name == peer.name) {
        return true;
    }
    let held = hoisted.get(peer.name.as_str());
    let Some(held) = held.and_then(|held| graph.packages.get(&held.dep_path)) else {
        return false;
    };
    aube_semver::Range::parse_loose(peer.specifier.as_deref().unwrap_or("*"))
        .is_some_and(|range| range.satisfies_str(&held.version))
}

/// Whether `name` is in `manifest`'s peers and in no other section.
fn is_only_a_peer(manifest: &PackageJson, name: &str) -> bool {
    (manifest.peer_dependencies.contains_key(name) || manifest.peer_dependency_is_optional(name))
        && !manifest.dependencies.contains_key(name)
        && !manifest.dev_dependencies.contains_key(name)
        && !manifest.optional_dependencies.contains_key(name)
}
