//! Dependencies that their package also declares as peers, as `ajv-formats` does with
//! `ajv`.
//!
//! npm, Bun and Yarn 1 install the dependency, and the peer asks for nothing more. pnpm
//! and later releases of Yarn let the peer take the dependency's place in some cases,
//! which [`OwnDependency`] names. Where the dependency stays, the peer is taken out of
//! the graph for as long as peers are bound, so that no step after this one has to tell
//! the two apart.

use super::{AutoInstalledPeers, PeerContextOptions, canonical_tail};
use crate::{FxHashMap, FxHashSet};
use aube_lockfile::{DirectDep, LockedPackage, LockfileGraph, PeerDepMeta, resolve_dep_edge};
use std::collections::BTreeMap;

/// What becomes of a dependency whose package also declares it as a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnDependency {
    /// It is installed, and nothing above the package replaces it.
    Stays,
    /// The peer replaces it. pnpm then installs a required peer for the project, and
    /// leaves out an optional one that nothing provides. The package needs that one at
    /// run time, so here the dependency stands in for it.
    Replaced,
    /// It is replaced if the name is [in scope](peers_in_scope).
    ReplacedInScope,
    /// It is replaced by what the package or project right above depends on, so one
    /// package can have both answers.
    ReplacedByParent,
}

impl PeerContextOptions {
    /// pnpm's `getPeerShadowedDependencies`. Up to 11.27, and from 12.0 to 12.6, it made
    /// no difference between an optional peer and a required one.
    pub(crate) fn own_dependency(&self, pkg: &LockedPackage, name: &str) -> OwnDependency {
        if self.parent_replaces_dependency {
            return OwnDependency::ReplacedByParent;
        }
        if !self.hoisting.is_pnpm() || pkg.meta_only_peers.contains(name) {
            return OwnDependency::Stays;
        }
        let optional = pkg.peer_dependencies_meta.get(name);
        let optional = optional.is_some_and(|meta| meta.optional);
        if self.auto_install_peers && (!optional || self.optional_peer_replaces_dependency) {
            OwnDependency::Replaced
        } else {
            OwnDependency::ReplacedInScope
        }
    }
}

/// The range of each peer that [`take_own_peers`] took, and its metadata, by package.
pub(crate) type OwnPeers = BTreeMap<String, BTreeMap<String, (String, Option<PeerDepMeta>)>>;

/// Take out the peers that packages supply themselves, until [`restore_own_peers`].
pub(crate) fn take_own_peers(
    graph: &mut LockfileGraph,
    auto_installed: &AutoInstalledPeers,
    options: &PeerContextOptions,
) -> OwnPeers {
    let mut own: Vec<(String, String)> = Vec::new();
    let mut undecided: FxHashMap<&str, Vec<&str>> = FxHashMap::default();
    for (key, pkg) in &graph.packages {
        let peers = pkg.peer_dependencies.keys();
        for name in peers.filter(|name| pkg.is_own_dependency(name)) {
            match options.own_dependency(pkg, name) {
                OwnDependency::Stays => own.push((key.clone(), name.clone())),
                OwnDependency::Replaced | OwnDependency::ReplacedByParent => {}
                OwnDependency::ReplacedInScope => undecided.entry(key).or_default().push(name),
            }
        }
    }
    if !undecided.is_empty() {
        let (projects, packages) = (&graph.importers, &graph.packages);
        let replaced = peers_in_scope(projects, packages, &undecided, auto_installed, options);
        let undecided = undecided
            .iter()
            .flat_map(|(key, names)| names.iter().map(move |name| (*key, *name)));
        own.extend(
            undecided
                .filter(|peer| !replaced.contains(peer))
                .map(|(key, name)| (key.to_string(), name.to_string())),
        );
    }
    let mut taken = OwnPeers::new();
    for (key, name) in own {
        let Some(pkg) = graph.packages.get_mut(&key) else {
            continue;
        };
        if let Some(range) = pkg.peer_dependencies.remove(&name) {
            let meta = pkg.peer_dependencies_meta.remove(&name);
            taken.entry(key).or_default().insert(name, (range, meta));
        }
    }
    taken
}

