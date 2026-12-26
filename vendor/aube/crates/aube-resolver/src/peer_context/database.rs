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
    /// A package it was installed for as a peer. What that one depends on is below it, and
    /// a peer comes from above it.
    Consumer(&'g str),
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
        let mut owners: FxHashMap<&str, Vec<Owner>> = FxHashMap::default();
        for deps in graph.importers.values() {
            for dep in deps {
                let owner = Owner::Importer(deps);
                owners.entry(&dep.dep_path).or_default().push(owner);
            }
        }
        let mut bound_peers = Vec::new();
        for (key, pkg) in &graph.packages {
            for (name, tail) in &pkg.dependencies {
                let Some((dependency, _)) = target(name, tail) else {
                    continue;
                };
                if pkg.is_own_dependency(name) {
                    let owner = Owner::Package(key, pkg);
                    owners.entry(dependency).or_default().push(owner);
                } else {
                    bound_peers.push((dependency, key));
                }
            }
        }
        // Something on the way to the consumer has the peer, which makes that its owner.
        // Only a peer that was installed for want of one has none.
        bound_peers.retain(|(peer, _)| !owners.contains_key(peer.as_str()));
        for (peer, consumer) in bound_peers {
            let owner = Owner::Consumer(consumer);
            owners.entry(peer).or_default().push(owner);
        }
        let root = graph.importers.get(".");
        let root = root.filter(|_| self.resolve_from_workspace_root);
        let direct = |deps: &[DirectDep], peer: &str| {
            let dep = deps.iter().rfind(|dep| dep.name == peer)?;
            graph.packages.get_key_value(&dep.dep_path)
        };

        let mut edges = Vec::new();
        for (key, peers) in &wanted {
            for peer in peers.keys() {
                let mut providers: BTreeMap<&str, &LockedPackage> = BTreeMap::new();
                let mut seen: FxHashSet<&str> = FxHashSet::default();
                let mut above = vec![key.as_str()];
                while let Some(key) = above.pop() {
                    for owner in owners.get(key).into_iter().flatten() {
                        let provider = match owner {
                            Owner::Importer(deps) => {
                                direct(deps, peer).or_else(|| direct(root?, peer))
                            }
                            Owner::Package(key, pkg) => match pkg.dependencies.get(peer) {
                                Some(tail) => target(peer, tail),
                                None => {
                                    above.extend(seen.insert(*key).then_some(*key));
                                    None
                                }
                            },
                            Owner::Consumer(key) => {
                                above.extend(seen.insert(*key).then_some(*key));
                                None
                            }
                        };
                        providers.extend(provider.map(|(key, pkg)| (key.as_str(), pkg)));
                    }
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
