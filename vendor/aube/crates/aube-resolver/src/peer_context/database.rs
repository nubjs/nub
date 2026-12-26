//! The links that packages get beyond those of the lockfile.
//!
//! An entry's optional peer repairs an import that a package's manifest doesn't name. No
//! package manager being mirrored knows of it, so it is part of no resolve and no
//! lockfile: [`DatabasePeers::link`] adds it to the graph an install is about to link,
//! wherever that graph comes from. So are the peers that the lockfile leaves out where a
//! project has them from a path of its own ([`left_out_peers`]).

use super::root_path::{copied_paths, left_out_peers};
use super::{LockedPackage, LockfileGraph};
use crate::package_ext::database_peers_by_package;
use crate::resolve::{link_workspace_members, lockfile_member_links, unlink_workspace_members};
use crate::{FxHashMap, FxHashSet, PackageExtension};
use aube_lockfile::DirectDep;
use aube_util::RootPathPeers;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The optional peers of an embedder's database, and what decides where they are found.
pub struct DatabasePeers<'a> {
    pub extensions: &'a [PackageExtension],
    pub resolve_from_workspace_root: bool,
    pub root_path_peers: RootPathPeers,
    /// Each project finds them among its own packages, as with declared peers.
    pub lockfile_per_project: bool,
}

/// What a dependency belongs to.
enum Owner<'g> {
    Importer(&'g [DirectDep]),
    Package(&'g str, &'g LockedPackage),
    /// A package that has it as a peer. A peer comes from above its consumer, and what the
    /// consumer depends on is below it.
    Consumer(&'g str),
}

/// What each package belongs to, by its key.
type Owners<'g> = FxHashMap<&'g str, Vec<Owner<'g>>>;

/// The projects that `package` was installed for as a peer, since nothing on the way from
/// them to a consumer of it has it. The resolver gives them such a peer as if it were a
/// dependency of theirs, so what they have comes first for it.
fn projects_without<'g>(package: &str, owners: &Owners<'g>) -> Vec<&'g [DirectDep]> {
    let of = |key: &str| owners.get(key).into_iter().flatten();
    let mut holders: FxHashSet<&str> = FxHashSet::default();
    let mut above = Vec::new();
    for owner in of(package) {
        match owner {
            Owner::Importer(_) => {}
            Owner::Package(key, _) => _ = holders.insert(key),
            Owner::Consumer(key) => above.push(*key),
        }
    }
    let mut projects = Vec::new();
    let mut seen: FxHashSet<&str> = above.iter().copied().collect();
    while let Some(key) = above.pop() {
        for owner in of(key) {
            match *owner {
                Owner::Importer(deps) => {
                    let has_it = deps.iter().any(|dep| dep.dep_path == package);
                    projects.extend((!has_it).then_some(deps));
                }
                Owner::Package(key, _) | Owner::Consumer(key) => {
                    let goes_on = !holders.contains(key) && seen.insert(key);
                    above.extend(goes_on.then_some(key));
                }
            }
        }
    }
    projects
}

