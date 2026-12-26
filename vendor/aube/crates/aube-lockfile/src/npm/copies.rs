//! What npm's tree has beyond the edges of the graph, which a resolve would lose.
//!
//! npm installs a version at several places and leaves each copy with what it finds from
//! there, as long as that is in range. The graph has one record per version, with the edges
//! of one copy, and a resolve starts from the records. Written back from them alone, every
//! copy would get what that one has, which moves packages nobody asked about. And npm keeps
//! the version that it once installed for a peer, while a resolve can bind the peer to
//! another one and lose it.

use super::canonical_key_from_dep_path;
use super::layout::{dep_path_tail, find_nested, resolve_nested, split_last_node_modules};
use super::place::location;
use crate::{LockedPackage, LockfileGraph, NpmNode, resolve_dep_edge};
use aube_util::collections::FxMap;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// A copy in npm's tree, with what its record in [`LockfileGraph::packages`] doesn't say.
/// The keys are `name@version`: it is about packages from a registry alone.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NpmCopy {
    pub package: String,
    /// The version it finds, by name, of each peer and of a dependency for which the record
    /// has another one.
    pub finds: BTreeMap<String, String>,
    /// The dependencies that it finds nothing for, although the record has a version. A
    /// resolved graph has none, so a lockfile with one differs from it and is written anew.
    pub lacks: BTreeSet<String>,
}

/// Whether a package has what is asked for at each install path where it finds that. By the
/// package, the name, and what it finds. It has only what a resolve can have to change, so
/// what isn't here stays.
pub type JudgedFinds<'g> = BTreeMap<[&'g str; 3], BTreeMap<&'g str, bool>>;

/// npm's tree by install path, to look much up in it.
pub struct NpmTree<'g>(FxMap<&'g str, Option<NpmPackage<'g>>>);

/// A package in npm's tree: its install path, its key, and its record.
pub type NpmPackage<'g> = (&'g str, &'g str, &'g LockedPackage);

impl<'g> NpmTree<'g> {
    /// The package at `place`, or the one that a link there leads to. Nothing for a link to a
    /// directory.
    pub fn at(&self, place: &str) -> Option<NpmPackage<'g>> {
        *self.0.get(place)?
    }

    /// What the package or project at `at` finds as `name`.
    pub fn finds(&self, at: &str, name: &str) -> Option<NpmPackage<'g>> {
        self.finds_among(at, name, |_| true)
    }

    /// Whether the package or project at `at` finds anything as `name`, a directory included.
    pub fn has(&self, at: &str, name: &str) -> bool {
        find_nested(at, name, |place| {
            self.0.contains_key(place.as_str()).then_some(())
        })
        .is_some()
    }

    /// What would be found in place of the package at `place` without it.
    pub fn finds_above(&self, place: &str) -> Option<NpmPackage<'g>> {
        let (holder, name) = split_last_node_modules(place)?;
        self.finds_among(holder, name, |at| at != place)
    }

    fn finds_among(
        &self,
        at: &str,
        name: &str,
        counts: impl Fn(&str) -> bool,
    ) -> Option<NpmPackage<'g>> {
        find_nested(at, name, |place| {
            let found = self.0.get(place.as_str())?;
            counts(place).then_some(*found)
        })?
    }

    /// Whether the package at `at`, or one above it, ships what it finds as `name`. The tree
    /// has no place for that, so [`Self::finds`] passes it over.
    pub fn is_shipped_to(&self, at: &str, name: &str) -> bool {
        let is_shipped = |place: &str| {
            let holder = split_last_node_modules(place).and_then(|(holder, _)| self.at(holder));
            holder.is_some_and(|(.., holder)| holder.bundled().iter().any(|it| it.path == name))
        };
        let found = find_nested(at, name, |place| {
            let is_shipped = is_shipped(place);
            (is_shipped || self.0.contains_key(place.as_str())).then_some(is_shipped)
        });
        found == Some(true)
    }
}

