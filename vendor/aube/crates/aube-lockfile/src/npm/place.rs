//! Where npm's Arborist places what a project installs, building its tree
//! from nothing: the root's dependencies, then what each directory linked
//! inside the project installs (a workspace member, a `file:` directory),
//! then what the directories those link to install. A directory outside it
//! installs its own.
//!
//! Arborist's queue pops the shallowest node first, by path within a depth
//! (`localeCompare('en')`), and places a node's edges in name order, each at
//! the highest target from the node up its directory ancestry where it does
//! not conflict (`place-dep.js`, `can-place-dep.js`, `build-ideal-tree.js`).
//! A conflict is a different package or link of that name already there, the
//! target's own edge to the name wanting something else, or a consumer below
//! the target that resolves the name through it wanting what it resolves
//! today; a package also goes only where the peers it resolves can sit
//! beside it, and they go with it, before anything else is placed. A newer
//! copy replaces the one there when every other edge resolving to that one
//! takes it, and for a peer an older copy does too. Where a peer can go no
//! deeper, the copy there also gives way when each peer set it belongs to
//! could sit below the edge entering that set, which is then dropped and
//! placed again, deeper (`peer-entry-sets.js`, `replaceOldDep`). As for
//! Arborist, a peer edge holds for any copy of its name the peer range
//! admits, from beside its dependent or above, never inside it, a name the
//! package also lists as a dependency not being a peer edge at all; every
//! other edge holds only for the version the graph resolves it to. The
//! linked directories wait until the queue drains, unless a placement leaves
//! one of their edges resolving to something it does not take, which queues
//! the directory at once. The root's own links count: Arborist places them
//! with the root's other dependencies, so a member's edge that one leaves
//! unmet, such as another member's dependency on a registry package of that
//! member's name, places it before what the root's packages need. So a
//! member's dependency goes to the root `node_modules` unless that would
//! change what something already resolves.
//!
//! A required peer only a compatibility repair names, which npm never sees,
//! is placed last, as a peer edge, where nothing npm placed takes it.
//!
//! A rewrite starts, as Arborist does from a lockfile, from the tree the
//! existing file records, and places only the edges that no longer resolve
//! to what they take, of the root, the packages it reaches, and each linked
//! directory on its turn: where one finds a package of its name in its own
//! `node_modules`, the new one replaces it, and whatever needed the old one
//! goes deeper; a newer one also replaces a package nothing else resolving
//! to needs. What only a linked directory reaches stays as the file has it,
//! an edge npm left unmet included, but for the packages the graph has since
//! bound otherwise ([`Placement::rebound`]). A required peer inside its
//! dependent, where npm finds none, goes first
//! ([`Placement::take_out_nested_peers`]), and comes back where no other copy
//! fits ([`Placement::give_back_peers`]). After each placement a nested
//! copy of the name is dropped where the same package sits above it or what
//! resolves to it could do without it (`pruneDedupable`). Where a copy that
//! has to stay hides the one a dependency could take from above, Arborist
//! leaves the dependency on the wrong version, until the next install or for
//! good: those are placed once its queue has drained
//! ([`Placement::behind`]). Arborist also replaces a package with a newer
//! version every dependent's range admits, which needs the ranges the graph
//! does not keep, so a package a dependent needs at its version stays.
//! A workspace member's link always goes to the root's slot of its name.
//!
//! Arborist goes through the old tree with the old versions still in it. Here
//! the ones that the graph no longer has are gone from it, so what the new
//! ones lead to is asked once the queue is empty.
//!
//! The tree then gives each package its flags (`calc-dep-flags.js`) and its
//! bundler (`Node.getBundler`). A package nothing reaches but through an
//! optional peer edge is `extraneous`, which a rewrite then drops and a tree
//! built from nothing keeps.

use super::copies::NpmCopy;
use super::layout::{resolve_nested_by, split_last_node_modules};
use super::read::inside_project;
use crate::{DirectDep, LocalSource, LockedPackage, LockfileGraph};
use aube_util::collections::{FxMap, FxSet};
use aube_util::pkg::locale_compare;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::rc::Rc;

/// What a slot must hold for an edge to resolve: a package's canonical key,
/// or `link:<dir>` for a link (`link:` alone for one to the root).
fn link_value(target: &str) -> String {
    format!("link:{target}")
}

/// What an edge to the package `key` must find: the package, or for a
/// directory the link to it.
fn wanted<'g>(
    canonical: &'g BTreeMap<String, &'g LockedPackage>,
    link_dirs: &BTreeMap<String, String>,
    key: &str,
) -> Option<Cow<'g, str>> {
    match link_dirs.get(key) {
        Some(dir) => Some(Cow::Owned(link_value(dir))),
        None => Some(Cow::Borrowed(canonical.get_key_value(key)?.0)),
    }
}

#[derive(Clone)]
struct Edge<'g> {
    name: &'g str,
    need: Need<'g>,
    kind: Kind,
    /// Whether the package lists the dependency as bundled and its tarball lacks it.
    /// Arborist places nothing for such an edge (`#problemEdges`), but what it finds
    /// counts as needed, like for any other.
    unshipped: bool,
}

/// An edge's type, as `calc-dep-flags.js` reads it: a devDependency, an
/// optional one (an optional peer included), a peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Kind {
    pub(super) dev: bool,
    pub(super) optional: bool,
    pub(super) peer: bool,
}

/// npm's `dev`, `optional`, `devOptional`, `peer` and `extraneous` for one
/// node of the tree: whether every path to it crosses an edge of that kind,
/// `devOptional` whether every one crosses a dev or an optional edge while
/// neither of the other two holds, `extraneous` whether none reaches it but
/// through an optional peer edge. Each starts set and the walk clears it, so
/// a node's first path from the root is a change, followed like any other,
/// even where it clears nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Flags {
    pub(super) dev: bool,
    pub(super) optional: bool,
    pub(super) dev_optional: bool,
    pub(super) peer: bool,
    pub(super) extraneous: bool,
}

impl Flags {
    const ALL: Flags = Flags {
        dev: true,
        optional: true,
        dev_optional: true,
        peer: true,
        extraneous: true,
    };
    pub(super) const NONE: Flags = Flags {
        dev: false,
        optional: false,
        dev_optional: false,
        peer: false,
        extraneous: false,
    };

    /// Unset what an edge of `kind` from a node flagged `from` disproves.
    fn unset_through(&mut self, from: Flags, kind: Kind) -> bool {
        let before = *self;
        self.dev &= from.dev || kind.dev;
        self.optional &= from.optional || kind.optional;
        self.dev_optional &=
            from.dev_optional || from.dev || from.optional || kind.dev || kind.optional;
        self.peer &= from.peer || kind.peer;
        self.extraneous &= from.extraneous || kind.peer && kind.optional;
        *self != before
    }

    /// Unset what a link flagged `link` disproves of its target.
    fn unset_by_link(&mut self, link: Flags) -> bool {
        let before = *self;
        self.dev &= link.dev;
        self.optional &= link.optional;
        self.dev_optional &= link.dev_optional;
        self.peer &= link.peer;
        self.extraneous &= link.extraneous;
        *self != before
    }
}

/// What the existing file records, which a rewrite starts from.
#[derive(Clone, Default)]
pub(super) struct Seed {
    /// Whether there is such a file. npm drops what nothing needs from a tree that it loaded,
    /// and keeps it in one that it built from nothing.
    pub(super) is_rewrite: bool,
    /// Packages by install path, as canonical keys.
    pub(super) placed: BTreeMap<String, String>,
    /// Links to a directory by install path, as the directory.
    pub(super) links: BTreeMap<String, String>,
    /// Links to a package placed above them, by install path, as its own.
    pub(super) pointers: BTreeMap<String, String>,
    /// The install paths of packages the graph no longer holds.
    pub(super) dropped: BTreeSet<String>,
    /// The packages with a required peer in their own `node_modules`, as canonical key and
    /// peer.
    pub(super) nested_peers: BTreeSet<(String, String)>,
}

impl Seed {
    pub(super) fn is_empty(&self) -> bool {
        self.placed.is_empty() && self.links.is_empty() && self.pointers.is_empty()
    }

    /// The seed without the packages at `slots`, and all that these hold.
    pub(super) fn without<'s>(mut self, slots: impl IntoIterator<Item = &'s String>) -> Self {
        for slot in slots {
            let held: Vec<String> = below(&self.placed, slot).cloned().collect();
            for gone in held.into_iter().chain([slot.clone()]) {
                self.placed.remove(&gone);
                self.links.remove(&gone);
                self.dropped.insert(gone);
            }
        }
        let placed = &self.placed;
        self.pointers
            .retain(|at, copy| placed.contains_key(copy) && !self.dropped.contains(at));
        self
    }
}

/// What an edge takes at the slot it resolves to: `want`, which placement
/// puts there when nothing it takes resolves, and for a peer also any copy
/// of the name its range admits.
#[derive(Clone)]
struct Need<'g> {
    want: Cow<'g, str>,
    range: Option<Rc<aube_semver::Range>>,
    /// An optional peer, which Arborist leaves without a package where it
    /// finds none, whatever another copy of its dependent has.
    can_miss: bool,
}

impl Need<'_> {
    /// Whether an edge that finds `held` has nothing to be placed for.
    fn is_met(&self, canonical: &BTreeMap<String, &LockedPackage>, held: Option<&str>) -> bool {
        held.is_none() && self.can_miss || self.accepts(canonical, held)
    }

    fn accepts(&self, canonical: &BTreeMap<String, &LockedPackage>, held: Option<&str>) -> bool {
        let Some(held) = held else {
            return false;
        };
        held == self.want || self.admits(canonical, held)
    }

    /// Whether the range of a peer takes the package `key`.
    fn admits(&self, canonical: &BTreeMap<String, &LockedPackage>, key: &str) -> bool {
        self.range.as_ref().is_some_and(|range| {
            key_name(key) == key_name(&self.want)
                && canonical
                    .get(key)
                    .is_some_and(|pkg| range.satisfies_str(&pkg.version))
        })
    }
}

/// The name of a canonical `name@version` key.
fn key_name(key: &str) -> &str {
    let end = key.get(1..).and_then(|rest| rest.find('@'));
    end.map_or(key, |end| &key[..end + 1])
}

