//! Where the packages of the lockfile still are, for the releases of pnpm that take some
//! of them together with everything below.

use super::ResolveDriver;
use crate::locked_index::is_same_package;
use crate::{FxHashMap, FxHashSet, ResolveTask};
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_util::{RaisesLocked, WholeSubtrees};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct LockedPlaces<'a> {
    /// Package of the lockfile → the projects that have it in its place there, each with
    /// how many packages are above it.
    found: FxHashMap<&'a str, Vec<(String, usize)>>,
    dependents: Option<Dependents<'a>>,
}

struct Dependents<'a> {
    /// Package of the lockfile → the ones that depend on it.
    of: FxHashMap<&'a str, Vec<&'a str>>,
    /// The packages that pnpm never takes whole, for something that is below them.
    split: FxHashSet<&'a str>,
}

impl<'a> Dependents<'a> {
    fn new(graph: &'a LockfileGraph, splits: impl Fn(&LockedPackage) -> bool) -> Self {
        let mut of: FxHashMap<&str, Vec<&str>> = FxHashMap::default();
        let mut open = Vec::new();
        for (dep_path, pkg) in &graph.packages {
            let mut is_split = splits(pkg);
            for (name, edge) in &pkg.dependencies {
                let target = graph.edge_target(name, edge);
                match target.and_then(|target| graph.packages.get_key_value(&target)) {
                    Some((target, _)) => of.entry(target).or_default().push(dep_path),
                    None => is_split = true,
                }
            }
            if is_split {
                open.push(dep_path.as_str());
            }
        }
        let mut split = FxHashSet::default();
        while let Some(package) = open.pop() {
            if split.insert(package) {
                open.extend(of.get(package).into_iter().flatten());
            }
        }
        Self { of, split }
    }
}

impl<'a> ResolveDriver<'a> {
    /// Remember that `task` leads to `locked` as it does in the lockfile.
    pub(super) fn record_place(&mut self, task: &ResolveTask, locked: &'a LockedPackage) {
        let level = self.level(task);
        let Some(choice) = &mut self.choice else {
            return;
        };
        if !choice.weights.one_project_at_a_time {
            return;
        }
        let places = choice.places.found.entry(&locked.dep_path).or_default();
        if places.last().is_none_or(|(last, _)| *last != task.importer) {
            places.push((task.importer.clone(), level));
        }
    }

    /// Give the package above `task` its place in the lockfile back, where a new way led to
    /// it first.
    ///
    /// pnpm 12 takes a locked package together with everything below it before it settles the
    /// other packages of that level, unless a project changed one of its dependencies. What
    /// is down there keeps its dependencies then, whichever way leads to it. Any other
    /// package is walked again by a later project that has it higher up, in its old place.
    pub(super) fn put_back(&mut self, task: &ResolveTask) {
        let Some(parent) = &task.parent else {
            return;
        };
        let Some(choice) = &mut self.choice else {
            return;
        };
        if !choice.weights.one_project_at_a_time {
            return;
        }
        let Some(reached) = choice.reached.get_mut(parent) else {
            return;
        };
        if std::mem::replace(&mut reached.is_placed, true) {
            return;
        }
        if self.is_where_it_was(parent) {
            return;
        }
        let found = self.place_elsewhere(parent, &task.importer, false);
        let reached = self
            .choice
            .as_mut()
            .and_then(|it| it.reached.get_mut(parent));
        if let (Some((found, project)), Some(reached)) = (found, reached) {
            reached.held = Some(found);
            reached.project = Some(project);
        }
    }

    /// Whether the package above `task` comes from the lockfile whole, so that `task` goes
    /// up to nothing.
    pub(super) fn is_whole(&mut self, task: &ResolveTask) -> bool {
        self.find_moved();
        self.find_dependents();
        let (Some(parent), Some(choice)) = (&task.parent, &self.choice) else {
            return false;
        };
        let held = choice.reached.get(parent).and_then(|it| it.held);
        match choice.weights.raises_locked {
            RaisesLocked::UnlessWhole => {
                let project = self.project_of_place(task);
                held.is_some_and(|held| !self.raises_dependencies_of(held, project))
            }
            RaisesLocked::UnlessBelowWhole => {
                self.place_elsewhere(parent, &task.importer, true).is_some()
            }
            _ => false,
        }
    }

