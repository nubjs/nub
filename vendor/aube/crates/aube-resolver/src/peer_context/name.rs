//! Names the copies [`Binding`](super::bind::Binding) found the way pnpm names
//! them, and merges the ones its `dedupePeerDependents` does.
//!
//! A copy is named `name@version` and a `(name@version…)` segment for each peer it
//! or anything below it takes from above it. pnpm names every copy before it
//! merges any, and a merge only points edges at another copy, so a package keeps
//! the name its own subtree gave it.

use super::bind::{Bound, Edge, Peer, Target, on_cycle};
use super::copies::{self, ProjectCopies};
use super::{
    PeerContextOptions, canonical_tail, effective_peer_suffix, join_peer_segments,
    link_path_to_peer_version,
};
use crate::{FxHashMap, FxHashSet};
use aube_lockfile::patch_groups::patch_hashes;
use aube_lockfile::{DirectDep, LocalSource, LockedPackage, LockfileGraph};
use aube_util::named_registry::unaliased_version;
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

/// What a segment of a copy's suffix names.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum Provider {
    Copy(usize),
    /// Written as it is, with nothing nested: a `link:` package's path, the manifest
    /// version of a `portal:` one, which pnpm lacks, or the tail of an edge whose
    /// package the graph doesn't hold.
    Version(Rc<str>),
}

pub(super) type Segments = BTreeMap<Peer, Provider>;

/// The importers and packages of a graph with its peers bound.
pub(super) type Contextualized = (
    BTreeMap<String, Vec<DirectDep>>,
    BTreeMap<String, LockedPackage>,
);

pub(super) fn contextualize(
    mut bound: Bound<'_>,
    graph: &LockfileGraph,
    options: &PeerContextOptions,
    copies: Option<&ProjectCopies<'_>>,
) -> Contextualized {
    let (segments, mixed) = segments(&bound);
    let named: Vec<Vec<usize>> = segments.iter().map(named_copies).collect();
    let cyclic = on_cycle(&named);
    let widened = widen_cyclic(&bound, &segments, &cyclic);
    let keys = Keys {
        bound: &bound,
        segments: &widened,
        cyclic: &cyclic,
        options,
        // Whoever records the patches on the finished graph reports a bad selector.
        patches: patch_hashes(graph).unwrap_or_default(),
        names_registries: graph.names_registries(),
        memo: vec![None; bound.nodes.len()],
    }
    .all();
    link_bubbled_peers(&mut bound, &segments);

    // Copies can still share a name: a `portal:` provider is named by its version
    // alone, a member of a peer cycle by nothing but its own, and every provider
    // under `dedupe-peers`. The one nearest to a project stands for them, as in pnpm.
    // So can one that is mixed and one that isn't: the project of the first has the
    // peer for this package alone and another version for one below it, and the
    // project of the second depends on it. The second then stands for both. In pnpm
    // the first binds neither peer, and gives way to the second as its subset.
    let depths = depths(&bound);
    let rank = |node: usize| (mixed[node], depths[node]);
    let mut standing: FxHashMap<&str, usize> = FxHashMap::default();
    for (node, key) in keys.iter().enumerate() {
        let first = standing.entry(key).or_insert(node);
        if rank(node) < rank(*first) {
            *first = node;
        }
    }
    let stands_for: Vec<usize> = keys.iter().map(|key| standing[&**key]).collect();
    redirect(&mut bound, |node| stands_for[node]);
    let linked = copies
        .map(|copies| copies.same_as_linked(&bound, &graph.importers, &keys, &widened))
        .unwrap_or_default();
    for &(importer, at) in &linked {
        bound.importers[importer][at] = Target::Absent("");
    }
    if options.dedupe_peer_dependents {
        let copies = (0..keys.len()).filter(|node| stands_for[*node] == *node);
        merge_dependents(&mut bound, copies, &keys, &widened);
    }
    let (mut importers, mut packages) = emit(&bound, &graph.importers, &keys);
    copies::link(&linked, &mut importers, &mut packages, graph);
    (importers, packages)
}