/// Packages by install path, as canonical keys, with the paths that hold each
/// name. Every placement looks for the other copies of what it places, which
/// over the paths alone would take a write time in the square of the tree.
#[derive(Default)]
struct Placed<'g> {
    /// Each package with its number in the order they were put in place.
    keys: BTreeMap<String, (&'g str, usize)>,
    copies: FxMap<String, BTreeSet<String>>,
    /// The edges of a copy as [`LockfileGraph::npm_copies`] has them, as
    /// long as it stays.
    edges: FxMap<String, Rc<[Edge<'g>]>>,
    count: usize,
    /// Whether a package came or went since this was last asked.
    has_changed: bool,
}

impl<'g> Placed<'g> {
    fn get(&self, slot: &str) -> Option<&'g str> {
        self.keys.get(slot).map(|(key, _)| *key)
    }

    fn contains_key(&self, slot: &str) -> bool {
        self.keys.contains_key(slot)
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &'g str)> {
        self.keys.iter().map(|(slot, (key, _))| (slot, *key))
    }

    fn insert(&mut self, slot: String, key: &'g str) {
        if let Some((_, name)) = holder(&slot) {
            let copies = self.copies.entry(name.to_string()).or_default();
            copies.insert(slot.clone());
        }
        self.count += 1;
        self.has_changed = true;
        self.edges.remove(&slot);
        self.keys.insert(slot, (key, self.count));
    }

    fn remove(&mut self, slot: &str) -> Option<&'g str> {
        if let Some((_, name)) = holder(slot)
            && let Some(copies) = self.copies.get_mut(name)
        {
            copies.remove(slot);
        }
        self.edges.remove(slot);
        let (key, _) = self.keys.remove(slot)?;
        self.has_changed = true;
        Some(key)
    }

    /// The paths that hold a package named `name`.
    fn copies(&self, name: &str) -> impl Iterator<Item = &String> {
        self.copies.get(name).into_iter().flatten()
    }

    /// The paths of [`Self::copies`] in the order they were filled, which is
    /// that of Arborist's inventory.
    fn copies_by_age(&self, name: &str) -> Vec<&String> {
        let mut copies: Vec<&String> = self.copies(name).collect();
        copies.sort_by_key(|slot| self.keys.get(*slot).map(|(_, number)| *number));
        copies
    }

    /// The paths below `slot`.
    fn below(&self, slot: &str) -> impl Iterator<Item = &String> {
        below(&self.keys, slot)
    }
}

/// The install paths below `slot` in a map by path.
fn below<'m, V>(
    paths: &'m BTreeMap<String, V>,
    slot: &str,
) -> impl Iterator<Item = &'m String> + use<'m, V> {
    let prefix = format!("{slot}/");
    paths
        .range(prefix.clone()..)
        .map(|(path, _)| path)
        .take_while(move |path| path.starts_with(&prefix))
}

/// The paths in `paths` that are `target` or lie below it, as [`descends`]
/// has it.
fn within<'s>(
    paths: &'s BTreeSet<String>,
    target: &str,
) -> impl Iterator<Item = &'s String> + use<'s> {
    // Not one range: `a-b` sorts between `a` and `a/b`.
    let prefix = match target {
        "" => String::new(),
        _ => format!("{target}/"),
    };
    let own = paths.get(target).filter(|_| !target.is_empty());
    own.into_iter().chain(
        paths
            .range(prefix.clone()..)
            .take_while(move |path| path.starts_with(&prefix)),
    )
}

/// The place of a package, the name of something it needs, and what it finds under that name.
type Finding<'g> = (String, &'g str, Option<Cow<'g, str>>);

pub(super) struct Placement<'g> {
    canonical: &'g BTreeMap<String, &'g LockedPackage>,
    npm_copies: Cow<'g, BTreeMap<String, NpmCopy>>,
    placed: Placed<'g>,
    /// Link records by install path, as the directory each points at.
    links: BTreeMap<String, String>,
    /// Links to a package placed above them, by install path, as its own.
    pointers: BTreeMap<String, String>,
    /// The directory each link points at, by the canonical key of what an
    /// edge to it names, `""` for the root.
    link_dirs: &'g BTreeMap<String, String>,
    /// Each processed directory's edges, by name in the order Arborist
    /// places them: an importer's, and those of a `file:` directory that is
    /// none, which a lockfile that copies it lists as a package.
    importer_edges: BTreeMap<&'g str, Rc<[Edge<'g>]>>,
    /// Each package's edges by canonical key ([`Self::edges_of`]).
    package_edges: FxMap<&'g str, Rc<[Edge<'g>]>>,
    /// The names some package bundles.
    bundled_names: FxSet<&'g str>,
    /// The directories placement processes, which also make the directory
    /// ancestry: every one inside the project but the root.
    importers: BTreeSet<&'g str>,
    /// The locations with an edge of each name: importers and packages.
    consumers: FxMap<&'g str, BTreeSet<String>>,
    /// Each package's peer edges by canonical key, with the range that
    /// admits a copy.
    peer_ranges: BTreeMap<&'g str, BTreeMap<&'g str, Rc<aube_semver::Range>>>,
    /// The links that hold their slots whatever else happens: the root's
    /// and each member's at the root.
    pinned: BTreeSet<String>,
    /// Those of them the existing file does not record, which Arborist
    /// places with the root's other dependencies.
    root_links: Vec<String>,
    /// See [`Seed::is_rewrite`].
    is_rewrite: bool,
    /// Where the existing file's tree has a package that the graph no longer holds, or a peer
    /// below the package that requires it.
    dropped: BTreeSet<String>,
    /// The packages that have such a peer in the file, and how many have it back, once
    /// those that found no other copy do.
    nested_peers: BTreeSet<(String, String)>,
    given_back: Option<usize>,
    /// What packages find for a dependency in the file, though the graph has another version.
    /// Either is fine, or the file is wrong, and npm leaves both below a project.
    left: BTreeSet<Finding<'g>>,
    /// The peer set being placed, by name: the package an edge placement
    /// starts from and the peers it brings, Arborist's virtual root.
    peer_set: BTreeMap<&'g str, Cow<'g, str>>,
    /// The packages a replacement took out of each install path. No
    /// replacement takes the same package out of a path twice: two
    /// dependents whose peers conflict over one slot, which nothing else
    /// holds there, would otherwise replace each other's peer for ever, as
    /// npm 11 does until it gives up without writing a lockfile. So there
    /// are finitely many replacements, and between them a placement fills
    /// an empty slot, below what it shadows or above a copy that then goes,
    /// and a dedupe drops only a copy nothing needs: placing ends whatever
    /// the input. A replacement refused is a conflict at that slot, settled
    /// as any other.
    evicted: BTreeMap<String, BTreeSet<&'g str>>,
    /// Each package's required peers that only a repair names
    /// ([`LockedPackage::repaired_peers`]), by canonical key, with their
    /// ranges. npm never sees them, so they are placed after everything it
    /// would place, and followed from then on (`repairs`).
    repair_ranges: BTreeMap<&'g str, BTreeMap<&'g str, Rc<aube_semver::Range>>>,
    repairs: bool,
    /// The edges Arborist leaves with a package they do not take, by node
    /// and name, and whether these are being placed.
    behind: Vec<(String, &'g str)>,
    correcting: bool,
    /// The copies and links placed below another of the same package, which
    /// a third version in between hides from what needs it.
    hidden: Vec<String>,
}

