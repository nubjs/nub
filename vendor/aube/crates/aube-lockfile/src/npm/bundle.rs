//! Bundled dependencies, as npm's lockfile records them.
//!
//! A package's `bundleDependencies` ship inside its tarball, and npm writes
//! each package it finds for them there as an entry of its own, at the path
//! the tarball ships it and flagged `inBundle`: Arborist reads the extracted
//! tree (`reify`'s `loadBundlesAndUpdateTrees`, or `buildIdealTree` cracking
//! the tarball open under `--package-lock-only`). The resolver never reaches
//! these packages, so they ride on their bundler as [`BundledPackage`]s, and
//! the writer puts them beneath wherever the bundler lands.

use crate::{BundledPackage, LockedPackage};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The flags npm derives from the tree rather than from the package.
pub(super) const TREE_FLAGS: [&str; 6] = [
    "dev",
    "devOptional",
    "extraneous",
    "inBundle",
    "optional",
    "peer",
];

/// What npm records of the packages `bundler`'s tarball ships: those a
/// bundled dependency reaches, each dependency resolved from where it sits
/// as Node resolves it, never above the bundler. `dirs` holds the
/// `package.json` of every package directory under the tarball's
/// `node_modules/`, keyed by its path below it (`form-data`,
/// `form-data/node_modules/async`).
pub fn read_bundle(
    bundler: &LockedPackage,
    dirs: &BTreeMap<String, aube_manifest::PackageJson>,
) -> Vec<BundledPackage> {
    let paths: BTreeSet<&str> = dirs.keys().map(String::as_str).collect();
    let mut reached = BTreeSet::new();
    let mut queue: VecDeque<&str> = bundler
        .bundled_dependencies
        .iter()
        .filter_map(|name| resolve(&paths, "", name))
        .collect();
    while let Some(path) = queue.pop_front() {
        if !reached.insert(path) {
            continue;
        }
        let manifest = &dirs[path];
        let names = manifest
            .dependencies
            .keys()
            .chain(manifest.optional_dependencies.keys())
            .chain(manifest.peer_dependencies.keys());
        queue.extend(names.filter_map(|name| resolve(&paths, path, name)));
    }
    reached
        .into_iter()
        .map(|path| BundledPackage {
            path: path.to_string(),
            entry: super::write::bundled_entry(folder_name(path), &dirs[path]),
        })
        .collect()
}

/// For each of `bundler`'s bundled packages, whether only optional edges
/// reach it, the bundler's own included, which makes it `optional`
/// whatever its bundler is.
pub(super) fn optional_within(bundler: &LockedPackage) -> Vec<bool> {
    let records = bundler.bundled();
    if records.is_empty() {
        return Vec::new();
    }
    let paths: BTreeSet<&str> = records.iter().map(|r| r.path.as_str()).collect();
    let by_path: BTreeMap<&str, &Map<String, Value>> = records
        .iter()
        .map(|r| (r.path.as_str(), &r.entry))
        .collect();
    let reach = |follow_optional: bool| {
        let mut reached = BTreeSet::new();
        let mut queue: VecDeque<&str> = bundler
            .bundled_dependencies
            .iter()
            .filter(|name| follow_optional || !bundler.declared_optional.contains(*name))
            .filter_map(|name| resolve(&paths, "", name))
            .collect();
        while let Some(path) = queue.pop_front() {
            if !reached.insert(path) {
                continue;
            }
            for (name, optional) in entry_edges(by_path[path]) {
                if optional && !follow_optional {
                    continue;
                }
                queue.extend(resolve(&paths, path, name));
            }
        }
        reached
    };
    let any = reach(true);
    let required = reach(false);
    records
        .iter()
        .map(|r| any.contains(r.path.as_str()) && !required.contains(r.path.as_str()))
        .collect()
}

/// The package whose tarball ships the `inBundle` entry at `install_path`:
/// the nearest entry above it that is not itself in a bundle, where that is
/// a package. A bundle of the root or a workspace member is none: those
/// install what they bundle like anything else.
pub(super) fn shipping_bundler(
    install_path: &str,
    in_bundle: impl Fn(&str) -> bool,
) -> Option<&str> {
    let mut bundler = install_path;
    loop {
        match bundler.rsplit_once("/node_modules/") {
            Some((parent, _)) => {
                bundler = parent;
                if !in_bundle(bundler) {
                    break;
                }
            }
            // Bundled all the way up: the root's bundle.
            None => return None,
        }
    }
    bundler.contains("node_modules/").then_some(bundler)
}

/// The bundles an npm lockfile records, by the install path of the package
/// that ships each: every `inBundle` entry whose bundler is a package, not
/// the root or a workspace member, which install what they bundle.
pub(super) fn from_lockfile(
    packages: &Map<String, Value>,
) -> BTreeMap<String, Vec<BundledPackage>> {
    let in_bundle = |path: &str| {
        packages
            .get(path)
            .and_then(|entry| entry.get("inBundle"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let mut bundles: BTreeMap<String, Vec<BundledPackage>> = BTreeMap::new();
    for (install_path, entry) in packages {
        let Some(entry) = entry.as_object().filter(|_| in_bundle(install_path)) else {
            continue;
        };
        let Some(bundler) = shipping_bundler(install_path, in_bundle) else {
            continue;
        };
        let mut entry = entry.clone();
        entry.retain(|key, _| !TREE_FLAGS.contains(&key.as_str()));
        bundles
            .entry(bundler.to_string())
            .or_default()
            .push(BundledPackage {
                path: install_path[bundler.len() + "/node_modules/".len()..].to_string(),
                entry,
            });
    }
    bundles
}

/// The package directory `name` resolves to from `from` (`""` for the
/// bundler itself), looking in each `node_modules/` up to the bundler's.
fn resolve<'p>(paths: &BTreeSet<&'p str>, from: &str, name: &str) -> Option<&'p str> {
    let mut dir = from;
    loop {
        let candidate = if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/node_modules/{name}")
        };
        if let Some(found) = paths.get(candidate.as_str()) {
            return Some(found);
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir
            .rsplit_once("/node_modules/")
            .map_or("", |(parent, _)| parent);
    }
}

/// A recorded entry's dependency edges, each with whether it is optional.
fn entry_edges(entry: &Map<String, Value>) -> impl Iterator<Item = (&str, bool)> {
    let names = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|map| map.keys().map(String::as_str))
    };
    let optional_peer = |name: &str| {
        entry
            .get("peerDependenciesMeta")
            .and_then(|meta| meta.get(name)?.get("optional")?.as_bool())
            .unwrap_or(false)
    };
    names("dependencies")
        .map(|name| (name, false))
        .chain(names("optionalDependencies").map(|name| (name, true)))
        .chain(names("peerDependencies").map(move |name| (name, optional_peer(name))))
}

/// The folder a bundled package sits in: the last segment of its path, two
/// for a scoped name.
fn folder_name(path: &str) -> &str {
    path.rsplit_once("/node_modules/")
        .map_or(path, |(_, folder)| folder)
}
