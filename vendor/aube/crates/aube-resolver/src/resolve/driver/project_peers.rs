//! Required peers that a project misses. pnpm picks a version for each project, in the range
//! that all of the project's packages agree on (`mergePkgsDeps`).
//!
//! - Since pnpm 11.14, it is there for those too that the lockfile has another version for.
//! - Up to pnpm 11, those that have the peer as an optional one have a say too, and no project
//!   sees what another one gets. pnpm 12 finishes one project, with the peers of what comes in
//!   there, before it looks at the next. That one goes along with what is there by then, since
//!   12.10 also in the place of what the lockfile has for it.
//! - Since 11.28.12 and 12.21, the version that the lockfile has for the project comes before
//!   the highest one that the lockfile has (`getRequiredPeerTiers`).

use super::version_choice::higher;
use super::{OwnPath, ResolveDriver, peer_is_optional};
use crate::local_source::dep_path_for;
use crate::peer_context::{PeerVersions, RecordedPeers};
use crate::resolve::vulnerable::is_vulnerable;
use crate::semver_util::{PublishTimes, peer_version_range, version_satisfies};
use crate::{Error, FxHashMap, ResolveTask};
use aube_lockfile::{DepType, LockedPackage};
use aube_util::named_registry::{plain_version, unaliased_version};
use aube_util::overrides::{Above, Blocks, Declared};
use aube_util::pkg::PlainRanges;
use aube_util::{NarrowsPeers, VersionWeights};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct ProjectPeers {
    /// A project and a peer that has no version yet, where all projects are looked at together.
    open: BTreeMap<(String, String), OpenPeer>,
    /// The parked ones of those peers. They take what is picked, whatever the lockfile has.
    waiting: Vec<ResolveTask>,
    /// The peers that were looked at in each project. A package that comes later doesn't
    /// change them.
    settled: BTreeMap<String, BTreeSet<String>>,
    asked: BTreeSet<(String, String)>,
    /// The versions of the lockfile that are too new for a dedupe, by peer.
    refused: BTreeSet<(String, String)>,
    /// How many projects are finished, where one goes after the other.
    finished: usize,
    /// How many packages there were when no project missed anything any more.
    checked: Option<usize>,
}

struct OpenPeer {
    range: String,
    /// The version that the lockfile has for the project.
    recorded: Option<String>,
    /// See [`ResolveDriver::come_later`].
    late: BTreeSet<String>,
}

/// A peer that a project misses.
struct Missing {
    peer: String,
    /// How many other missing peers lead to the packages that have it.
    round: usize,
    /// Those of them that need it, unless the project looked at the peer before.
    asked_by: Option<AskedBy>,
    /// Those of them that have it parked.
    parents: Vec<usize>,
}

/// The packages that need a peer, and those that have it as an optional one, by number.
type AskedBy = [Vec<usize>; 2];

/// The packages so far, by number, for walks down from the projects.
pub(super) struct Tree {
    pub(super) ids: FxHashMap<String, usize>,
    edges: Vec<Vec<(usize, Edge)>>,
}

/// What a package has another one as.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    /// A dependency of its own.
    Dependency,
    /// A peer, which its project has for it.
    Peer,
    OptionalPeer,
}

impl Tree {
    /// The packages that the one with this number leads to.
    pub(super) fn targets(&self, id: usize) -> impl Iterator<Item = usize> {
        self.edges[id].iter().map(|(target, _)| *target)
    }

    /// How many peers lie on the way from `first` to each package, unless one before it
    /// `provides` what is looked for. pnpm installs what is missing in rounds, and what a round
    /// brings is looked at in the next. Optional peers come once no required one is missing, so
    /// a way through them only counts with `through_optional`.
    pub(super) fn rounds_from(
        &self,
        first: impl Iterator<Item = usize>,
        provides: impl Fn(usize) -> bool,
        through_optional: bool,
    ) -> Vec<Option<usize>> {
        let mut rounds = vec![None; self.edges.len()];
        let mut next: VecDeque<_> = first.map(|id| (id, 0)).collect();
        while let Some((id, round)) = next.pop_front() {
            if rounds[id].is_some() {
                continue;
            }
            rounds[id] = Some(round);
            if provides(id) {
                continue;
            }
            for &(target, edge) in &self.edges[id] {
                match edge {
                    Edge::Dependency => next.push_front((target, round)),
                    Edge::OptionalPeer if !through_optional => {}
                    Edge::Peer | Edge::OptionalPeer => next.push_back((target, round + 1)),
                }
            }
        }
        rounds
    }
}