impl LockfileGraph {
    pub fn npm_tree_by_place(&self) -> NpmTree<'_> {
        let package_at = |place: &str| {
            let (place, NpmNode::Package(key)) = self.npm_tree.get_key_value(place)? else {
                return None;
            };
            Some((&**place, &**key, self.packages.get(key)?))
        };
        let nodes = self.npm_tree.iter().map(|(place, node)| {
            let found = match node {
                NpmNode::Package(key) => {
                    let package = self.packages.get(key);
                    package.map(|package| (&**place, &**key, package))
                }
                NpmNode::Link(target) => package_at(target),
            };
            (&**place, found)
        });
        NpmTree(nodes.collect())
    }

    /// Give each package an edge to the peers in range that it finds in npm's tree, so that
    /// they stay installed for it. The reader does that for a lockfile that lists the peers,
    /// which one of npm 6 doesn't.
    pub fn bind_npm_peers(&mut self) {
        if aube_util::engine_context().legacy_peer_deps {
            return;
        }
        let tree = self.npm_tree_by_place();
        let mut places: Vec<&String> = self.npm_tree.keys().collect();
        // As in the reader, the copy nearest the top speaks for its version.
        places.sort_by_key(|at| at.matches("node_modules/").count());
        let mut found = Vec::new();
        for (at, key, pkg) in places.into_iter().filter_map(|at| tree.at(at)) {
            for (name, range) in &pkg.peer_dependencies {
                let is_edge = pkg.dependencies.contains_key(name);
                if is_edge || pkg.meta_only_peers.contains(name) {
                    continue;
                }
                let peer = tree.finds(at, name);
                let peer = peer.filter(|(.., it)| aube_semver::satisfies(&it.version, range));
                found.extend(peer.map(|(_, to, _)| [key, name, to].map(str::to_string)));
            }
        }
        for [key, name, to] in found {
            let Some(pkg) = self.packages.get_mut(&key) else {
                continue;
            };
            let edge = dep_path_tail(&name, &to).to_string();
            let meta = pkg.peer_dependencies_meta.get(&name);
            if meta.is_some_and(|meta| meta.optional) {
                let edges = &mut pkg.optional_dependencies;
                edges.entry(name.clone()).or_insert_with(|| edge.clone());
            }
            pkg.dependencies.entry(name).or_insert(edge);
        }
    }

    /// Take the copies at `places` out of npm's tree, with all below them. What found one of
    /// them gets the next one above it.
    pub fn drop_npm_places(&mut self, places: &BTreeSet<String>) {
        let is_dropped = |at: &str| {
            let above = at.match_indices("/node_modules/").map(|(end, _)| end);
            let mut ends = above.chain([at.len()]);
            ends.any(|end| places.contains(&at[..end]))
        };
        let tree = self.npm_tree_by_place();
        // The key of what is found now and goes, and of what is found then.
        let moves = |at: &str, name: &str| {
            let (_, key, _) = tree.finds(at, name).filter(|it| is_dropped(it.0))?;
            let (_, instead, _) = tree.finds_among(at, name, |place| !is_dropped(place))?;
            Some((key, instead))
        };
        let mut rows: Vec<(String, usize, String)> = Vec::new();
        for (importer, deps) in &self.importers {
            for (row, dep) in deps.iter().enumerate() {
                let moved = moves(location(importer), &dep.name);
                if let Some((_, instead)) = moved.filter(|(key, _)| *key == dep.dep_path) {
                    rows.push((importer.clone(), row, instead.to_string()));
                }
            }
        }
        let mut edges: Vec<(String, String, String)> = Vec::new();
        for (at, node) in self.npm_tree.iter().filter(|(at, _)| !is_dropped(at)) {
            let NpmNode::Package(key) = node else {
                continue;
            };
            let Some(package) = self.packages.get(key) else {
                continue;
            };
            for (name, value) in &package.dependencies {
                let is_bound = |dropped: &str| {
                    let bound = self.edge_target(name, value);
                    bound.is_some_and(|bound| bound == dropped)
                };
                if let Some((_, instead)) = moves(at, name).filter(|it| is_bound(it.0)) {
                    let instead = dep_path_tail(name, instead).to_string();
                    edges.push((key.clone(), name.clone(), instead));
                }
            }
        }
        self.npm_tree.retain(|at, _| !is_dropped(at));
        for (importer, row, instead) in rows {
            if let Some(deps) = self.importers.get_mut(&importer) {
                deps[row].dep_path = instead;
            }
        }
        for (key, name, instead) in edges {
            if let Some(package) = self.packages.get_mut(&key) {
                let optional = package.optional_dependencies.get_mut(&name);
                let edges = package.dependencies.get_mut(&name).into_iter();
                edges
                    .chain(optional)
                    .for_each(|edge| edge.clone_from(&instead));
            }
        }
        self.retain_reached();
    }

    /// The copies that find something the graph's edges don't tell, or lack something that
    /// these have, by install path. They follow from npm's tree, and are left to be asked for
    /// because an install that changes nothing doesn't need them. A resolved graph has no
    /// tree, only what it took over.
    pub fn npm_copies(&self) -> Cow<'_, BTreeMap<String, NpmCopy>> {
        if self.npm_tree.is_empty() {
            return Cow::Borrowed(&self.kept_npm_copies);
        }
        let packages = self.packages.iter();
        let packages: HashMap<String, &LockedPackage> = packages
            .filter(|(_, package)| package.local_source.is_none())
            .map(|(dep_path, package)| (canonical_key_from_dep_path(dep_path), package))
            .collect();
        let package_at = |at: &str| match self.npm_tree.get(at)? {
            NpmNode::Package(key) => Some((key, *packages.get(key)?)),
            NpmNode::Link(_) => None,
        };
        let copy = |at: &String| {
            let (key, record) = package_at(at)?;
            let mut copy = NpmCopy::default();
            for (name, tail) in &record.dependencies {
                let is_peer = !record.declared_dependencies.contains_key(name);
                let Some(found) = resolve_nested(at, name, &self.npm_tree) else {
                    if !is_peer && !record.lists_as_bundled(name) {
                        copy.lacks.insert(name.clone());
                    }
                    continue;
                };
                // Less a link, and what a package ships.
                let Some((found, _)) = package_at(&found) else {
                    continue;
                };
                let is_recorded =
                    |key: String| canonical_key_from_dep_path(&key).as_str() == found.as_str();
                if is_peer || !self.edge_target(name, tail).is_some_and(is_recorded) {
                    copy.finds.insert(name.clone(), found.clone());
                }
            }
            if copy.finds.is_empty() && copy.lacks.is_empty() {
                return None;
            }
            copy.package.clone_from(key);
            Some((at.clone(), copy))
        };
        Cow::Owned(self.npm_tree.keys().filter_map(copy).collect())
    }

    /// Take over from `existing`, the lockfile that this graph was resolved from, what its
    /// copies find, with the versions that only they have. A copy goes by its record where
    /// the resolve has bound the dependency anew, where it isn't what is asked for by
    /// `judged`, and where a package's dependency on what is locked for it `moves`, which can
    /// be further down as well.
    ///
    /// An override can bind the record of a package for one of its copies alone. The others
    /// keep what they have if `judged` says that it is asked for there.
    pub fn keep_tree(
        &mut self,
        existing: &Self,
        judged: &JudgedFinds<'_>,
        moves: impl Fn(&LockedPackage, &str) -> bool,
    ) {
        let edge = |graph: &Self, package: &str, name: &str| {
            let tail = graph.packages.get(package)?.dependencies.get(name)?;
            resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))
        };
        let mut copies = existing.npm_copies();
        for ([package, name, found], places) in judged {
            for (at, _) in places.iter().filter(|(_, is_asked)| **is_asked) {
                let copy = copies.to_mut().entry(at.to_string());
                let copy = copy.or_insert_with(|| NpmCopy {
                    package: package.to_string(),
                    ..Default::default()
                });
                copy.finds.insert(name.to_string(), found.to_string());
            }
        }
        let is_asked_at = |package: &str, name: &str, found: &str, at: &str| {
            let places = judged.get(&[package, name, found]);
            places.and_then(|places| places.get(at).copied())
        };
        // Without a place, for one that no copy has right.
        let moves = |package: &LockedPackage, name: &str, found: &str, at: Option<&str>| {
            let key = canonical_key_from_dep_path(&package.dep_path);
            let places = judged.get(&[&key, name, found]);
            let is_unasked = places.is_some_and(|places| match at {
                Some(at) => places.get(at) == Some(&false),
                None => !places.values().any(|is_asked| *is_asked),
            });
            is_unasked || moves(package, name)
        };
        let mut left: Vec<_> = copies.iter().collect();
        loop {
            let (known, unknown): (Vec<_>, Vec<_>) = left
                .into_iter()
                .partition(|(_, copy)| self.packages.contains_key(&copy.package));
            // A version that comes back for one copy can have copies itself.
            if known.is_empty() {
                return;
            }
            left = unknown;
            for (at, copy) in known {
                let mut finds = copy.finds.clone();
                finds.retain(|name, found| {
                    let record = &self.packages[&copy.package];
                    let bound = edge(self, &copy.package, name);
                    // Less one that is bound to what a project has from a folder now.
                    let is_apart = || {
                        let bound = bound.as_ref().and_then(|bound| self.packages.get(bound));
                        bound.is_some_and(|bound| bound.local_source.is_none())
                            && is_asked_at(&copy.package, name, found, at) == Some(true)
                    };
                    (bound == edge(existing, &copy.package, name) || is_apart())
                        && !moves(record, name, found, Some(at))
                        && self.bring_back(existing, found, &moves)
                });
                if !finds.is_empty() {
                    let copy = NpmCopy {
                        package: copy.package.clone(),
                        finds,
                        ..Default::default()
                    };
                    self.kept_npm_copies.insert(at.clone(), copy);
                }
            }
        }
    }

    /// Add the version `key` of `existing` with all below it, unless something there `moves`.
    fn bring_back(
        &mut self,
        existing: &Self,
        key: &str,
        moves: &impl Fn(&LockedPackage, &str, &str, Option<&str>) -> bool,
    ) -> bool {
        let mut missing = BTreeMap::new();
        let mut left = vec![key];
        while let Some(key) = left.pop() {
            if self.packages.contains_key(key) || missing.contains_key(key) {
                continue;
            }
            let Some((key, package)) = existing.packages.get_key_value(key) else {
                continue;
            };
            for (name, tail) in &package.dependencies {
                let is_there = |key: &str| existing.packages.contains_key(key);
                let found = resolve_dep_edge(name, tail, is_there);
                let found = found.and_then(|key| existing.packages.get_key_value(&key));
                let Some((key, _)) = found else {
                    continue;
                };
                if moves(package, name, key, None) {
                    return false;
                }
                left.push(key);
            }
            missing.insert(key.as_str(), package);
        }
        let missing = missing.into_iter();
        self.packages
            .extend(missing.map(|(key, package)| (key.to_string(), package.clone())));
        true
    }

    /// What the copies of each package find that its record doesn't have ([`NpmCopy::finds`]),
    /// with the name it goes by. By keys of [`LockfileGraph::packages`].
    pub fn found_by_npm_copies(&self) -> BTreeMap<&str, Vec<(String, &str)>> {
        let by_key = self.dep_paths_by_key();
        let mut found: BTreeMap<&str, Vec<(String, &str)>> = BTreeMap::new();
        for copy in self.npm_copies().values() {
            for package in by_key.get(&copy.package).into_iter().flatten() {
                let finds = copy.finds.iter().flat_map(|(name, key)| {
                    let children = by_key.get(key).into_iter().flatten();
                    children.map(|child| (name.clone(), *child))
                });
                found.entry(package).or_default().extend(finds);
            }
        }
        found
    }

    /// The keys of [`LockfileGraph::packages`] by `name@version`.
    fn dep_paths_by_key(&self) -> BTreeMap<String, Vec<&str>> {
        let mut by_key: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for dep_path in self.packages.keys() {
            let key = canonical_key_from_dep_path(dep_path);
            by_key.entry(key).or_default().push(dep_path);
        }
        by_key
    }

    /// Add to `reached` what the copies of its packages find, and all below that.
    pub(crate) fn reach_npm_copies(&self, reached: &mut HashSet<String>) {
        if self.kept_npm_copies.is_empty() {
            return;
        }
        let by_key = self.dep_paths_by_key();
        loop {
            let is_reached = |key: &String| {
                let copies = by_key.get(key).into_iter().flatten();
                copies.copied().any(|dep_path| reached.contains(dep_path))
            };
            let copies = self.kept_npm_copies.values();
            let found: Vec<&str> = copies
                .filter(|copy| is_reached(&copy.package))
                .flat_map(|copy| copy.finds.values())
                .filter_map(|key| by_key.get(key))
                .flatten()
                .copied()
                .filter(|dep_path| !reached.contains(*dep_path))
                .collect();
            if found.is_empty() {
                return;
            }
            reached.extend(self.transitive_closure(found));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DepType, DirectDep, LocalSource};

    fn package(name: &str, version: &str) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            ..Default::default()
        }
    }

    /// `w` with the version of `u` that its record has, beside some more versions of `u`.
    fn graph(bound: &str, versions: &[&str]) -> LockfileGraph {
        let mut w = package("w", "1.0.0");
        w.dependencies.insert("u".to_string(), bound.to_string());
        let versions = versions.iter().map(|version| package("u", version));
        let packages = [w].into_iter().chain(versions);
        LockfileGraph {
            packages: packages.map(|it| (it.dep_path.clone(), it)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_copy_goes_by_its_record_once_that_is_bound_anew() {
        let mut existing = graph("1.0.0", &["1.0.0", "1.1.0"]);
        let copy = NpmCopy {
            package: "w@1.0.0".to_string(),
            finds: [("u".to_string(), "u@1.1.0".to_string())].into(),
            ..Default::default()
        };
        let at = "node_modules/n/node_modules/w".to_string();
        existing.kept_npm_copies.insert(at, copy);

        let mut resolved = graph("1.0.0", &["1.0.0"]);
        resolved.keep_tree(&existing, &JudgedFinds::new(), |_, _| false);
        assert_eq!(resolved.kept_npm_copies, existing.kept_npm_copies);
        assert!(resolved.packages.contains_key("u@1.1.0"));

        let mut resolved = graph("2.0.0", &["2.0.0"]);
        resolved.keep_tree(&existing, &JudgedFinds::new(), |_, _| false);
        assert!(resolved.kept_npm_copies.is_empty());
        assert!(!resolved.packages.contains_key("u@1.1.0"));

        // It keeps what is asked for there, unless a project has a folder as `u` now.
        let judged = JudgedFinds::from([(
            ["w@1.0.0", "u", "u@1.1.0"],
            BTreeMap::from([("node_modules/n/node_modules/w", true)]),
        )]);
        for (is_folder, stays) in [(false, true), (true, false)] {
            let mut resolved = graph("2.0.0", &["2.0.0"]);
            if is_folder {
                let u = resolved.packages.get_mut("u@2.0.0").unwrap();
                u.local_source = Some(LocalSource::Link("u".into()));
            }
            resolved.keep_tree(&existing, &judged, |_, _| false);
            assert_eq!(resolved.packages.contains_key("u@1.1.0"), stays);
        }
    }

    #[test]
    fn what_found_a_dropped_copy_gets_the_one_above_it() {
        let mut new = package("new", "1.0.0");
        new.dependencies.insert("z".into(), "1.0.0".into());
        let mut z = package("z", "1.0.0");
        z.dependencies.insert("y".into(), "1.0.0".into());
        let packages = [new, z, package("z", "1.1.0"), package("y", "1.0.0")];
        let row = |name: &str, dep_path: &str| DirectDep {
            name: name.to_string(),
            dep_path: dep_path.to_string(),
            dep_type: DepType::Production,
            specifier: None,
        };
        let one = "packages/one/node_modules/z".to_string();
        let nested = "node_modules/new/node_modules/z".to_string();
        let mut graph = LockfileGraph {
            importers: BTreeMap::from([
                (
                    ".".into(),
                    vec![row("new", "new@1.0.0"), row("z", "z@1.1.0")],
                ),
                ("packages/one".into(), vec![row("z", "z@1.0.0")]),
            ]),
            packages: packages.map(|it| (it.dep_path.clone(), it)).into(),
            npm_tree: [
                ("node_modules/new", "new@1.0.0"),
                (&nested, "z@1.0.0"),
                ("node_modules/y", "y@1.0.0"),
                ("node_modules/z", "z@1.1.0"),
                (&one, "z@1.0.0"),
            ]
            .map(|(at, key)| (at.to_string(), NpmNode::Package(key.to_string())))
            .into(),
            ..Default::default()
        };
        graph.drop_npm_places(&BTreeSet::from([nested, one]));
        assert_eq!(graph.packages["new@1.0.0"].dependencies["z"], "1.1.0");
        assert_eq!(graph.importers["packages/one"][0].dep_path, "z@1.1.0");
        // And nothing leads to `y` any more.
        let left: Vec<&String> = graph.packages.keys().collect();
        assert_eq!(left, ["new@1.0.0", "z@1.1.0"]);
    }
}
