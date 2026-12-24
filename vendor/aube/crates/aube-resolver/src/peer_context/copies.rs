//! Which copies of a workspace project give way to a link: pnpm's `dedupeInjectedDeps`.
//!
//! A project that has everything the copy depends on, bound the same, loads what the
//! copy would. What the copy itself links counts as missing there, as in pnpm: its
//! lockfile writes `link:util` for the copy and `link:../util` for the project.

use super::bind::{Bound, Target};
use super::name::{Segments, fits};
use crate::FxHashMap;
use aube_lockfile::{DirectDep, LocalSource, LockedPackage, LockfileGraph};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// The projects that dependencies of an importer can be copies of.
pub(crate) struct ProjectCopies<'a> {
    /// By importer path.
    pub projects: BTreeSet<&'a str>,
    /// What the projects that aren't resolved now depend on.
    pub locked: Option<&'a LockfileGraph>,
}

/// A direct dependency, by the position of its importer and its own there.
pub(super) type Direct = (usize, usize);

impl ProjectCopies<'_> {
    /// The direct dependencies that can link their project.
    pub(super) fn same_as_linked(
        &self,
        bound: &Bound,
        importers: &BTreeMap<String, Vec<DirectDep>>,
        keys: &[Rc<str>],
        segments: &[Segments],
    ) -> Vec<Direct> {
        let positions: FxHashMap<&str, usize> = importers
            .keys()
            .enumerate()
            .map(|(at, path)| (path.as_str(), at))
            .collect();
        let deps: Vec<&Vec<DirectDep>> = importers.values().collect();
        let package = |node: usize| &bound.packages[bound.nodes[node].package];
        let is_link = |node: usize| {
            matches!(
                package(node).locked.local_source,
                Some(LocalSource::Link(_))
            )
        };

        let has_all = |copy: usize, project: &str| {
            let edges = &bound.nodes[copy].edges;
            if let Some(&project) = positions.get(project) {
                return edges.iter().all(|edge| {
                    let own = deps[project].iter().position(|dep| dep.name == edge.name);
                    match (own.map(|own| bound.importers[project][own]), edge.target) {
                        (Some(Target::Node(own)), Target::Node(needed)) => {
                            !is_link(needed)
                                && (own == needed
                                    || bound.nodes[own].package == bound.nodes[needed].package
                                        && fits(bound, segments, needed, own))
                        }
                        _ => false,
                    }
                });
            }
            match self.locked.and_then(|graph| graph.importers.get(project)) {
                Some(locked) => edges.iter().all(|edge| {
                    edge.target.node().is_some_and(|needed| {
                        let is_same = |dep: &DirectDep| {
                            dep.name == edge.name && *dep.dep_path == *keys[needed]
                        };
                        !is_link(needed) && locked.iter().any(is_same)
                    })
                }),
                // pnpm, too, goes by the key alone here: peers would make it longer.
                None => *keys[copy] == *package(copy).key,
            }
        };

        let direct = bound.importers.iter().enumerate();
        direct
            .flat_map(|(importer, targets)| {
                let targets = targets.iter().enumerate();
                targets.map(move |(at, target)| ((importer, at), target))
            })
            .filter(|(_, target)| {
                target.node().is_some_and(|node| {
                    let source = package(node).locked.local_source.as_ref();
                    source.is_some_and(|source| {
                        let dir = source.path_posix();
                        matches!(source, LocalSource::Directory(_))
                            && self.projects.contains(dir.as_str())
                            && has_all(node, &dir)
                    })
                })
            })
            .map(|(direct, _)| direct)
            .collect()
    }
}

/// Make each of `linked`, which still names its copy, a link to that copy's project.
pub(super) fn link(
    linked: &[Direct],
    importers: &mut BTreeMap<String, Vec<DirectDep>>,
    packages: &mut BTreeMap<String, LockedPackage>,
    canonical: &LockfileGraph,
) {
    let mut importers: Vec<&mut Vec<DirectDep>> = importers.values_mut().collect();
    for &(importer, at) in linked {
        let dep = &mut importers[importer][at];
        let Some(copy) = canonical.packages.get(&dep.dep_path) else {
            continue;
        };
        let link = copy.linked_as(&dep.name);
        dep.dep_path.clone_from(&link.dep_path);
        packages.entry(link.dep_path.clone()).or_insert(link);
    }
}