/// How far below a project each copy first appears.
fn depths(bound: &Bound) -> Vec<usize> {
    let mut depths = vec![usize::MAX; bound.nodes.len()];
    let direct = bound.importers.iter().flatten();
    let mut queue: VecDeque<(usize, usize)> = direct
        .filter_map(|target| Some((target.node()?, 0)))
        .collect();
    while let Some((node, depth)) = queue.pop_front() {
        if depths[node] == usize::MAX {
            depths[node] = depth;
            let below = bound.nodes[node].edges.iter();
            queue.extend(below.filter_map(|edge| Some((edge.target.node()?, depth + 1))));
        }
    }
    depths
}

/// The peers in each copy's suffix: its own, and those of its dependencies that it
/// doesn't depend on itself, the first dependency by name deciding the provider.
/// A peer's own peers were bound where the peer is installed, so they show only
/// inside its segment. A dependency that stands in for a peer is not one.
///
/// A name shows once, so also tells which copies are mixed: something in them binds
/// another provider than the one their suffix shows for that name.
fn segments(bound: &Bound) -> (Vec<Segments>, Vec<bool>) {
    let mut all: Vec<Segments> = bound
        .nodes
        .iter()
        .map(|node| {
            node.bound
                .iter()
                .map(|(peer, target)| (*peer, provider(bound, *target)))
                .collect()
        })
        .collect();
    let below: Vec<Vec<usize>> = bound
        .nodes
        .iter()
        .map(|node| {
            let is_peer = |name: &str| {
                let id = bound.peer(name);
                node.bound.iter().any(|(peer, _)| Some(*peer) == id)
            };
            node.edges
                .iter()
                .filter(|edge| !is_peer(edge.name))
                .filter_map(|edge| edge.target.node())
                .collect()
        })
        .collect();
    let provided: Vec<FxHashSet<Peer>> = bound
        .nodes
        .iter()
        .map(|node| {
            let own_name = bound.packages[node.package].locked.name.as_str();
            node.edges
                .iter()
                .map(|edge| edge.name)
                .chain([own_name])
                .filter_map(|name| bound.peer(name))
                .collect()
        })
        .collect();
    // Dependencies come before their dependents, so one round is enough for a graph
    // with no dependency cycle.
    let order = dependencies_first(&below);
    let mut mixed = vec![false; all.len()];
    loop {
        let mut changed = false;
        for node in &order {
            let mut own = std::mem::take(&mut all[*node]);
            let before = (own.len(), mixed[*node]);
            for below in &below[*node] {
                mixed[*node] |= mixed[*below];
                for (peer, provider) in &all[*below] {
                    if let Some(shown) = own.get(peer) {
                        mixed[*node] |= shown != provider;
                    } else if !provided[*node].contains(peer) {
                        own.insert(*peer, provider.clone());
                    }
                }
            }
            changed |= (own.len(), mixed[*node]) != before;
            all[*node] = own;
        }
        if !changed {
            return (all, mixed);
        }
    }
}

fn provider(bound: &Bound, target: Target) -> Provider {
    let node = match target {
        Target::Node(node) => node,
        Target::Absent(tail) => return Provider::Version(tail.into()),
    };
    let package = bound.packages[bound.nodes[node].package].locked;
    match &package.local_source {
        Some(link @ LocalSource::Link(_)) => {
            Provider::Version(link_path_to_peer_version(&link.path_posix()).into())
        }
        Some(LocalSource::Portal(_)) => Provider::Version(package.version.as_str().into()),
        _ => Provider::Copy(node),
    }
}

fn named_copies(segments: &Segments) -> Vec<usize> {
    segments
        .values()
        .filter_map(|provider| match provider {
            Provider::Copy(node) => Some(*node),
            Provider::Version(_) => None,
        })
        .collect()
}

