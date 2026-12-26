//! Binds every peer to a provider, which decides how many copies of a package
//! the graph needs.
//!
//! A package needs one copy per set of providers its whole subtree takes from
//! above it, declared by the package or not: `wrap` declares no peers, but its
//! `lib` peers on `react`, so two workspace members on different versions of
//! `react` each get a `wrap`. [`Binding`] finds those copies top down. It first
//! works out which peers can leave each package's subtree ([`Binding::escaping`]),
//! then keys a copy by the package and the provider in scope for each of them.
//!
//! A provider is the copy where it is installed, whoever peers on it. That makes
//! the key of one copy depend on others, and on itself around a peer cycle, so a
//! provider still being placed is keyed by the place it is installed. Two places
//! can then hold copies that turn out equal, and [`Binding::distinct`] merges
//! those, so a finer key costs time and never an extra copy.

use super::recorded::Pins;
use super::root_path::{is_shared, own_paths};
use super::{
    AutoInstalledPeers, canonical_tail, highest_version, peer_candidates, root_admits, root_range,
};
use crate::semver_util::version_satisfies;
use crate::{FxHashMap, FxHashSet, satisfies_peer};
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_util::{PeerHoisting, RootPathPeers};
use std::collections::BTreeSet;

type PackageId = usize;
type ImporterId = usize;
/// A name some package peers on, numbered in name order.
pub(super) type Peer = u32;
type PlaceId = usize;
type CopyId = usize;

const NONE: u32 = u32::MAX;

/// What installs a package: a workspace importer or a copy of another package.
#[derive(Clone, Copy)]
enum Frame {
    Importer(ImporterId),
    Copy(CopyId),
    /// Nothing: what a package goes on with for a peer ([`Pins`]).
    Pinned,
}

/// A named dependency of an importer or a package.
pub(super) struct Entry<'g> {
    pub name: &'g str,
    /// The dependency as its owner's edge writes it.
    pub tail: &'g str,
    /// `None` when the graph holds no such package.
    pub package: Option<PackageId>,
    /// `name`, when anything peers on it.
    peer: Option<Peer>,
    /// Whether its owner asks for it, rather than holding it for somebody's peer.
    depended_on: bool,
}

struct DeclaredPeer<'g> {
    peer: Peer,
    range: &'g str,
    optional: bool,
    /// The entry for a version from elsewhere in the graph, which a required peer
    /// takes when nothing provides it.
    fallback: Option<usize>,
    /// Whether it replaces a dependency of the package's own, which stands in for it
    /// where nothing provides it, and is then no peer (`OwnDependency::Replaced`).
    replaces_own: bool,
    /// Whether only the frame right above the package can provide it, before a
    /// dependency of the package's own (`OwnDependency::ReplacedByParent`).
    from_parent: bool,
}

pub(super) struct Package<'g> {
    pub key: &'g str,
    pub locked: &'g LockedPackage,
    /// Its dependencies in name order, then the fallbacks of its peers.
    entries: Vec<Entry<'g>>,
    dependencies: usize,
    peers: Vec<DeclaredPeer<'g>>,
    /// Whether it can be reached from its own dependencies.
    on_cycle: bool,
    /// Whether it can provide a peer in a project that doesn't have it.
    pub is_shared: bool,
}

struct Importer<'g> {
    entries: Vec<Entry<'g>>,
    first_place: PlaceId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Empty,
    Placing,
    Holds(CopyId),
}

/// Where one entry of a frame is installed.
struct Place {
    frame: Frame,
    entry: u32,
    state: State,
}

struct PackageCopy<'g> {
    package: PackageId,
    /// What the lockfile has in its place, where that can matter ([`Pins`]).
    locked: Option<&'g LockedPackage>,
    /// The first place that held it, which leads to the frames above it.
    place: PlaceId,
    first_place: PlaceId,
    /// The provider in scope for each peer that escapes the package.
    scope: Vec<(Peer, PlaceId)>,
    /// The provider of each peer the package itself declares, where there is one.
    bound: Vec<(Peer, PlaceId)>,
}

/// How a provider in scope tells two copies apart.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Identity {
    Copy(CopyId),
    /// Still being placed, or in no package the graph holds.
    Place(PlaceId),
    /// The copy itself, which its own subtree peers on.
    Own,
}

/// A package, and the provider in scope for each peer that escapes it with whether that
/// one outranks the package's own copy, and the key of [`PackageCopy::locked`].
/// [`Binding::provider`] goes by nothing else, so copies with equal keys bind alike.
type CopyKey<'g> = (PackageId, Option<&'g str>, Vec<(Peer, Identity, bool)>);

/// What a dependency edge or a peer leads to.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Target<'g> {
    Node(usize),
    /// A package the graph doesn't hold, by the tail of its edge.
    Absent(&'g str),
}

impl Target<'_> {
    pub fn node(&self) -> Option<usize> {
        match self {
            Self::Node(node) => Some(*node),
            Self::Absent(_) => None,
        }
    }
}

pub(super) struct Edge<'g> {
    pub name: &'g str,
    pub target: Target<'g>,
    /// The tail of the entry it came from.
    pub tail: &'g str,
    /// Whether it leads to what provides a peer, in the place of any dependency the
    /// package has under that name.
    pub from_peer: bool,
}