impl ProjectPeers {
    pub(super) fn is_open(&self) -> bool {
        !self.open.is_empty()
    }

    pub(super) fn refuses(&self, peer: &str, version: &str) -> bool {
        let mut refused = self.refused.iter();
        refused.any(|(name, refused)| name == peer && refused == version)
    }
}

impl ResolveDriver<'_> {
    /// The rules of the project's pnpm, if it picks such peers.
    fn picks_peers(&self) -> Option<&VersionWeights> {
        let choice = self.choice.as_ref();
        let choice = choice.filter(|_| self.resolver.auto_install_peers);
        choice.map(|choice| &choice.weights)
    }

    fn narrows_peers(&self) -> NarrowsPeers {
        self.picks_peers()
            .map_or(NarrowsPeers::Never, |rules| rules.narrows_peers)
    }

    fn recalls_peers(&self) -> bool {
        self.picks_peers().is_some_and(|rules| rules.recalls_peers)
    }

    fn aligns_locked_peers(&self) -> bool {
        self.picks_peers()
            .is_some_and(|rules| rules.aligns_locked_peers)
    }

    /// Whether a project takes what an earlier one got.
    fn picks_in_turn(&self) -> bool {
        self.picks_peers()
            .is_some_and(|rules| rules.one_project_at_a_time)
    }

    /// Whether `package` has `peer` from its project, rather than a dependency of its own.
    pub(super) fn asks_project(&self, package: &LockedPackage, peer: &str) -> bool {
        package.peer_dependencies.contains_key(peer)
            && (!package.is_own_dependency(peer)
                || self.installs_peer_instead(peer_is_optional(package, peer)))
    }

    pub(super) fn tree(&self) -> Tree {
        let ids = self.resolved.keys().cloned().enumerate();
        let ids: FxHashMap<String, usize> = ids.map(|(id, key)| (key, id)).collect();
        let edges = self.resolved.values().map(|package| {
            let edges = package.dependencies.iter().filter_map(|(name, tail)| {
                let target = ids.get(&dep_path_for(name, tail))?;
                let edge = match self.asks_project(package, name) {
                    false => Edge::Dependency,
                    true if peer_is_optional(package, name) => Edge::OptionalPeer,
                    true => Edge::Peer,
                };
                Some((*target, edge))
            });
            edges.collect()
        });
        Tree {
            edges: edges.collect(),
            ids,
        }
    }

    /// Each peer that some package needs, with the packages that do and those that have it as
    /// an optional one. A project of the workspace that provides it is linked instead.
    fn needed_peers(&self) -> BTreeMap<String, AskedBy> {
        let mut peers: BTreeMap<&str, AskedBy> = BTreeMap::new();
        for (id, package) in self.resolved.values().enumerate() {
            for peer in package.peer_dependencies.keys() {
                if self.asks_project(package, peer) {
                    let optional = usize::from(peer_is_optional(package, peer));
                    peers.entry(peer).or_default()[optional].push(id);
                }
            }
        }
        peers.retain(|peer, _| !self.is_linkable_member(peer));
        let peers = peers.into_iter();
        peers.map(|(peer, by)| (peer.to_string(), by)).collect()
    }

    /// The peers that `project` misses and hasn't looked at yet, and those that its packages
    /// have `parked`.
    fn missing_in(
        &self,
        project: &str,
        tree: &Tree,
        needed_peers: &BTreeMap<String, AskedBy>,
        parked: &[ResolveTask],
        root_paths: &BTreeMap<String, (String, OwnPath)>,
    ) -> Vec<Missing> {
        let deps = self.importers[project].iter();
        let deps = deps.filter_map(|dep| tree.ids.get(&dep.dep_path).copied());
        let below = tree.rounds_from(deps.clone(), |_| false, false);
        let mut parents: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for task in parked {
            let parent = task.parent.as_deref().and_then(|key| tree.ids.get(key));
            if let Some(parent) = parent.filter(|id| below[**id].is_some()) {
                parents.entry(&task.name).or_default().push(*parent);
            }
        }
        let settled = &self.project_peers.settled;
        let settled = settled.get(project);
        let from_root = self.root_provided_peers();
        let open = needed_peers.iter().filter(|(peer, [needed, _])| {
            !from_root.contains(*peer)
                && !settled.is_some_and(|settled| settled.contains(*peer))
                && needed.iter().any(|id| below[*id].is_some())
        });
        let open: BTreeMap<&str, &AskedBy> = open.map(|(peer, by)| (peer.as_str(), by)).collect();
        let peers: BTreeSet<&str> = parents.keys().chain(open.keys()).copied().collect();
        let declared = self.importer_declared_dep_names.get(project);
        let is_provided = |peer: &str| {
            declared.is_some_and(|names| names.contains(peer))
                || from_root.contains(peer) && !root_paths.contains_key(peer)
        };
        let packages: Vec<&LockedPackage> = match peers.is_empty() {
            true => return Vec::new(),
            false => self.resolved.values().collect(),
        };
        let missing = peers.into_iter().filter(|peer| !is_provided(peer));
        let missing = missing.filter_map(|peer| {
            let provides = |id: usize| self.provides_to_its_own(packages[id], peer);
            let rounds = tree.rounds_from(deps.clone(), provides, false);
            let first = |ids: &[usize]| ids.iter().filter_map(|id| rounds[*id]).min();
            let of_round = |ids: &[usize], round| -> Vec<usize> {
                let ids = ids.iter().copied();
                ids.filter(|id| rounds[*id] == Some(round)).collect()
            };
            let parents = parents.get(peer).map(Vec::as_slice).unwrap_or_default();
            let open = open.get(peer).and_then(|by| Some((first(&by[0])?, by)));
            let round = open.map(|(round, _)| round).or_else(|| first(parents))?;
            Some(Missing {
                peer: peer.to_string(),
                round,
                asked_by: open.map(|(_, by)| by.each_ref().map(|ids| of_round(ids, round))),
                parents: of_round(parents, round),
            })
        });
        missing.collect()
    }

    /// What the packages of `project` agree on for the peers they miss in `round`. `None` for
    /// one that is left to go by the packages, for they agree on nothing or an override
    /// decides.
    fn agreed_in(
        &self,
        project: &str,
        missing: Vec<Missing>,
        round: usize,
        tree: &Tree,
        parked: &[ResolveTask],
        recorded: Option<&RecordedPeers<'_>>,
    ) -> Vec<(String, Option<OpenPeer>)> {
        let missing = missing.into_iter().filter(|missing| missing.round == round);
        let missing = missing.filter_map(|missing| Some((missing.peer, missing.asked_by?)));
        let missing: Vec<(String, AskedBy)> = missing.collect();
        if missing.is_empty() {
            return Vec::new();
        }
        let recorded = recorded.filter(|_| self.recalls_peers()).map(|recorded| {
            let deps = self.importers[project].iter();
            let deps = deps.filter_map(|dep| Some((dep, self.resolved.get(&dep.dep_path)?)));
            recorded.of_project(project, deps)
        });
        let packages: Vec<&LockedPackage> = self.resolved.values().collect();
        let agreed = missing.into_iter().map(|(peer, by)| {
            let [needed, optional] = by.each_ref().map(|ids| -> BTreeSet<&str> {
                let ranges = ids
                    .iter()
                    .map(|id| &*packages[*id].peer_dependencies[&peer]);
                ranges.collect()
            });
            // Before 11.14, one that a package has a version for wasn't among them.
            let is_parked = |id: &usize| {
                let mut parked = parked.iter().filter(|task| task.name == peer);
                parked.any(|task| task.parent.as_ref() == Some(&packages[*id].dep_path))
            };
            let common = || Some(common_range(&needed)?.to_string());
            let range = self.narrowed_range(&peer, &needed, &optional);
            let range = range.or_else(common).filter(|range| {
                (self.aligns_locked_peers() || by[0].iter().all(is_parked))
                    && !self.is_overridden(&peer, range, &Blocks::default())
            });
            let open = range.map(|range| {
                let recalls = !self.is_freed(&peer, true);
                let recorded = recorded.as_deref().filter(|_| recalls);
                let recorded = recorded.and_then(|it| self.recalled(it, &peer, &range));
                let task = peer_of_project(project, &peer, &range);
                let brought = self.highest_brought(&task, &BTreeSet::new());
                let brought = brought.filter(|version| recorded.as_ref() != Some(version));
                let late = brought.map(|_| self.come_later(project, &peer, round, tree));
                OpenPeer {
                    range,
                    recorded,
                    late: late.unwrap_or_default(),
                }
            });
            (peer, open)
        });
        agreed.collect()
    }

    /// The versions of `peer` that only come with the peers that `project` misses in `round`,
    /// or with later ones. pnpm doesn't have them yet when it picks one.
    fn come_later(&self, project: &str, peer: &str, round: usize, tree: &Tree) -> BTreeSet<String> {
        let rounds_of = |is_meant: &dyn Fn(&str) -> bool| {
            let projects = self.importers.iter().filter(|(it, _)| is_meant(it));
            let deps = projects.flat_map(|(_, deps)| deps);
            let deps = deps.filter_map(|dep| tree.ids.get(&dep.dep_path).copied());
            tree.rounds_from(deps, |_| false, false)
        };
        // With the last round of theirs that is there.
        let projects = match self.picks_in_turn() {
            false => vec![(rounds_of(&|_| true), round)],
            true => vec![
                (rounds_of(&|it| it < project), usize::MAX),
                (rounds_of(&|it| it == project), round),
                (rounds_of(&|it| it > project), 0),
            ],
        };
        let versions = self.resolved_versions.get(peer).into_iter().flatten();
        let late = versions.filter(|version| {
            let Some(id) = tree.ids.get(&dep_path_for(peer, version)) else {
                return false;
            };
            let mut rounds = projects
                .iter()
                .filter_map(|(rounds, last)| Some((rounds[*id]?, *last)))
                .peekable();
            rounds.peek().is_some() && rounds.all(|(round, last)| round > last)
        });
        late.cloned().collect()
    }

    /// Where pnpm looks at all projects together, find what they miss in the first round that
    /// is left.
    pub(super) fn open_project_peers(&mut self) {
        let size = self.resolved.len();
        if self.picks_peers().is_none()
            || self.picks_in_turn()
            || self.project_peers.checked == Some(size)
        {
            return;
        }
        while !self.project_peers.is_open()
            && self.open_round()
            && self.deferred_auto_peers.is_empty()
        {}
    }

    /// Returns false once nothing is missing any more.
    fn open_round(&mut self) -> bool {
        let (tree, needed_peers) = (self.tree(), self.needed_peers());
        let root_paths = self.resolved_root_paths();
        let parked = &self.deferred_auto_peers;
        let missing: Vec<(&String, Vec<Missing>)> = (self.importers.keys())
            .map(|project| {
                let missing = self.missing_in(project, &tree, &needed_peers, parked, &root_paths);
                (project, missing)
            })
            .collect();
        let rounds = missing.iter().flat_map(|(_, missing)| missing);
        let Some(round) = rounds.map(|missing| missing.round).min() else {
            self.project_peers.checked = Some(self.resolved.len());
            return false;
        };
        let recorded = self.resolver.recorded_peers(self.existing);
        let mut agreed = Vec::new();
        for (project, missing) in missing {
            let of_project =
                self.agreed_in(project, missing, round, &tree, parked, recorded.as_ref());
            agreed.extend(of_project.into_iter().map(|it| (project.clone(), it)));
        }
        let mut opened: BTreeSet<String> = BTreeSet::new();
        for (project, (peer, open)) in agreed {
            let settled = self.project_peers.settled.entry(project.clone());
            settled.or_default().insert(peer.clone());
            if let Some(open) = open {
                opened.insert(peer.clone());
                self.project_peers.open.insert((project, peer), open);
            }
        }
        // The rest goes first, for it must not depend on what is picked.
        let parked = std::mem::take(&mut self.deferred_auto_peers).into_iter();
        let (waiting, parked) = parked.partition(|task| opened.contains(&task.name));
        self.deferred_auto_peers = parked;
        self.project_peers.waiting = waiting;
        true
    }

    /// Whether a project of the workspace can be what a plain range of `name` gives.
    fn is_linkable_member(&self, name: &str) -> bool {
        self.resolver.plain_ranges != PlainRanges::Registry && self.members.get(name).is_some()
    }

    /// Whether an override says what pnpm installs for a missing `peer`, whatever the tree and
    /// the lockfile have. No manifest declares that, so one for a parent or a section doesn't
    /// count.
    pub(super) fn is_overridden(&self, peer: &str, range: &str, blocks: &Blocks) -> bool {
        let undeclared = Declared::new(peer, range, None);
        let above = Above {
            parents: &[],
            blocks,
        };
        self.resolver.peer_hoisting.is_pnpm()
            && aube_util::engine_context().pnpm_reaches((11, 18, 0))
            && self.enter_override(undeclared, above).0.is_some()
    }

    /// The highest version in `range` of those `recorded` for the `peer` of a project, as long
    /// as the lockfile has it of the package `peer`. Under an alias, another one provides it.
    fn recalled(&self, recorded: &PeerVersions<'_>, peer: &str, range: &str) -> Option<String> {
        let recorded = recorded.get(peer)?;
        let mut locked: BTreeSet<Cow<'_, str>> = BTreeSet::new();
        locked.extend(
            self.locked_index
                .of_package(peer)
                .map(|pkg| pkg.version_in_key()),
        );
        // A dedupe has no lockfile to reuse, only its versions.
        let preferred = self.resolver.preferred_versions.get(peer);
        locked.extend(preferred.into_iter().flatten().map(|it| it.as_str().into()));
        let versions = recorded.iter().filter(|keyed| {
            let version = plain_version(keyed);
            locked.contains(**keyed)
                && version_satisfies(version, range)
                && !is_vulnerable(peer, version, &self.resolver.vulnerable_ranges)
        });
        versions.map(|version| version.to_string()).reduce(higher)
    }

    /// The range that all agree on, if that is another than the one of those that need `peer`.
    fn narrowed_range(
        &self,
        peer: &str,
        needed: &BTreeSet<&str>,
        optional: &BTreeSet<&str>,
    ) -> Option<String> {
        let narrows = self.narrows_peers();
        if narrows == NarrowsPeers::Never {
            return None;
        }
        let needed = common_range(needed)?;
        let optional = parse_ranges(optional)?;
        let is_there = || {
            let task = peer_of_project("", peer, &needed.to_string());
            self.highest_settled(&task).is_some()
                || self.highest_locked(peer, &task.range).is_some()
        };
        if narrows == NarrowsPeers::UnlessThere && is_there() {
            return None;
        }
        let common = aube_semver::Range::common(std::iter::once(needed.clone()).chain(optional))?;
        Some(common.to_string())
    }

    /// Pick a version for what the projects miss, and say whether there was anything.
    pub(super) async fn pick_project_peers(&mut self) -> Result<bool, Error> {
        if self.picks_in_turn() {
            return self.finish_projects().await;
        }
        if !self.project_peers.is_open() {
            return Ok(false);
        }
        for ((project, peer), missing) in std::mem::take(&mut self.project_peers.open) {
            let version = self.version_there(&project, &peer, &missing);
            if !self.pick_for(&project, &peer, &missing, version).await? {
                self.project_peers.open.insert((project, peer), missing);
            }
        }
        if !self.project_peers.is_open() {
            let waiting = &mut self.project_peers.waiting;
            self.deferred_auto_peers.append(waiting);
        }
        Ok(true)
    }

    /// Pick the versions for one project after the other, as long as they are there already.
    /// Returns true once something is to be resolved first.
    async fn finish_projects(&mut self) -> Result<bool, Error> {
        let size = self.resolved.len();
        let Some(weights) = self.picks_peers().copied() else {
            return Ok(false);
        };
        if self.project_peers.finished == self.importers.len() {
            return Ok(false);
        }
        let of_dedupe = self.resolver.recorded_lockfile.clone();
        let recorded = RecordedPeers::of(self.existing.or(of_dedupe.as_deref()), weights);
        let (mut tree, needed_peers) = (self.tree(), self.needed_peers());
        let root_paths = self.resolved_root_paths();
        let projects: Vec<String> = self.importers.keys().cloned().collect();
        while let Some(project) = projects.get(self.project_peers.finished) {
            let parked = &self.parked_peers;
            let mut missing = self.missing_in(project, &tree, &needed_peers, parked, &root_paths);
            let Some(round) = missing.iter().map(|missing| missing.round).min() else {
                self.project_peers.finished += 1;
                continue;
            };
            let parked: Vec<Missing> = missing
                .extract_if(.., |missing| missing.asked_by.is_none())
                .collect();
            let agreed = self.agreed_in(project, missing, round, &tree, &[], recorded.as_ref());
            let versions = agreed.iter().map(|(peer, open)| {
                let open = open.as_ref()?;
                self.version_there(project, peer, open)
            });
            let versions: Vec<_> = versions.collect();
            for ((peer, open), version) in agreed.into_iter().zip(versions) {
                let is_settled = match &open {
                    Some(open) => self.pick_for(project, &peer, open, version).await?,
                    None => true,
                };
                if is_settled {
                    let settled = self.project_peers.settled.entry(project.clone());
                    settled.or_default().insert(peer);
                }
            }
            for missing in parked.iter().filter(|missing| missing.round == round) {
                self.settle_parked_peers(missing, &mut tree, &root_paths)
                    .await?;
            }
            if self.queue.len() > 0 || self.resolved.len() != size {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Bind the parked peers of `missing`, until one of them has to be resolved.
    async fn settle_parked_peers(
        &mut self,
        missing: &Missing,
        tree: &mut Tree,
        root_paths: &BTreeMap<String, (String, OwnPath)>,
    ) -> Result<(), Error> {
        let size = self.resolved.len();
        let mut later = Vec::new();
        for task in std::mem::take(&mut self.parked_peers) {
            let parent = task.parent.as_deref().and_then(|key| tree.ids.get(key));
            let parent = parent
                .copied()
                .filter(|parent| task.name == missing.peer && missing.parents.contains(parent));
            let is_waiting = self.queue.len() > 0 || self.resolved.len() != size;
            let Some(parent) = parent.filter(|_| !is_waiting) else {
                later.push(task);
                continue;
            };
            let Some(task) = self.take_parked(task, root_paths) else {
                continue;
            };
            let (peer, key) = (task.name.clone(), task.parent.clone());
            self.settle_parked_peer(task).await?;
            let package = key.and_then(|key| self.resolved.get(&key));
            let tail = package.and_then(|package| package.dependencies.get(&peer));
            let target = tail.and_then(|tail| tree.ids.get(&dep_path_for(&peer, tail)));
            tree.edges[parent].extend(target.map(|target| (*target, Edge::Peer)));
        }
        later.append(&mut self.parked_peers);
        self.parked_peers = later;
        Ok(())
    }

    /// Give `project` the `version` of its missing `peer` that is there, or ask the registry
    /// for one. Returns false as long as one may be on its way.
    async fn pick_for(
        &mut self,
        project: &str,
        peer: &str,
        missing: &OpenPeer,
        version: Option<String>,
    ) -> Result<bool, Error> {
        let mut task = peer_of_project(project, peer, &missing.range);
        let version = match version {
            Some(version) if self.is_too_new(&task, &version).await? => {
                let refused = &mut self.project_peers.refused;
                refused.insert((peer.to_string(), version));
                None
            }
            version => version,
        };
        if let Some(version) = version {
            if !self.is_installed(peer, &version) {
                task.stand_in(unaliased_version(&version).to_string());
                self.keep_recorded_peer(task);
            }
            let picked = self.picked_peers.entry(project.to_string()).or_default();
            picked.insert(peer.to_string(), version);
            return Ok(true);
        }
        let range = (peer.to_string(), missing.range.clone());
        if self.project_peers.asked.insert(range) && self.is_offered(&task).await? {
            self.queue.push_back(task);
        }
        // The same range of another project can be on its way.
        Ok(self.queue.len() == 0)
    }

    /// The highest version that a project has got for the peer that `task` asks for, if the
    /// tree has it.
    pub(super) fn highest_picked(&self, task: &ResolveTask) -> Option<String> {
        let picked = self.picked_peers.values();
        let picked = picked.filter_map(|picked| picked.get(&task.name));
        let picked = picked.filter(|version| {
            version_satisfies(plain_version(version), &task.range)
                && self.is_installed(&task.name, version)
        });
        picked.cloned().reduce(higher)
    }

    /// The version of the tree or of the lockfile that `project` gets for its `missing` peer.
    fn version_there(&self, project: &str, peer: &str, missing: &OpenPeer) -> Option<String> {
        let task = &peer_of_project(project, peer, &missing.range);
        let taken = self.highest_picked(task).filter(|_| self.picks_in_turn());
        let or_taken = |held: Option<String>| held.into_iter().chain(taken).reduce(higher);
        if self.is_unlocked(project, peer, &[]) {
            return or_taken(self.highest_brought(task, &missing.late));
        }
        let locked = self.highest_locked(peer, &missing.range);
        let Some(brought) = or_taken(self.highest_brought(task, &missing.late)) else {
            return missing.recorded.clone().or(locked);
        };
        let before = locked.filter(|locked| !self.provides_before(&brought, locked));
        before.or(Some(brought))
    }

    /// Whether `version` is only in the lockfile, and too new for a dedupe.
    async fn is_too_new(&mut self, task: &ResolveTask, version: &str) -> Result<bool, Error> {
        let is_there = self.existing.is_some() || self.is_installed(&task.name, version);
        let version = unaliased_version(version);
        if is_there || self.cutoff_of(task, version).is_none() {
            return Ok(false);
        }
        let package = task.package();
        self.await_packument(&package).await?;
        let Some(packument) = self.resolver.cache.get(&package) else {
            return Ok(false);
        };
        let times = PublishTimes::read(packument, self.undated_versions());
        Ok(!times.clear(version, self.cutoff_of(task, version)))
    }

    /// Whether the registry has a version in the range of `task`.
    async fn is_offered(&mut self, task: &ResolveTask) -> Result<bool, Error> {
        let package = task.package();
        self.await_packument(&package).await?;
        let packument = self.resolver.cache.get(&package);
        let mut versions = packument.into_iter().flat_map(|it| it.versions.keys());
        Ok(versions.any(|version| version_satisfies(version, &task.range)))
    }
}

fn parse_ranges(ranges: &BTreeSet<&str>) -> Option<Vec<aube_semver::Range>> {
    let ranges = ranges.iter().map(|range| peer_version_range(range));
    ranges
        .map(|range| aube_semver::parse_range(&range).ok())
        .collect()
}

fn common_range(ranges: &BTreeSet<&str>) -> Option<aube_semver::Range> {
    aube_semver::Range::common(parse_ranges(ranges)?)
}

/// The peer as if the project asked for it itself. One that a policy refuses stays out.
fn peer_of_project(project: &str, peer: &str, range: &str) -> ResolveTask {
    let mut task = ResolveTask::transitive(
        peer.to_string(),
        range.to_string(),
        DepType::Optional,
        String::new(),
        project.to_string(),
        Arc::from([]),
        Blocks::default(),
    );
    task.parent = None;
    task.override_decided = true;
    task
}