fn dependencies_first(edges: &[Vec<usize>]) -> Vec<usize> {
    let mut order = Vec::with_capacity(edges.len());
    let mut seen = vec![false; edges.len()];
    for start in 0..edges.len() {
        if std::mem::replace(&mut seen[start], true) {
            continue;
        }
        let mut stack = vec![(start, 0)];
        while let Some((node, next)) = stack.pop() {
            let Some(target) = edges[node].get(next) else {
                order.push(node);
                continue;
            };
            stack.push((node, next + 1));
            if !std::mem::replace(&mut seen[*target], true) {
                stack.push((*target, 0));
            }
        }
    }
    order
}

/// `segments`, widened where a suffix names a package on a peer cycle. That package
/// is written bare, so the suffix takes the peers whose provider differs between
/// the package's copies, which would otherwise be all that told them apart: two
/// workspace members on different ESLint versions each keep their own
/// `eslint-module-utils`, and the one context of a single-member project adds
/// nothing. pnpm's `propagateCyclicPeerContexts`, to the same fixed point. pnpm
/// skips it under `dedupe-peers`, and its two members then share one `utils`
/// snapshot bound to the first member's ESLint; here the keys stay apart.
fn widen_cyclic(bound: &Bound, segments: &[Segments], cyclic: &[bool]) -> Vec<Segments> {
    let mut widened = segments.to_vec();
    if !cyclic.contains(&true) {
        return widened;
    }
    let mut copies: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for (node, copy) in bound.nodes.iter().enumerate() {
        copies.entry(copy.package).or_default().push(node);
    }
    loop {
        let mut changed = false;
        for node in 0..bound.nodes.len() {
            let own_name = bound.peer(&bound.packages[bound.nodes[node].package].locked.name);
            for target in named_copies(&widened[node]) {
                if !cyclic[target] {
                    continue;
                }
                let others = &copies[&bound.nodes[target].package];
                for (peer, provider) in widened[target].clone() {
                    if Some(peer) == own_name
                        || provider == Provider::Copy(node)
                        || widened[node].contains_key(&peer)
                        || others
                            .iter()
                            .all(|other| widened[*other].get(&peer) == Some(&provider))
                    {
                        continue;
                    }
                    widened[node].insert(peer, provider);
                    changed = true;
                }
            }
        }
        if !changed {
            return widened;
        }
    }
}

/// A copy's key as the graph spells it, and as the lockfile does: with the hash of each
/// patch, the source of a package from outside the registry (`kit@file:kit`), and
/// without the registries where the project's pnpm leaves those out.
#[derive(Clone)]
struct Key {
    plain: Rc<str>,
    written: Rc<str>,
}

impl Key {
    fn map(self, spell: impl Fn(Rc<str>) -> Rc<str>) -> Self {
        Self {
            plain: spell(self.plain),
            written: spell(self.written),
        }
    }
}

struct Keys<'b, 'g> {
    bound: &'b Bound<'g>,
    segments: &'b [Segments],
    cyclic: &'b [bool],
    options: &'b PeerContextOptions,
    /// By the key of the package a patch applies to.
    patches: BTreeMap<&'g str, &'g str>,
    /// See [`LockfileGraph::names_registries`].
    names_registries: bool,
    memo: Vec<Option<Key>>,
}

impl Keys<'_, '_> {
    fn all(mut self) -> Vec<Rc<str>> {
        (0..self.bound.nodes.len())
            .map(|node| self.key(node).plain)
            .collect()
    }