/// One copy of a package, with its dependencies and peers bound.
pub(super) struct Node<'g> {
    pub package: PackageId,
    pub edges: Vec<Edge<'g>>,
    pub bound: Vec<(Peer, Target<'g>)>,
}

/// The copies a graph needs, no two of them equal.
pub(super) struct Bound<'g> {
    pub packages: Vec<Package<'g>>,
    pub peer_names: Vec<&'g str>,
    pub nodes: Vec<Node<'g>>,
    /// The target of each direct dependency, per importer.
    pub importers: Vec<Vec<Target<'g>>>,
}

impl Bound<'_> {
    /// `name`, when anything peers on it.
    pub fn peer(&self, name: &str) -> Option<Peer> {
        let found = self.peer_names.binary_search(&name).ok()?;
        Some(found as Peer)
    }
}

pub(super) struct Rules {
    pub resolve_from_workspace_root: bool,
    /// Leave a required peer nothing but its path to bind from, as an optional
    /// one has: neither the copy the resolver installed beside the package nor a
    /// version from elsewhere in the graph. What is then unbound is what pnpm
    /// finds missing. What a package holds for an optional peer, as a lockfile
    /// records it, leads nowhere for pnpm until that peer is hoisted.
    pub path_only: bool,
    /// Whose rules bind. Under pnpm's, each set of providers gets its own copy of a
    /// package that only passes them on, where npm and Bun place one for the whole
    /// project, and whoever installs it first here decides what its subtree binds.
    /// And what sits above a package outranks the package's own copy
    /// ([`Binding::provider`]).
    pub hoisting: PeerHoisting,
    pub root_path_peers: RootPathPeers,
    pub auto_install_peers: bool,
    pub parent_replaces_dependency: bool,
}

pub(super) struct Binding<'g> {
    graph: &'g LockfileGraph,
    packages: Vec<Package<'g>>,
    peer_names: Vec<&'g str>,
    /// Bit sets over [`Peer`], `words` long, by package.
    escaping: Vec<u64>,
    words: usize,
    importer_paths: Vec<&'g str>,
    /// The graph's, then one of its own for each package [`Self::place_alone`] placed.
    importers: Vec<Importer<'g>>,
    root: Option<ImporterId>,
    /// The peers that the root has from a path of its own.
    root_paths: FxHashSet<Peer>,
    root_path_peers: RootPathPeers,
    hoisting: PeerHoisting,
    pins: Option<Pins<'g>>,
    /// The entries of the [`Frame::Pinned`] places, and the place of each package there.
    pinned: Vec<Entry<'g>>,
    pinned_places: FxHashMap<PackageId, PlaceId>,
    /// The packages that something depends on, if anything is picked for a project.
    depended_on: FxHashSet<PackageId>,
    places: Vec<Place>,
    copies: Vec<PackageCopy<'g>>,
    by_identity: FxHashMap<CopyKey<'g>, CopyId>,
}

