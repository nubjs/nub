//! Peers that take part in picking a version, under npm's rules (`#loadPeerSet` and `PlaceDep`
//! in arborist). Where a package finds a copy out of its peer's range, the newest version in
//! that range takes the copy's place, if all that use the copy accept it. Otherwise the package
//! gets a copy of its own, beside it in the package that brings it. If that one depends on the
//! peer too, both go up to the root, unless the root project has a version there already. In a
//! project that depends on both there's no such place, so npm refuses to install, and the copy
//! stays as it is.
//!
//! npm does this as it places each package, and this once the tree is there. So the answers can
//! differ where a dependency further down needs the version that a project's own peer refuses:
//! npm gives it a copy of its own or stops, by the order of the names.

use super::project_peers::Tree;
use super::version_choice::{Kind, kind_of};
use super::{ResolveDriver, is_vulnerable};
use crate::local_source::{dep_path_for, is_folder_or_script};
use crate::semver_util::{
    normalize_range, peer_version_range, ranges_intersect, version_satisfies,
};
use crate::{Error, FxHashMap, FxHashSet, Pick, ResolveTask};
use aube_lockfile::{DepType, DirectDep, LockedPackage, NpmNode};
use aube_registry::NetworkMode;
use aube_util::PeerHoisting;
use aube_util::overrides::{Above, Blocks, Declared, Section};
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Default)]
pub(super) struct NpmPeers {
    /// How many packages the tree held when nothing was left to change.
    checked: Option<usize>,
    /// The newest version for a peer, by its name, its range, and whether the command lets it
    /// leave the locked one.
    newest: FxHashMap<(String, String, bool), Option<String>>,
    /// What was led to which version of a package. Each goes to one only once, so that two
    /// peers which exclude each other come to an end.
    led_to: FxHashSet<(Holder, String, String)>,
    /// Whether npm would stop, with nothing in the lockfile changed.
    stops: bool,
}

/// A project, by its importer path, or a package, by its key.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Holder {
    Project(String),
    Package(String),
}

/// A dependency on the package that peers ask for, or a peer's own copy of it.
struct Edge {
    holder: Holder,
    /// `None` for one that no version of the registry's package can meet.
    range: Option<String>,
    version: String,
    /// Whether it leads to the registry's package of that name.
    is_plain: bool,
    is_peer: bool,
}

/// A package whose peer goes by what is above it.
#[derive(Clone)]
struct Ask {
    package: String,
    range: String,
    importer: String,
    /// The edge to what it finds. Without one that is the copy at the root.
    edge: Option<usize>,
    /// Whether the edge's holder depends on this package itself.
    is_beside: bool,
    /// The edge to its own copy, if that is in range.
    own: Option<usize>,
    /// Whether the lockfile has that copy.
    is_locked: bool,
    /// Whether the lockfile has it out of its range already.
    was_misfit: bool,
    /// Whether npm can't move the package further down ([`ResolveDriver::held_at_root`]).
    stays_at_root: bool,
}

/// Which copy of its own a package can have.
enum Room<'u> {
    None,
    Newest,
    Only(&'u str),
}

/// How a package gets a version in its peer's range.
struct WayOut {
    version: String,
    /// The edges to lead there in place of what the package finds.
    moves: Vec<usize>,
    /// With a copy of its own, the edges that go along.
    along: Option<Vec<usize>>,
}

/// What uses the copies of one package.
struct Uses {
    name: String,
    edges: Vec<Edge>,
    asks: Vec<Ask>,
    /// The root project's own dependency.
    root_row: Option<usize>,
    at_root: Option<String>,
}

/// `depValid` in arborist, for which `*` takes a prerelease too.
fn admits(range: &str, version: &str) -> bool {
    normalize_range(range) == "*"
        || version_satisfies(version, range)
        || kind_of(range) == Some(Kind::Tag)
}

fn can_agree(range: &str, other: &str) -> bool {
    kind_of(other) == Some(Kind::Tag) || ranges_intersect(range, other)
}

impl Uses {
    fn found(&self, ask: &Ask) -> Option<&str> {
        match ask.edge.map(|edge| &self.edges[edge]) {
            Some(edge) => edge.is_plain.then_some(&*edge.version),
            None => self.at_root.as_deref(),
        }
    }