    /// The version of a package as its key in the lockfile has it.
    fn written_version<'p>(&self, locked: &'p LockedPackage) -> Cow<'p, str> {
        match self.names_registries {
            true => locked.registry_version(),
            false => locked.version.as_str().into(),
        }
    }

    /// pnpm measures a suffix as its lockfile spells it, and makes the hash that stands
    /// for a long one from all of it.
    ///
    /// A git or remote-tarball package takes only the peers it declares. pnpm keys
    /// one by its pinned URL and adds nothing for what its subtree resolves: a
    /// segment from below would give one tarball a path per consumer, and split the
    /// single global-store entry a content-pinned singleton must load from.
    fn key(&mut self, node: usize) -> Key {
        if let Some(key) = &self.memo[node] {
            return key.clone();
        }
        let copy = &self.bound.nodes[node];
        let package = &self.bound.packages[copy.package];
        let own_only = package
            .locked
            .local_source
            .as_ref()
            .is_some_and(LocalSource::is_globally_shareable);
        let segments = self.segments;
        let (plain, written): (Vec<String>, Vec<String>) = segments[node]
            .iter()
            .filter(|(peer, _)| !own_only || copy.bound.iter().any(|(own, _)| own == *peer))
            .map(|(peer, provider)| match provider {
                Provider::Copy(node) => {
                    let name = self.name_in_suffix(*node);
                    (format!("({})", name.plain), format!("({})", name.written))
                }
                Provider::Version(version) => {
                    let name = self.bound.peer_names[*peer as usize];
                    let segment = format!("({name}@{version})");
                    (segment.clone(), segment)
                }
            })
            .unzip();
        let whole = join_peer_segments(written.into_iter());
        let written = effective_peer_suffix(&whole, self.options.peers_suffix_max_length);
        let plain = if written == whole {
            join_peer_segments(plain.into_iter())
        } else {
            written.clone()
        };
        let name = canonical_tail(package.key);
        let locked = package.locked;
        let written_name = match locked.named_registry() {
            Some(_) => format!("{}@{}", locked.name, self.written_version(locked)).into(),
            None => written_source(locked, &locked.name).map_or(Cow::from(name), Cow::from),
        };
        let patch = self.patches.get(package.key);
        let patch = patch.map(|hash| format!("(patch_hash={hash})"));
        let key = Key {
            plain: format!("{name}{plain}").into(),
            written: format!("{written_name}{}{written}", patch.unwrap_or_default()).into(),
        };
        self.memo[node] = Some(key.clone());
        key
    }

    /// A package on a peer cycle is named bare, as `name@version`, in every key that
    /// names it: pnpm settles each name on a cycle to that, so the members' own keys
    /// and `eslint-module-utils`, which names `eslint-import-resolver-typescript`
    /// from outside its cycle with `eslint-plugin-import`, all show it bare.
    /// `dedupe-peers` names every package that way. One from git or a URL has its
    /// source there, as pnpm 12 writes it: that release refuses the version, and 10
    /// and 11, which write the version, take either.
    ///
    /// pnpm names the package, not the alias it is installed under: `typescript`
    /// declared as `npm:@typescript/typescript6@6.0.2` is
    /// `(@typescript/typescript6@6.0.2)`.
    fn name_in_suffix(&mut self, node: usize) -> Key {
        let locked = self.bound.packages[self.bound.nodes[node].package].locked;
        let name = locked.alias_of.as_ref().unwrap_or(&locked.name);
        if self.options.dedupe_peers || self.cyclic[node] {
            let written = format!("{name}@{}", self.written_version(locked));
            return match &locked.local_source {
                Some(source) if source.is_globally_shareable() => Key {
                    plain: source.dep_path(name).into(),
                    written: written_source(locked, name).unwrap_or(written).into(),
                },
                _ => Key {
                    plain: locked.registry_key().into(),
                    written: written.into(),
                },
            };
        }
        self.key(node).map(|key| {
            let version = key.strip_prefix(locked.name.as_str());
            match version.and_then(|it| it.strip_prefix('@')) {
                Some(version) if locked.alias_of.is_some() || locked.is_told_apart() => {
                    format!("{name}@{}", unaliased_version(version)).into()
                }
                _ => key,
            }
        })
    }
}

/// How a pnpm lockfile keys a package that isn't from the registry, under `name`.
/// It writes no key for a `link:`, and has no `portal:` or `exec:`.
fn written_source(locked: &LockedPackage, name: &str) -> Option<String> {
    let source = locked.local_source.as_ref().filter(|source| {
        matches!(
            source,
            LocalSource::Directory(_)
                | LocalSource::Tarball(_)
                | LocalSource::Git(_)
                | LocalSource::RemoteTarball(_)
        )
    })?;
    Some(format!("{name}@{}", source.pnpm_specifier()))
}