impl<'g> Binding<'g> {
    /// `auto_installed` names the importer entries that are there for a peer only.
    pub fn new(
        graph: &'g LockfileGraph,
        auto_installed: &AutoInstalledPeers,
        rules: &Rules,
        pins: Option<Pins<'g>>,
    ) -> Self {
        let ids: FxHashMap<&str, PackageId> = graph
            .packages
            .keys()
            .enumerate()
            .map(|(id, key)| (key.as_str(), id))
            .collect();
        let peer_names: Vec<&'g str> = graph
            .packages
            .values()
            .flat_map(|pkg| pkg.peer_dependencies.keys())
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let peers: FxHashMap<&str, Peer> = peer_names
            .iter()
            .enumerate()
            .map(|(peer, name)| (*name, peer as Peer))
            .collect();
        let entry = |name: &'g str, tail: &'g str, package: Option<PackageId>, depended_on| Entry {
            name,
            tail,
            package,
            peer: peers.get(name).copied(),
            depended_on,
        };
        let providers = graph.packages.values();
        let providers = providers
            .filter(|pkg| peers.contains_key(pkg.name.as_str()))
            .filter(|pkg| is_shared(rules.root_path_peers, graph, pkg));
        let versions = peer_candidates(providers, rules.hoisting);

        let mut packages: Vec<Package<'g>> = Vec::with_capacity(ids.len());
        for (key, locked) in &graph.packages {
            let is_optional = |peer: &str| {
                locked
                    .peer_dependencies_meta
                    .get(peer)
                    .is_some_and(|meta| meta.optional)
            };
            let hidden = |name: &str| {
                rules.path_only
                    && locked.peer_dependencies.contains_key(name)
                    && (!is_optional(name)
                        || rules.hoisting.is_pnpm() && !locked.is_own_dependency(name))
            };
            let mut entries: Vec<Entry<'g>> = locked
                .dependencies
                .iter()
                .filter(|(name, _)| !hidden(name))
                .map(|(name, tail)| {
                    let key = graph.edge_target(name, tail);
                    let depended_on = !locked.peer_dependencies.contains_key(name);
                    entry(name, tail, key.map(|key| ids[key.as_str()]), depended_on)
                })
                .collect();
            let dependencies = entries.len();
            let mut declared = Vec::with_capacity(locked.peer_dependencies.len());
            for (name, range) in &locked.peer_dependencies {
                let optional = rules.path_only || is_optional(name);
                let candidate =
                    versions
                        .get(name.as_str())
                        .filter(|_| !optional)
                        .and_then(|found| {
                            highest_version(found.iter().copied(), |pkg| {
                                satisfies_peer(&pkg.version, range)
                            })
                        });
                let fallback = candidate.map(|pkg| {
                    let tail = pkg
                        .dep_path
                        .strip_prefix(name.as_str())
                        .and_then(|rest| rest.strip_prefix('@'))
                        .unwrap_or(&pkg.dep_path);
                    let package = ids.get(pkg.dep_path.as_str()).copied();
                    entries.push(entry(name, tail, package, false));
                    entries.len() - 1
                });
                // A dependency under a required peer's name is the copy the resolver
                // installed for that peer.
                let installed = rules.auto_install_peers && !is_optional(name);
                let own = locked.is_own_dependency(name);
                declared.push(DeclaredPeer {
                    peer: peers[name.as_str()],
                    range,
                    optional,
                    fallback,
                    replaces_own: own && !installed && !rules.parent_replaces_dependency,
                    from_parent: own && rules.parent_replaces_dependency,
                });
            }
            packages.push(Package {
                key,
                locked,
                entries,
                dependencies,
                peers: declared,
                on_cycle: false,
                is_shared: is_shared(rules.root_path_peers, graph, locked),
            });
        }
        let edges: Vec<Vec<usize>> = packages
            .iter()
            .map(|pkg| pkg.entries.iter().filter_map(|e| e.package).collect())
            .collect();
        for (pkg, on_cycle) in packages.iter_mut().zip(on_cycle(&edges)) {
            pkg.on_cycle = on_cycle;
        }

        let mut importer_paths = Vec::with_capacity(graph.importers.len());
        let mut importers = Vec::with_capacity(graph.importers.len());
        let mut places = Vec::new();
        for (id, (path, deps)) in graph.importers.iter().enumerate() {
            let hoisted = auto_installed.get(path);
            let entries: Vec<Entry<'g>> = deps
                .iter()
                .map(|dep| {
                    let tail = dep
                        .dep_path
                        .strip_prefix(dep.name.as_str())
                        .and_then(|rest| rest.strip_prefix('@'))
                        .filter(|tail| !tail.is_empty())
                        .unwrap_or(&dep.dep_path);
                    let package = ids.get(dep.dep_path.as_str()).copied();
                    let depended_on = !hoisted.is_some_and(|names| names.contains(&dep.name));
                    entry(&dep.name, tail, package, depended_on)
                })
                .collect();
            let first_place = places.len();
            places.extend((0..entries.len()).map(|entry| Place {
                frame: Frame::Importer(id),
                entry: entry as u32,
                state: State::Empty,
            }));
            importer_paths.push(path.as_str());
            importers.push(Importer {
                entries,
                first_place,
            });
        }
        let root = importer_paths
            .iter()
            .position(|path| *path == ".")
            .filter(|_| rules.resolve_from_workspace_root);
        let root_paths = own_paths(rules.root_path_peers, graph);
        let root_paths = root_paths
            .filter_map(|name| peers.get(name).copied())
            .collect();

        let of_packages = packages.iter().flat_map(|package| &package.entries);
        let of_projects = importers.iter().flat_map(|project| &project.entries);
        let depended_on = (of_packages.chain(of_projects))
            .filter(|entry| entry.depended_on && pins.is_some_and(Pins::has_picks))
            .filter_map(|entry| entry.package)
            .collect();
        let words = peer_names.len().div_ceil(64);
        let escaping = escaping_peers(&packages, words, rules.hoisting.is_pnpm());
        let mut binding = Self {
            graph,
            packages,
            peer_names,
            escaping,
            words,
            importer_paths,
            importers,
            root,
            root_paths,
            root_path_peers: rules.root_path_peers,
            hoisting: rules.hoisting,
            pins,
            pinned: Vec::new(),
            pinned_places: FxHashMap::default(),
            depended_on,
            places,
            copies: Vec::new(),
            by_identity: FxHashMap::default(),
        };
        binding.place_from(0);
        binding
    }