    /// The version that `ask` finds, if its package can't do with that.
    fn misfit(&self, ask: &Ask) -> Option<&str> {
        let found = self.found(ask)?;
        // Beside a dependency on the peer, a version that suits both comes first.
        let keeps_own =
            !ask.is_beside || ask.is_locked || self.goes_up(ask) && self.root_row.is_some();
        let is_met = admits(&ask.range, found) || ask.own.is_some() && keeps_own;
        (!is_met).then_some(found)
    }

    /// Whether what brings the package depends on the peer too, so that the package goes up to
    /// the root to get another version.
    fn goes_up(&self, ask: &Ask) -> bool {
        let holder = ask.edge.map(|edge| &self.edges[edge].holder);
        ask.is_beside && matches!(holder, Some(Holder::Package(_)))
    }

    /// Whether the package stands at the root, if only once it has another version.
    fn is_at_root(&self, ask: &Ask) -> bool {
        ask.edge.is_none() || ask.was_misfit || self.goes_up(ask)
    }

    fn room(&self, ask: &Ask) -> Room<'_> {
        match self.root_row.map(|row| &self.edges[row]) {
            _ if ask.is_beside && !self.is_at_root(ask) => Room::None,
            Some(row) if self.is_at_root(ask) => {
                match row.is_plain && admits(&ask.range, &row.version) {
                    true => Room::Only(&row.version),
                    false => Room::None,
                }
            }
            _ => Room::Newest,
        }
    }

    /// Whether the package has its version at the root, whatever what brings it depends on.
    fn is_met_above(&self, ask: &Ask) -> bool {
        self.goes_up(ask)
            && match self.room(ask) {
                Room::None => false,
                Room::Newest => ask.own.is_some(),
                Room::Only(_) => true,
            }
    }

    fn edges_to(&self, version: &str) -> impl Iterator<Item = usize> {
        let edges = self.edges.iter().enumerate();
        let edges = edges.filter(move |(_, edge)| edge.is_plain && edge.version == version);
        edges.map(|(id, _)| id)
    }

    /// Whether the edge can lead to a version that `suits` its range and those of the peers
    /// beside it.
    fn takes(&self, edge: usize, suits: impl Fn(&str) -> bool) -> bool {
        let mut beside = (self.asks.iter()).filter(|ask| ask.is_beside && ask.edge == Some(edge));
        let range = self.edges[edge].range.as_deref();
        range.is_some_and(&suits) && beside.all(|ask| suits(&ask.range) || self.is_met_above(ask))
    }

    /// The edges to lead to `version`, for `ask` to find that in place of `found`.
    fn moves(&self, ask: &Ask, found: &str, version: &str) -> Vec<usize> {
        let takes = |edge: &usize| self.takes(*edge, |range| admits(range, version));
        let stays_met = |other: &Ask| {
            self.found(other) != Some(found)
                || other.own.is_some()
                || !admits(&other.range, found)
                || admits(&other.range, version)
        };
        if self.edges_to(found).all(|edge| takes(&edge)) && self.asks.iter().all(stays_met) {
            return self.edges_to(found).collect();
        }
        match ask.edge.filter(|edge| ask.is_beside && takes(edge)) {
            Some(edge) if self.edges[edge].holder == Holder::Project(".".to_string()) => {
                self.edges_to(found).filter(takes).collect()
            }
            edge => edge.into_iter().collect(),
        }
    }

    /// Whether [`Self::moves`] can have an answer for some version, to look for none otherwise.
    fn can_move(&self, ask: &Ask, found: &str) -> bool {
        let takes = |edge: usize| self.takes(edge, |range| can_agree(&ask.range, range));
        match ask.edge {
            Some(edge) => takes(edge),
            None => self.edges_to(found).all(takes),
        }
    }

    /// The edges that go along when `ask` gets its own `version` at the root: those that take
    /// it in place of the one that was there. If a package that has to stay there needs that
    /// one, none does, and what the lockfile has out of its range stays so (`None`). npm moves
    /// any other package with such a peer further down, but not for one that is new.
    fn along(&self, ask: &Ask, version: &str) -> Option<Vec<usize>> {
        let there = self.at_root.as_deref();
        let Some(there) = there.filter(|it| self.is_at_root(ask) && *it != version) else {
            return Some(Vec::new());
        };
        let (take, refuse): (Vec<_>, Vec<_>) = self
            .edges_to(there)
            .partition(|edge| self.takes(*edge, |range| admits(range, version)));
        let holds = |other: &Ask| {
            let own = other.own.map(|own| &*self.edges[own].version);
            other.stays_at_root
                && own.or_else(|| self.found(other)) == Some(there)
                && admits(&other.range, there)
                && !admits(&other.range, version)
        };
        if self.asks.iter().any(holds) {
            return (!ask.was_misfit).then(Vec::new);
        }
        let is_held = !ask.was_misfit && refuse.iter().any(|edge| self.edges[*edge].is_peer);
        Some(if is_held { Vec::new() } else { take })
    }
}

