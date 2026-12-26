//! What npm's tree has beyond the edges of the graph, which a resolve would lose.
//!
//! npm installs a version at several places and leaves each copy with what it finds from
//! there, as long as that is in range. The graph has one record per version, with the edges
//! of one copy, and a resolve starts from the records. Written back from them alone, every
//! copy would get what that one has, which moves packages nobody asked about. And npm keeps
//! the version that it once installed for a peer, while a resolve can bind the peer to
//! another one and lose it.

use super::canonical_key_from_dep_path;
use super::layout::resolve_nested;
use crate::{LockedPackage, LockfileGraph, NpmNode, resolve_dep_edge};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

/// A copy in npm's tree, with what its record in [`LockfileGraph::packages`] doesn't say.
/// The keys are `name@version`: it is about packages from a registry alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpmCopy {
    pub package: String,
    /// The version it finds, by name, of each peer and of a dependency for which the record
    /// has another one.
    pub finds: BTreeMap<String, String>,
}

impl LockfileGraph {
    /// The copies that find something the graph's edges don't tell, by install path. They
    /// follow from npm's tree, and are left to be asked for because an install that changes
    /// nothing doesn't need them. A resolved graph has no tree, only what it took over.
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
            let find = |(name, tail): (&String, &String)| {
                let found = resolve_nested(at, name, &self.npm_tree)?;
                // Less a link, and what a package ships.
                let (found, _) = package_at(&found)?;
                let is_peer = !record.declared_dependencies.contains_key(name);
                let is_recorded =
                    |key: String| canonical_key_from_dep_path(&key).as_str() == found.as_str();
                let is_told = !is_peer && self.edge_target(name, tail).is_some_and(is_recorded);
                (!is_told).then(|| (name.clone(), found.clone()))
            };
            let finds: BTreeMap<_, _> = record.dependencies.iter().filter_map(find).collect();
            let package = key.clone();
            (!finds.is_empty()).then(|| (at.clone(), NpmCopy { package, finds }))
        };
        Cow::Owned(self.npm_tree.keys().filter_map(copy).collect())
    }

    /// Take over from `existing`, the lockfile that this graph was resolved from, what its
    /// copies find, with the versions that only they have. A copy goes by its record where
    /// the resolve has bound the dependency anew, and where a package's dependency on what
    /// is locked for it `moves`, which can be further down as well.
    pub fn keep_tree(
        &mut self,
        existing: &Self,
        moves: impl Fn(&LockedPackage, &str, &LockedPackage) -> bool,
    ) {
        let edge = |graph: &Self, package: &str, name: &str| {
            let tail = graph.packages.get(package)?.dependencies.get(name)?;
            resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))
        };
        let copies = existing.npm_copies();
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
                    let version = existing.packages.get(found);
                    edge(self, &copy.package, name) == edge(existing, &copy.package, name)
                        && !version.is_some_and(|version| moves(record, name, version))
                        && self.bring_back(existing, found, &moves)
                });
                if !finds.is_empty() {
                    let package = copy.package.clone();
                    self.kept_npm_copies
                        .insert(at.clone(), NpmCopy { package, finds });
                }
            }
        }
    }

    /// Add the version `key` of `existing` with all below it, unless something there `moves`.
    fn bring_back(
        &mut self,
        existing: &Self,
        key: &str,
        moves: &impl Fn(&LockedPackage, &str, &LockedPackage) -> bool,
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
                let Some((key, version)) = found else {
                    continue;
                };
                if moves(package, name, version) {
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

    /// Add to `reached` what the copies of its packages find, and all below that.
    pub(crate) fn reach_npm_copies(&self, reached: &mut HashSet<String>) {
        if self.kept_npm_copies.is_empty() {
            return;
        }
        let mut by_key: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for dep_path in self.packages.keys() {
            let key = canonical_key_from_dep_path(dep_path);
            by_key.entry(key).or_default().push(dep_path);
        }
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

    /// `w` with the version of `u` that its record has, beside some more versions of `u`.
    fn graph(bound: &str, versions: &[&str]) -> LockfileGraph {
        let package = |name: &str, version: &str| LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            ..Default::default()
        };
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
        };
        let at = "node_modules/n/node_modules/w".to_string();
        existing.kept_npm_copies.insert(at, copy);

        let mut resolved = graph("1.0.0", &["1.0.0"]);
        resolved.keep_tree(&existing, |_, _, _| false);
        assert_eq!(resolved.kept_npm_copies, existing.kept_npm_copies);
        assert!(resolved.packages.contains_key("u@1.1.0"));

        let mut resolved = graph("2.0.0", &["2.0.0"]);
        resolved.keep_tree(&existing, |_, _, _| false);
        assert!(resolved.kept_npm_copies.is_empty());
        assert!(!resolved.packages.contains_key("u@1.1.0"));
    }
}
