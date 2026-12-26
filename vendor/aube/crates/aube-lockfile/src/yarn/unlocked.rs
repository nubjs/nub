//! What the project's `resolutions` ask for and a Yarn 1 lockfile has otherwise.
//!
//! Yarn 1 installs from such a lockfile, with `--frozen-lockfile` as well: it resolves
//! what the entries say now, and goes back to the declared range where there's none left.
//! It has one package for each pattern (`leaf@^1.0.0`), so an entry for one package's
//! dependency also moves that of any other that asks for it with the same text.

use super::classic::{Asker, Resolution, Walk, follow};
use super::{unlocked_resolution, version_satisfies};
use crate::{DirectDep, LockedPackage, UnlockedResolution};
use std::collections::{BTreeMap, BTreeSet};

/// A project's dependency that the lockfile has a package for.
pub(super) struct Direct<'a> {
    pub importer: &'a str,
    /// The project's name, if it is a member.
    pub member: Option<&'a str>,
    pub name: &'a str,
    pub pattern: String,
}

struct Asked {
    by: Asker,
    pattern: String,
    /// The key of the package it leads to, if there is one.
    key: Option<String>,
    /// The places of the entries that are for it, one for each path that leads here.
    entries: BTreeSet<usize>,
}

/// The lockfile as read so far.
pub(super) struct Read<'a> {
    pub resolutions: &'a [Resolution<'a>],
    pub direct: Vec<Direct<'a>>,
    /// The key of the package that each pattern is locked to.
    pub locked: &'a BTreeMap<String, String>,
    /// See [`left_by_an_entry`].
    pub left: BTreeSet<&'a str>,
    /// The names of the dependencies whose pattern isn't in the lockfile.
    pub without_entry: &'a BTreeSet<String>,
    /// The version of each workspace member, by name.
    pub members: &'a BTreeMap<String, String>,
}

