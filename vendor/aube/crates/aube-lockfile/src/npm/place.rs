//! Where npm's Arborist places what a project installs, building its tree
//! from nothing: the root's dependencies, then what each directory the root
//! links to inside the project installs (a workspace member, a `file:`
//! directory), then what the directories those link to install.
//!
//! Arborist's queue pops the shallowest node first, by path within a depth
//! (`localeCompare('en')`), and places a node's edges in name order, each at
//! the highest target from the node up its directory ancestry where it does
//! not conflict (`place-dep.js`, `can-place-dep.js`, `build-ideal-tree.js`).
//! A conflict is a different package or link of that name already there, the
//! target's own edge to the name wanting something else, or a consumer below
//! the target that resolves the name through it wanting what it resolves
//! today; a package also goes only where the peers it resolves can sit
//! beside it. As for Arborist, a peer edge holds for any copy of its name
//! the peer range admits, a name the package also lists as a dependency not
//! being a peer edge at all; every other edge holds only for the version the
//! graph resolves it to. The linked directories wait until the queue drains, unless a
//! placement leaves one of their edges resolving to another package, which
//! queues the directory at once. So a member's dependency goes to the root
//! `node_modules` unless that would change what something already resolves.
//!
//! Replacing a placed package with a newer version that every dependent
//! accepts (Arborist's `REPLACE`) needs the ranges, which the graph does not
//! keep, so a placed package is never replaced. A rewrite starts from the
//! root's tree as the existing file has it.

use super::layout::resolve_nested_by;
use crate::{DirectDep, LockedPackage, LockfileGraph};
use aube_util::pkg::locale_compare;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::rc::Rc;

/// What a slot must hold for an edge to resolve: a package's canonical key,
/// or `link:<dir>` for a link (`link:` alone for one to the root).
fn link_value(target: &str) -> String {
    format!("link:{target}")
}

struct Edge {
    name: String,
    want: String,
}

/// What an edge takes at the slot it resolves to: `want`, which placement
/// puts there when nothing it takes resolves, and for a peer also any copy
/// of the name its range admits.
struct Need {
    want: String,
    range: Option<Rc<aube_semver::Range>>,
}

impl Need {
    fn exact(want: String) -> Self {
        Need { want, range: None }
    }

    fn accepts(&self, canonical: &BTreeMap<String, &LockedPackage>, held: Option<&str>) -> bool {
        let Some(held) = held else {
            return false;
        };
        held == self.want
            || self.range.as_ref().is_some_and(|range| {
                key_name(held) == key_name(&self.want)
                    && canonical
                        .get(held)
                        .is_some_and(|pkg| range.satisfies_str(&pkg.version))
            })
    }
}

/// The name of a canonical `name@version` key.
fn key_name(key: &str) -> &str {
    key.rsplit_once('@').map_or(key, |(name, _)| name)
}

pub(super) struct Placement<'g> {
    canonical: &'g BTreeMap<String, &'g LockedPackage>,
    /// Packages by install path, as canonical keys.
    placed: BTreeMap<String, String>,
    /// Link records by install path, as the directory each points at.
    links: BTreeMap<String, String>,
    /// Links to a package placed above them, by install path, as its own.
    pointers: BTreeMap<String, String>,
    /// Each processed importer's edges: its packages, and its links by the
    /// directory `link_target` gives.
    importer_edges: BTreeMap<&'g str, Vec<Edge>>,
    /// The importers placement processes, which also make the directory
    /// ancestry: every one inside the project but the root.
    importers: BTreeSet<&'g str>,
    /// The locations with an edge of each name: importers and packages.
    consumers: BTreeMap<String, BTreeSet<String>>,
    /// Each package's peer edges by canonical key, with the range that
    /// admits a copy.
    peer_ranges: BTreeMap<&'g str, BTreeMap<&'g str, Rc<aube_semver::Range>>>,
}

