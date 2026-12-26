//! What the workspace's root has from a path, for the projects that miss it as a peer.
//!
//! A path means something to the project that declares it. So from 11.18 on, pnpm gives
//! another project the registry's package in the version of what is there
//! (pnpm/pnpm#13387), and later releases refuse a lockfile in which a package of one
//! project gets a folder or an archive that only another has
//! (`ERR_PNPM_LOCAL_SUBDEP_NOT_ALLOWED`). A project of the workspace is everyone's, and
//! so is a path that an override gives.

use super::{LockedPackage, LockfileGraph, PeerContextOptions};
use crate::semver_util::version_satisfies;
use aube_lockfile::{DirectDep, LocalSource};
use aube_util::RootPathPeers;
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{is_file_spec, is_link_spec, is_path_spec, is_workspace_spec};
use std::collections::BTreeSet;

pub(crate) fn names_a_path(specifier: &str) -> bool {
    is_file_spec(specifier)
        || is_link_spec(specifier)
        || is_path_spec(specifier) && aube_lockfile::parse_git_spec(specifier).is_none()
}

/// What a project has from a path that is no project of the workspace.
pub(crate) struct OwnPath {
    version: String,
    is_archive: bool,
}

impl OwnPath {
    pub fn of(pkg: &LockedPackage, is_project: impl FnOnce(&str) -> bool) -> Option<Self> {
        let source = pkg.local_source.as_ref()?;
        let is_archive = matches!(source, LocalSource::Tarball(_));
        let is_folder = matches!(source, LocalSource::Directory(_) | LocalSource::Link(_));
        let is_own =
            is_archive || is_folder && !is_project(&normalize_dep_path(&source.path_posix()));
        is_own.then_some(Self {
            version: pkg.version.clone(),
            is_archive,
        })
    }

    /// The version that a peer in `range` takes, or `None` where the range decides. A
    /// manifest without a version reads as `0.0.0`.
    pub fn version_for(&self, range: &str, rule: RootPathPeers) -> Option<&str> {
        let version = self.version.as_str();
        let is_valid = node_semver::Version::parse(version).is_ok() && version != "0.0.0";
        let counts =
            !self.is_archive || rule == RootPathPeers::Version && version_satisfies(version, range);
        (is_valid && counts).then_some(version)
    }
}

/// [`OwnPath::of`] for a package that provides no peer in another project.
fn own_path(rule: RootPathPeers, graph: &LockfileGraph, pkg: &LockedPackage) -> Option<OwnPath> {
    let given = graph.overrides.get(&pkg.name);
    if rule == RootPathPeers::Copy || given.is_some_and(|value| names_a_path(value)) {
        return None;
    }
    OwnPath::of(pkg, |path| graph.importers.contains_key(path))
}

/// [`own_path`] for a dependency of the root.
fn own_path_of(rule: RootPathPeers, graph: &LockfileGraph, dep: &DirectDep) -> Option<OwnPath> {
    if dep.specifier.as_deref().is_some_and(is_workspace_spec) {
        return None;
    }
    own_path(rule, graph, graph.packages.get(&dep.dep_path)?)
}

impl PeerContextOptions {
    /// What the root provides for the peers that the other projects miss: its dependencies,
    /// but for those from a path of its own.
    pub(super) fn offered_by_root(&self, graph: &LockfileGraph) -> Vec<DirectDep> {
        let root = graph.importers.get(".");
        let root = root.filter(|_| self.resolve_from_workspace_root);
        let is_own = |dep: &DirectDep| own_path_of(self.root_path_peers, graph, dep).is_some();
        let offered = root.into_iter().flatten().filter(|dep| !is_own(dep));
        offered.cloned().collect()
    }
}

/// Whether `pkg` can provide a peer in a project that doesn't have it.
pub(super) fn is_shared(rule: RootPathPeers, graph: &LockfileGraph, pkg: &LockedPackage) -> bool {
    own_path(rule, graph, pkg).is_none()
}

/// Drop the peers that a lockfile without peer contexts leads to a path of some project.
/// npm places one copy for everyone, so whoever has the path gets it back from above.
pub(super) fn unlink_own_paths(rule: RootPathPeers, graph: &mut LockfileGraph) {
    let mut unlinked: Vec<(String, String)> = Vec::new();
    for (key, pkg) in &graph.packages {
        let peers = pkg.peer_dependencies.keys();
        for name in peers.filter(|name| !pkg.is_own_dependency(name)) {
            let edge = pkg.dependencies.get(name);
            let target = edge.and_then(|tail| graph.edge_target(name, tail));
            let provider = target.and_then(|key| graph.packages.get(&key));
            if provider.is_some_and(|provider| !is_shared(rule, graph, provider)) {
                unlinked.push((key.clone(), name.clone()));
            }
        }
    }
    for (key, name) in unlinked {
        if let Some(pkg) = graph.packages.get_mut(&key) {
            pkg.dependencies.remove(&name);
            pkg.optional_dependencies.remove(&name);
        }
    }
}

/// The names that the root has from a path of its own.
pub(super) fn own_paths(rule: RootPathPeers, graph: &LockfileGraph) -> impl Iterator<Item = &str> {
    let root = graph.importers.get(".").into_iter().flatten();
    root.filter(move |dep| own_path_of(rule, graph, dep).is_some())
        .map(|dep| dep.name.as_str())
}

/// The copies of folders and archives that projects have from a path of their own. pnpm has
/// them in `node_modules/.pnpm/node_modules`, where every package finds them, unlike what
/// a `link:` leads to.
pub(super) fn copied_paths(
    rule: RootPathPeers,
    graph: &LockfileGraph,
) -> impl Iterator<Item = (&String, &LockedPackage)> {
    let is_link = |pkg: &LockedPackage| matches!(pkg.local_source, Some(LocalSource::Link(_)));
    let packages = graph.packages.iter();
    packages.filter(move |(_, pkg)| !is_link(pkg) && !is_shared(rule, graph, pkg))
}

/// The peers that a lockfile leaves out because projects have them from a path of their
/// own: the package's key, the peer and its range. In pnpm a package finds them without a
/// link, the root's because it lies below the root's `node_modules`.
pub(super) fn left_out_peers(
    rule: RootPathPeers,
    graph: &LockfileGraph,
) -> Vec<(&String, &String, &String)> {
    let copied = copied_paths(rule, graph).map(|(_, pkg)| pkg.name.as_str());
    let names: BTreeSet<&str> = own_paths(rule, graph).chain(copied).collect();
    if names.is_empty() {
        return Vec::new();
    }
    let packages = graph.packages.iter().flat_map(|(key, pkg)| {
        let peers = pkg.peer_dependencies.iter();
        let left_out = peers.filter(|(peer, _)| {
            names.contains(peer.as_str()) && !pkg.dependencies.contains_key(*peer)
        });
        left_out.map(move |(peer, range)| (key, peer, range))
    });
    packages.collect()
}
