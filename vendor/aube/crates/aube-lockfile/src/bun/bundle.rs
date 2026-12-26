//! What a package ships in its tarball, as `bun.lock` records it.
//!
//! Bun resolves a package's `bundleDependencies` from the registry like any
//! dependency and lists them below the package, marked `"bundled": true`. What those
//! depend on is there as well, unmarked. It installs none of it, since the tarball has
//! its own copies. A resolve here never reaches these packages, so what a `bun.lock`
//! has of them stays with the package that ships them, and the writer puts it back
//! beneath wherever that package lands.

use super::raw::BunEntry;
use super::source::{bun_key_to_alias_name, resolve_nested_bun, split_ident};
use crate::BunBundled;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The bundles in a lockfile's `packages`, by the key of the package that ships each.
/// This takes the marks off `entries`: a mark is about one copy of a package, and what
/// an entry says goes for every copy.
pub(super) fn take(
    packages: &BTreeMap<String, Vec<Value>>,
    entries: &mut BTreeMap<String, BunEntry>,
) -> BTreeMap<String, Vec<BunBundled>> {
    let mut marked = BTreeSet::new();
    for (key, entry) in entries.iter_mut() {
        if entry.meta.extra.remove("bundled") == Some(Value::Bool(true)) {
            marked.insert(key.clone());
        }
    }
    let mut reached: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for key in &marked {
        let name = bun_key_to_alias_name(key);
        // Nub used to mark a project's own copy too, which nothing ships.
        let bundler = key.strip_suffix(&name).and_then(|it| it.strip_suffix('/'));
        let Some(bundler) = bundler.filter(|it| lists(entries, it, &name)) else {
            continue;
        };
        let bundle = reached.entry(bundler.to_string()).or_default();
        let below = format!("{bundler}/");
        // What the package depends on itself is installed for it, and the copy that it
        // ships finds that. The entry stays with the dependency.
        let is_its_own = |key: &str| {
            let name = bun_key_to_alias_name(key);
            !marked.contains(key) && key[below.len()..] == name && lists(entries, bundler, &name)
        };
        let mut queue = vec![key.clone()];
        while let Some(key) = queue.pop() {
            if !key.starts_with(&below) || is_its_own(&key) || !bundle.insert(key.clone()) {
                continue;
            }
            let is_entry = |key: &str| entries.contains_key(key);
            let names = dependencies(&entries[&key]);
            queue.extend(names.filter_map(|name| resolve_nested_bun(&key, name, is_entry)));
        }
    }
    let bundled = |bundler: &str, key: &String| {
        let (_, version) = split_ident(&entries[key].ident)?;
        Some(BunBundled {
            package: format!("{}@{version}", bun_key_to_alias_name(key)),
            path: names_in(&key[bundler.len() + 1..]),
            entry: Value::Array(packages[key].clone()),
        })
    };
    reached
        .into_iter()
        .map(|(bundler, keys)| {
            let bundle = keys.iter().filter_map(|key| bundled(&bundler, key));
            let bundle = bundle.collect();
            (bundler, bundle)
        })
        .collect()
}

fn dependencies(entry: &BunEntry) -> impl Iterator<Item = &String> {
    let meta = &entry.meta;
    (meta.dependencies.keys())
        .chain(meta.optional_dependencies.keys())
        .chain(meta.peer_dependencies.keys())
}

/// Whether the entry `key` lists `name`, which a workspace project's never does.
fn lists(entries: &BTreeMap<String, BunEntry>, key: &str, name: &str) -> bool {
    let entry = entries.get(key);
    entry.is_some_and(|entry| dependencies(entry).any(|it| it == name))
}

/// The names of the packages on the path `key`, a scope's slash being part of one.
fn names_in(key: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for part in key.split('/') {
        match names.last_mut() {
            Some(scope) if scope.starts_with('@') && !scope.contains('/') => {
                scope.push('/');
                scope.push_str(part);
            }
            _ => names.push(part.to_string()),
        }
    }
    names
}