impl<'g> Placement<'g> {
    /// `placed` and `links` hold what is placed already: a rewrite's root
    /// tree, the root's links and each member's link at the root.
    /// `link_target` names the directory a link dependency points at, `""`
    /// for the root.
    pub(super) fn new(
        graph: &'g LockfileGraph,
        canonical: &'g BTreeMap<String, &'g LockedPackage>,
        placed: BTreeMap<String, String>,
        links: BTreeMap<String, String>,
        link_target: impl Fn(&DirectDep) -> Option<String>,
    ) -> Self {
        let importer_edges: BTreeMap<&str, Vec<Edge>> = graph
            .importers
            .iter()
            .filter(|(path, _)| inside_project(path))
            .map(|(path, deps)| {
                let edges = deps
                    .iter()
                    .filter_map(|dep| {
                        let want = match link_target(dep) {
                            Some(target) => link_value(&target),
                            None => {
                                let key = super::canonical_key_from_dep_path(&dep.dep_path);
                                canonical.contains_key(&key).then_some(key)?
                            }
                        };
                        Some(Edge {
                            name: dep.name.clone(),
                            want,
                        })
                    })
                    .collect();
                (path.as_str(), edges)
            })
            .collect();
        let importers = importer_edges
            .keys()
            .copied()
            .filter(|path| *path != ".")
            .collect();
        // A peer the package also declares under `dependencies` or
        // `optionalDependencies` is an ordinary edge, which Arborist loads
        // over the peer edge. Without recorded declarations that cannot be
        // told, so every edge stays exact. (`optional_dependencies` is no
        // guide: it carries the optional peers the graph resolved too.)
        let peer_ranges = canonical
            .iter()
            .filter(|(_, pkg)| pkg.declared_dependencies_known)
            .map(|(key, pkg)| {
                let ranges: BTreeMap<&str, Rc<aube_semver::Range>> = pkg
                    .peer_dependencies
                    .iter()
                    .filter(|(peer, _)| {
                        pkg.dependencies.contains_key(*peer)
                            && !pkg.declared_dependencies.contains_key(*peer)
                    })
                    .filter_map(|(peer, range)| {
                        Some((
                            peer.as_str(),
                            Rc::new(aube_semver::Range::parse_loose(range)?),
                        ))
                    })
                    .collect();
                (key.as_str(), ranges)
            })
            .filter(|(_, ranges)| !ranges.is_empty())
            .collect();
        let mut placement = Self {
            canonical,
            placed,
            links,
            pointers: BTreeMap::new(),
            importer_edges,
            importers,
            consumers: BTreeMap::new(),
            peer_ranges,
        };
        let locations: Vec<String> = placement
            .importer_edges
            .keys()
            .map(|path| location(path).to_string())
            .chain(placement.placed.keys().cloned())
            .collect();
        for loc in locations {
            placement.index(&loc);
        }
        placement
    }