impl ResolveDriver<'_> {
    /// Make the first such move, or else give each package that needs one a copy of its own,
    /// and say whether anything changed. What is next goes by the tree that this leaves.
    pub(super) async fn fit_npm_peers(&mut self) -> Result<bool, Error> {
        let size = self.resolved.len();
        if self.resolver.peer_hoisting != PeerHoisting::Npm
            || !self.resolver.auto_install_peers
            || self.npm_peers.checked == Some(size)
        {
            return Ok(false);
        }
        let mut all = self.uses_of_misfits();
        // Offline there may be no version but the locked one, though the metadata has others.
        let is_offline = self.resolver.client.network_mode() == NetworkMode::Offline;
        if is_offline || self.npm_stops(&all).await {
            for uses in &mut all {
                uses.asks.retain(|ask| !ask.was_misfit);
            }
        }
        let mut own_copies = Vec::new();
        for uses in &all {
            let holders = |edges: Vec<usize>| -> Vec<Holder> {
                let holders = edges.iter().map(|edge| &uses.edges[*edge].holder);
                holders.cloned().collect()
            };
            for ask in &uses.asks {
                let Some(way) = self.way_out(uses, ask).await else {
                    continue;
                };
                let moves = holders(way.moves);
                if !moves.is_empty()
                    && (moves.iter()).all(|holder| self.is_new(holder, &uses.name, &way.version))
                {
                    self.lead(moves, &uses.name, &way.version, ask).await?;
                    return Ok(true);
                }
                if let Some(along) = way.along {
                    let name = uses.name.clone();
                    own_copies.push((ask.clone(), name, way.version, holders(along)));
                }
            }
        }
        // Only now, since a move for another package may make these fit.
        let mut has_changed = false;
        for (ask, name, version, along) in own_copies {
            let holder = Holder::Package(ask.package.clone());
            if self.is_new(&holder, &name, &version) && self.resolved.contains_key(&ask.package) {
                let new = along
                    .into_iter()
                    .filter(|it| self.is_new(it, &name, &version));
                let holders = std::iter::once(holder).chain(new).collect();
                self.lead(holders, &name, &version, &ask).await?;
                has_changed = true;
            }
        }
        if !has_changed {
            self.npm_peers.checked = Some(size);
        }
        Ok(has_changed)
    }

    /// What to do about `ask`, if its package can't do with what it finds. `None` also where
    /// nothing can be done.
    async fn way_out(&mut self, uses: &Uses, ask: &Ask) -> Option<WayOut> {
        let found = uses.misfit(ask)?;
        let room = uses.room(ask);
        let (version, moves) = match room {
            Room::Only(version) => (version.to_string(), Vec::new()),
            Room::None if !uses.can_move(ask, found) => return None,
            _ => {
                let version = self.newest_for_peer(&uses.name, ask).await?;
                let moves = uses.moves(ask, found, &version);
                (version, moves)
            }
        };
        let along = match room {
            Room::None => None,
            _ => uses.along(ask, &version),
        };
        (!moves.is_empty() || along.is_some()).then_some(WayOut {
            version,
            moves,
            along,
        })
    }

    /// Whether npm stops with `ERESOLVE`. It leaves a peer out of its range otherwise, but
    /// not that of a package which a project asks for, or which is a peer of such a one
    /// (`isMine` in arborist). Only of interest if the lockfile has some out of range.
    async fn npm_stops(&mut self, all: &[Uses]) -> bool {
        let has_misfit = |uses: &Uses| uses.asks.iter().any(|ask| ask.was_misfit);
        if self.npm_peers.stops || !all.iter().any(has_misfit) {
            return self.npm_peers.stops;
        }
        let mine = self.projects_own();
        for uses in all {
            for ask in &uses.asks {
                if mine.contains(&ask.package)
                    && uses.misfit(ask).is_some()
                    && self.way_out(uses, ask).await.is_none()
                    && !self.is_replaced(all, &ask.package).await
                {
                    self.npm_peers.stops = true;
                    return true;
                }
            }
        }
        false
    }

    /// Whether another version has taken every place of the package at `key` by the time npm
    /// gets there. It goes by name: `@vitest/coverage-v8`, whose peer moves `vitest`, comes
    /// before the `vitest` that refuses it.
    async fn is_replaced(&mut self, all: &[Uses], key: &str) -> bool {
        let Some((name, version)) = self.path_to(key) else {
            return false;
        };
        for uses in all.iter().filter(|uses| uses.name == name) {
            for ask in &uses.asks {
                let is_before = self.path_to(&ask.package).is_some_and(|it| it.0 < name);
                if is_before
                    && uses.misfit(ask) == Some(&*version)
                    && let Some(way) = self.way_out(uses, ask).await
                    && way.moves.len() == uses.edges_to(&version).count()
                {
                    return true;
                }
            }
        }
        false
    }

    fn is_new(&self, holder: &Holder, name: &str, version: &str) -> bool {
        let led = (holder.clone(), name.to_string(), version.to_string());
        !self.npm_peers.led_to.contains(&led)
    }

    /// The version that the package at `key` finds in the lockfile, unless an update lets that
    /// move.
    fn locked_for(&self, name: &str, key: &str, importer: &str) -> Option<&str> {
        let locked = self.existing?;
        let found = locked.dependency(locked.packages.get(key)?, name)?;
        let path = self.path_to(key);
        let is_unlocked = self.is_unlocked(importer, name, path.as_slice());
        (!is_unlocked).then_some(&*found.version)
    }

    /// The version of `name` that the lockfile has at the root.
    fn locked_at_root(&self, name: &str) -> Option<&String> {
        let locked = self.existing?;
        match locked.npm_tree.get(&format!("node_modules/{name}"))? {
            NpmNode::Package(key) => Some(&locked.packages.get(key)?.version),
            NpmNode::Link(_) => None,
        }
    }

    /// The package at `key`, which is what an update goes by for its dependencies. It lets them
    /// all go or keeps them, wherever in a project's tree the package is.
    fn path_to(&self, key: &str) -> Option<(String, String)> {
        let package = self.resolved.get(key)?;
        Some((package.name.clone(), package.version.clone()))
    }

    /// The newest version for the peer, or the locked one, whatever else is in the tree. `None`
    /// also where that can't be had, or has what `nub audit --fix` is getting rid of: the peer
    /// stays as it is.
    async fn newest_for_peer(&mut self, name: &str, ask: &Ask) -> Option<String> {
        let path = self.path_to(&ask.package);
        let is_unlocked = self.is_unlocked(&ask.importer, name, path.as_slice());
        // `add x` goes to a newer one, with a peer too. Offline there may be none.
        let is_offline = self.resolver.client.network_mode() == NetworkMode::Offline;
        let mut picks = self.resolver.picks.projects.values();
        let is_named = !is_offline && picks.any(|picks| picks.contains_key(name));
        let peer = (name.to_string(), ask.range.clone(), is_unlocked || is_named);
        if let Some(version) = self.npm_peers.newest.get(&peer) {
            return version.clone();
        }
        let settled = self.resolved_versions.remove(name).unwrap_or_default();
        // Nested overrides would open a settled version again, and it would go with the new ones.
        // They only matter for what it brings.
        let mut task = self.detached(name, &ask.range, ask);
        task.blocks = Blocks::default();
        let is_freed = is_named && self.freed.insert(name.to_string());
        let picked = self.process_task(task).await;
        if is_freed {
            self.freed.remove(name);
        }
        let new = self.resolved_versions.insert(name.to_string(), settled);
        let new = new.unwrap_or_default();
        let version = match picked {
            Ok(()) => {
                let settled = &self.resolved_versions[name];
                let in_range = settled.iter().chain(&new).filter(|version| {
                    let package = self.resolved.get(&dep_path_for(name, version));
                    package.is_some_and(is_plain) && version_satisfies(version, &ask.range)
                });
                in_range
                    .max_by_key(|version| node_semver::Version::parse(version).ok())
                    .filter(|it| !is_vulnerable(name, it, &self.resolver.vulnerable_ranges))
                    .cloned()
            }
            Err(error) => {
                tracing::debug!("no version of {name} for a peer in {}: {error}", ask.range);
                None
            }
        };
        self.forget(new.iter().map(|it| dep_path_for(name, it)).collect());
        self.npm_peers.newest.insert(peer, version.clone());
        version
    }

    /// Lead the edges of `holders` to `version`, and drop what only the last one brought.
    async fn lead(
        &mut self,
        holders: Vec<Holder>,
        name: &str,
        version: &str,
        ask: &Ask,
    ) -> Result<(), Error> {
        let before = self.reached();
        self.process_task(self.detached(name, version, ask)).await?;
        for holder in holders {
            match &holder {
                Holder::Project(importer) => {
                    let rows = self.importers.get_mut(importer).into_iter().flatten();
                    for row in rows.filter(|row| row.name == name) {
                        row.dep_path = dep_path_for(name, version);
                    }
                }
                Holder::Package(key) => {
                    if let Some(package) = self.resolved.get_mut(key) {
                        if let Some(edge) = package.optional_dependencies.get_mut(name) {
                            *edge = version.to_string();
                        }
                        let edges = &mut package.dependencies;
                        edges.insert(name.to_string(), version.to_string());
                    }
                }
            }
            let led = (holder, name.to_string(), version.to_string());
            self.npm_peers.led_to.insert(led);
        }
        let after = self.reached();
        self.forget(before.difference(&after).cloned().collect());
        self.importer_versions = None;
        self.npm_peers.checked = None;
        self.parked_peers_checked = None;
        Ok(())
    }

    /// The keys of the packages that a project leads to.
    fn reached(&self) -> FxHashSet<String> {
        self.reached_from(keys_of(self.importers.values().flatten()), |_, _| true)
    }

    /// Those that a project asks for, with the peers they came with (`isMine` in arborist).
    fn projects_own(&self) -> FxHashSet<String> {
        let rows = self.importers.values().flatten();
        self.reached_from(keys_of(rows), LockedPackage::is_peer_edge)
    }

    /// Those that the root leads to with no link in between, which has no dependencies in npm.
    fn reached_from_root(&self) -> FxHashSet<String> {
        let rows = self.importers.get(".").into_iter().flatten();
        self.reached_from(keys_of(rows), |package, _| !is_folder_or_script(package))
    }

    /// Those that npm leaves at the root when another version is to take a place there: what the
    /// root project asks for, and what a package brings that has one of the same peers, since
    /// both have to find that in one place. Their own peers stay there with them
    /// (`checkCanPlaceCurrent` in arborist).
    fn held_at_root(&self) -> FxHashSet<String> {
        let rows = self.importers.get(".").into_iter().flatten();
        let mut held = self.reached_from(keys_of(rows), LockedPackage::is_peer_edge);
        for package in self.resolved.values() {
            let peers = self.peers_of(package);
            if peers.is_empty() {
                continue;
            }
            for (name, tail) in &package.dependencies {
                let key = dep_path_for(name, tail);
                if package.is_peer_edge(name) || held.contains(&key) {
                    continue;
                }
                let set = self.reached_from(std::iter::once(&*key), LockedPackage::is_peer_edge);
                let mut theirs = (set.iter())
                    .filter_map(|key| self.resolved.get(key))
                    .flat_map(|it| self.peers_of(it));
                if theirs.any(|peer| peers.contains(&peer)) {
                    held.extend(set);
                }
            }
        }
        held
    }

    /// The peers of `package` that are in the tree.
    fn peers_of<'p>(&self, package: &'p LockedPackage) -> Vec<&'p str> {
        let peers = package.manifest_peer_dependencies();
        let peers = peers.map(|(name, _)| &**name).filter(|name| {
            let versions = self.resolved_versions.get(*name);
            versions.is_some_and(|versions| !versions.is_empty())
                && !package.is_own_dependency(name)
        });
        peers.collect()
    }

    fn reached_from<'r>(
        &self,
        keys: impl Iterator<Item = &'r str>,
        leads_on: impl Fn(&LockedPackage, &str) -> bool,
    ) -> FxHashSet<String> {
        let mut stack: Vec<String> = keys.map(str::to_string).collect();
        let mut reached = FxHashSet::default();
        while let Some(key) = stack.pop() {
            let Some(package) = self.resolved.get(&key) else {
                continue;
            };
            if reached.insert(key) {
                let edges = package.dependencies.iter();
                let edges = edges.filter(|(name, _)| leads_on(package, name));
                stack.extend(edges.map(|(name, tail)| dep_path_for(name, tail)));
            }
        }
        reached
    }

    /// A task that puts a version for `ask` into the tree, with nothing that leads to it yet.
    fn detached(&self, name: &str, range: &str, ask: &Ask) -> ResolveTask {
        let peer = Declared::new(name, range, Some(Section::Peer));
        let blocks = self.enter_below(&ask.package, &[], peer).1;
        let mut task = ResolveTask::transitive(
            name.to_string(),
            range.to_string(),
            DepType::Production,
            String::new(),
            ask.importer.clone(),
            self.path_to(&ask.package).into_iter().collect(),
            blocks,
        );
        task.parent = None;
        task.override_decided = true;
        task
    }

    /// Take the packages at `keys` out of the tree, as if nothing had asked for them.
    fn forget(&mut self, keys: FxHashSet<String>) {
        self.drop_edges_of(|package| keys.contains(package));
        for key in &keys {
            self.visited.remove(key.as_str());
            let Some(package) = self.resolved.remove(key) else {
                continue;
            };
            let declares = Some(package.spec_key());
            self.unfetched.retain(|gap, _| gap.package != declares);
            if let Some(versions) = self.resolved_versions.get_mut(&package.name) {
                versions.retain(|version| dep_path_for(&package.name, version) != *key);
            }
        }
    }

    /// For each package that is somewhere out of a peer's range, what uses it.
    fn uses_of_misfits(&self) -> Vec<Uses> {
        let mut names = BTreeSet::new();
        for package in self.resolved.values() {
            for (name, _) in package.manifest_peer_dependencies() {
                let versions = self.resolved_versions.get(name).into_iter().flatten();
                let mut versions = versions.peekable();
                if names.contains(name) || versions.peek().is_none() {
                    continue;
                }
                let range = self.range_of_peer(package, name);
                if range.is_some_and(|range| versions.any(|version| !admits(&range, version))) {
                    names.insert(name);
                }
            }
        }
        if names.is_empty() {
            return Vec::new();
        }
        let tree = self.tree();
        let packages: Vec<&LockedPackage> = self.resolved.values().collect();
        let held = self.held_at_root();
        let (from_root, projects_own) = (OnceCell::new(), OnceCell::new());
        let mut uses: Vec<_> = (names.into_iter())
            .map(|name| self.uses_of(name, &tree, &packages, &held))
            .collect();
        for uses in &mut uses {
            let at_root = self.locked_at_root(&uses.name).map(String::as_str);
            let row = uses.root_row.map(|row| &*uses.edges[row].version);
            let is_taken = row.is_some() && row != at_root;
            let mut asks = std::mem::take(&mut uses.asks);
            // npm looks at what is in the lockfile only from the root on (`#initTree`), so a
            // workspace project's packages stay as they are, and have no say.
            asks.retain_mut(|ask| {
                let is_seen = || {
                    let from_root = from_root.get_or_init(|| self.reached_from_root());
                    from_root.contains(&ask.package)
                };
                let locked = self.locked_for(&uses.name, &ask.package, &ask.importer);
                let own = ask.own.map(|own| &*uses.edges[own].version);
                ask.is_locked = own.is_some() && own == locked;
                let goes_along = || {
                    let own = projects_own.get_or_init(|| self.projects_own());
                    own.contains(&ask.package) && !is_seen()
                };
                // The root project's dependency takes the place where the package found it. npm
                // asks every package again that loses it, but not a workspace project's plugin.
                if is_taken && ask.is_locked && own == at_root && !goes_along() {
                    ask.own = None;
                    ask.is_beside &= ask.edge == uses.root_row;
                    ask.edge = uses.root_row;
                }
                ask.was_misfit = uses.misfit(ask).is_some_and(|it| Some(it) == locked);
                !ask.was_misfit || is_seen()
            });
            uses.asks = asks;
        }
        uses
    }

    /// Walk the tree level by level, as npm does, for what uses the package `name`.
    fn uses_of(
        &self,
        name: &str,
        tree: &Tree,
        packages: &[&LockedPackage],
        held: &FxHashSet<String>,
    ) -> Uses {
        let edge_to = |holder, range, is_peer, key: &str| {
            let package = self.resolved.get(key);
            Edge {
                holder,
                range,
                is_peer,
                version: package.map_or_else(String::new, |package| package.version.clone()),
                is_plain: package.is_some_and(is_plain),
            }
        };
        let mut edges: Vec<Edge> = Vec::new();
        let mut queue = VecDeque::new();
        let mut roots = None;
        let (root, projects): (Vec<_>, Vec<_>) =
            (self.importers.iter()).partition(|(importer, _)| importer.as_str() == ".");
        for (importer, rows) in root.into_iter().chain(projects) {
            let row = rows.iter().find(|row| row.name == name);
            let own = row.map(|row| {
                let declared = row.specifier.as_deref();
                let range = declared.and_then(|declared| self.plain_range(name, declared));
                let holder = Holder::Project(importer.clone());
                let mut edge = edge_to(holder, range, false, &row.dep_path);
                // `add x` saves `^1.4.0` for the version it picks, but takes any other too. And
                // `add x@1.4.0` saves the same, but takes no other.
                let asked = match self.pick(importer, name, declared) {
                    Some(Pick::Version { asked, .. }) => Some(asked.clone()),
                    Some(Pick::Tagged) => Some(edge.version.clone()),
                    Some(Pick::NewestCommit) | None => None,
                };
                if asked.is_some()
                    && !declared.is_some_and(|declared| self.is_overridden_row(row, declared))
                {
                    edge.range = asked;
                }
                edges.push(edge);
                edges.len() - 1
            });
            if importer == "." {
                roots = own;
            }
            let rows: BTreeMap<&str, &str> = (rows.iter())
                .map(|row| (&*row.name, &*row.dep_path))
                .collect();
            let ids = rows.values().filter_map(|key| tree.ids.get(*key));
            queue.extend(ids.map(|id| (*id, importer, own.or(roots), own.is_some())));
        }

        let mut asks = Vec::new();
        let mut edge_of: FxHashMap<usize, usize> = FxHashMap::default();
        let (mut asked, mut seen) = (FxHashSet::default(), FxHashSet::default());
        while let Some((id, importer, above, is_beside)) = queue.pop_front() {
            let package = packages[id];
            // What it brings finds itself.
            if package.name == name {
                continue;
            }
            let peer = self.range_of_peer(package, name);
            let own = edge_of.get(&id).copied().or_else(|| {
                let tail = package.dependencies.get(name)?;
                let range = peer.clone().or_else(|| {
                    let declared = package.declared_dependencies.get(name)?;
                    self.range_in_package(package, name, declared)
                });
                let holder = Holder::Package(package.dep_path.clone());
                let key = dep_path_for(name, tail);
                let mut edge = edge_to(holder, range, peer.is_some(), &key);
                if let Some(asked) = self.resolver.picks.packages.get(name)
                    && !edge.is_peer
                {
                    let is_tag = kind_of(asked) == Some(Kind::Tag);
                    let range = if is_tag { &edge.version } else { asked };
                    edge.range = Some(range.clone());
                }
                edges.push(edge);
                edge_of.insert(id, edges.len() - 1);
                Some(edges.len() - 1)
            });
            let is_met = |edge: Option<usize>| {
                let edge = edge.map(|edge| &edges[edge]);
                let peer = peer.as_deref();
                peer.zip(edge)
                    .is_some_and(|(range, edge)| admits(range, &edge.version))
            };
            if let Some(range) = &peer
                && asked.insert((id, above, is_beside))
            {
                asks.push(Ask {
                    package: package.dep_path.clone(),
                    range: range.clone(),
                    importer: importer.clone(),
                    edge: above,
                    is_beside,
                    own: own.filter(|_| is_met(own)),
                    is_locked: false,
                    was_misfit: false,
                    stays_at_root: held.contains(&package.dep_path),
                });
            }
            // A peer out of range can also lead to what is above, as the lockfile has it.
            let is_above = |own: &usize| {
                let (own, above) = (&edges[*own], above.map(|above| &edges[above]));
                own.is_peer && above.is_some_and(|above| above.version == own.version)
            };
            let below = own.filter(|own| !is_met(above) && !is_above(own));
            let below = (below.or(above), below.is_some());
            if seen.insert((id, below.0)) {
                let children = tree.targets(id);
                queue.extend(children.map(|child| (child, importer, below.0, below.1)));
            }
        }
        // The first to settle gets there if the lockfile has none that stays.
        let settled = self.resolved_versions.get(name).and_then(|it| it.first());
        let mut at_root = [self.locked_at_root(name), settled].into_iter().flatten();
        let at_root = at_root.find(|version| {
            let package = self.resolved.get(&dep_path_for(name, version));
            package.is_some_and(is_plain)
        });
        Uses {
            name: name.to_string(),
            edges,
            asks,
            root_row: roots,
            at_root: at_root.cloned(),
        }
    }

    /// Whether an override has given a project's `row` the range that it was resolved with.
    fn is_overridden_row(&self, row: &DirectDep, declared: &str) -> bool {
        static NONE: Blocks = Blocks::NONE;
        let above = Above {
            parents: &[],
            blocks: &NONE,
        };
        let declared = Declared::new(&row.name, declared, None);
        self.enter_override(declared, above).0.is_some()
    }

    /// The range of the package's peer, unless it brings that itself. npm doesn't know the
    /// peers that only a repair adds.
    fn range_of_peer(&self, package: &LockedPackage, name: &str) -> Option<String> {
        let mut peers = package.manifest_peer_dependencies();
        let (_, declared) = peers.find(|(peer, _)| *peer == name)?;
        if package.is_own_dependency(name) || package.lists_as_bundled(name) {
            return None;
        }
        self.range_in_package(package, name, &peer_version_range(declared))
    }

    /// What `package` asks for under `name` once an override is in.
    fn range_in_package(
        &self,
        package: &LockedPackage,
        name: &str,
        declared: &str,
    ) -> Option<String> {
        let above = [(package.name.clone(), package.version.clone())];
        let asked = Declared::new(name, declared, Some(package.section_of(name)));
        let overridden = self.enter_below(&package.dep_path, &above, asked).0;
        self.plain_range(name, overridden.unwrap_or(declared))
    }

    /// [`Self::enter_override`] for what the package at `key` brings.
    fn enter_below(
        &self,
        key: &str,
        parents: &[(String, String)],
        declared: Declared<'_>,
    ) -> (Option<&str>, Blocks) {
        static NONE: Blocks = Blocks::NONE;
        let blocks = self.reached_under.get(key).unwrap_or(&NONE);
        self.enter_override(declared, Above { parents, blocks })
    }

    /// The versions that a specifier takes of the registry's package `name`.
    fn plain_range(&self, name: &str, specifier: &str) -> Option<String> {
        let range = self.expand_catalog(name, specifier)?;
        let range = match parse_npm_spec(&range) {
            Some(NpmSpec::Alias { name: to, range }) if to == name => range?.to_string(),
            Some(NpmSpec::Alias { .. }) => return None,
            Some(NpmSpec::Range(range)) => range.to_string(),
            None => range,
        };
        kind_of(&range).is_some().then_some(range)
    }
}

fn keys_of<'r>(rows: impl Iterator<Item = &'r DirectDep>) -> impl Iterator<Item = &'r str> {
    rows.map(|row| &*row.dep_path)
}

/// Whether the registry has the package under its own name.
fn is_plain(package: &LockedPackage) -> bool {
    package.local_source.is_none() && package.registry_name() == package.name
}