    /// Whether the dependencies of the locked `package` can go up to what `importer` depends
    /// on, changed or not, as far as that package alone tells.
    pub(super) fn raises_dependencies_of(&self, package: &LockedPackage, importer: &str) -> bool {
        let Some(choice) = &self.choice else {
            return false;
        };
        match choice.weights.raises_locked {
            RaisesLocked::Never | RaisesLocked::New => false,
            RaisesLocked::Own => true,
            _ => {
                let dependents = choice.places.dependents.as_ref();
                dependents.is_some_and(|it| it.split.contains(package.dep_path.as_str()))
                    || self.has_moved_below(&package.dep_path, importer)
            }
        }
    }

    pub(super) fn find_dependents(&mut self) {
        let (Some(existing), Some(choice)) = (self.existing, &self.choice) else {
            return;
        };
        if choice.places.dependents.is_some() || !choice.weights.one_project_at_a_time {
            return;
        }
        let taken = choice.weights.whole_subtrees;
        let is_none_whole = choice.takes_nothing_whole();
        let dependents = Dependents::new(existing, |pkg| {
            let has_peers =
                !pkg.peer_dependencies.is_empty() || !pkg.peer_dependencies_meta.is_empty();
            is_none_whole
                || pkg.local_source.is_some()
                || self.abandoned.contains(pkg.dep_path.as_str())
                || has_peers && taken == WholeSubtrees::WithoutPeers
        });
        let choice = self.choice.as_mut().expect("checked above");
        choice.places.dependents = Some(dependents);
    }

    /// The place in the lockfile that another way gives the package at `dep_path` back, which
    /// was reached in `importer`, and the project that has it: below a package that is taken
    /// `whole`, or also one that a later project walks again.
    fn place_elsewhere(
        &mut self,
        dep_path: &str,
        importer: &str,
        whole: bool,
    ) -> Option<(&'a LockedPackage, String)> {
        self.find_moved();
        self.find_dependents();
        let choice = self.choice.as_ref()?;
        let dependents = choice.places.dependents.as_ref()?;
        let level = choice.reached.get(dep_path)?.level;
        let pkg = self.resolved.get(dep_path)?;
        let mut locked = self.locked_index.of_package(pkg.registry_name());
        locked.find_map(|locked| {
            if !is_same_package(locked, pkg) {
                return None;
            }
            let mut seen = FxHashSet::default();
            let mut open = VecDeque::from([(locked.dep_path.as_str(), 0)]);
            while let Some((package, below)) = open.pop_front() {
                let is_split = dependents.split.contains(package);
                if whole && is_split || !seen.insert(package) {
                    continue;
                }
                let has_it = |(other, above): &(String, usize)| {
                    let is_whole = || !is_split && !self.has_moved_below(package, other);
                    if other == importer {
                        *above <= level && is_whole()
                    } else {
                        above + below < level && (!whole || is_whole())
                    }
                };
                let mut places = choice.places.found.get(package).into_iter().flatten();
                if let Some((project, _)) = places.find(|place| has_it(place)) {
                    return Some((locked, project.clone()));
                }
                let above = dependents.of.get(package).into_iter().flatten();
                open.extend(above.map(|above| (*above, below + 1)));
            }
            None
        })
    }

    /// Whether `importer`, or in some releases any project, changed a dependency that the
    /// locked `package` has, too.
    fn has_moved_below(&self, package: &str, importer: &str) -> bool {
        let (Some(existing), Some(choice)) = (self.existing, &self.choice) else {
            return false;
        };
        let any = choice.weights.raises_locked == RaisesLocked::UnlessWhole;
        let edges = existing.packages.get(package);
        let mut edges = edges.into_iter().flat_map(|pkg| &pkg.dependencies);
        edges.any(|(name, edge)| {
            let target = existing.edge_target(name, edge);
            let Some(target) = target.and_then(|it| existing.packages.get(&it)) else {
                return false;
            };
            let moved = choice.moved.as_ref();
            let moved = moved.and_then(|moved| moved.get(target.registry_name()));
            moved
                .into_iter()
                .flatten()
                .any(|(project, version)| project == importer || any && *version != target.version)
        })
    }

    /// How many packages are above what `task` leads to. A missing peer is installed after
    /// everything else.
    pub(super) fn level(&self, task: &ResolveTask) -> usize {
        if task.auto_peer {
            return usize::MAX;
        }
        let above = task.parent.as_deref().and_then(|parent| {
            let reached = self.choice.as_ref()?.reached.get(parent)?;
            Some(reached.level)
        });
        above.map_or(0, |above| above.saturating_add(1))
    }
}