/// Finds what is to be resolved, and moves a dependency that is only locked under another
/// entry's pattern than the one that is for it now.
pub(super) fn unlocked_resolutions(
    read: &Read<'_>,
    importers: &mut BTreeMap<String, Vec<DirectDep>>,
    packages: &mut BTreeMap<String, LockedPackage>,
) -> Vec<UnlockedResolution> {
    let mut by_name: BTreeMap<&str, Vec<&Resolution>> = BTreeMap::new();
    for entry in read.resolutions.iter().filter(|it| it.is_followed()) {
        by_name.entry(&entry.name).or_default().push(entry);
    }
    let mut unlocked = Vec::new();
    let mut moves: Vec<(Asker, &str, &str)> = Vec::new();
    for (name, entries) in &by_name {
        if read.is_in_order(name, entries, packages) {
            continue;
        }
        let mut by_pattern: BTreeMap<String, Vec<Asked>> = BTreeMap::new();
        for asked in read.askers(name, entries, importers, packages) {
            let pattern = asked.pattern.clone();
            by_pattern.entry(pattern).or_default().push(asked);
        }
        // A target can be a pattern that another entry is for, by way of one of those that ask
        // for it. Yarn has that one's version there, and leaves it.
        let is_shared = |target: &String| {
            let asked = by_pattern.get(target).into_iter().flatten();
            let mut others = asked.flat_map(|it| &it.entries).map(|it| entries[*it]);
            others.any(|it| {
                read.target_key(it)
                    .is_some_and(|key| read.locked.get(target) == Some(key))
            })
        };
        let target_key = |entry: &Resolution| {
            let target = entry.pattern();
            let shared = || read.locked.get(&target).filter(|_| is_shared(&target));
            read.target_key(entry).or_else(shared)
        };
        for (pattern, asked) in &by_pattern {
            let is_settled = |it: &Asked| {
                let mut own = it.entries.iter().map(|entry| entries[*entry]);
                own.any(|entry| {
                    let key = it.key.as_ref();
                    key.is_some_and(|key| {
                        target_key(entry) == Some(key) || read.is_met(entry, key, packages)
                    })
                })
            };
            // Each that has an entry, and isn't what that asks for.
            let open: Vec<(&Asked, &Resolution)> = asked
                .iter()
                .filter(|it| !is_settled(it))
                .filter_map(|it| Some((it, entries[*it.entries.first()?])))
                .collect();
            // Yarn has the target of each entry in the lockfile, and can still have left the
            // dependencies where they were, for a path to one of several that ask for the same
            // pattern.
            let is_new = |(_, entry): &&(_, &Resolution)| {
                entry.is_for_every_dependency() || target_key(entry).is_none()
            };
            if let Some((_, new)) = open.iter().find(is_new) {
                for it in asked.iter().filter(|it| !is_settled(it)) {
                    let entry = it.entries.first().map_or(new, |entry| &entries[*entry]);
                    if let Some(key) = target_key(entry) {
                        moves.push((it.by.clone(), name, key));
                        continue;
                    }
                    let (key, target) = (Some(entry.key), entry.target);
                    let unlocked = unlocked_resolution(&mut unlocked, key, name, target);
                    read.add(&it.by, unlocked);
                }
            } else if asked.iter().all(|it| it.entries.is_empty()) {
                for it in asked {
                    read.add_if_left(&it.by, name, pattern, it.key.as_deref(), &mut unlocked);
                }
            } else {
                let is_kept = open.len() < asked.len();
                for (it, entry) in open {
                    if let Some(key) = target_key(entry)
                        && !(is_kept && it.key.is_some())
                    {
                        moves.push((it.by.clone(), name, key));
                    }
                }
            }
        }
    }
    if !read.left.is_empty() {
        let mut add = |by: Asker, name: &str, pattern: &str, key: Option<&str>| {
            if !by_name.contains_key(name) {
                read.add_if_left(&by, name, pattern, key, &mut unlocked);
            }
        };
        for (index, direct) in read.direct.iter().enumerate() {
            let key = read.direct_key(direct, importers);
            add(Asker::Project(index), direct.name, &direct.pattern, key);
        }
        for key in super::reached(importers.values().flatten(), packages) {
            let package = &packages[&key];
            for (name, range) in &package.declared_dependencies {
                let edge = package.dependencies.get(name);
                let to = edge.and_then(|tail| target(packages, name, tail));
                let (by, pattern) = (Asker::Package(key.clone()), format!("{name}@{range}"));
                add(by, name, &pattern, to.as_deref());
            }
        }
    }
    for (by, name, key) in moves {
        let direct = match &by {
            Asker::Package(package) => {
                let Some(package) = packages.get_mut(package) else {
                    continue;
                };
                let tail = crate::npm::dep_path_tail(name, key);
                let optional = &mut package.optional_dependencies;
                for edges in [&mut package.dependencies, optional] {
                    if let Some(edge) = edges.get_mut(name) {
                        *edge = tail.to_string();
                    }
                }
                continue;
            }
            Asker::Project(index) => importers.get_mut(read.direct[*index].importer),
        };
        for dep in direct.into_iter().flatten().filter(|dep| dep.name == name) {
            dep.dep_path = key.to_string();
        }
    }
    unlocked
}

/// The patterns that are locked to a version outside their range. An entry has left them there,
/// and Yarn 1 resolves them again unless one still is for what asks for them. It would do so on
/// each install for a prerelease that the range has no word of, and end up with what is locked.
pub(super) fn left_by_an_entry<'a>(
    locked: &'a BTreeMap<String, String>,
    packages: &BTreeMap<String, LockedPackage>,
) -> BTreeSet<&'a str> {
    let is_left = |(pattern, key): &(&String, &String)| {
        let Some(package) = packages.get(*key) else {
            return false;
        };
        let range = pattern.strip_prefix(&package.name);
        let Some(range) = range.and_then(|it| it.strip_prefix('@')) else {
            return false;
        };
        let version = package.version.split(['-', '+']).next().unwrap_or_default();
        package.local_source.is_none()
            && range != package.version
            && aube_semver::parse_range(range).is_ok()
            && node_semver::Version::parse(version).is_ok()
            && !version_satisfies(&package.version, range)
            && !version_satisfies(version, range)
    };
    let left = locked.iter().filter(is_left);
    left.map(|(pattern, _)| pattern.as_str()).collect()
}

fn target(packages: &BTreeMap<String, LockedPackage>, name: &str, tail: &str) -> Option<String> {
    crate::resolve_dep_edge(name, tail, |key| packages.contains_key(key))
}

impl<'a> Read<'a> {
    fn add(&self, by: &Asker, unlocked: &mut UnlockedResolution) {
        match by {
            Asker::Project(index) => {
                let importer = self.direct[*index].importer;
                unlocked.projects.insert(importer.to_string())
            }
            Asker::Package(package) => unlocked.packages.insert(package.clone()),
        };
    }

