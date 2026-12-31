//! The order in which a resolve works through its dependencies.

use crate::{FxHashMap, ResolveTask};
use std::collections::{BTreeMap, VecDeque};

/// What is left to resolve, first in, first out. That is what the projects depend on, then
/// one level after another of all their trees.
///
/// pnpm 12 finishes one project's tree before it starts the next one's. A package resolves
/// its dependencies once, where it is reached first, and what is on the way there decides
/// which versions they take. So the order shows in the lockfile.
pub(super) struct TaskQueue {
    tasks: VecDeque<ResolveTask>,
    /// What waits for the projects before its own, or `None` where the projects take turns.
    waiting: Option<Waiting>,
    /// The project whose tree is being resolved, once one has its turn.
    project: Option<String>,
}

#[derive(Default)]
struct Waiting {
    /// Importer path → the tasks of its tree.
    tasks: BTreeMap<String, VecDeque<ResolveTask>>,
    /// The packages whose dependencies are among them → the importer path.
    packages: FxHashMap<String, String>,
}

impl TaskQueue {
    pub(super) fn new(tasks: VecDeque<ResolveTask>, one_project_at_a_time: bool) -> Self {
        Self {
            tasks,
            waiting: one_project_at_a_time.then(Waiting::default),
            project: None,
        }
    }

    pub(super) fn push_back(&mut self, task: ResolveTask) {
        match &mut self.waiting {
            Some(waiting) if !task.is_root && self.project.as_ref() != Some(&task.importer) => {
                if let Some(parent) = &task.parent {
                    let project = task.importer.clone();
                    waiting.packages.insert(parent.clone(), project);
                }
                let tasks = waiting.tasks.entry(task.importer.clone()).or_default();
                tasks.push_back(task);
            }
            _ => self.tasks.push_back(task),
        }
    }

    pub(super) fn pop_front(&mut self) -> Option<ResolveTask> {
        while self.tasks.is_empty()
            && let Some(waiting) = &mut self.waiting
            && let Some((project, tasks)) = waiting.tasks.pop_first()
        {
            self.project = Some(project);
            self.tasks = tasks;
        }
        self.tasks.pop_front()
    }

    /// Take out the dependencies of the package at `dep_path`, if they wait for the turn of
    /// a project after `importer`.
    pub(super) fn take_from_later(&mut self, importer: &str, dep_path: &str) -> Vec<ResolveTask> {
        let Some(waiting) = &mut self.waiting else {
            return Vec::new();
        };
        let project = waiting.packages.get(dep_path);
        if project.is_none_or(|project| project.as_str() <= importer) {
            return Vec::new();
        }
        let project = waiting.packages.remove(dep_path);
        let Some(tasks) = project.and_then(|project| waiting.tasks.get_mut(&project)) else {
            return Vec::new();
        };
        let is_below = |task: &ResolveTask| task.parent.as_deref() == Some(dep_path);
        let all = std::mem::take(tasks).into_iter();
        let (below, rest): (Vec<_>, Vec<_>) = all.partition(is_below);
        *tasks = rest.into();
        below
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &ResolveTask> {
        self.tasks.iter().chain(self.all_waiting().flatten())
    }

    pub(super) fn len(&self) -> usize {
        self.tasks.len() + self.all_waiting().map(VecDeque::len).sum::<usize>()
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&ResolveTask) -> bool) {
        self.tasks.retain(&keep);
        let waiting = self.waiting.iter_mut();
        for tasks in waiting.flat_map(|waiting| waiting.tasks.values_mut()) {
            tasks.retain(&keep);
        }
    }

    fn all_waiting(&self) -> impl Iterator<Item = &VecDeque<ResolveTask>> {
        let waiting = self.waiting.iter();
        waiting.flat_map(|waiting| waiting.tasks.values())
    }
}

impl Extend<ResolveTask> for TaskQueue {
    fn extend<T: IntoIterator<Item = ResolveTask>>(&mut self, tasks: T) {
        tasks.into_iter().for_each(|task| self.push_back(task));
    }
}