    /// Place each of the `packages` once more, on its own: it finds a peer in the root and
    /// nowhere else, and none of the graph's importers gets it.
    pub fn place_alone<'k>(&mut self, packages: impl IntoIterator<Item = &'k str>) {
        let first = self.importers.len();
        for key in packages {
            let Ok(package) = self.packages.binary_search_by_key(&key, |pkg| pkg.key) else {
                continue;
            };
            let name = self.packages[package].locked.name.as_str();
            let entry = Entry {
                name,
                tail: self.packages[package].key,
                package: Some(package),
                peer: self
                    .peer_names
                    .binary_search(&name)
                    .ok()
                    .map(|id| id as Peer),
                depended_on: true,
            };
            let first_place = self.places.len();
            self.places.push(Place {
                frame: Frame::Importer(self.importers.len()),
                entry: 0,
                state: State::Empty,
            });
            self.importer_paths.push("");
            self.importers.push(Importer {
                entries: vec![entry],
                first_place,
            });
        }
        self.place_from(first);
    }

    /// The packages that no importer leads to.
    pub fn unplaced(&self) -> Vec<&'g str> {
        let placed: FxHashSet<PackageId> = self.copies.iter().map(|copy| copy.package).collect();
        let packages = self.packages.iter().enumerate();
        let unplaced = packages.filter(|(package, _)| !placed.contains(package));
        unplaced.map(|(_, package)| package.key).collect()
    }

    /// The peers that a package or anything below it can take from above the
    /// package, which are those that tell two copies of it apart.
    fn escaping(&self, package: PackageId) -> impl Iterator<Item = Peer> + use<> {
        let words = self.escaping[package * self.words..][..self.words].to_vec();
        words.into_iter().enumerate().flat_map(|(word, mut bits)| {
            std::iter::from_fn(move || {
                let bit = (bits != 0).then(|| bits.trailing_zeros())?;
                bits &= bits - 1;
                Some(word as Peer * 64 + bit)
            })
        })
    }

    /// Place everything the importers from the `first` on reach, a dependency's whole
    /// subtree before the next dependency.
    fn place_from(&mut self, first: ImporterId) {
        let mut expanded: FxHashSet<CopyId> = FxHashSet::default();
        let mut stack: Vec<PlaceId> = Vec::new();
        for importer in first..self.importers.len() {
            let first = self.importers[importer].first_place;
            stack.extend((first..first + self.importers[importer].entries.len()).rev());
            while let Some(place) = stack.pop() {
                let Some(copy) = self.place(place) else {
                    continue;
                };
                if expanded.insert(copy) {
                    let places: Vec<PlaceId> =
                        self.edges(copy).map(|(_, place, _)| place).collect();
                    stack.extend(places.into_iter().rev());
                }
            }
        }
    }

    fn entry(&self, place: PlaceId) -> &Entry<'g> {
        let Place { frame, entry, .. } = self.places[place];
        match frame {
            Frame::Importer(id) => &self.importers[id].entries[entry as usize],
            Frame::Copy(id) => &self.packages[self.copies[id].package].entries[entry as usize],
            Frame::Pinned => &self.pinned[entry as usize],
        }
    }

    /// The place a package installed by `frame` finds `peer` in.
    fn lookup(&self, frame: Frame, peer: Peer) -> Option<PlaceId> {
        match frame {
            Frame::Importer(id) => self.importer_place(id, peer),
            Frame::Pinned => None,
            Frame::Copy(id) => {
                let copy = &self.copies[id];
                find(&copy.bound, peer)
                    .or_else(|| self.own_dependency(id, peer))
                    .or_else(|| find(&copy.scope, peer))
                    .or_else(|| {
                        // A peer that escapes a shared wrapper is no part of its
                        // scope, and comes from where it was first installed.
                        let above = self.places[copy.place].frame;
                        (!self.hoisting.is_pnpm()).then(|| self.lookup(above, peer))?
                    })
            }
        }
    }

    /// Whether `frame` itself has the `provider` that it finds for `peer`, and not only
    /// for a peer of another package.
    fn provides(&self, frame: Frame, peer: Peer, provider: PlaceId) -> bool {
        let Frame::Copy(id) = frame else {
            return self.entry(provider).depended_on;
        };
        find(&self.copies[id].bound, peer).is_some()
            || self.own_dependency(id, peer).is_some()
            || self.entry(provider).package == Some(self.copies[id].package)
    }

    fn importer_place(&self, id: ImporterId, peer: Peer) -> Option<PlaceId> {
        let importer = &self.importers[id];
        let entry = importer
            .entries
            .iter()
            .rposition(|entry| entry.peer == Some(peer))?;
        Some(importer.first_place + entry)
    }

    fn own_dependency(&self, id: CopyId, peer: Peer) -> Option<PlaceId> {
        let copy = &self.copies[id];
        let package = &self.packages[copy.package];
        let entry = package.entries[..package.dependencies]
            .iter()
            .position(|entry| entry.peer == Some(peer))?;
        Some(copy.first_place + entry)
    }

    /// The copy `place` holds, creating it on the first visit. `None` for a package
    /// the graph doesn't hold, and for a place reached again while its own copy is
    /// being worked out.
    fn place(&mut self, place: PlaceId) -> Option<CopyId> {
        match self.places[place].state {
            State::Holds(copy) => return Some(copy),
            State::Placing => return None,
            State::Empty => {}
        }
        let package = self.entry(place).package?;
        if let Some(copy) = self.enclosing_copy(place, package) {
            self.places[place].state = State::Holds(copy);
            return Some(copy);
        }
        self.places[place].state = State::Placing;
        let frame = self.places[place].frame;
        let mut locked = None;
        let mut scope = Vec::new();
        let mut identity = Vec::new();
        for peer in self.escaping(package) {
            let Some(mut provider) = self.lookup(frame, peer) else {
                continue;
            };
            let mut declared = self.packages[package].peers.iter();
            if declared.any(|declared| declared.peer == peer && declared.from_parent)
                && !self.provides(frame, peer, provider)
            {
                continue;
            }
            if self.pins.is_some() && self.is_hoisted(provider) {
                let locked = *locked.get_or_insert_with(|| self.locked_at(place, package));
                let is_picked = self.is_picked(provider);
                let pinned = locked.and_then(|locked| self.pin(package, peer, locked));
                let pinned = pinned.filter(|place| !is_picked || self.is_depended_on(*place));
                provider = pinned.unwrap_or(provider);
            }
            let id = if provider == place {
                Identity::Own
            } else {
                self.place(provider)
                    .map_or(Identity::Place(provider), Identity::Copy)
            };
            scope.push((peer, provider));
            identity.push((peer, id, self.outranks_own(provider, place)));
        }
        let locked = locked.flatten();
        let key = (package, locked.map(|it| it.dep_path.as_str()), identity);
        let copy = match self.by_identity.get(&key) {
            Some(copy) => *copy,
            None => {
                let copy = self.add_copy(package, locked, place, scope);
                self.by_identity.insert(key, copy);
                copy
            }
        };
        self.places[place].state = State::Holds(copy);
        Some(copy)
    }

    /// Whether `place` holds what is there for the peers of the packages below only.
    fn is_hoisted(&self, place: PlaceId) -> bool {
        !matches!(self.places[place].frame, Frame::Copy(_)) && !self.entry(place).depended_on
    }

    /// Whether `place` holds what was picked for a project in the range of all its packages.
    fn is_picked(&self, place: PlaceId) -> bool {
        let Frame::Importer(id) = self.places[place].frame else {
            return false;
        };
        let project = self.importer_paths[id];
        (self.pins).is_some_and(|pins| pins.is_picked(project, self.entry(place).name))
    }

    /// Whether anything depends on the package at `place`, and doesn't only have it for a
    /// peer. pnpm goes on with no other (`lockedPeerProviderIsStable`).
    fn is_depended_on(&self, place: PlaceId) -> bool {
        let package = self.entry(place).package;
        package.is_some_and(|package| self.depended_on.contains(&package))
    }

    /// What the lockfile has at `place`, which holds `package`.
    fn locked_at(&self, place: PlaceId, package: PackageId) -> Option<&'g LockedPackage> {
        let pins = self.pins?;
        let now = self.packages[package].locked;
        let Place { frame, entry, .. } = self.places[place];
        match frame {
            Frame::Importer(id) => {
                let project = self.importer_paths[id];
                let row = self.graph.importers.get(project)?.get(entry as usize)?;
                pins.direct(project, row, now)
            }
            Frame::Copy(id) => pins.below(self.copies[id].locked?, self.entry(place).name, now),
            Frame::Pinned => None,
        }
    }

    /// The place of what `package` goes on with for `peer`, given what the lockfile has in
    /// its place. The graph has to hold it, which it doesn't for a provider that had peers
    /// of its own, and the ranges to admit it.
    fn pin(
        &mut self,
        package: PackageId,
        peer: Peer,
        locked: &'g LockedPackage,
    ) -> Option<PlaceId> {
        let name = self.peer_names[peer as usize];
        let mut declared = self.packages[package].peers.iter();
        let range = declared.find(|declared| declared.peer == peer)?.range;
        let provider = self.pins?.provider(locked, name)?;
        let by_key = |package: &Package<'g>| package.key.cmp(&provider.dep_path);
        let id = self.packages.binary_search_by(by_key).ok()?;
        let rule = self.root_path_peers;
        let of_root = self.root.and_then(|_| root_range(self.graph, rule, name));
        if !self.packages[id].is_shared
            || !satisfies_peer(&provider.version, range)
            || of_root.is_some_and(|range| !version_satisfies(&provider.version, &range))
        {
            return None;
        }
        if let Some(place) = self.pinned_places.get(&id) {
            return Some(*place);
        }
        let place = self.places.len();
        self.pinned_places.insert(id, place);
        self.places.push(Place {
            frame: Frame::Pinned,
            entry: self.pinned.len() as u32,
            state: State::Empty,
        });
        self.pinned.push(Entry {
            name,
            tail: &self.packages[id].key[name.len() + 1..],
            package: Some(id),
            peer: None,
            depended_on: false,
        });
        Some(place)
    }

    /// The copy to link back to when `package` recurs below itself. Two packages on
    /// a dependency cycle can each provide a peer the other's subtree takes, and
    /// every turn would then see a new provider. pnpm also unrolls a cycle once
    /// (`parentIdsContainSequence`).
    fn enclosing_copy(&self, place: PlaceId, package: PackageId) -> Option<CopyId> {
        if !self.packages[package].on_cycle {
            return None;
        }
        let mut nearest = None;
        let mut frame = self.places[place].frame;
        while let Frame::Copy(id) = frame {
            if self.copies[id].package == package {
                if nearest.is_some() {
                    return nearest;
                }
                nearest = Some(id);
            }
            frame = self.places[self.copies[id].place].frame;
        }
        None
    }

    fn add_copy(
        &mut self,
        package: PackageId,
        locked: Option<&'g LockedPackage>,
        place: PlaceId,
        scope: Vec<(Peer, PlaceId)>,
    ) -> CopyId {
        let id = self.copies.len();
        let first_place = self.places.len();
        self.places.extend(
            (0..self.packages[package].entries.len()).map(|entry| Place {
                frame: Frame::Copy(id),
                entry: entry as u32,
                state: State::Empty,
            }),
        );
        self.copies.push(PackageCopy {
            package,
            locked,
            place,
            first_place,
            scope,
            bound: Vec::new(),
        });
        let bound = self.packages[package]
            .peers
            .iter()
            .filter_map(|declared| Some((declared.peer, self.provider(id, declared)?)))
            .collect();
        self.copies[id].bound = bound;
        id
    }

    /// The place that provides a declared peer:
    ///
    /// 1. the nearest one above the package, or in place of one that is only hoisted there,
    ///    the one it goes on with ([`Pins`]). pnpm takes one that its owner depends on
    ///    whatever the range, and warns, for an optional peer as well (#937). It drops
    ///    the package's own dependency of that name. Then the workspace root's, where
    ///    that would be hoisted first ([`PeerHoisting::takes_root_first`]) and the
    ///    package has none that the root's range admits as well;
    /// 2. the package's own copy, in range. The resolver installs a required peer
    ///    there for the paths that provide none. It also outranks one out of range
    ///    that is above for another package's peer only: pnpm installs neither when
    ///    the ranges exclude each other. So does the version step 5 would take, since
    ///    a relock keeps the copy as no more than a version the lockfile holds. pnpm
    ///    10 has no such version: it hoists the highest there is for every range. A
    ///    dependency that the peer has replaced outranks nothing;
    /// 3. the nearest one above and then its own, out of range;
    /// 4. the workspace root's, in range;
    /// 5. for a required peer, the highest version in range anywhere in the graph. An
    ///    optional one gets there only by being hoisted to the importer
    ///    (`hoist_missing_peers`), which weighs every package missing it at once;
    /// 6. the workspace root's, out of range.
    ///
    /// What the root has from a path may be its own alone ([`RootPathPeers`]).
    ///
    /// npm and Bun place a package's own copy because the one above doesn't fit, so
    /// under their rules only one in range comes first.
    ///
    /// A dependency that merely stands in for a peer ([`DeclaredPeer::replaces_own`])
    /// provides nothing, so the peer is missing.
    fn provider(&self, copy: CopyId, declared: &DeclaredPeer<'g>) -> Option<PlaceId> {
        let in_range =
            |place: &PlaceId| satisfies_peer(self.provided_version(*place), declared.range);
        let place = self.copies[copy].place;
        let above = find(&self.copies[copy].scope, declared.peer);
        let own = self.own_dependency(copy, declared.peer);
        if declared.from_parent {
            return above.or(own);
        }
        let root = self
            .root
            .filter(|_| !self.root_paths.contains(&declared.peer))
            .and_then(|root| self.importer_place(root, declared.peer));
        let held = own.filter(|place| in_range(place) && !declared.replaces_own);
        let suits_root = || {
            let name = self.peer_names[declared.peer as usize];
            held.is_some_and(|held| {
                let version = self.provided_version(held);
                root_admits(self.graph, self.root_path_peers, name, version)
            })
        };
        let elsewhere = declared
            .fallback
            .filter(|_| !declared.optional)
            .map(|entry| self.copies[copy].first_place + entry);
        above
            .filter(|provider| in_range(provider) || self.outranks_own(*provider, place))
            .or(root.filter(|root| {
                let (rules, optional) = (self.hoisting, declared.optional);
                let comes_first = match rules.is_pnpm() {
                    true => rules.takes_root_first(optional, in_range(root)) && !suits_root(),
                    false => !optional,
                };
                comes_first && self.outranks_own(*root, place)
            }))
            .or(held)
            .or(elsewhere.filter(|_| self.hoisting.is_pnpm_11() && above.is_some()))
            .or(above)
            .or(own)
            .or(root.filter(in_range))
            .or(elsewhere)
            .or(root)
            .filter(|place| !declared.replaces_own || Some(*place) != own)
    }

    /// Whether a provider comes before the own copy of the package at `place` even out of
    /// range. pnpm installs what a package has for a peer beside it, where it finds none of
    /// the package's dependencies.
    fn outranks_own(&self, provider: PlaceId, place: PlaceId) -> bool {
        let is_beside = || {
            let (Frame::Copy(owner), Frame::Copy(provides)) =
                (self.places[place].frame, self.places[provider].frame)
            else {
                return false;
            };
            owner == provides && !self.entry(place).depended_on
        };
        self.hoisting.is_pnpm() && self.entry(provider).depended_on && !is_beside()
    }

    /// The version in a provider's manifest, whatever source the edge to it names.
    fn provided_version(&self, place: PlaceId) -> &'g str {
        let entry = self.entry(place);
        entry.package.map_or(canonical_tail(entry.tail), |id| {
            &self.packages[id].locked.version
        })
    }

    /// The dependencies and bound peers of a copy: the name, the place it leads to,
    /// and whether that is what provides a peer rather than a dependency.
    fn edges(&self, id: CopyId) -> impl Iterator<Item = (&'g str, PlaceId, bool)> {
        let copy = &self.copies[id];
        let package = &self.packages[copy.package];
        let dependencies = &package.entries[..package.dependencies];
        let own = dependencies.iter().enumerate().map(move |(i, entry)| {
            let bound = entry.peer.and_then(|peer| find(&copy.bound, peer));
            let own = copy.first_place + i;
            let from_peer = bound.is_some_and(|place| place != own);
            (entry.name, bound.unwrap_or(own), from_peer)
        });
        let peers = copy
            .bound
            .iter()
            .filter(move |(peer, place)| {
                self.entry(*place).package.is_some()
                    && dependencies.iter().all(|entry| entry.peer != Some(*peer))
            })
            .map(move |(peer, place)| (self.peer_names[*peer as usize], *place, true));
        own.chain(peers)
    }

    /// The copies the importers reach, in the order they were reached, with those
    /// that hold the same packages as one.
    pub fn distinct(self) -> Bound<'g> {
        let held = |place: PlaceId| match self.places[place].state {
            State::Holds(copy) => Some(copy),
            _ => None,
        };
        let mut reached: Vec<CopyId> = Vec::new();
        let mut index = vec![NONE; self.copies.len()];
        let mut stack: Vec<CopyId> = Vec::new();
        for importer in self.importers.iter().rev() {
            let places = importer.first_place..importer.first_place + importer.entries.len();
            stack.extend(places.rev().filter_map(held));
        }
        while let Some(copy) = stack.pop() {
            if index[copy] != NONE {
                continue;
            }
            index[copy] = reached.len() as u32;
            reached.push(copy);
            let next: Vec<CopyId> = self
                .edges(copy)
                .filter_map(|(_, place, _)| held(place))
                .collect();
            stack.extend(next.into_iter().rev());
        }

        // Partition refinement: start from one class per package and set of bound
        // peers, and split a class whose members' edges lead to different classes.
        let targets: Vec<Vec<u32>> = reached
            .iter()
            .map(|copy| {
                self.edges(*copy)
                    .map(|(_, place, _)| held(place).map_or(NONE, |copy| index[copy]))
                    .collect()
            })
            .collect();
        type Peers<'a> = Vec<(Peer, Option<&'a str>)>;
        let mut classes: FxHashMap<(PackageId, Peers), u32> = FxHashMap::default();
        let mut class_of: Vec<u32> = Vec::with_capacity(reached.len());
        for copy in &reached {
            let copy = &self.copies[*copy];
            let bound = copy
                .bound
                .iter()
                .map(|(peer, place)| {
                    let entry = self.entry(*place);
                    (*peer, entry.package.is_none().then_some(entry.tail))
                })
                .collect();
            let next = classes.len() as u32;
            class_of.push(*classes.entry((copy.package, bound)).or_insert(next));
        }
        let mut count = classes.len();
        loop {
            let mut split: FxHashMap<(u32, Vec<u32>), u32> = FxHashMap::default();
            let refined: Vec<u32> = targets
                .iter()
                .zip(&class_of)
                .map(|(targets, class)| {
                    let targets = targets
                        .iter()
                        .map(|t| {
                            if *t == NONE {
                                NONE
                            } else {
                                class_of[*t as usize]
                            }
                        })
                        .collect();
                    let next = split.len() as u32;
                    *split.entry((*class, targets)).or_insert(next)
                })
                .collect();
            class_of = refined;
            if split.len() == count {
                break;
            }
            count = split.len();
        }

        let target = |place: PlaceId| match held(place) {
            Some(copy) => Target::Node(class_of[index[copy] as usize] as usize),
            None => Target::Absent(self.entry(place).tail),
        };
        let mut nodes: Vec<Node<'g>> = Vec::with_capacity(count);
        for (position, copy) in reached.iter().enumerate() {
            if class_of[position] as usize != nodes.len() {
                continue;
            }
            nodes.push(Node {
                package: self.copies[*copy].package,
                edges: self
                    .edges(*copy)
                    .map(|(name, place, from_peer)| Edge {
                        name,
                        target: target(place),
                        tail: self.entry(place).tail,
                        from_peer,
                    })
                    .collect(),
                bound: self.copies[*copy]
                    .bound
                    .iter()
                    .map(|(peer, place)| (*peer, target(*place)))
                    .collect(),
            });
        }
        let importers = self
            .importers
            .iter()
            .map(|importer| {
                (0..importer.entries.len())
                    .map(|entry| target(importer.first_place + entry))
                    .collect()
            })
            .collect();
        Bound {
            packages: self.packages,
            peer_names: self.peer_names,
            nodes,
            importers,
        }
    }

    /// The packages that nothing leads to but a dependency which stands in for a peer.
    /// pnpm installs none of them, so they provide no other peer either.
    pub fn left_out(&self) -> FxHashSet<&'g str> {
        let stands_in = |id: CopyId, place: PlaceId| {
            let copy = &self.copies[id];
            let peers = self.packages[copy.package].peers.iter();
            let mut replacing = peers.filter(|declared| declared.replaces_own);
            replacing.any(|declared| {
                find(&copy.bound, declared.peer).is_none()
                    && self.own_dependency(id, declared.peer) == Some(place)
            })
        };
        let any = |package: &Package| package.peers.iter().any(|declared| declared.replaces_own);
        if !self.packages.iter().any(any) {
            return FxHashSet::default();
        }
        let reached = |with_stand_ins: bool| {
            let mut seen: FxHashSet<CopyId> = FxHashSet::default();
            let importers = self.importers.iter();
            let mut stack: Vec<PlaceId> = importers
                .flat_map(|importer| {
                    importer.first_place..importer.first_place + importer.entries.len()
                })
                .collect();
            while let Some(place) = stack.pop() {
                if let State::Holds(copy) = self.places[place].state
                    && seen.insert(copy)
                {
                    let places = self.edges(copy).map(|(_, place, _)| place);
                    stack.extend(places.filter(|place| with_stand_ins || !stands_in(copy, *place)));
                }
            }
            let packages: FxHashSet<PackageId> =
                seen.iter().map(|copy| self.copies[*copy].package).collect();
            packages
        };
        let held = reached(false);
        let only_stand_ins = reached(true).into_iter().filter(|id| !held.contains(id));
        only_stand_ins.map(|id| self.packages[id].key).collect()
    }

    /// The path of each importer, with every copy it reaches.
    pub fn reached(&self) -> impl Iterator<Item = (&'g str, Vec<Reached<'_, 'g>>)> {
        self.importers
            .iter()
            .enumerate()
            .map(move |(id, importer)| {
                let mut seen: FxHashSet<CopyId> = FxHashSet::default();
                let mut copies = Vec::new();
                let places = importer.first_place..importer.first_place + importer.entries.len();
                let mut stack: Vec<PlaceId> = places.collect();
                while let Some(place) = stack.pop() {
                    let State::Holds(copy) = self.places[place].state else {
                        continue;
                    };
                    if seen.insert(copy) {
                        copies.push(Reached {
                            binding: self,
                            copy,
                        });
                        stack.extend(self.edges(copy).map(|(_, place, _)| place));
                    }
                }
                (self.importer_paths[id], copies)
            })
    }
}