impl<'g> Placement<'g> {
    /// `seed` is what the existing file records, empty for a write from
    /// nothing; `held` the root's links and each member's link at the root,
    /// which keep their slots. `link_dirs` has the directory of each link by
    /// its canonical key, and `kind` an importer's edge's type.
    pub(super) fn new(
        graph: &'g LockfileGraph,
        canonical: &'g BTreeMap<String, &'g LockedPackage>,
        seed: Seed,
        held: BTreeMap<String, String>,
        link_dirs: &'g BTreeMap<String, String>,
        kind: impl Fn(&str, &DirectDep) -> Kind,
    ) -> Self {
        let importer_edges: BTreeMap<&str, Rc<[Edge]>> = graph
            .importers
            .iter()
            .filter(|(path, _)| inside_project(path))
            .map(|(path, deps)| {
                let mut edges: Vec<Edge> = deps
                    .iter()
                    .filter_map(|dep| {
                        let key = super::canonical_key_from_dep_path(&dep.dep_path);
                        let want = wanted(canonical, link_dirs, &key)?;
                        Some(Edge {
                            name: &dep.name,
                            need: Need {
                                want,
                                range: None,
                                can_miss: false,
                            },
                            kind: kind(path, dep),
                            unshipped: false,
                        })
                    })
                    .collect();
                edges.sort_by(|a, b| locale_compare(a.name, b.name));
                (path.as_str(), edges.into())
            })
            .collect();
        let importers = importer_edges
            .keys()
            .copied()
            .filter(|path| *path != ".")
            .collect();
        // Packages share most of their ranges, and parsing one costs more
        // than placing the edge.
        let mut parsed: FxMap<&str, Option<Rc<aube_semver::Range>>> = FxMap::default();
        let mut parse = |range: &'g str| {
            parsed
                .entry(range)
                .or_insert_with(|| aube_semver::Range::parse_loose(range).map(Rc::new))
                .clone()
        };
        // A peer the package also declares under `dependencies` or
        // `optionalDependencies` is an ordinary edge, which Arborist loads
        // over the peer edge. Without recorded declarations that cannot be
        // told, so every edge stays exact. (`optional_dependencies` is no
        // guide: it carries the optional peers the graph resolved too.) The
        // ranges are the manifest's, as npm reads them, not a repair's.
        let peer_ranges = canonical
            .iter()
            .filter(|(_, pkg)| pkg.declared_dependencies_known)
            .map(|(key, pkg)| {
                let ranges: BTreeMap<&str, Rc<aube_semver::Range>> = pkg
                    .manifest_peer_dependencies()
                    .filter(|(peer, _)| {
                        pkg.dependencies.contains_key(*peer)
                            && !pkg.declared_dependencies.contains_key(*peer)
                    })
                    .filter_map(|(peer, range)| Some((peer.as_str(), parse(range)?)))
                    .collect();
                (key.as_str(), ranges)
            })
            .filter(|(_, ranges)| !ranges.is_empty())
            .collect();
        let repair_ranges = canonical
            .iter()
            .map(|(key, pkg)| {
                let ranges: BTreeMap<&str, Rc<aube_semver::Range>> = pkg
                    .repaired_peers()
                    .filter(|(peer, _)| pkg.dependencies.contains_key(*peer))
                    .filter_map(|(peer, range)| Some((peer.as_str(), parse(range)?)))
                    .collect();
                (key.as_str(), ranges)
            })
            .filter(|(_, ranges)| !ranges.is_empty())
            .collect();
        let pinned = held.keys().cloned().collect();
        let root_links = held
            .iter()
            .filter(|(slot, target)| seed.links.get(*slot) != Some(*target))
            .map(|(slot, _)| slot.clone())
            .collect();
        let mut links = seed.links;
        links.extend(held);
        let mut placed = Placed::default();
        for (slot, key) in seed.placed {
            if let Some((key, _)) = canonical.get_key_value(&key) {
                placed.insert(slot, key);
            }
        }
        let bundled_names = canonical
            .values()
            .flat_map(|pkg| pkg.bundled_dependencies.iter().map(String::as_str))
            .collect();
        let mut placement = Self {
            canonical,
            npm_copies: graph.npm_copies(),
            placed,
            links,
            pointers: seed.pointers,
            link_dirs,
            importer_edges,
            package_edges: FxMap::default(),
            bundled_names,
            importers,
            consumers: FxMap::default(),
            peer_ranges,
            pinned,
            root_links,
            is_rewrite: seed.is_rewrite,
            dropped: seed.dropped,
            nested_peers: seed.nested_peers,
            given_back: None,
            left: BTreeSet::new(),
            peer_set: BTreeMap::new(),
            evicted: BTreeMap::new(),
            behind: Vec::new(),
            correcting: false,
            hidden: Vec::new(),
            repair_ranges,
            repairs: false,
        };
        // The root's slots of these names are for the links, whatever the file has there.
        for slot in placement.pinned.clone() {
            placement.drop_node(&slot);
        }
        placement.package_edges = canonical
            .iter()
            .map(|(key, pkg)| (key.as_str(), placement.edges_of(key, pkg)))
            .collect();
        placement.keep_copies();
        for (key, pkg) in canonical {
            if let Some(dir) = link_dirs.get(key)
                && matches!(pkg.local_source, Some(LocalSource::Directory(_)))
                && !dir.is_empty()
                && inside_project(dir)
                && !placement.importer_edges.contains_key(dir.as_str())
            {
                let edges = placement.package_edges[key.as_str()].clone();
                placement.importer_edges.insert(dir, edges);
                placement.importers.insert(dir);
            }
        }
        let locations: Vec<String> = placement
            .importer_edges
            .keys()
            .map(|path| location(path).to_string())
            .chain(placement.placed.keys.keys().cloned())
            .collect();
        for loc in locations {
            placement.index(&loc);
        }
        placement.take_out_nested_peers();
        placement
    }

    /// Take the required peers out of the packages that require them, where npm finds none
    /// ([`Self::edge_resolves_to`]), so that what found one there is asked again. One that
    /// another package takes as well stays, as npm writes such lockfiles itself.
    fn take_out_nested_peers(&mut self) {
        let nested = self.nested_peers().filter_map(|slot| {
            let (above, name) = holder(slot)?;
            let peer = (self.placed.get(above)?.to_string(), name.to_string());
            let is_shared = self.takers(slot).iter().any(|taker| taker != above);
            (!is_shared).then(|| (slot.clone(), peer))
        });
        for (slot, peer) in nested.collect::<Vec<_>>() {
            self.nested_peers.insert(peer);
            self.drop_node(&slot);
            self.links.remove(&slot);
            self.dropped.insert(slot);
        }
    }

    /// The packages, and the link records with what each resolves to, by
    /// install path.
    pub(super) fn into_parts(self) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let mut links = self.links;
        links.extend(self.pointers);
        let placed = self.placed.keys.into_iter();
        (
            placed
                .map(|(slot, (key, _))| (slot, key.to_string()))
                .collect(),
            links,
        )
    }

    /// Place what the root installs, then what the directories its links
    /// point at install, and those their links point at, until every
    /// importer is placed.
    pub(super) fn run(&mut self) {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue = Queue::default();
        queue.push(String::new());
        for slot in std::mem::take(&mut self.root_links) {
            // A project's own link to the same directory is redundant then.
            let name = holder(&slot).map(|it| it.1);
            let is_nested = |it: &&String| **it != slot && holder(it).map(|it| it.1) == name;
            let nested: Vec<String> = self.links.keys().filter(is_nested).cloned().collect();
            for link in nested {
                self.dedupe(&link);
            }
            self.queue_invalidated(&slot, "", &mut queue);
        }
        let rebound = self.rebound();
        let others = self.placed.iter().filter(|it| !rebound.contains(it.0));
        self.left = others.flat_map(|it| self.unmet(it.0, false)).collect();
        let mut known = self.left.clone();
        let mut reached: BTreeSet<String> = BTreeSet::new();
        self.queue_reached(String::new(), &mut reached, &mut queue, |loc| {
            !self.unmet(loc, true).is_empty()
        });
        let mut stragglers = false;
        loop {
            while let Some(loc) = queue.pop() {
                let directory = self.importers.contains(loc.as_str());
                if directory {
                    seen.insert(loc.clone());
                }
                for &Edge { name, .. } in self.edges(&loc).iter().filter(|it| !it.unshipped) {
                    // Placing an edge can take out the node itself.
                    let Some(need) = self.need(&loc, name) else {
                        continue;
                    };
                    if !need.is_met(self.canonical, self.edge_resolves_to(&loc, name).as_deref()) {
                        self.place(&loc, name, &need, &loc, &mut queue);
                    }
                }
                if directory {
                    let asks = |loc: &str| rebound.contains(loc);
                    self.queue_reached(loc, &mut reached, &mut queue, asks);
                } else {
                    reached.insert(loc);
                }
            }
            // Arborist's `#resolveLinks`: the directories the links point
            // at, once the queue drains, then any importer nothing links.
            let mut next: Vec<String> = self
                .links
                .values()
                .filter(|target| self.importers.contains(target.as_str()))
                .filter(|target| !seen.contains(*target))
                .cloned()
                .collect();
            if next.is_empty() && !stragglers {
                stragglers = true;
                next = self
                    .importers
                    .iter()
                    .filter(|importer| !seen.contains(**importer))
                    .map(|importer| importer.to_string())
                    .collect();
            }
            // Now something leads to what the file has behind a version that is gone, and to a
            // copy that has taken the place of one below it. And a package can have lost what
            // it had found. This ends, since a walk that queues something meets a new place or
            // a new finding, and there are finitely many.
            if next.is_empty() && std::mem::take(&mut self.placed.has_changed) {
                let mut now: BTreeSet<String> = BTreeSet::new();
                for from in std::iter::once(&"").chain(&self.importers) {
                    self.queue_reached(from.to_string(), &mut now, &mut queue, |loc| {
                        if !reached.contains(loc) {
                            return !self.unmet(loc, true).is_empty();
                        }
                        let before = known.len();
                        known.extend(self.unmet(loc, false));
                        known.len() > before
                    });
                }
                reached.append(&mut now);
                continue;
            }
            if next.is_empty() && !self.behind.is_empty() {
                self.correcting = true;
                for (loc, name) in std::mem::take(&mut self.behind) {
                    if let Some(need) = self.need(&loc, name)
                        && !self.valid(&loc, name)
                    {
                        self.place(&loc, name, &need, &loc, &mut queue);
                    }
                }
                continue;
            }
            if next.is_empty() {
                // What was in between may have gone since.
                for copy in std::mem::take(&mut self.hidden) {
                    self.dedupe(&copy);
                }
                if self.placed.has_changed {
                    continue;
                }
                if self.given_back.is_none() {
                    self.give_back_peers(&mut queue);
                } else if self.repairs || !self.start_repairs(&mut queue) {
                    break;
                }
                continue;
            }
            for target in next {
                queue.push(target);
            }
        }
    }

    /// The packages in reach of a project that find a version which a required peer refuses,
    /// though the resolve has bound that to one that it takes, each with where it finds the
    /// other. A peer that the resolve leaves alone goes with what its package finds, as in npm.
    /// A dependency that has no room counts as well.
    pub(super) fn refused(&self) -> BTreeMap<String, BTreeSet<String>> {
        let found = |loc: &str| -> BTreeSet<String> {
            let edges = self.edges(loc);
            let is_left = |name: &str| self.keeps(loc, name);
            let required = edges.iter().filter(|it| it.kind.peer && !it.kind.optional);
            let required = required.filter(|it| !is_left(it.name));
            let refuses = required.filter(|Edge { name, need, .. }| {
                let found = self.resolves_to(loc, name);
                need.admits(self.canonical, &need.want)
                    && found.is_some_and(|it| !need.accepts(self.canonical, Some(&it)))
            });
            let unmet = self.unmet(loc, false).into_iter();
            let unmet = unmet.filter(|it| !self.left.contains(it));
            let names = refuses.map(|it| it.name).chain(unmet.map(|it| it.1));
            let slots = names.map(|name| self.resolve(loc, name));
            slots.map(|it| it.unwrap_or(loc.to_string())).collect()
        };
        let (mut reached, mut refused) = (BTreeSet::new(), Queue::default());
        for from in std::iter::once(&"").chain(&self.importers) {
            self.queue_reached(from.to_string(), &mut reached, &mut refused, |loc| {
                !found(loc).is_empty()
            });
        }
        let refused = refused.queued.into_iter();
        refused.map(|loc| (loc.clone(), found(&loc))).collect()
    }

    /// Put back each peer that the file has below its package where the package finds no
    /// other copy in its range. `npm install --force` leaves it there as well.
    fn give_back_peers(&mut self, queue: &mut Queue) {
        self.given_back = Some(0);
        if self.nested_peers.is_empty() {
            return;
        }
        let mut without: Vec<(String, &'g str)> = Vec::new();
        for (loc, (key, _)) in &self.placed.keys {
            for peer in self.required_peers(loc) {
                let package = (key.to_string(), peer.to_string());
                let is_without = || {
                    // The file's own can have stayed below this copy of the package.
                    !self.valid(loc, peer) && self.held(&slot(loc, peer)).is_none()
                };
                if self.nested_peers.contains(&package) && is_without() {
                    without.push((loc.clone(), peer));
                }
            }
        }
        for (loc, name) in without {
            if self.present(&loc)
                && let Some(need) = self.need(&loc, name)
            {
                self.put(&loc, name, &need, &loc, queue);
                self.given_back = self.given_back.map(|peers| peers + 1);
            }
        }
    }

    /// Whether a package has its peer below it because it found no other copy.
    pub(super) fn has_given_back_peers(&self) -> bool {
        self.given_back.is_some_and(|peers| peers > 0)
    }

    /// The packages that the file has a required peer below, and the peer.
    pub(super) fn had_nested_peers(&self) -> &BTreeSet<(String, String)> {
        &self.nested_peers
    }

    /// How many packages do not get a peer that they require: with `every_project` of all
    /// that a project needs, else of those for which npm refuses a lockfile and stops when
    /// it installs (`ERESOLVE`). The root reaches these, and a project asks for them or for
    /// a package whose peer they are (`isMine`). npm leaves any other as it is.
    pub(super) fn lacking(&self, every_project: bool) -> usize {
        let lacks = |loc: &str| {
            let required = self.required_peers(loc);
            required.into_iter().any(|peer| !self.valid(loc, peer))
                && (every_project || self.is_mine(loc))
        };
        let (mut reached, mut lacking) = (BTreeSet::new(), Queue::default());
        let projects = self.importers.iter().filter(|_| every_project);
        for from in std::iter::once(&"").chain(projects) {
            self.queue_reached(from.to_string(), &mut reached, &mut lacking, lacks);
        }
        let packages = lacking.queued.iter().map(|loc| self.placed.get(loc));
        packages.collect::<BTreeSet<_>>().len()
    }

    /// Whether a project asks for the package at `loc`, or for one whose peer it is
    /// (`isMine`).
    fn is_mine(&self, loc: &str) -> bool {
        let mut entries = self.peer_entry_sets(loc);
        entries.any(|(from, ..)| self.is_top(&from))
    }

    /// Queue each package the directory `from` reaches by package edges that
    /// `asks` again, less those already `reached` from another. A package
    /// nothing reaches is left as it is, to be pruned.
    fn queue_reached(
        &self,
        from: String,
        reached: &mut BTreeSet<String>,
        queue: &mut Queue,
        mut asks: impl FnMut(&str) -> bool,
    ) {
        let mut stack = vec![from];
        while let Some(loc) = stack.pop() {
            for edge in self.edges(&loc).iter() {
                if let Some(slot) = self.resolve(&loc, edge.name)
                    && self.placed.contains_key(&slot)
                    && reached.insert(slot.clone())
                {
                    if asks(&slot) {
                        queue.push(slot.clone());
                    }
                    stack.push(slot);
                }
            }
        }
    }

    /// The packages of the existing file's tree with an edge the graph has
    /// since bound otherwise: what it found there is gone from the graph, or
    /// no copy of the package found there what the graph has for it. A peer that
    /// finds a version outside its range was unmet in the file already, and
    /// stays so (for one that the resolve has moved, see [`Self::refused`]).
    /// Arborist asks the packages the root reaches for every unmet
    /// edge, and no others, as the root's links have no edges of their own;
    /// what it updates it replaces where it sits, and asks what depends on
    /// that.
    fn rebound(&self) -> BTreeSet<String> {
        // Whether the package finds what it found in the file. Without some packages of that it can
        // come upon what the graph has by chance.
        let is_as_before = |loc: &str, name: &str| {
            let slot = self.resolve(loc, name);
            let recorded = resolve_nested_by(loc, name, |path| {
                self.dropped.contains(path) || slot.as_deref() == Some(path)
            });
            recorded == slot
        };
        let moved = |loc: &str, key: &str, edge: &Edge| {
            let found = self.edge_resolves_to(loc, edge.name);
            if edge.unshipped || edge.need.is_met(self.canonical, found.as_deref()) {
                return false;
            }
            let held_by_a_copy = || {
                holder(loc).is_some_and(|(_, name)| {
                    self.placed.copies(name).any(|copy| {
                        self.placed.get(copy) == Some(key)
                            && self.resolves_to(copy, edge.name).as_ref() == Some(&edge.need.want)
                            && is_as_before(copy, edge.name)
                    })
                })
            };
            !is_as_before(loc, edge.name) || edge.need.range.is_none() && !held_by_a_copy()
        };
        self.placed
            .iter()
            .filter(|(loc, key)| self.edges(loc).iter().any(|edge| moved(loc, key, edge)))
            .map(|(loc, _)| loc.clone())
            .collect()
    }

    /// The dependencies, and with `peers` those as well, for which the package at `loc` finds
    /// something that they don't take.
    fn unmet(&self, loc: &str, peers: bool) -> Vec<Finding<'g>> {
        let edges = self.edges(loc);
        let asked = edges
            .iter()
            .filter(|it| !it.unshipped && (peers || !it.kind.peer));
        let found = asked.map(|it| (it, self.edge_resolves_to(loc, it.name)));
        let unmet = found.filter(|(it, found)| !it.need.is_met(self.canonical, found.as_deref()));
        unmet
            .map(|(it, found)| (loc.to_string(), it.name, found))
            .collect()
    }

    /// Once npm's tree is placed, follow the peers only a repair names, as
    /// peer edges, and queue each package one of them leaves unmet. Placed
    /// last, a target takes no slot a package npm places would, and npm's
    /// tree stays as it is where none is missing. Whether any package has
    /// such a peer.
    fn start_repairs(&mut self, queue: &mut Queue) -> bool {
        if self.repair_ranges.is_empty() {
            return false;
        }
        self.repairs = true;
        for (key, ranges) in &self.repair_ranges {
            let peers = self.peer_ranges.entry(*key).or_default();
            for (peer, range) in ranges {
                peers.entry(*peer).or_insert_with(|| range.clone());
            }
        }
        let changed: Vec<(&str, Rc<[Edge]>)> = self
            .repair_ranges
            .keys()
            .filter_map(|key| Some((*key, self.edges_of(key, self.canonical.get(*key)?))))
            .collect();
        self.package_edges.extend(changed);
        self.keep_copies();
        let repaired: Vec<String> = self
            .placed
            .iter()
            .filter(|(_, key)| self.repair_ranges.contains_key(key))
            .map(|(loc, _)| loc.clone())
            .collect();
        for loc in repaired {
            self.index(&loc);
            if !self.unmet(&loc, true).is_empty() {
                queue.push(loc);
            }
        }
        true
    }

    /// Each package's and directory's flags, by install path, from the
    /// root and the `tops` (the members, which the root's workspace edges
    /// reach) down every edge (`calc-dep-flags.js`). `optional_peers` names
    /// those of a directory, for which the graph has no edge: nothing is
    /// placed for them, but what they find counts. A node left extraneous
    /// has none. Arborist then prunes those from a tree it loaded
    /// (`#idealTreePrune`), so what only an optional peer edge reaches still
    /// counts toward the flags of what it depends on; one built from nothing
    /// keeps them, flagged extraneous.
    pub(super) fn flags<'t>(
        &mut self,
        tops: impl IntoIterator<Item = &'t str>,
        optional_peers: impl Fn(&str) -> Vec<&'t str>,
    ) -> BTreeMap<String, Flags> {
        let flags = self.calc_flags(tops, optional_peers);
        if self.is_rewrite {
            let unreached: Vec<String> = self
                .placed
                .iter()
                .filter(|(slot, _)| !flags.contains_key(*slot))
                .map(|(slot, _)| slot.clone())
                .collect();
            for slot in unreached {
                self.placed.remove(&slot);
            }
            self.pointers.retain(|slot, _| flags.contains_key(slot));
            let pinned = &self.pinned;
            self.links
                .retain(|slot, _| flags.contains_key(slot) || pinned.contains(slot));
        }
        flags
    }

    /// [`Self::flags`], before the prune.
    fn calc_flags<'t>(
        &self,
        tops: impl IntoIterator<Item = &'t str>,
        optional_peers: impl Fn(&str) -> Vec<&'t str>,
    ) -> BTreeMap<String, Flags> {
        let mut flags: BTreeMap<String, Flags> = BTreeMap::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue: Vec<String> = std::iter::once("")
            .chain(tops)
            .map(str::to_string)
            .collect();
        for top in &queue {
            flags.insert(top.clone(), Flags::NONE);
        }
        let get = |flags: &BTreeMap<String, Flags>, loc: &str| {
            flags.get(loc).copied().unwrap_or(Flags::ALL)
        };
        while let Some(node) = queue.pop() {
            seen.insert(node.clone());
            let from = get(&flags, &node);
            // A link passes what it disproves on to what it points at.
            let target = self
                .links
                .get(&node)
                .or_else(|| self.pointers.get(&node))
                .cloned();
            if let Some(target) = target {
                let mut to = get(&flags, &target);
                let changed = to.unset_by_link(from);
                flags.insert(target.clone(), to);
                if changed || !seen.contains(&target) {
                    queue.push(target);
                }
                continue;
            }
            let edges = self.edges(&node);
            let edges = edges.iter().map(|edge| (edge.name, edge.kind));
            let kind = Kind {
                dev: false,
                optional: true,
                peer: true,
            };
            let peers = optional_peers(&node).into_iter().map(|name| (name, kind));
            for (name, kind) in edges.chain(peers) {
                let Some(slot) = self.resolve(&node, name) else {
                    continue;
                };
                let mut to = get(&flags, &slot);
                if to.unset_through(from, kind) {
                    flags.insert(slot.clone(), to);
                    queue.push(slot);
                }
            }
        }
        // `devOptional` only where neither of the other two holds.
        for flag in flags.values_mut() {
            if flag.dev || flag.optional {
                flag.dev_optional = false;
            }
        }
        flags.retain(|_, flag| !flag.extraneous);
        flags
    }

    /// The peers that only a repair names ([`LockedPackage::repaired_peers`]) and that are
    /// in the tree for nothing else, by the install path of the package that needs them.
    /// `npm install` takes a package that no entry asks for out of the lockfile, so its
    /// entry has to list these. One is left out if `npm ci` would refuse the lockfile for
    /// what it brings. `tops` as in [`Self::flags`].
    pub(super) fn repairs_alone<'t>(
        &self,
        tops: impl IntoIterator<Item = &'t str>,
    ) -> BTreeMap<String, Vec<String>> {
        let mut alone = BTreeMap::new();
        if self.repair_ranges.is_empty() {
            return alone;
        }
        let tops: Vec<&str> = std::iter::once("").chain(tops).collect();
        let asked_for = self.asked_for(&tops, false);
        let mut from_root: BTreeSet<String> = BTreeSet::new();
        self.queue_reached(String::new(), &mut from_root, &mut Queue::default(), |_| {
            false
        });
        let is_refused = |loc: &String| {
            !asked_for.contains(loc) && self.has_peer_out_of_range(loc) && self.is_mine(loc)
        };
        let refused: BTreeSet<String> = from_root.into_iter().filter(is_refused).collect();
        for loc in self.asked_for(&tops, true) {
            let key = self.placed.get(&loc);
            let Some(ranges) = key.and_then(|key| self.repair_ranges.get(key)) else {
                continue;
            };
            let is_alone = |peer: &&&str| {
                let slot = self.resolve(&loc, peer);
                let slot = slot.filter(|slot| !asked_for.contains(slot) && self.valid(&loc, peer));
                slot.is_some_and(|slot| self.asked_for(&[&slot], false).is_disjoint(&refused))
            };
            let peers = ranges.keys().filter(is_alone);
            let peers: Vec<String> = peers.map(|peer| peer.to_string()).collect();
            if !peers.is_empty() {
                alone.insert(loc, peers);
            }
        }
        alone
    }

    /// Everything that the packages and directories at `from` lead to, themselves included.
    /// An optional peer asks for nothing. The peers of repairs count `with_repairs` alone.
    fn asked_for(&self, from: &[&str], with_repairs: bool) -> BTreeSet<String> {
        let mut asked_for: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = from.iter().map(|loc| loc.to_string()).collect();
        while let Some(loc) = stack.pop() {
            if !asked_for.insert(loc.clone()) {
                continue;
            }
            if let Some(target) = self.links.get(&loc).or_else(|| self.pointers.get(&loc)) {
                stack.push(target.clone());
                continue;
            }
            let key = self.placed.get(&loc);
            for edge in self.edges(&loc).iter() {
                let counts = match key.is_some_and(|key| self.repaired(key, edge.name)) {
                    true => with_repairs,
                    false => !(edge.kind.peer && edge.kind.optional),
                };
                if counts {
                    stack.extend(self.resolve(&loc, edge.name));
                }
            }
        }
        asked_for
    }

    /// Whether a peer that the manifest of the package at `loc` requires isn't in range
    /// where the package finds it. The graph can have bound it so ([`Self::valid`]).
    fn has_peer_out_of_range(&self, loc: &str) -> bool {
        let key = self.placed.get(loc);
        let edges = self.edges(loc);
        let mut required = edges.iter().filter(|edge| {
            let is_repair = key.is_some_and(|key| self.repaired(key, edge.name));
            !edge.kind.optional && !is_repair
        });
        required.any(|edge| {
            let found = self.edge_resolves_to(loc, edge.name);
            let found = found.and_then(|found| self.canonical.get(found.as_ref()));
            let range = edge.need.range.as_ref();
            range
                .zip(found)
                .is_some_and(|(range, found)| !range.satisfies_str(&found.version))
        })
    }

    /// The packages a directory or package bundles, by install path: those
    /// its `bundleDependencies` names that it holds, and what they depend on
    /// that sits beside them (Arborist's `Node.getBundler`). `bundles` gives
    /// a directory's list; a package's is its own.
    pub(super) fn in_bundle(&self, bundles: impl Fn(&str) -> Vec<String>) -> BTreeSet<String> {
        // A package's own bundle is the copies its tarball ships, which
        // placement never puts anything in, so only a directory's bundle
        // can hold a package placed here.
        let bundles_of = |loc: &str| -> Vec<String> {
            match self.placed.get(loc).and_then(|key| self.canonical.get(key)) {
                Some(pkg) => pkg.bundled_dependencies.clone(),
                None => bundles(loc),
            }
        };
        let any = self
            .importer_edges
            .keys()
            .any(|path| !bundles(location(path)).is_empty());
        if !any {
            return BTreeSet::new();
        }
        let mut takers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let locations = self
            .importer_edges
            .keys()
            .map(|path| location(path).to_string())
            .chain(self.placed.keys.keys().cloned());
        for loc in locations {
            for edge in self.edges(&loc).iter() {
                if let Some(slot) = self.resolve(&loc, edge.name) {
                    takers.entry(slot).or_default().push(loc.clone());
                }
            }
        }
        self.placed
            .keys
            .keys()
            .filter(|slot| {
                let mut path = Vec::new();
                self.bundled_by(slot, &mut path, &takers, &bundles_of)
                    .is_some()
            })
            .cloned()
            .collect()
    }

    /// `Node.getBundler`: the directory or package whose bundle holds the
    /// package at `loc`. `path` is the walk so far, shared across the
    /// recursion as Arborist shares it.
    fn bundled_by(
        &self,
        loc: &str,
        path: &mut Vec<String>,
        takers: &BTreeMap<String, Vec<String>>,
        bundles_of: &impl Fn(&str) -> Vec<String>,
    ) -> Option<String> {
        if path.iter().any(|seen| seen == loc) {
            return None;
        }
        path.push(loc.to_string());
        let (above, name) = holder(loc)?;
        if let Some(bundler) = self.bundled_by(above, path, takers, bundles_of) {
            return Some(bundler);
        }
        if bundles_of(above).iter().any(|bundled| bundled == name) {
            return Some(above.to_string());
        }
        // What a bundled package depends on, deduped up to its bundler's
        // level, is bundled too.
        for from in takers.get(loc).into_iter().flatten() {
            if self.bundled_by(from, path, takers, bundles_of).as_deref() == Some(above) {
                return Some(above.to_string());
            }
        }
        None
    }

    /// `loc`'s edges in the order Arborist places them: by name.
    fn edges(&self, loc: &str) -> Rc<[Edge<'g>]> {
        self.edges_at(loc).cloned().unwrap_or_default()
    }

    fn edges_at(&self, loc: &str) -> Option<&Rc<[Edge<'g>]>> {
        self.importer_edges
            .get(importer_key(loc))
            .or_else(|| self.placed.edges.get(loc))
            .or_else(|| self.package_edges.get(self.placed.get(loc)?))
    }

    /// Whether the package at `loc` has what it found as `name` in the file.
    fn keeps(&self, loc: &str, name: &str) -> bool {
        let copy = self.npm_copies.get(loc);
        copy.is_some_and(|copy| {
            self.placed.get(loc) == Some(copy.package.as_str()) && copy.finds.contains_key(name)
        })
    }

    /// Give each copy the edges that [`LockfileGraph::npm_copies`] has for it.
    fn keep_copies(&mut self) {
        for (loc, copy) in self.npm_copies.iter() {
            if self.placed.get(loc) != Some(copy.package.as_str()) {
                continue;
            }
            let mut edges = self.package_edges[copy.package.as_str()].to_vec();
            for (name, found) in &copy.finds {
                let Some((found, _)) = self.canonical.get_key_value(found) else {
                    continue;
                };
                if let Some(edge) = edges.iter_mut().find(|edge| edge.name == name) {
                    edge.need.want = Cow::Borrowed(found.as_str());
                }
            }
            self.placed.edges.insert(loc.clone(), edges.into());
        }
    }

    /// What `loc`'s edge named `name` takes, as [`Self::edges`] has it.
    fn need(&self, loc: &str, name: &str) -> Option<Need<'g>> {
        let edge = self.edges_at(loc)?.iter().find(|edge| edge.name == name)?;
        Some(edge.need.clone())
    }

    /// The edges of the package `key` that placement follows, by name. It
    /// follows none npm does not link
    /// ([`crate::LockedPackage::manifest_links`]), and none to a copy that
    /// the package's own tarball ships: that holds its slot under the
    /// bundler, as [`Self::bundled`] says, and the writer puts it there.
    fn edges_of(&self, key: &str, pkg: &'g LockedPackage) -> Rc<[Edge<'g>]> {
        let ranges = self.peer_ranges.get(key);
        let mut edges: Vec<Edge> = pkg
            .dependencies
            .iter()
            .filter_map(|(name, value)| {
                let repaired = self.repaired(key, name);
                if pkg.lists_as_bundled(name) || !(pkg.manifest_links(name) || repaired) {
                    return None;
                }
                let want = super::canonical_child(self.canonical, name, value)?;
                let want = wanted(self.canonical, self.link_dirs, &want)?;
                // A peer the package also declares as a dependency is that,
                // as Arborist loads it over the peer edge.
                let peer = (pkg.declares_peer(name) || repaired)
                    && !pkg.declared_dependencies.contains_key(name);
                let optional = pkg.optional_dependencies.contains_key(name)
                    || peer
                        && pkg
                            .manifest_peer_dependencies_meta()
                            .get(name)
                            .is_some_and(|meta| meta.optional);
                Some(Edge {
                    name,
                    need: Need {
                        want,
                        range: ranges.and_then(|ranges| ranges.get(name.as_str())).cloned(),
                        can_miss: peer && optional,
                    },
                    kind: Kind {
                        dev: false,
                        optional,
                        peer,
                    },
                    unshipped: false,
                })
            })
            .collect();
        // A fresh resolve has no edge for what a package lists as bundled, so these come
        // from what it declares.
        let listed = pkg.bundled_dependencies.iter();
        edges.extend(listed.filter(|name| !pkg.ships(name)).filter_map(|name| {
            let range = pkg.declared_dependencies.get(name)?;
            Some(Edge {
                name,
                need: Need {
                    want: Cow::Owned(format!("{name}@")),
                    range: aube_semver::Range::parse_loose(range).map(Rc::new),
                    can_miss: false,
                },
                kind: Kind {
                    dev: false,
                    optional: pkg.declared_optional.contains(name),
                    peer: false,
                },
                unshipped: true,
            })
        }));
        edges.sort_by(|a, b| locale_compare(a.name, b.name));
        edges.into()
    }

    /// Whether the package `key`'s edge named `name` is to a peer only a
    /// repair names, once placement follows those.
    fn repaired(&self, key: &str, name: &str) -> bool {
        self.repairs
            && self
                .repair_ranges
                .get(key)
                .is_some_and(|ranges| ranges.contains_key(name))
    }

    fn index(&mut self, loc: &str) {
        for edge in self.edges(loc).iter() {
            self.consumers
                .entry(edge.name)
                .or_default()
                .insert(loc.to_string());
        }
    }

    fn held(&self, slot: &str) -> Option<Cow<'g, str>> {
        self.placed
            .get(slot)
            .map(Cow::Borrowed)
            .or_else(|| Some(Cow::Owned(link_value(self.links.get(slot)?))))
            .or_else(|| self.placed.get(self.pointers.get(slot)?).map(Cow::Borrowed))
            .or_else(|| self.bundled(slot).map(Cow::Owned))
    }

    /// What a bundler's tarball holds at `slot`, which nothing else can take.
    fn bundled(&self, slot: &str) -> Option<String> {
        let (pkg, name) = self.bundler(slot).filter(|(pkg, name)| pkg.ships(name))?;
        let shipped = pkg.dependencies.get(name);
        Some(
            shipped
                .and_then(|value| super::canonical_child(self.canonical, name, value))
                .unwrap_or_else(|| format!("bundled:{slot}")),
        )
    }

    /// The package that lists what belongs at `slot` as bundled, and the name of that.
    /// Nothing else goes there, even where the tarball lacks it: npm takes a copy that
    /// its lockfile has there for the tarball's, and doesn't install it.
    fn bundler<'s>(&self, slot: &'s str) -> Option<(&'g LockedPackage, &'s str)> {
        let (bundler, name) = split_last_node_modules(slot)?;
        if !self.bundled_names.contains(name) {
            return None;
        }
        let pkg = *self.canonical.get(self.placed.get(bundler)?)?;
        pkg.bundled_dependencies
            .iter()
            .any(|bundled| bundled == name)
            .then_some((pkg, name))
    }

    /// The slot `name` resolves to from `loc` by Node's upward walk.
    fn resolve(&self, loc: &str, name: &str) -> Option<String> {
        let bundled = self.bundled_names.contains(name);
        let copies = self.placed.copies.get(name);
        resolve_nested_by(loc, name, |path| {
            copies.is_some_and(|copies| copies.contains(path))
                || self.links.contains_key(path)
                || self.pointers.contains_key(path)
                || bundled && self.bundled(path).is_some()
        })
    }

    fn resolves_to(&self, loc: &str, name: &str) -> Option<Cow<'g, str>> {
        self.resolve(loc, name).and_then(|slot| self.held(&slot))
    }

    /// Whether `loc`'s edge named `name` is a peer edge of a package.
    fn peer_edge(&self, loc: &str, name: &str) -> bool {
        self.placed
            .get(loc)
            .and_then(|key| self.peer_ranges.get(key))
            .is_some_and(|ranges| ranges.contains_key(name))
    }

    /// The install paths of the peers in the `node_modules` of a package that requires them.
    fn nested_peers(&self) -> impl Iterator<Item = &String> {
        let slots = self.placed.keys.keys();
        let slots = slots.chain(self.links.keys());
        let slots = slots.chain(self.pointers.keys());
        slots.filter(|slot| {
            holder(slot).is_some_and(|(above, name)| {
                self.peer_edge(above, name) && self.required_peers(above).contains(&name)
            })
        })
    }

    /// The peers that the package at `loc` requires.
    fn required_peers(&self, loc: &str) -> Vec<&'g str> {
        let edges = self.edges(loc);
        let required = edges.iter().filter(|it| it.kind.peer && !it.kind.optional);
        required.map(|edge| edge.name).collect()
    }

    /// What `loc`'s edge named `name` takes from where it resolves. A peer
    /// edge that finds a package in its dependent's own `node_modules` takes
    /// nothing there, as Arborist counts it (`PEER LOCAL`): a peer sits
    /// beside its dependent or above it. The edge still reaches that
    /// package, as Arborist's edge does, for what reaches what.
    fn edge_resolves_to(&self, loc: &str, name: &str) -> Option<Cow<'g, str>> {
        let slot = self.resolve(loc, name)?;
        if self.peer_edge(loc, name) && holder(&slot).is_some_and(|(above, _)| above == loc) {
            return None;
        }
        self.held(&slot)
    }

    /// The deepest node from `from` up where a package named `name` may go:
    /// never in a package with a peer edge of that name
    /// (`deepest-nesting-target.js`).
    fn nesting_target<'l>(&self, from: &'l str, name: &str) -> Option<&'l str>
    where
        'g: 'l,
    {
        std::iter::successors(Some(from), |at| self.parent(at)).find(|at| !self.peer_edge(at, name))
    }

    /// The node `loc` resolves through after its own `node_modules`: the
    /// package or directory holding it, else the nearest importer above it,
    /// else the root.
    fn parent<'l>(&self, loc: &'l str) -> Option<&'l str>
    where
        'g: 'l,
    {
        if loc.is_empty() {
            return None;
        }
        if let Some((above, _)) = holder(loc) {
            return Some(above);
        }
        let importers = self.importers.iter().copied();
        Some(
            importers
                .filter(|importer| loc != *importer && descends(loc, importer))
                .max_by_key(|importer| importer.len())
                .unwrap_or_default(),
        )
    }

    /// Whether placing `need.want` as `name` at `target` keeps every edge
    /// that resolves through it taking what it resolves to, for an edge of
    /// `from`, where it is placed yet, in a placement `entry` started: the
    /// node whose edge placed the package, or whose edge placed the package
    /// whose peer this is.
    fn verdict(
        &self,
        target: &str,
        name: &str,
        need: &Need,
        entry: &str,
        from: Option<&str>,
    ) -> Verdict {
        let want = &*need.want;
        let slot = slot(target, name);
        if let Some(held) = self.held(&slot) {
            return if need.accepts(self.canonical, Some(&held)) {
                Verdict::Keep
            } else if !self.taken_out_before(&slot)
                && self.replaces(target, &slot, need, entry, from, &held)
            {
                Verdict::Replace
            } else {
                Verdict::Conflict
            };
        }
        if self.bundler(&slot).is_some() {
            return Verdict::Conflict;
        }
        // What `target` depends on itself comes first, also for a peer of what it brings.
        if self
            .need(target, name)
            .is_some_and(|own| !own.accepts(self.canonical, Some(want)))
        {
            return Verdict::Conflict;
        }
        if target == entry {
            return Verdict::Ok;
        }
        let Some(current) = self.resolve(target, name) else {
            return Verdict::Ok;
        };
        let held = self.held(&current);
        if held.as_deref() == Some(want) {
            return Verdict::Ok;
        }
        let shadowed = self.consumers_within(target, name).any(|consumer| {
            self.need(consumer, name).is_some_and(|theirs| {
                !theirs.accepts(self.canonical, Some(want))
                    && theirs.accepts(self.canonical, held.as_deref())
            }) && self.resolve(consumer, name).as_ref() == Some(&current)
        });
        if shadowed {
            Verdict::Conflict
        } else {
            Verdict::Ok
        }
    }

    /// Whether a replacement already took the package at `slot` out of it.
    fn taken_out_before(&self, slot: &str) -> bool {
        self.placed
            .get(slot)
            .is_some_and(|key| self.evicted.get(slot).is_some_and(|out| out.contains(key)))
    }

    /// What `entry` depends on itself under the name of a peer that doesn't take it. In the
    /// peer set that `entry` brings, this has the peer's place (`#loadPeerSet`): the package
    /// goes up as if its peer took it, and asks for its peer from there.
    fn own_over(&self, entry: &str, peer: &Edge<'g>) -> Option<Need<'g>> {
        let own = self.need(entry, peer.name)?;
        (!peer.need.accepts(self.canonical, Some(&own.want))).then_some(own)
    }

    /// The peer edges of the package `key`, with what each takes, in the
    /// order Arborist places them with it: the required ones, then the
    /// optional ones (`Node._loadDeps`), each by name, since the graph does
    /// not keep the manifest's order. A required peer placed first can take
    /// a slot an optional one's dependencies would otherwise shadow.
    fn peer_needs(&self, key: &str) -> Vec<Edge<'g>> {
        let edges = self.package_edges.get(key).into_iter();
        let mut peers: Vec<Edge> = edges
            .flat_map(|edges| edges.iter())
            .filter(|edge| edge.need.range.is_some() && !edge.unshipped)
            .cloned()
            .collect();
        if peers.len() > 1
            && let Some(pkg) = self.canonical.get(key)
        {
            peers.sort_by_key(|edge| {
                pkg.peer_dependencies_meta
                    .get(edge.name)
                    .is_some_and(|meta| meta.optional)
            });
        }
        peers
    }

    /// Whether the peers `want` resolves, and theirs, can sit beside it,
    /// placed at `target`, as Arborist requires of a package it places
    /// there (`canPlacePeers`): each resolves from `target` to what it takes
    /// already, or could be placed there for it. `seen` holds the peer set
    /// checked so far.
    fn peers_fit(&self, target: &str, want: &str, entry: &str, seen: &mut Vec<String>) -> bool {
        if seen.iter().any(|key| key == want) {
            return true;
        }
        seen.push(want.to_string());
        self.peer_needs(want).iter().all(|edge| {
            let peer = edge.name;
            let own = self.own_over(entry, edge);
            let found = self.resolves_to(target, peer);
            let is_met = |need: &Need| need.is_met(self.canonical, found.as_deref());
            if is_met(&edge.need) || own.as_ref().is_some_and(is_met) {
                return true;
            }
            let need = own.as_ref().unwrap_or(&edge.need);
            let Some(at) = self.nesting_target(target, peer) else {
                return false;
            };
            match self.verdict(at, peer, need, entry, None) {
                Verdict::Keep => true,
                Verdict::Ok | Verdict::Replace => self.peers_fit(at, &need.want, entry, seen),
                Verdict::Conflict => false,
            }
        })
    }

    /// Place what `need` wants as `name`, for an edge of `from`, with the
    /// peers it brings (`place-dep.js`). `entry` is the node whose edge
    /// started the placement: `from` itself, or for a peer placed with its
    /// dependent, what placed the dependent.
    fn place(
        &mut self,
        from: &str,
        name: &'g str,
        need: &Need<'g>,
        entry: &str,
        queue: &mut Queue,
    ) {
        if from == entry {
            self.peer_set = self.peer_closure(name, &need.want, entry);
        }
        // The highest target where the package and its peers fit, else, as
        // Arborist settles a peer conflict it is not strict about, the
        // highest where the package alone does. A package with a peer edge
        // of the name is passed over: its peer sits beside it or above.
        // `keep` is whether the target chosen holds a copy the edge takes,
        // `beside` the one that was chosen below it.
        let (mut chosen, mut alone, mut beside) = (None, None, None);
        let mut keep = false;
        let mut target = self.nesting_target(from, name);
        while let Some(at) = target {
            if self.peer_edge(at, name) {
                target = self.parent(at);
                continue;
            }
            match self.verdict(at, name, need, entry, Some(from)) {
                Verdict::Conflict => break,
                Verdict::Keep => {
                    if !keep {
                        beside = chosen.or(alone);
                    }
                    (chosen, keep) = (Some(at), true);
                }
                Verdict::Ok | Verdict::Replace => {
                    alone = Some(at);
                    if !self.peers_fit(at, &need.want, entry, &mut Vec::new()) {
                        break;
                    }
                    (chosen, keep) = (Some(at), false);
                }
            }
            target = self.parent(at);
        }
        let Some(mut at) = chosen.or(alone) else {
            return;
        };
        if keep {
            // Arborist stops here, once it has pruned what is redundant
            // below. That can take the copy too, since nothing resolves to
            // it yet, or another version still hides it from `from`: a peer
            // then stays unmet, as here.
            self.dedupe_within(at);
            if !self.present(from) || self.valid(from, name) {
                return;
            }
            let gone = self.held(&slot(at, name)).is_none();
            if self.peer_edge(from, name) && !gone {
                return;
            }
            if !self.correcting {
                self.behind.push((from.to_string(), name));
                return;
            }
            if gone {
                return self.place(from, name, need, entry, queue);
            }
            let Some(below) = beside else {
                return;
            };
            at = below;
        }
        let mut last = at;
        let mut placed: Vec<String> = self.put(from, name, need, at, queue).into_iter().collect();
        // A nested copy that could not go still shadows the one placed
        // above: the edge takes a copy in its own `node_modules`. A peer
        // never goes there, and a node the placement's dedupe dropped takes
        // nothing.
        if at != from
            && self.present(from)
            && !self.peer_edge(from, name)
            && !self.valid(from, name)
        {
            if !self.correcting {
                self.behind.push((from.to_string(), name));
            } else if matches!(
                self.verdict(from, name, need, entry, Some(from)),
                Verdict::Ok | Verdict::Replace
            ) {
                placed.extend(self.put(from, name, need, from, queue));
                (last, keep) = (from, true);
            }
        }
        if keep {
            self.hidden.push(slot(last, name));
        }
        // Its peers go with it, so a package placed after it cannot take
        // the slots they need.
        for slot in placed {
            let Some(key) = self.placed.get(&slot) else {
                continue;
            };
            for edge in self.peer_needs(key) {
                let found = self.edge_resolves_to(&slot, edge.name);
                if self.present(&slot)
                    && self.own_over(entry, &edge).is_none()
                    && !edge.need.is_met(self.canonical, found.as_deref())
                {
                    self.place(&slot, edge.name, &edge.need, entry, queue);
                }
            }
        }
    }

    /// Whether `loc` is the root, a directory, or a package still placed.
    fn present(&self, loc: &str) -> bool {
        self.is_top(loc) || self.placed.contains_key(loc)
    }

    /// Put what `need` wants as `name` at `at`, for an edge of `from`; the
    /// slot, where that is a package.
    fn put(
        &mut self,
        from: &str,
        name: &str,
        need: &Need,
        at: &str,
        queue: &mut Queue,
    ) -> Option<String> {
        let want = &*need.want;
        let slot = slot(at, name);
        // A package that would go below a copy of itself links to that copy,
        // as Arborist ends a loop of conflicting versions (`a1 -> b1 -> a2 ->
        // b2 -> a1`) that would otherwise nest forever. So no package sits
        // below itself, no install path is deeper than there are packages,
        // and every placement fills a slot nothing it replaces comes back
        // to: placing ends. The depth bound only guards that reasoning.
        let copy_above = std::iter::successors(Some(at), |p| self.parent(p))
            .find(|p| self.placed.get(p) == Some(want))
            .map(str::to_string);
        if depth(&slot) > self.canonical.len() + 1 {
            return None;
        }
        // What it replaces goes. A package keeps what it holds for the one
        // replacing it, as Arborist's `Node.replace` does; a link holds
        // nothing.
        self.links.remove(&slot);
        self.pointers.remove(&slot);
        let package = want.strip_prefix("link:").is_none() && copy_above.is_none();
        let displaced = if package && self.placed.contains_key(&slot) {
            self.displaced_peer_sets(at, &slot, need)
        } else {
            Vec::new()
        };
        let old = self.placed.remove(&slot);
        if let Some(old) = old {
            let first = self.evicted.entry(slot.clone()).or_default().insert(old);
            debug_assert!(first, "a replacement took {old} out of {slot} twice");
            self.drop_links_to(&slot, queue);
            if !package {
                self.remove_below(&slot);
            }
        }
        if let Some(target) = want.strip_prefix("link:") {
            self.links.insert(slot.clone(), target.to_string());
        } else if let Some(copy) = copy_above {
            self.pointers.insert(slot.clone(), copy);
        } else if let Some((key, _)) = self.canonical.get_key_value(want) {
            self.placed.insert(slot.clone(), key);
            self.index(&slot);
            queue.push(slot.clone());
            if let Some(old) = old {
                self.prune_for_replacement(&slot, old);
            }
            // A peer set the replacement leaves without its peer goes, and
            // what resolved to it is placed again, deeper.
            let again: Vec<String> = displaced.iter().flat_map(|dep| self.takers(dep)).collect();
            for dep in &displaced {
                self.drop_node(dep);
            }
            for node in again {
                if self.present(&node) {
                    queue.push(node);
                }
            }
            self.dedupe_below(at, name, &slot);
        }
        self.queue_invalidated(&slot, from, queue);
        package.then_some(slot)
    }

    /// Queue each node but `from` whose edge resolves to `slot` without
    /// taking what it holds, visited or not, whose own placement then nests
    /// what it wants, as Arborist re-queues the dependents a placement
    /// invalidates when it saves a lockfile (npm/cli#8726).
    fn queue_invalidated(&self, slot: &str, from: &str, queue: &mut Queue) {
        let (Some((_, name)), Some(held)) = (holder(slot), self.held(slot)) else {
            return;
        };
        for taker in self.takers(slot) {
            if taker != from
                && self
                    .need(&taker, name)
                    .is_some_and(|theirs| !theirs.accepts(self.canonical, Some(&held)))
            {
                queue.push(taker);
            }
        }
    }

    /// What `replaceOldDep` prunes when what `need` wants replaces the
    /// package at `slot`, in `at`: each peer set entered below an importer
    /// that a package beside it, whose peer edge the new one fails, belongs
    /// to, with what only that set reaches. Arborist leaves a set an importer
    /// enters, which then has its peer unmet.
    fn displaced_peer_sets(&self, at: &str, slot: &str, need: &Need) -> Vec<String> {
        let Some((_, name)) = holder(slot) else {
            return Vec::new();
        };
        let mut doomed: Vec<String> = Vec::new();
        for taker in self.takers(slot) {
            let beside = holder(&taker).is_some_and(|(above, _)| above == at);
            if !beside
                || !self.peer_edge(&taker, name)
                || self
                    .need(&taker, name)
                    .is_some_and(|theirs| theirs.accepts(self.canonical, Some(&need.want)))
            {
                continue;
            }
            for (from, entered, _) in self.peer_entry_sets(&taker) {
                if self.is_top(&from) {
                    continue;
                }
                let set = self.only_needed_through(vec![entered.clone()], false, |_, dep| {
                    dep != entered && dep != slot
                });
                for dep in set {
                    if !doomed.contains(&dep) {
                        doomed.push(dep);
                    }
                }
            }
        }
        doomed
    }

    /// Drop what only the package `old` that the one at `slot` replaced
    /// needed, and what an edge of the new one finds and does not take, where
    /// nothing else takes it (`pruneForReplacement`): that frees the slot for
    /// what the new one wants. The new one stays, though Arborist drops it
    /// too where `old`'s dependencies lead back to it round a cycle.
    fn prune_for_replacement(&mut self, slot: &str, old: &str) {
        let edges: BTreeSet<&str> = self.edges(slot).iter().map(|edge| edge.name).collect();
        let mut invalid: Vec<String> = edges
            .iter()
            .filter(|name| !self.valid(slot, name))
            .filter_map(|name| self.resolve(slot, name))
            .filter(|to| self.placed.contains_key(to) || self.pointers.contains_key(to))
            .collect();
        let gone: Vec<String> = self
            .canonical
            .get(old)
            .into_iter()
            .flat_map(|pkg| {
                pkg.dependencies
                    .keys()
                    .filter(|name| pkg.manifest_links(name) || self.repaired(old, name))
            })
            .filter(|name| !edges.contains(name.as_str()))
            .filter_map(|name| self.resolve(slot, name))
            .filter(|to| self.placed.contains_key(to) || self.pointers.contains_key(to))
            .collect();
        for to in gone {
            invalid.extend(
                self.only_needed_through(vec![to.clone()], true, |_, dep| {
                    *dep != to && dep != slot
                }),
            );
        }
        let doomed =
            self.only_needed_through(invalid, true, |from, dep| from != slot && dep != slot);
        for dep in doomed {
            self.drop_node(&dep);
        }
    }

    /// Arborist's `gatherDepSet`: the packages and cycle links `set` reaches
    /// by edges that `follows` (with the one they come from and go to), less
    /// each one such an edge from outside them also takes. With
    /// `valid_only`, an edge counts only where it resolves to what it takes.
    /// A cycle link has no edges of its own, as Arborist's `Link` has none.
    fn only_needed_through(
        &self,
        set: Vec<String>,
        valid_only: bool,
        follows: impl Fn(&str, &str) -> bool,
    ) -> Vec<String> {
        let deps = self.reached(set, valid_only, &follows);
        let mut seen: FxSet<String> = deps.iter().cloned().collect();
        // Each that goes can leave another with a taker outside, so this
        // passes over them until none goes, looking up what takes each once.
        let mut deps: Vec<(String, Vec<String>)> = deps
            .into_iter()
            .map(|dep| {
                let takers = self.takers(&dep);
                (dep, takers)
            })
            .collect();
        loop {
            let before = deps.len();
            deps.retain(|(dep, takers)| {
                let kept = holder(dep).is_some_and(|(_, name)| {
                    !takers.iter().any(|from| {
                        !seen.contains(from)
                            && (!valid_only || self.valid(from, name))
                            && follows(from, dep)
                    })
                });
                if !kept {
                    seen.remove(dep);
                }
                kept
            });
            if deps.len() == before {
                return deps.into_iter().map(|(dep, _)| dep).collect();
            }
        }
    }

    /// What [`Self::only_needed_through`] starts from: `set` and all it
    /// reaches, in the order met.
    fn reached(
        &self,
        set: Vec<String>,
        valid_only: bool,
        follows: impl Fn(&str, &str) -> bool,
    ) -> Vec<String> {
        let mut deps: Vec<String> = Vec::new();
        let mut seen: FxSet<String> = FxSet::default();
        for dep in set {
            if seen.insert(dep.clone()) {
                deps.push(dep);
            }
        }
        let mut i = 0;
        while i < deps.len() {
            let node = deps[i].clone();
            i += 1;
            for edge in self.edges(&node).iter() {
                if let Some(to) = self.resolve(&node, edge.name)
                    && !seen.contains(&to)
                    && (self.placed.contains_key(&to) || self.pointers.contains_key(&to))
                    && (!valid_only || self.valid(&node, edge.name))
                    && follows(&node, &to)
                {
                    seen.insert(to.clone());
                    deps.push(to);
                }
            }
        }
        deps
    }

    /// Whether `loc`'s edge named `name` resolves to what it takes.
    fn valid(&self, loc: &str, name: &str) -> bool {
        self.need(loc, name).is_some_and(|need| {
            need.is_met(self.canonical, self.edge_resolves_to(loc, name).as_deref())
        })
    }

    /// Whether what `need` wants replaces what holds `slot` at `target`, for
    /// an edge of `from` in a placement `entry` started
    /// (`checkCanPlaceCurrent`): a newer version, or for a peer any, that
    /// every other edge resolving to the old one takes; else, at the deepest
    /// place it can go, a package or link of the name that an edge's own
    /// `node_modules` needs, or one whose peer sets give way.
    fn replaces(
        &self,
        target: &str,
        slot: &str,
        need: &Need,
        entry: &str,
        from: Option<&str>,
        held: &str,
    ) -> bool {
        if self.pinned.contains(slot) || self.bundler(slot).is_some() {
            return false;
        }
        let Some((_, name)) = holder(slot) else {
            return false;
        };
        let newer = self.compare(&need.want, held).is_some_and(Ordering::is_ge);
        // Arborist places peers preferring to dedupe, so an older one
        // replaces too.
        let peer = from.is_none_or(|from| self.peer_edge(from, name));
        if (newer || peer) && self.can_replace(slot, &need.want, false) {
            return true;
        }
        if self.nesting_target(entry, name) != Some(target) {
            return false;
        }
        (target == entry && need.range.is_none()) || self.peer_sets_give_way(target, slot)
    }

    /// How the versions of the packages `one` and `other` compare, by
    /// canonical key; none for a link.
    fn compare(&self, one: &str, other: &str) -> Option<Ordering> {
        let version = |key: &str| {
            let pkg = self.canonical.get(key)?;
            aube_semver::Version::parse_loose(&pkg.version)
        };
        version(one)?.partial_cmp(&version(other)?)
    }

    /// `Node.canReplaceWith`: whether every edge resolving to the package at
    /// `slot` takes `with`, but those of what only it reaches. With `in_set`,
    /// a peer edge from beside it of a package the peer set being placed
    /// replaces too does not count.
    fn can_replace(&self, slot: &str, with: &str, in_set: bool) -> bool {
        let Some((above, name)) = holder(slot) else {
            return false;
        };
        let mut refusing: Vec<&String> = Vec::new();
        for taker in self.consumers_within(above, name) {
            let refuses = self
                .need(taker, name)
                .is_some_and(|theirs| !theirs.accepts(self.canonical, Some(with)));
            if !refuses || self.resolve(taker, name).as_deref() != Some(slot) {
                continue;
            }
            let replaced = in_set
                && self.peer_edge(taker, name)
                && holder(taker).is_some_and(|(beside, taker_name)| {
                    beside == above && self.peer_set.contains_key(taker_name)
                });
            if replaced {
                continue;
            }
            // Only a package can be one that nothing but this one reaches,
            // and one without edges reaches none.
            if self.is_top(taker) || self.edges(slot).is_empty() {
                return false;
            }
            refusing.push(taker);
        }
        if refusing.is_empty() {
            return true;
        }
        // Every way up from each must end here. Most lead to an importer
        // within a few steps, long before all this one reaches is known.
        let mut up: FxSet<String> = FxSet::default();
        let mut walk: Vec<String> = refusing.into_iter().cloned().collect();
        while let Some(node) = walk.pop() {
            if node == slot || up.contains(&node) {
                continue;
            }
            let Some((_, name)) = holder(&node) else {
                return false;
            };
            for taker in self.takers(&node) {
                if self.valid(&taker, name) {
                    if self.is_top(&taker) {
                        return false;
                    }
                    walk.push(taker);
                }
            }
            up.insert(node);
        }
        // A way up can also end at a package nothing needs any more.
        let reached = self.reached(vec![slot.to_string()], true, |_, dep| dep != slot);
        up.iter().all(|node| reached.contains(node))
    }

    /// The peer set placement starts from `entry`'s edge named `name` that takes
    /// `want`: it and, by name, every peer it brings.
    fn peer_closure(
        &self,
        name: &'g str,
        want: &Cow<'g, str>,
        entry: &str,
    ) -> BTreeMap<&'g str, Cow<'g, str>> {
        let mut set = BTreeMap::from([(name, want.clone())]);
        let mut stack = vec![want.clone()];
        while let Some(key) = stack.pop() {
            for edge in self.peer_needs(&key) {
                let want = self.own_over(entry, &edge).unwrap_or(edge.need).want;
                if let std::collections::btree_map::Entry::Vacant(slot) = set.entry(edge.name) {
                    slot.insert(want.clone());
                    stack.push(want);
                }
            }
        }
        set
    }

    /// Arborist's `peerEntrySets`: each edge entering a peer set the package
    /// at `slot` belongs to, one that is not a peer edge or comes from an
    /// importer, as the node it comes from, the package it enters at, and
    /// the set from there. One by one, as hundreds of packages can share a
    /// peer and the first edge often settles what is asked.
    fn peer_entry_sets(&self, slot: &str) -> impl Iterator<Item = (String, String, Vec<String>)> {
        let peers_out = move |node: &str| -> Vec<String> {
            self.edges(node)
                .iter()
                .filter(|edge| self.peer_edge(node, edge.name) && self.valid(node, edge.name))
                .filter_map(|edge| self.resolve(node, edge.name))
                .filter(|to| self.placed.contains_key(to))
                .collect()
        };
        let mut union = vec![slot.to_string()];
        let mut done: usize = 0;
        let members = std::iter::from_fn(move || {
            let last = done.checked_sub(1).map(|last| union[last].clone());
            if let Some(node) = last
                && let Some((_, name)) = holder(&node)
            {
                let peers_in = self
                    .takers(&node)
                    .into_iter()
                    .filter(|from| self.peer_edge(from, name) && self.valid(from, name));
                for next in peers_out(&node).into_iter().chain(peers_in) {
                    if !union.contains(&next) {
                        union.push(next);
                    }
                }
            }
            let node = union.get(done)?.clone();
            done += 1;
            Some(node)
        });
        members.flat_map(move |peer| {
            let mut entries = Vec::new();
            let Some((_, name)) = holder(&peer) else {
                return entries;
            };
            let mut from = self.takers(&peer);
            from.retain(|from| {
                self.valid(from, name) && (!self.peer_edge(from, name) || self.is_top(from))
            });
            if from.is_empty() {
                return entries;
            }
            let mut set = vec![peer.clone()];
            let mut i = 0;
            while i < set.len() {
                for next in peers_out(&set[i]) {
                    if !set.contains(&next) {
                        set.push(next);
                    }
                }
                i += 1;
            }
            if set.iter().any(|node| node == slot) {
                entries.extend(
                    from.into_iter()
                        .map(|from| (from, peer.clone(), set.clone())),
                );
            }
            entries
        })
    }

    /// Whether each peer set holding the package at `slot` gives way to the
    /// one being placed at `target`, the deepest place it can go: the
    /// package it enters at is one the new set replaces, or one whose peers
    /// all take what the new set brings, or the whole set could sit deeper,
    /// below the node whose edge enters it.
    fn peer_sets_give_way(&self, target: &str, slot: &str) -> bool {
        self.peer_entry_sets(slot).all(|(from, entered, sub)| {
            let Some((_, name)) = holder(&entered) else {
                return true;
            };
            let gives_way = match self.peer_set.get(name) {
                Some(rep) => self.can_replace(&entered, rep, true),
                None => self.clobbers(&entered),
            };
            gives_way
                || sub.iter().all(|peer| {
                    holder(peer).is_some_and(|(_, peer_name)| {
                        self.nesting_target(&from, peer_name)
                            .is_some_and(|deep| !descends(target, deep))
                    })
                })
        })
    }

    /// Whether the peers reached from the package at `entered`, where the
    /// set being placed has none of its name, take what that set brings for
    /// each name it has.
    fn clobbers(&self, entered: &str) -> bool {
        let mut walk = vec![entered.to_string()];
        let mut i = 0;
        while i < walk.len() {
            let node = walk[i].clone();
            i += 1;
            for &Edge { name, ref need, .. } in self.edges(&node).iter() {
                if !self.peer_edge(&node, name) || !self.valid(&node, name) {
                    continue;
                }
                match self.peer_set.get(name) {
                    Some(rep) => {
                        if !need.accepts(self.canonical, Some(rep)) {
                            return false;
                        }
                    }
                    None => {
                        if let Some(to) = self.resolve(&node, name)
                            && !walk.contains(&to)
                        {
                            walk.push(to);
                        }
                    }
                }
            }
        }
        true
    }

    /// The root and the directories it links.
    fn is_top(&self, loc: &str) -> bool {
        loc.is_empty() || self.importers.contains(loc)
    }

    /// The nodes at `target` or below it with an edge named `name`.
    fn consumers_within(&self, target: &str, name: &str) -> impl Iterator<Item = &String> {
        let consumers = self.consumers.get(name).into_iter();
        consumers.flat_map(move |consumers| within(consumers, target))
    }

    /// The nodes whose edge of `slot`'s name resolves to it. Node's walk goes
    /// up, so each is the node holding `slot` or sits below it.
    fn takers(&self, slot: &str) -> Vec<String> {
        let Some((above, name)) = holder(slot) else {
            return Vec::new();
        };
        self.consumers_within(above, name)
            .filter(|consumer| self.resolve(consumer, name).as_deref() == Some(slot))
            .cloned()
            .collect()
    }

    /// Arborist's `pruneDedupable` of what a placement at `at` makes
    /// redundant: each other copy of `name` below it, and, of each that
    /// stays, what it holds.
    fn dedupe_below(&mut self, at: &str, name: &str, placed: &str) {
        let copies: Vec<String> = self
            .placed
            .copies_by_age(name)
            .into_iter()
            .filter(|slot| *slot != placed && descends(slot, at))
            .cloned()
            .collect();
        for copy in copies {
            if !self.placed.contains_key(&copy) || self.dedupe(&copy) {
                continue;
            }
            let kids: Vec<String> = self
                .placed
                .below(&copy)
                .filter(|slot| holder(slot).is_some_and(|(above, _)| above == copy))
                .cloned()
                .collect();
            for kid in kids {
                self.dedupe(&kid);
            }
        }
    }

    /// Arborist's `pruneDedupable` of `at`, which holds what an edge below
    /// it asked for: that itself, else what it holds and what the directories
    /// right below it hold, at any depth.
    fn dedupe_within(&mut self, at: &str) {
        if self.dedupe(at) {
            return;
        }
        let mut tops = vec![at];
        if self.is_top(at) {
            let importers = self.importers.iter().copied();
            tops.extend(importers.filter(|dir| self.parent(dir) == Some(at)));
        }
        let mut held: Vec<String> = Vec::new();
        for top in tops {
            let modules = slot(top, "");
            let modules = modules.trim_end_matches('/');
            held.extend(self.placed.below(modules).cloned());
            held.extend(below(&self.links, modules).cloned());
        }
        for copy in held {
            self.dedupe(&copy);
        }
    }

    /// Drop the package at `slot`, with all it holds and what nothing else
    /// needs, where nothing resolves to it, or where what does would find
    /// the same package without it, or one no older that it takes
    /// (`Node.canDedupe`, then `gatherDepSet`). A link goes likewise. A
    /// directory's own dependency at the root stays, as does a bundle's copy.
    fn dedupe(&mut self, slot: &str) -> bool {
        let Some((above, name)) = holder(slot) else {
            return false;
        };
        let link = self.links.contains_key(slot);
        if above.is_empty()
            || !(link || self.placed.contains_key(slot))
            || self.bundler(slot).is_some()
            || !(self.placed.contains_key(above) || self.importers.contains(above))
        {
            return false;
        }
        let fallback = self
            .parent(above)
            .and_then(|beyond| self.resolve(beyond, name));
        let instead = fallback.as_deref().and_then(|at| self.held(at));
        // The same package replaces it even for an edge neither copy meets,
        // which stays as unmet as it was (`Node.matches`). A link matches
        // another to its target, a cycle link nothing.
        let held = self.held(slot);
        let same = fallback.as_deref().is_some_and(|at| {
            self.links.contains_key(at) == link && !self.pointers.contains_key(at)
        }) && instead == held;
        let needs: Vec<Need> = (self.takers(slot).iter())
            .filter_map(|taker| self.need(taker, name))
            .collect();
        let suits = |need: &Need| need.accepts(self.canonical, instead.as_deref());
        let older = instead
            .as_deref()
            .zip(held.as_deref())
            .is_some_and(|(instead, held)| self.compare(instead, held) == Some(Ordering::Less));
        let redundant = same || needs.is_empty() || !older && needs.iter().all(suits);
        if redundant && link {
            self.links.remove(slot);
        } else if redundant {
            // With what only it needed, a peer beside it included, but never
            // the copy its dependents fall back to. Arborist's `gatherDepSet`
            // takes that one too where a dependency cycle leads from the
            // dropped copy to it, which leaves those dependents on whatever
            // sits above.
            let keep = |dep: &str| dep != slot && Some(dep) != fallback.as_deref();
            for dep in self.only_needed_through(vec![slot.to_string()], true, |_, dep| keep(dep)) {
                self.drop_node(&dep);
            }
        }
        redundant
    }

    /// Drop each cycle link to the copy at `slot`, which is being replaced,
    /// and queue what took it to be placed again. npm 11.19.0 keeps such a
    /// link, which then finds the new copy, and `npm ls` reports it invalid.
    fn drop_links_to(&mut self, slot: &str, queue: &mut Queue) {
        let stale: Vec<String> = self
            .pointers
            .iter()
            .filter(|(_, copy)| *copy == slot)
            .map(|(link, _)| link.clone())
            .collect();
        for link in stale {
            let takers = self.takers(&link);
            self.pointers.remove(&link);
            for taker in takers {
                if self.placed.contains_key(&taker) {
                    queue.push(taker);
                }
            }
        }
    }

    /// Drop the package at `slot` with all it holds, or the cycle link there.
    fn drop_node(&mut self, slot: &str) {
        if self.placed.remove(slot).is_some() {
            self.remove_below(slot);
        }
        self.pointers.remove(slot);
    }

    /// Drop everything placed below `slot`.
    fn remove_below(&mut self, slot: &str) {
        let placed: Vec<String> = self.placed.below(slot).cloned().collect();
        for path in placed {
            self.placed.remove(&path);
        }
        for paths in [&mut self.links, &mut self.pointers] {
            let gone: Vec<String> = below(paths, slot).cloned().collect();
            for path in gone {
                paths.remove(&path);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Ok,
    Keep,
    Replace,
    Conflict,
}

/// Arborist's queue of nodes whose edges are still to place: the shallowest
/// first, then by path.
#[derive(Default)]
struct Queue {
    heap: BinaryHeap<Queued>,
    queued: BTreeSet<String>,
}

impl Queue {
    fn push(&mut self, loc: String) {
        if self.queued.insert(loc.clone()) {
            self.heap.push(Queued {
                depth: depth(&loc),
                loc,
            });
        }
    }

    fn pop(&mut self) -> Option<String> {
        let Queued { loc, .. } = self.heap.pop()?;
        self.queued.remove(&loc);
        Some(loc)
    }
}

#[derive(PartialEq, Eq)]
struct Queued {
    depth: usize,
    loc: String,
}

impl Ord for Queued {
    // Reversed, so the max-heap pops the least node.
    fn cmp(&self, other: &Self) -> Ordering {
        (other.depth.cmp(&self.depth))
            .then_with(|| locale_compare(&other.loc, &self.loc))
            .then_with(|| other.loc.cmp(&self.loc))
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A node's depth in Arborist's tree: a directory is a top, at 0, and a
/// package one below whatever holds it.
fn depth(loc: &str) -> usize {
    loc.matches("node_modules/").count()
}

/// Where npm's tree has a project. The root importer's key is `.`, its location the empty path.
pub fn location(importer: &str) -> &str {
    if importer == "." { "" } else { importer }
}

fn importer_key(loc: &str) -> &str {
    if loc.is_empty() { "." } else { loc }
}

fn slot(target: &str, name: &str) -> String {
    if target.is_empty() {
        format!("node_modules/{name}")
    } else {
        format!("{target}/node_modules/{name}")
    }
}

/// The node holding the package at install path `loc` (`""` for the
/// root's `node_modules`), and the name it holds it under; none for a
/// directory.
fn holder(loc: &str) -> Option<(&str, &str)> {
    split_last_node_modules(loc).or_else(|| Some(("", loc.strip_prefix("node_modules/")?)))
}

/// Whether `loc` is `target` or lies below it.
fn descends(loc: &str, target: &str) -> bool {
    target.is_empty()
        || loc
            .strip_prefix(target)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}