/// Link the peers a copy declares, couldn't bind, and is named with all the same.
/// An optional peer nothing above the copy provides can bubble up from a descendant
/// that bound the name, typically a required peer the resolver installed beside
/// that descendant, where pnpm hoists it to the importer. pnpm links the same
/// provider for the copy, and a key with no matching edge leaves the package unable
/// to import its own peer (#937: `@sentry/node-core` and `@opentelemetry/core`).
fn link_bubbled_peers(bound: &mut Bound, segments: &[Segments]) {
    for (node, segments) in bound.nodes.iter_mut().zip(segments) {
        let declared = &bound.packages[node.package].locked.peer_dependencies;
        for (peer, provider) in segments {
            let name = bound.peer_names[*peer as usize];
            let Provider::Copy(target) = provider else {
                continue;
            };
            if declared.contains_key(name) && node.edges.iter().all(|edge| edge.name != name) {
                node.edges.push(Edge {
                    name,
                    target: Target::Node(*target),
                    tail: "",
                    from_peer: true,
                });
            }
        }
    }
}

fn redirect(bound: &mut Bound, to: impl Fn(usize) -> usize) {
    let edges = bound.nodes.iter_mut().flat_map(|node| &mut node.edges);
    let targets = edges
        .map(|edge| &mut edge.target)
        .chain(bound.importers.iter_mut().flatten());
    for target in targets {
        if let Target::Node(node) = target {
            *node = to(*node);
        }
    }
}

/// pnpm's `dedupePeerDependents`: a copy whose dependencies and resolved peers are
/// all present in a larger copy of the same package gives way to it, until no copy
/// does. The largest is tried first, ties going to the greater key
/// (`createDepCountSorter`), so a copy that fits two incompatible larger ones lands
/// on a choice no order of the graph can change.
fn merge_dependents(
    bound: &mut Bound,
    copies: impl Iterator<Item = usize>,
    keys: &[Rc<str>],
    segments: &[Segments],
) {
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for node in copies {
        groups
            .entry(bound.nodes[node].package)
            .or_default()
            .push(node);
    }
    groups.retain(|_, copies| copies.len() > 1);
    loop {
        let mut merged: FxHashMap<usize, usize> = FxHashMap::default();
        for copies in groups.values_mut() {
            copies.sort_by(|a, b| {
                size(bound, segments, *a)
                    .cmp(&size(bound, segments, *b))
                    .then_with(|| keys[*a].cmp(&keys[*b]))
            });
            let mut kept = Vec::with_capacity(copies.len());
            while let Some(larger) = copies.pop() {
                copies.retain(|smaller| {
                    let fits = fits(bound, segments, *smaller, larger);
                    if fits {
                        merged.insert(*smaller, larger);
                    }
                    !fits
                });
                kept.push(larger);
            }
            *copies = kept;
        }
        if merged.is_empty() {
            return;
        }
        redirect(bound, |node| merged.get(&node).copied().unwrap_or(node));
    }
}

fn size(bound: &Bound, segments: &[Segments], node: usize) -> usize {
    bound.nodes[node].edges.len() + segments[node].len()
}

/// Whether every dependency and resolved peer of `smaller` is in `larger`, as the
/// same copy or as one that itself fits (pnpm's `isCompatibleAndHasMoreDeps`). That
/// recursion lets a package whose dependency carries a peer absorb the copy whose
/// dependency does not, while a dependency bound to another version of a peer keeps
/// the two apart. So does a peer that `larger` alone has, from a path of its own
/// project. A pair reached twice counts as fitting, which ends a cycle.
pub(super) fn fits(bound: &Bound, segments: &[Segments], smaller: usize, larger: usize) -> bool {
    let mut seen: FxHashSet<(usize, usize)> = FxHashSet::default();
    let mut pending = vec![(smaller, larger)];
    while let Some((smaller, larger)) = pending.pop() {
        if size(bound, segments, smaller) > size(bound, segments, larger)
            || segments[smaller]
                .keys()
                .any(|peer| !segments[larger].contains_key(peer))
        {
            return false;
        }
        let is_new = |name: &str| bound.nodes[smaller].edges.iter().all(|it| it.name != name);
        let is_own_path = |target: Target| {
            let node = target.node().map(|node| &bound.nodes[node]);
            node.is_some_and(|node| !bound.packages[node.package].is_shared)
        };
        let mut gained = bound.nodes[larger].edges.iter();
        if gained.any(|edge| is_own_path(edge.target) && is_new(edge.name)) {
            return false;
        }
        for edge in &bound.nodes[smaller].edges {
            let other = bound.nodes[larger]
                .edges
                .iter()
                .find(|other| other.name == edge.name);
            match (edge.target, other.map(|other| other.target)) {
                (one, Some(other)) if one == other => {}
                (Target::Node(one), Some(Target::Node(other)))
                    if bound.nodes[one].package == bound.nodes[other].package =>
                {
                    if seen.insert((one, other)) {
                        pending.push((one, other));
                    }
                }
                _ => return false,
            }
        }
    }
    true
}