/// A copy as a probe of the graph sees it.
#[derive(Clone, Copy)]
pub(super) struct Reached<'b, 'g> {
    binding: &'b Binding<'g>,
    copy: CopyId,
}

impl<'g> Reached<'_, 'g> {
    pub fn package(self) -> &'g LockedPackage {
        self.binding.packages[self.binding.copies[self.copy].package].locked
    }

    /// The package that provides `peer`. The outer `None` means that nothing does.
    pub fn provider(self, peer: &str) -> Option<Option<&'g LockedPackage>> {
        let names = &self.binding.peer_names;
        let id = names.binary_search(&peer).ok()? as Peer;
        find(&self.binding.copies[self.copy].bound, id)?;
        let (_, place, _) = self
            .binding
            .edges(self.copy)
            .find(|(name, ..)| *name == peer)?;
        let package = self.binding.entry(place).package;
        Some(package.map(|id| self.binding.packages[id].locked))
    }
}

fn find(places: &[(Peer, PlaceId)], peer: Peer) -> Option<PlaceId> {
    let found = places.binary_search_by_key(&peer, |(peer, _)| *peer).ok()?;
    Some(places[found].1)
}

/// The least sets where a package's holds the peers it declares, and those of its
/// dependencies' sets it doesn't depend on itself, where `through` a package's
/// dependencies count at all.
fn escaping_peers(packages: &[Package], words: usize, through: bool) -> Vec<u64> {
    let mut sets = vec![0_u64; packages.len() * words];
    let mut provided = sets.clone();
    let bit = |peer: Peer| (peer as usize / 64, 1_u64 << (peer % 64));
    for (id, package) in packages.iter().enumerate() {
        for declared in &package.peers {
            let (word, mask) = bit(declared.peer);
            sets[id * words + word] |= mask;
        }
        for entry in &package.entries[..package.dependencies] {
            if let Some(peer) = entry.peer {
                let (word, mask) = bit(peer);
                provided[id * words + word] |= mask;
            }
        }
    }
    if !through {
        return sets;
    }
    loop {
        let mut changed = false;
        for (id, package) in packages.iter().enumerate() {
            for below in package.entries.iter().filter_map(|entry| entry.package) {
                for word in 0..words {
                    let added = sets[below * words + word] & !provided[id * words + word];
                    let set = &mut sets[id * words + word];
                    changed |= *set | added != *set;
                    *set |= added;
                }
            }
        }
        if !changed {
            return sets;
        }
    }
}

