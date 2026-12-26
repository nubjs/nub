//! Required peers that a project misses and the workspace root depends on. pnpm installs one as
//! if the project asked for what the root asks for (`workspaceRootDeps` in `hoistPeers`), so it
//! is the version that the project has reasons for, and not always the root's.

use super::version_choice::{Kind, kind_of};
use super::{ResolveDriver, peer_is_optional};
use crate::local_source::dep_path_for;
use crate::resolve::vulnerable::is_vulnerable;
use crate::semver_util::version_satisfies;
use crate::{Error, FxHashMap, FxHashSet, ResolveTask};
use aube_lockfile::{DepType, LockedPackage};
use aube_util::overrides::Blocks;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

impl ResolveDriver<'_> {
    /// Pick a version for each project that misses such a peer, and say whether one of them
    /// has to be resolved first.
    pub(super) async fn pick_root_peers(&mut self) -> Result<bool, Error> {
        let size = self.resolved.len();
        if self.choice.is_none()
            || self.resolver.lockfile_per_project
            || self.root_peers_checked.replace(size) == Some(size)
        {
            return Ok(false);
        }
        let mut resolves = false;
        for (task, recorded) in self.root_peers_to_pick() {
            let version = match recorded {
                Some(version) => version,
                // With no reason for one it is the version that the root got.
                None => match self.weigh(&task).await? {
                    Some(version) => version,
                    None => continue,
                },
            };
            if !self
                .resolved
                .contains_key(&dep_path_for(&task.name, &version))
            {
                let mut task = ResolveTask::transitive(
                    task.name.clone(),
                    version.clone(),
                    DepType::Production,
                    String::new(),
                    task.importer.clone(),
                    Arc::from([]),
                    Blocks::default(),
                );
                task.parent = None;
                task.override_decided = true;
                self.queue.push_back(task);
                resolves = true;
            }
            let of_project = self.picked_peers.entry(task.importer).or_default();
            of_project.insert(task.name, version);
        }
        Ok(resolves)
    }

    /// The peers that have no pick yet, each with the version that the lockfile settles where
    /// it does ([`keeps_root_peers`](aube_util::VersionWeights::keeps_root_peers)).
    fn root_peers_to_pick(&self) -> Vec<(ResolveTask, Option<String>)> {
        let choice = self.choice.as_ref();
        let keeps = choice.is_some_and(|choice| choice.weights.keeps_root_peers);
        let recorded = self.resolver.recorded_peers(self.existing);
        let recorded = recorded.filter(|_| keeps);
        let vulnerable = &self.resolver.vulnerable_ranges;
        let mut tasks = Vec::new();
        for (project, peer) in self.missing_root_peers() {
            let picked = self.picked_peers.get(&project);
            if picked.is_some_and(|picked| picked.contains_key(&peer)) {
                continue;
            }
            let Some(range) = self.range_of_the_root(&peer) else {
                continue;
            };
            let task = ResolveTask::root(peer, range, DepType::Production, project);
            let recorded = recorded.as_ref().filter(|_| !self.leaves_locked(&task));
            let version = recorded.and_then(|recorded| {
                recorded.only_provider(&task.importer, &task.name, |version| {
                    version_satisfies(version, &task.range)
                        && !is_vulnerable(&task.name, version, vulnerable)
                })
            });
            let version = version.map(Cow::into_owned);
            tasks.push((task, version));
        }
        tasks
    }

    /// The range in which the workspace root asks for `name`, unless it has a project of the
    /// workspace or a path of its own for it.
    fn range_of_the_root(&self, name: &str) -> Option<String> {
        let links = self.importer_member_links.get(".");
        if links.is_some_and(|links| links.contains_key(name)) {
            return None;
        }
        let mut deps = self.importers.get(".")?.iter();
        let asked = deps.find(|dep| dep.name == name)?.specifier.as_deref()?;
        let entry = self.resolver.resolve_catalog_spec(name, asked).ok()?;
        let range = entry.map_or_else(|| asked.to_string(), |(_, range)| range);
        (kind_of(&range) == Some(Kind::Range)).then_some(range)
    }

    /// The projects that miss such a peer, each with its name. They are found from the
    /// packages that need one, up to the projects that lead there with nothing on the way
    /// that provides it. What a package had in the lockfile is for the peer pass to give back.
    fn missing_root_peers(&self) -> BTreeSet<(String, String)> {
        let mut missing = BTreeSet::new();
        let mut needed: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (key, package) in &self.resolved {
            for peer in package.peer_dependencies.keys() {
                if self.root_provided_peers().contains(peer) && !peer_is_optional(package, peer) {
                    needed.entry(peer).or_default().push(key);
                }
            }
        }
        if needed.is_empty() {
            return missing;
        }
        let mut dependents: FxHashMap<&str, Vec<&LockedPackage>> = FxHashMap::default();
        for package in self.resolved.values() {
            for (name, tail) in &package.dependencies {
                let target = self.resolved.get_key_value(&dep_path_for(name, tail));
                if let Some((target, _)) = target {
                    dependents.entry(target).or_default().push(package);
                }
            }
        }
        for (peer, mut reached) in needed {
            let mut lacks_it: FxHashSet<&str> = FxHashSet::default();
            while let Some(key) = reached.pop() {
                if !lacks_it.insert(key) {
                    continue;
                }
                let above = dependents.get(key).into_iter().flatten();
                let above = above.filter(|package| !self.provides_to_its_own(package, peer));
                reached.extend(above.map(|package| package.dep_path.as_str()));
            }
            for (project, deps) in &self.importers {
                let declared = self.importer_declared_dep_names.get(project);
                if project != "."
                    && !declared.is_some_and(|names| names.contains(peer))
                    && deps
                        .iter()
                        .any(|dep| lacks_it.contains(dep.dep_path.as_str()))
                {
                    missing.insert((project.clone(), peer.to_string()));
                }
            }
        }
        missing
    }
}
