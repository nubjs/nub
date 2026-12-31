//! The lockfile that a write replaces. npm keeps its version, its places and what it says
//! of each copy, so an install that adds one package leaves the rest of the file alone.

use super::bundle::TREE_FLAGS;
use crate::LockedPackage;
use aube_util::named_registry::aliased_version;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// An entry as the file has it.
pub(super) type Entry = Map<String, Value>;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Existing {
    #[serde(rename = "lockfileVersion")]
    version: Option<u32>,
    /// By install path.
    pub(super) packages: BTreeMap<String, Entry>,
    /// The older section, which version 2 has beside `packages`.
    pub(super) dependencies: Entry,
}

impl Existing {
    /// The lockfile at `path`, or an empty one.
    pub(super) fn read(path: &Path) -> Self {
        let mut existing: Self = crate::read_lockfile(path)
            .ok()
            .and_then(|content| crate::parse_json(path, &content).ok())
            .unwrap_or_default();
        if existing.version.unwrap_or(1) < 2 && !existing.dependencies.is_empty() {
            existing.version = Some(1);
            existing.packages = super::read::version_1_places(&existing.dependencies);
        }
        super::read::normalize_install_path_prefixes(&mut existing.packages, |entry| {
            if !is_set(entry, "link") {
                return None;
            }
            match entry.get_mut("resolved") {
                Some(Value::String(target)) => Some(target),
                _ => None,
            }
        });
        existing
    }

    /// The version to write. npm leaves a lockfile at version 2, and moves version 1 to 3.
    pub(super) fn written_version(&self) -> u32 {
        match self.version {
            Some(2) => 2,
            _ => 3,
        }
    }

    /// The tree the file records, of what the graph still holds: its packages by
    /// install path, as canonical keys, its links, and where it has a package the graph no
    /// longer holds. A copy a package's tarball ships is the writer's to put back from the
    /// bundler, so it is left out, as is one older npm lists for a linked directory outside
    /// the project.
    pub(super) fn seed(&self, canonical: &BTreeMap<String, &LockedPackage>) -> super::place::Seed {
        let mut seed = super::place::Seed {
            is_rewrite: self.version.is_some(),
            ..Default::default()
        };
        let in_bundle = |at: &str| {
            self.packages
                .get(at)
                .is_some_and(|it| is_set(it, "inBundle"))
        };
        for (at, entry) in &self.packages {
            if !is_installed(at) {
                continue;
            }
            if is_set(entry, "link") {
                if let Some(target) = text(entry, "resolved") {
                    let links = if is_installed(target) {
                        &mut seed.pointers
                    } else {
                        &mut seed.links
                    };
                    links.insert(at.clone(), target.to_string());
                }
                continue;
            }
            if in_bundle(at) && super::bundle::shipping_bundler(at, in_bundle).is_some() {
                continue;
            }
            let Some(key) = key_of(at, entry, |key| canonical.contains_key(key)) else {
                continue;
            };
            if canonical.contains_key(&key) {
                seed.placed.insert(at.clone(), key);
            } else {
                seed.dropped.insert(at.clone());
            }
        }
        let placed = &seed.placed;
        seed.pointers.retain(|_, copy| placed.contains_key(copy));
        seed
    }

    /// The copies of each package, by its name in the tree and its version.
    pub(super) fn copies(&self) -> BTreeMap<String, Vec<&Entry>> {
        let mut copies: BTreeMap<String, Vec<&Entry>> = BTreeMap::new();
        let packages = self.packages.iter();
        for (at, entry) in packages.filter(|(at, entry)| is_installed(at) && !is_set(entry, "link"))
        {
            if let Some(key) = key_of(at, entry, |_| true) {
                copies.entry(key).or_default().push(entry);
            }
        }
        copies
    }

    /// `entry`, the one for `at`, in the words of the file, if that has the same package
    /// there and `entry` knows nothing new about it. A lockfile can say more of one copy
    /// than of another, such as a `license` or an `integrity`, and the graph has one
    /// record for all of them. The flags are those of `entry`.
    pub(super) fn retold(
        &self,
        at: &str,
        entry: &Entry,
        copies: &BTreeMap<String, Vec<&Entry>>,
    ) -> Option<Entry> {
        // Version 4 has fields that go with others the writer doesn't know, and version 1
        // lacks most of them.
        if !matches!(self.version, Some(2 | 3)) {
            return None;
        }
        let recorded = self.packages.get(at)?;
        let same = |key: &str| recorded.get(key) == entry.get(key);
        let has_all = |section: &str| {
            let Some(asked) = entry.get(section).and_then(Value::as_object) else {
                return true;
            };
            let listed = recorded.get(section).and_then(Value::as_object);
            listed.is_some_and(|listed| {
                asked
                    .iter()
                    .all(|(name, range)| listed.get(name) == Some(range))
            })
        };
        let copies = copies.get(&key_of(at, recorded, |_| true)?)?;
        let is_known = |key: &str| match entry.get(key) {
            None => true,
            value => copies.iter().any(|copy| copy.get(key) == value),
        };
        // Of a repository, the commit is what counts. npm never compares the checksum, which
        // depends on how the archive was made, and leaves it out of some entries.
        let is_same_commit = || {
            let source = |it| super::source::local_git_source_from_resolved(it);
            same("resolved") && text(entry, "resolved").and_then(source).is_some()
        };
        let own = [
            "name",
            "version",
            "link",
            "packageExtensionsApplied",
            "patched",
        ];
        let holds = own.into_iter().all(same)
            && is_known("resolved")
            && (is_known("integrity") || is_same_commit())
            && SECTIONS.into_iter().all(has_all);
        if !holds {
            return None;
        }
        let mut retold = recorded.clone();
        for flag in TREE_FLAGS {
            match entry.get(flag) {
                Some(value) => retold.insert(flag.to_string(), value.clone()),
                None => retold.shift_remove(flag),
            };
        }
        Some(retold)
    }
}

/// What a package lists of others in its entry.
const SECTIONS: [&str; 3] = ["dependencies", "optionalDependencies", "peerDependencies"];

pub(super) fn text<'e>(entry: &'e Entry, key: &str) -> Option<&'e str> {
    entry.get(key)?.as_str()
}

pub(super) fn is_set(entry: &Entry, flag: &str) -> bool {
    entry.get(flag) == Some(&Value::Bool(true))
}

/// Whether `at` is in some `node_modules` of the project.
fn is_installed(at: &str) -> bool {
    super::read::inside_project(at)
        && (at.starts_with("node_modules/") || at.contains("/node_modules/"))
}

/// The key of the package that `entry` has at `at`. For an alias it says what that stands for
/// if `is_key` knows that key.
fn key_of(at: &str, entry: &Entry, is_key: impl Fn(&str) -> bool) -> Option<String> {
    let name = super::layout::package_name_from_install_path(at)?;
    let version = text(entry, "version")?;
    let package = text(entry, "name").filter(|package| *package != name);
    let told_apart = package.map(|it| format!("{name}@{}", aliased_version(it, version)));
    let told_apart = told_apart.filter(|key| is_key(key));
    Some(told_apart.unwrap_or_else(|| format!("{name}@{version}")))
}