/// Which nodes can be reached from one of their own edges, by Kosaraju's two passes.
pub(super) fn on_cycle(edges: &[Vec<usize>]) -> Vec<bool> {
    let mut finished: Vec<usize> = Vec::with_capacity(edges.len());
    let mut seen = vec![false; edges.len()];
    for start in 0..edges.len() {
        if std::mem::replace(&mut seen[start], true) {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some((node, next)) = stack.pop() {
            let Some(target) = edges[node].get(next) else {
                finished.push(node);
                continue;
            };
            stack.push((node, next + 1));
            if !std::mem::replace(&mut seen[*target], true) {
                stack.push((*target, 0));
            }
        }
    }
    let mut reverse: Vec<Vec<usize>> = vec![Vec::new(); edges.len()];
    for (node, targets) in edges.iter().enumerate() {
        for target in targets {
            reverse[*target].push(node);
        }
    }
    let mut on_cycle: Vec<bool> = edges
        .iter()
        .enumerate()
        .map(|(node, targets)| targets.contains(&node))
        .collect();
    let mut placed = vec![false; edges.len()];
    for root in finished.into_iter().rev() {
        if std::mem::replace(&mut placed[root], true) {
            continue;
        }
        let mut component = vec![root];
        let mut next = 0;
        while next < component.len() {
            for source in &reverse[component[next]] {
                if !std::mem::replace(&mut placed[*source], true) {
                    component.push(*source);
                }
            }
            next += 1;
        }
        if component.len() > 1 {
            for node in component {
                on_cycle[node] = true;
            }
        }
    }
    on_cycle
}