impl DatabasePeers<'_> {
    /// The peers to link, by package: `peer -> range`.
    fn wanted(&self, graph: &LockfileGraph) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut wanted = database_peers_by_package(graph, self.extensions);
        for (key, peer, range) in left_out_peers(self.root_path_peers, graph) {
            let peers = wanted.entry(key.clone()).or_default();
            peers.insert(peer.clone(), range.clone());
        }
        wanted
    }

    /// Link each package to the peers that the database has for it, where something above
    /// the package provides them. That is where a declared optional peer is found, and like
    /// one it installs nothing. With no provider the package's phantom eject decides how
    /// the import resolves.
    ///
    /// `graph` holds what gets installed and nothing else, or a link would lead to a
    /// package that a platform or `--prod` leaves out. `project_dir` has the members of the
    /// workspace, which the graph can name without holding a package for them.
    pub fn link(&self, graph: LockfileGraph, project_dir: &Path) -> LockfileGraph {
        let peers = self.wanted(&graph);
        let peers: BTreeSet<&str> = peers
            .values()
            .flat_map(BTreeMap::keys)
            .map(|p| &**p)
            .collect();
        if peers.is_empty() {
            return graph;
        }
        let start = std::time::Instant::now();
        let members = lockfile_member_links(&graph, project_dir, |name| peers.contains(name));
        let mut linked_members = BTreeMap::new();
        let mut link = |mut graph: LockfileGraph| {
            linked_members.extend(link_workspace_members(&mut graph, &members));
            for (key, peer, tail) in self.edges(&graph) {
                if let Some(pkg) = graph.packages.get_mut(&key) {
                    pkg.optional_dependencies.insert(peer.clone(), tail.clone());
                    pkg.dependencies.insert(peer, tail);
                }
            }
            graph
        };
        let mut graph = if self.lockfile_per_project {
            graph.map_projects(link)
        } else {
            link(graph)
        };
        // The links may be all that still reaches a member.
        unlink_workspace_members(&mut graph, &linked_members);
        tracing::debug!("database peers {:.1?}", start.elapsed());
        graph
    }

    /// `(package key, peer, edge)` for every peer that something provides.
    ///
    /// A package has one target whatever depends on it: two members on different versions
    /// of the peer would otherwise need two copies of the package, where pnpm installs one.
    fn edges(&self, graph: &LockfileGraph) -> Vec<(String, String, String)> {
        let importers = graph.importers.values().flatten().map(|dep| &dep.name);
        let dependencies = graph.packages.values().flat_map(|p| p.dependencies.keys());
        let provided: FxHashSet<&String> = importers.chain(dependencies).collect();
        let mut wanted = self.wanted(graph);
        for peers in wanted.values_mut() {
            peers.retain(|peer, _| provided.contains(peer));
        }
        wanted.retain(|_, peers| !peers.is_empty());
        if wanted.is_empty() {
            return Vec::new();
        }

        let target = |name: &str, tail: &str| {
            let key = graph.edge_target(name, tail)?;
            graph.packages.get_key_value(&key)
        };
        let mut owners = Owners::default();
        for deps in graph.importers.values() {
            for dep in deps {
                let owner = Owner::Importer(deps);
                owners.entry(&dep.dep_path).or_default().push(owner);
            }
        }
        for (key, pkg) in &graph.packages {
            for (name, tail) in &pkg.dependencies {
                let Some((dependency, _)) = target(name, tail) else {
                    continue;
                };
                let owner = match pkg.is_own_dependency(name) {
                    true => Owner::Package(key, pkg),
                    false => Owner::Consumer(key),
                };
                owners.entry(dependency).or_default().push(owner);
            }
        }
        let root = graph.importers.get(".");
        let root = root.filter(|_| self.resolve_from_workspace_root);
        let direct = |deps: &[DirectDep], peer: &str| {
            let dep = deps.iter().rfind(|dep| dep.name == peer)?;
            graph.packages.get_key_value(&dep.dep_path)
        };
        let in_scope = |deps: &[DirectDep], peer: &str| {
            let provider = direct(deps, peer).or_else(|| direct(root?, peer));
            provider.map(|(key, pkg)| (key.as_str(), pkg))
        };

        let mut without: FxHashMap<&str, Vec<&[DirectDep]>> = FxHashMap::default();
        let mut provided_above = |key, peer: &str, through_consumers: bool| {
            let mut providers: BTreeMap<&str, &LockedPackage> = BTreeMap::new();
            let mut seen: FxHashSet<&str> = FxHashSet::default();
            let mut above: Vec<&str> = vec![key];
            while let Some(key) = above.pop() {
                let projects = without.entry(key);
                let projects = projects.or_insert_with(|| projects_without(key, &owners));
                providers.extend(projects.iter().filter_map(|deps| in_scope(deps, peer)));
                for owner in owners.get(key).into_iter().flatten() {
                    let next = match owner {
                        Owner::Importer(deps) => {
                            providers.extend(in_scope(deps, peer));
                            continue;
                        }
                        Owner::Package(key, pkg) => {
                            if let Some(tail) = pkg.dependencies.get(peer) {
                                let provider = target(peer, tail);
                                providers.extend(provider.map(|(key, it)| (key.as_str(), it)));
                                continue;
                            }
                            *key
                        }
                        Owner::Consumer(key) if through_consumers && !projects.is_empty() => *key,
                        Owner::Consumer(_) => continue,
                    };
                    above.extend(seen.insert(next).then_some(next));
                }
            }
            providers
        };
        let mut edges = Vec::new();
        for (key, peers) in &wanted {
            for peer in peers.keys() {
                let mut providers = provided_above(key.as_str(), peer, false);
                // The project's version comes before that of a package on the way to the consumer.
                if providers.is_empty() {
                    providers = provided_above(key.as_str(), peer, true);
                }
                if providers.is_empty() && graph.packages[key].peer_dependencies.contains_key(peer)
                {
                    let copied = copied_paths(self.root_path_peers, graph);
                    let copied = copied.filter(|(_, pkg)| pkg.name == *peer);
                    providers.extend(copied.map(|(key, pkg)| (key.as_str(), pkg)));
                }
                if let Some(provider) = preferred(providers) {
                    let tail = provider
                        .strip_prefix(peer)
                        .and_then(|t| t.strip_prefix('@'));
                    let tail = tail.unwrap_or(provider).to_string();
                    edges.push((key.clone(), peer.clone(), tail));
                }
            }
        }
        edges
    }
}

/// The provider to link of those that the paths to a package have: the highest version, and
/// of its variants the largest, then the one with the greater key. A package from a folder
/// or a URL comes before all of them, since not every lockfile says which version it is.
fn preferred<'g>(providers: BTreeMap<&'g str, &'g LockedPackage>) -> Option<&'g str> {
    let rank = |(key, pkg): &(&'g str, &LockedPackage)| {
        let local = pkg.local_source.is_some();
        let version = (!local).then(|| node_semver::Version::parse(&pkg.version).ok());
        (local, version, pkg.dependencies.len(), *key)
    };
    let preferred = providers.into_iter().max_by_key(rank);
    preferred.map(|(key, _)| key)
}
