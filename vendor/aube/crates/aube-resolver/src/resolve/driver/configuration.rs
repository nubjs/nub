//! What pnpm does with a lockfile that was written under other overrides, catalogs or hooks.

use crate::Resolver;
use aube_lockfile::{CatalogEntry, DirectDep, LockfileGraph};
use aube_util::overrides::{OverrideMap, OverrideRule, Segment};
use aube_util::pkg::catalog_name;
use std::collections::BTreeSet;

/// The dependencies that an override gave everywhere before and that is gone now. What it
/// locked can still be in range, so pnpm resolves them as if the lockfile didn't have them. An
/// override for one parent, range, or section gave only some, and those stay.
pub(super) fn freed_dependencies(
    before: &[OverrideRule],
    now: &[OverrideRule],
) -> BTreeSet<String> {
    let gone = before.iter().filter(|rule| {
        rule.gives_everywhere() && now.iter().all(|other| other.raw_key != rule.raw_key)
    });
    gone.map(|rule| rule.target.name.clone()).collect()
}

/// Whether pnpm 12 takes nothing in `locked` together with what is below it, but looks at
/// each dependency, for how the configuration of the projects changed. A simple change of an
/// override or a catalog goes into the lockfile first and leaves the rest as it was.
pub(super) fn reads_every_dependency(
    resolver: &Resolver,
    locked: &LockfileGraph,
    rules: &[OverrideRule],
) -> bool {
    let catalogs = locked.catalogs.iter().flat_map(|(catalog, entries)| {
        let now = resolver.catalogs.get(catalog);
        entries.iter().map(move |(name, entry)| {
            let range = now.and_then(|now| now.get(name));
            (
                catalog.as_str(),
                name.as_str(),
                entry,
                range.map(String::as_str),
            )
        })
    });
    let mut catalogs =
        catalogs.filter(|(_, _, entry, range)| *range != Some(entry.specifier.as_str()));
    locked.ignored_optional_dependencies != resolver.ignored_optional_dependencies
        || !takes_overrides(locked, &resolver.recorded_overrides(), rules)
        || !catalogs.all(|(catalog, name, entry, range)| {
            takes_catalog_entry(locked, catalog, name, entry, range)
        })
}

fn takes_overrides(locked: &LockfileGraph, now: &OverrideMap, rules: &[OverrideRule]) -> bool {
    let mut before = locked.overrides.keys();
    let mut changed = (now.iter()).filter(|(key, value)| locked.overrides.get(*key) != Some(value));
    before.all(|key| now.contains_key(key))
        && changed.all(|(key, value)| {
            let rule = rules.iter().find(|rule| rule.raw_key == *key);
            rule.is_some_and(|rule| {
                let name = &rule.target.name;
                let mut of_name = rules.iter().filter(|other| other.target.names(name));
                let mut segments = rule.parents.iter().chain([&rule.target]);
                rule.target.version_req.is_none()
                    && !segments.any(Segment::is_pattern)
                    && rule.section.is_none()
                    && of_name.all(|other| other == rule)
                    && (value == "-" || can_move(locked, name, value))
            })
        })
}

fn takes_catalog_entry(
    locked: &LockfileGraph,
    catalog: &str,
    name: &str,
    entry: &CatalogEntry,
    range: Option<&str>,
) -> bool {
    let is_from_here = |dep: &DirectDep| {
        let specifier = dep.specifier.as_deref();
        specifier.and_then(catalog_name) == Some(catalog)
    };
    let rows = locked.importers.values().flatten();
    let mut rows = rows.filter(|dep| dep.name == name);
    let Some(range) = range else {
        return !rows.any(is_from_here);
    };
    let mut packages = locked.packages.values();
    aube_semver::satisfies(&entry.version, range)
        || node_semver::Version::parse(range).is_ok()
            && rows.all(is_from_here)
            && packages.all(|pkg| !pkg.dependencies.contains_key(name))
            && can_move(locked, name, range)
}

/// Whether the package `name` can get another version in the lockfile itself. No peer may
/// depend on it, and the version has to be known.
fn can_move(locked: &LockfileGraph, name: &str, version: &str) -> bool {
    let mut packages = (locked.packages.values()).filter(|pkg| pkg.name == name);
    let is_known = node_semver::Version::parse(version).is_ok()
        || packages
            .clone()
            .any(|pkg| aube_semver::satisfies(&pkg.version, version));
    is_known && packages.all(|pkg| pkg.peer_dependencies.is_empty() && !pkg.optional)
}