pub(crate) fn restore_own_peers(graph: &mut LockfileGraph, taken: &OwnPeers) {
    if taken.is_empty() {
        return;
    }
    for (key, pkg) in &mut graph.packages {
        for (name, (range, meta)) in taken.get(canonical_tail(key)).into_iter().flatten() {
            pkg.peer_dependencies.insert(name.clone(), range.clone());
            if let Some(meta) = meta {
                pkg.peer_dependencies_meta
                    .insert(name.clone(), meta.clone());
            }
        }
    }
}

/// What installs a package on the way from a project.
enum Level<'g> {
    Project(&'g str, &'g [DirectDep]),
    Package(&'g LockedPackage),
}

/// Those of the `undecided` names that are in scope of their package: the project, or a
/// package on the way to it, depends on the name. What stands right beside the package
/// counts only in the project itself, and what is installed there for a peer not at all.
///
/// pnpm resolves the dependencies of a package once for all projects, on the shallowest
/// path to it, of those on the one from the first project, and then on the first by the
/// names on the way (`compareChildrenResolutionOwners`). What a package has for its peer
/// alone, as a lockfile records it, leads nowhere here.
pub(crate) fn peers_in_scope<'g>(
    projects: &'g BTreeMap<String, Vec<DirectDep>>,
    packages: &'g BTreeMap<String, LockedPackage>,
    undecided: &FxHashMap<&'g str, Vec<&'g str>>,
    auto_installed: &AutoInstalledPeers,
    options: &PeerContextOptions,
) -> FxHashSet<(&'g str, &'g str)> {
    let depends_on = |level: &Level, name: &str| match level {
        Level::Project(path, deps) => {
            let installed = auto_installed.get(*path);
            deps.iter().any(|dep| dep.name == name)
                && !installed.is_some_and(|installed| installed.contains(name))
        }
        Level::Package(pkg) => {
            pkg.is_own_dependency(name)
                && (!pkg.peer_dependencies.contains_key(name)
                    || options.own_dependency(pkg, name) != OwnDependency::Replaced)
        }
    };
    // Each with the level above it.
    let mut levels: Vec<(Level<'g>, Option<usize>)> = Vec::new();
    let mut next: Vec<(usize, &'g str)> = Vec::new();
    for (path, deps) in projects {
        let mut keys: Vec<&str> = deps.iter().map(|dep| dep.dep_path.as_str()).collect();
        keys.sort_unstable();
        next.extend(keys.into_iter().map(|key| (levels.len(), key)));
        levels.push((Level::Project(path, deps), None));
    }
    let mut found = FxHashSet::default();
    let mut reached: FxHashSet<&str> = FxHashSet::default();
    while !next.is_empty() {
        for (parent, key) in std::mem::take(&mut next) {
            let Some(pkg) = packages.get(key).filter(|_| reached.insert(key)) else {
                continue;
            };
            for name in undecided.get(key).into_iter().flatten() {
                let mut above = levels[parent].1.or(Some(parent));
                while let Some(level) = above {
                    if depends_on(&levels[level].0, name) {
                        found.insert((key, *name));
                        break;
                    }
                    above = levels[level].1;
                }
            }
            let mut keys: Vec<&str> = pkg
                .dependencies
                .iter()
                .filter(|(name, _)| pkg.is_own_dependency(name))
                .filter_map(|(name, tail)| {
                    resolve_dep_edge(name, tail, |key| packages.contains_key(key))
                })
                .filter_map(|key| packages.get_key_value(&key))
                .map(|(key, _)| key.as_str())
                .collect();
            keys.sort_unstable();
            next.extend(keys.into_iter().map(|key| (levels.len(), key)));
            levels.push((Level::Package(pkg), Some(parent)));
        }
    }
    found
}