    /// The packages, and the link records with what each resolves to, by
    /// install path.
    pub(super) fn into_parts(self) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let mut links = self.links;
        links.extend(self.pointers);
        (self.placed, links)
    }

    /// Place what the root installs, then what the directories its links
    /// point at install, and those their links point at, until every
    /// importer is placed.
    pub(super) fn run(&mut self) {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue = Queue::default();
        queue.push(String::new());
        let mut stragglers = false;
        loop {
            while let Some(loc) = queue.pop() {
                if self.importers.contains(loc.as_str()) {
                    seen.insert(loc.clone());
                }
                for (name, _) in self.edges(&loc) {
                    let Some(need) = self.need(&loc, &name) else {
                        continue;
                    };
                    if !need.accepts(self.canonical, self.resolves_to(&loc, &name).as_deref()) {
                        self.place(&loc, &name, &need, &mut queue);
                    }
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
            if next.is_empty() {
                break;
            }
            for target in next {
                queue.push(target);
            }
        }
    }

    /// `loc`'s edges in the order Arborist places them: by name.
    fn edges(&self, loc: &str) -> Vec<(String, String)> {
        let mut edges: Vec<(String, String)> =
            if let Some(edges) = self.importer_edges.get(importer_key(loc)) {
                edges
                    .iter()
                    .map(|edge| (edge.name.clone(), edge.want.clone()))
                    .collect()
            } else if let Some(pkg) = self.placed.get(loc).and_then(|key| self.canonical.get(key)) {
                // A bundled dependency ships inside its bundler's tarball, so
                // placement neither places nor moves it: it holds its slot
                // under the bundler, as `bundled` says, and the writer puts
                // the copies the tarball ships there.
                pkg.dependencies
                    .iter()
                    .filter(|(name, _)| {
                        !pkg.bundled_dependencies.contains(name) && super::npm_links(pkg, name)
                    })
                    .map(|(name, value)| (name.clone(), super::child_canonical_key(name, value)))
                    .filter(|(_, key)| self.canonical.contains_key(key))
                    .collect()
            } else {
                Vec::new()
            };
        edges.sort_by(|(a, _), (b, _)| locale_compare(a, b));
        edges
    }

    /// What `loc`'s edge named `name` takes, as [`Self::edges`] has it.
    fn need(&self, loc: &str, name: &str) -> Option<Need> {
        if let Some(edges) = self.importer_edges.get(importer_key(loc)) {
            return edges
                .iter()
                .find(|edge| edge.name == name)
                .map(|edge| Need::exact(edge.want.clone()));
        }
        self.package_need(self.placed.get(loc)?, name)
    }

    /// What the package `key`'s edge named `name` takes.
    fn package_need(&self, key: &str, name: &str) -> Option<Need> {
        let pkg = self.canonical.get(key)?;
        if pkg
            .bundled_dependencies
            .iter()
            .any(|bundled| bundled == name)
            || !super::npm_links(pkg, name)
        {
            return None;
        }
        let want = super::child_canonical_key(name, pkg.dependencies.get(name)?);
        if !self.canonical.contains_key(&want) {
            return None;
        }
        let range = self
            .peer_ranges
            .get(key)
            .and_then(|ranges| ranges.get(name))
            .cloned();
        Some(Need { want, range })
    }

    fn index(&mut self, loc: &str) {
        for (name, _) in self.edges(loc) {
            self.consumers
                .entry(name)
                .or_default()
                .insert(loc.to_string());
        }
    }

    fn held(&self, slot: &str) -> Option<String> {
        self.placed
            .get(slot)
            .cloned()
            .or_else(|| self.links.get(slot).map(|target| link_value(target)))
            .or_else(|| self.placed.get(self.pointers.get(slot)?).cloned())
            .or_else(|| self.bundled(slot))
    }

    /// What a bundler's tarball holds at `slot`, which nothing else can take.
    fn bundled(&self, slot: &str) -> Option<String> {
        let (pkg, name) = self.bundler(slot)?;
        Some(match pkg.dependencies.get(name) {
            Some(value) => super::child_canonical_key(name, value),
            None => format!("bundled:{slot}"),
        })
    }

    /// The package whose tarball holds `slot`, and the name it holds there.
    fn bundler<'s>(&self, slot: &'s str) -> Option<(&'g LockedPackage, &'s str)> {
        let canonical = self.canonical;
        let (bundler, name) = slot.rsplit_once("/node_modules/")?;
        let pkg = *canonical.get(self.placed.get(bundler)?)?;
        pkg.bundled_dependencies
            .iter()
            .any(|bundled| bundled == name)
            .then_some((pkg, name))
    }

    /// The slot `name` resolves to from `loc` by Node's upward walk.
    fn resolve(&self, loc: &str, name: &str) -> Option<String> {
        resolve_nested_by(loc, name, |path| {
            self.placed.contains_key(path)
                || self.links.contains_key(path)
                || self.pointers.contains_key(path)
                || self.bundler(path).is_some()
        })
    }

    fn resolves_to(&self, loc: &str, name: &str) -> Option<String> {
        self.resolve(loc, name).and_then(|slot| self.held(&slot))
    }

    /// The node `loc` resolves through after its own `node_modules`: the
    /// package or directory holding it, else the nearest importer above it,
    /// else the root.
    fn parent(&self, loc: &str) -> Option<String> {
        if loc.is_empty() {
            return None;
        }
        if let Some(idx) = loc.rfind("/node_modules/") {
            return Some(loc[..idx].to_string());
        }
        if loc.starts_with("node_modules/") {
            return Some(String::new());
        }
        Some(
            self.importers
                .iter()
                .filter(|importer| loc.starts_with(&format!("{importer}/")))
                .max_by_key(|importer| importer.len())
                .map(|importer| importer.to_string())
                .unwrap_or_default(),
        )
    }

    /// Whether placing `need.want` as `name` at `target` keeps every edge
    /// that resolves through it taking what it resolves to, for an edge of
    /// `from`.
    fn verdict(&self, target: &str, name: &str, need: &Need, from: &str) -> Verdict {
        let want = need.want.as_str();
        let slot = slot(target, name);
        if let Some(held) = self.held(&slot) {
            return if need.accepts(self.canonical, Some(&held)) {
                Verdict::Keep
            } else {
                Verdict::Conflict
            };
        }
        if target == from {
            return Verdict::Ok;
        }
        if self
            .need(target, name)
            .is_some_and(|own| !own.accepts(self.canonical, Some(want)))
        {
            return Verdict::Conflict;
        }
        let Some(current) = self.resolve(target, name) else {
            return Verdict::Ok;
        };
        let held = self.held(&current);
        if held.as_deref() == Some(want) {
            return Verdict::Ok;
        }
        let shadowed = self
            .consumers
            .get(name)
            .into_iter()
            .flatten()
            .any(|consumer| {
                descends(consumer, target)
                    && self.resolve(consumer, name).as_ref() == Some(&current)
                    && self.need(consumer, name).is_some_and(|theirs| {
                        theirs.accepts(self.canonical, held.as_deref())
                            && !theirs.accepts(self.canonical, Some(want))
                    })
            });
        if shadowed {
            Verdict::Conflict
        } else {
            Verdict::Ok
        }
    }

    /// Whether the peers `want` resolves can sit beside it, placed as `name`
    /// at `target`, as Arborist requires of a package it places there
    /// (`canPlacePeers`): each resolves from `target` to that version
    /// already, or could be placed there for it.
    fn peers_fit(&self, target: &str, name: &str, want: &str) -> bool {
        let Some(pkg) = self.canonical.get(want) else {
            return true;
        };
        pkg.peer_dependencies.keys().all(|peer| {
            let Some(need) = self
                .package_need(want, peer)
                .filter(|need| need.range.is_some())
            else {
                return true;
            };
            need.accepts(self.canonical, self.resolves_to(target, peer).as_deref())
                || matches!(
                    self.verdict(target, peer, &need, &slot(target, name)),
                    Verdict::Ok | Verdict::Keep
                )
        })
    }

    fn place(&mut self, from: &str, name: &str, need: &Need, queue: &mut Queue) {
        let want = need.want.as_str();
        // The highest target where the package and its peers fit, else, as
        // Arborist settles a peer conflict it is not strict about, the
        // highest where the package alone does.
        let (mut chosen, mut alone) = (None, None);
        let mut target = Some(from.to_string());
        while let Some(at) = target {
            match self.verdict(&at, name, need, from) {
                Verdict::Conflict => break,
                Verdict::Keep => {
                    (chosen, alone) = (None, None);
                    break;
                }
                Verdict::Ok => {
                    alone = Some(at.clone());
                    if !self.peers_fit(&at, name, want) {
                        break;
                    }
                    chosen = Some(at.clone());
                }
            }
            target = self.parent(&at);
        }
        let Some(at) = chosen.or(alone) else {
            return;
        };
        let slot = slot(&at, name);
        // A package that would go below a copy of itself links to that copy,
        // as Arborist ends a loop of conflicting versions (`a1 -> b1 -> a2 ->
        // b2 -> a1`) that would otherwise nest forever. So no package sits
        // below itself, no install path is deeper than there are packages,
        // and every placement fills an empty slot for good: placing ends.
        // The depth bound only guards that reasoning.
        let copy_above = std::iter::successors(Some(at.clone()), |p| self.parent(p))
            .find(|p| self.placed.get(p).map(String::as_str) == Some(want));
        if depth(&slot) > self.canonical.len() + 1 {
            return;
        }
        // An edge this placement now shadows re-queues its node, whose own
        // placement then nests what it wants, as Arborist re-queues the
        // dependents a placement invalidates.
        let shadowed: Vec<String> = self
            .consumers
            .get(name)
            .into_iter()
            .flatten()
            .filter(|consumer| consumer.as_str() != from && descends(consumer, &at))
            .cloned()
            .collect();
        if let Some(target) = want.strip_prefix("link:") {
            self.links.insert(slot.clone(), target.to_string());
        } else if let Some(copy) = copy_above {
            self.pointers.insert(slot.clone(), copy);
        } else {
            self.placed.insert(slot.clone(), want.to_string());
            self.index(&slot);
            queue.push(slot.clone());
        }
        for consumer in shadowed {
            if self.resolve(&consumer, name).as_ref() == Some(&slot)
                && self
                    .need(&consumer, name)
                    .is_some_and(|theirs| !theirs.accepts(self.canonical, Some(want)))
            {
                queue.push(consumer);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Ok,
    Keep,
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
            self.heap.push(Queued(loc));
        }
    }

    fn pop(&mut self) -> Option<String> {
        let Queued(loc) = self.heap.pop()?;
        self.queued.remove(&loc);
        Some(loc)
    }
}

#[derive(PartialEq, Eq)]
struct Queued(String);

impl Ord for Queued {
    // Reversed, so the max-heap pops the least node.
    fn cmp(&self, other: &Self) -> Ordering {
        depth(&other.0)
            .cmp(&depth(&self.0))
            .then_with(|| locale_compare(&other.0, &self.0))
            .then_with(|| other.0.cmp(&self.0))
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

/// The root importer's key is `.`, its location the empty path.
fn location(importer: &str) -> &str {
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

/// Whether `loc` is `target` or lies below it.
fn descends(loc: &str, target: &str) -> bool {
    target.is_empty() || loc == target || loc.starts_with(&format!("{target}/"))
}

pub(super) fn inside_project(path: &str) -> bool {
    path != ".." && !path.starts_with("../") && !std::path::Path::new(path).is_absolute()
}