/// The graph's importers and packages, for every copy the importers still reach.
fn emit(
    bound: &Bound,
    importers: &BTreeMap<String, Vec<DirectDep>>,
    keys: &[Rc<str>],
) -> Contextualized {
    let mut reached = vec![false; bound.nodes.len()];
    let mut stack: Vec<usize> = bound
        .importers
        .iter()
        .flatten()
        .filter_map(|target| target.node())
        .collect();
    let mut packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    while let Some(node) = stack.pop() {
        if std::mem::replace(&mut reached[node], true) {
            continue;
        }
        let copy = &bound.nodes[node];
        stack.extend(copy.edges.iter().filter_map(|edge| edge.target.node()));
        let locked = bound.packages[copy.package].locked;
        let mut package = LockedPackage {
            dep_path: keys[node].to_string(),
            ..locked.clone()
        };
        package.dependencies = copy
            .edges
            .iter()
            .map(|edge| (edge.name.to_string(), tail(bound, keys, edge)))
            .collect();
        // An optional peer's edge is an optional edge, as pnpm records it: platform
        // filtering may drop it, and it never makes a provider reachable only
        // through optional edges required.
        package.optional_dependencies = copy
            .edges
            .iter()
            .filter(|edge| {
                locked.optional_dependencies.contains_key(edge.name)
                    || (edge.from_peer
                        && locked
                            .peer_dependencies_meta
                            .get(edge.name)
                            .is_some_and(|meta| meta.optional))
            })
            .map(|edge| (edge.name.to_string(), tail(bound, keys, edge)))
            .collect();
        packages.insert(package.dep_path.clone(), package);
    }
    let importers = importers
        .iter()
        .zip(&bound.importers)
        .map(|((path, deps), targets)| {
            let deps = deps
                .iter()
                .zip(targets)
                .map(|(dep, target)| DirectDep {
                    dep_path: match target.node() {
                        Some(node) => keys[node].to_string(),
                        None => dep.dep_path.clone(),
                    },
                    ..dep.clone()
                })
                .collect();
            (path.clone(), deps)
        })
        .collect();
    (importers, packages)
}

/// What an edge writes for the copy it leads to: the copy's key without the name.
/// A git or tarball package can be keyed apart from the URL its dependents write,
/// so an edge to a package whose key took no peers keeps its own, without any that the
/// package came with: one with peers and one without can end up under the same key.
fn tail(bound: &Bound, keys: &[Rc<str>], edge: &Edge) -> String {
    let Some(node) = edge.target.node() else {
        return edge.tail.to_string();
    };
    let key = &keys[node];
    let unchanged = bound.packages[bound.nodes[node].package].key == &**key;
    if unchanged && !edge.tail.is_empty() {
        let own = match key.contains('(') {
            true => edge.tail,
            false => canonical_tail(edge.tail),
        };
        return own.to_string();
    }
    key.strip_prefix(edge.name)
        .and_then(|rest| rest.strip_prefix('@'))
        .unwrap_or(if edge.tail.is_empty() { key } else { edge.tail })
        .to_string()
}