    /// The key of the package that Yarn locked for `entry`. Where the lockfile has the pattern
    /// from another entry, with that one's version, it is not what this one asks for.
    fn target_key(&self, entry: &Resolution) -> Option<&'a String> {
        let pattern = entry.pattern();
        let key = self.locked.get(&pattern)?;
        (!self.left.contains(pattern.as_str())).then_some(key)
    }

    /// Whether what asks for `name` is locked under one of its `entries`, or nothing does.
    fn is_in_order(
        &self,
        name: &str,
        entries: &[&Resolution],
        packages: &BTreeMap<String, LockedPackage>,
    ) -> bool {
        let prefix = format!("{name}@");
        let of_name = |it: &&String| it.starts_with(&prefix);
        if self.without_entry.contains(name) {
            return false;
        }
        let mut keys = packages.range(prefix.clone()..).map(|(key, _)| key);
        if !keys.next().is_some_and(|key| of_name(&key)) {
            return true;
        }
        let targets: Vec<_> = entries.iter().map(|it| self.target_key(it)).collect();
        let patterns = self.locked.range(prefix.clone()..);
        let mut patterns = patterns.take_while(|(pattern, _)| of_name(pattern));
        !targets.contains(&None)
            && patterns.all(|(pattern, key)| {
                targets.contains(&Some(key))
                    && !(self.left.contains(pattern.as_str())
                        && entries.iter().any(|it| !it.is_for_every_dependency()))
            })
    }

    /// Whether the package with this key is what `entry` asks for, whatever it is locked for.
    fn is_met(
        &self,
        entry: &Resolution,
        key: &str,
        packages: &BTreeMap<String, LockedPackage>,
    ) -> bool {
        let member = self.members.get(&entry.name);
        match packages.get(key) {
            Some(package) => entry.can_be(package, member.map(String::as_str)),
            // One member's dependency on another has no package.
            None => member.is_some_and(|version| version_satisfies(version, entry.target)),
        }
    }

    /// What depends on `name`, with the entries that are for each.
    fn askers(
        &self,
        name: &'a str,
        entries: &[&'a Resolution<'a>],
        importers: &BTreeMap<String, Vec<DirectDep>>,
        packages: &BTreeMap<String, LockedPackage>,
    ) -> Vec<Asked> {
        let direct = self.direct.iter().map(|it| {
            let key = self.direct_key(it, importers).map(str::to_string);
            (it.member, it.name, key)
        });
        let edges = |key: &str| -> Vec<(&str, Option<String>)> {
            let edges = packages
                .get(key)
                .into_iter()
                .flat_map(|it| &it.dependencies);
            edges
                .map(|(name, tail)| (name.as_str(), target(packages, name, tail)))
                .collect()
        };
        let walk = Walk {
            name,
            resolutions: entries,
            is_whole: true,
        };
        let mut asked: BTreeMap<Asker, Asked> = BTreeMap::new();
        follow(&walk, direct, edges, |by, key, entry| {
            let pattern = match by {
                Asker::Project(index) => self.direct[*index].pattern.clone(),
                Asker::Package(package) => {
                    let declared = &packages[package].declared_dependencies;
                    let Some(range) = declared.get(name) else {
                        return;
                    };
                    format!("{name}@{range}")
                }
            };
            let asked = asked.entry(by.clone()).or_insert_with(|| Asked {
                by: by.clone(),
                pattern,
                key: key.map(str::to_string),
                entries: BTreeSet::new(),
            });
            asked.entries.extend(entry);
        });
        asked.into_values().collect()
    }

    /// The key of the package that a project has for one of its own dependencies.
    fn direct_key<'g>(
        &self,
        direct: &Direct,
        importers: &'g BTreeMap<String, Vec<DirectDep>>,
    ) -> Option<&'g str> {
        let mut deps = importers.get(direct.importer)?.iter();
        let dep = deps.find(|dep| dep.name == direct.name)?;
        Some(&dep.dep_path)
    }

    /// Adds a dependency that no entry is for, if it leads to a package that one left there.
    fn add_if_left(
        &self,
        by: &Asker,
        name: &str,
        pattern: &str,
        key: Option<&str>,
        unlocked: &mut Vec<UnlockedResolution>,
    ) {
        if self.left.contains(pattern) && self.locked.get(pattern).map(String::as_str) == key {
            let range = &pattern[name.len() + 1..];
            self.add(by, unlocked_resolution(unlocked, None, name, range));
        }
    }
}
