//! A by-name index over the existing lockfile graph.
//!
//! The resolver consults the existing lockfile graph three times per
//! task on the warm (add / update / drift) path:
//!
//!   1. `try_lockfile_reuse` — first satisfying, non-vulnerable locked
//!      version for a task's name + range,
//!   2. the inline `locked_version` hint fed to `pick_version`,
//!   3. `existing_local_source_integrity` — the integrity of a locked
//!      package matching a name + version + local source.
//!
//! Each of those is otherwise a `graph.packages.values().find(..)`
//! linear scan over the whole `BTreeMap`, which costs the warm path
//! `O(tasks × lockfile)`. Building a `name → candidates` index once
//! collapses every lookup to the (almost always single-entry) bucket
//! for the task's name.
//!
//! Output identity is the bar: `packages` is a `BTreeMap` keyed by
//! dep_path, so `.values()` yields packages in dep_path order and
//! `.find()` returns the first match in that order. The index is built
//! by iterating `.values()` in that same order and pushing into each
//! name's bucket, so the first element of a bucket is the first
//! `.values()` match — applying the same predicate to the bucket
//! selects the byte-identical package. (`find_satisfying` additionally
//! excludes `inBundle` entries — see its doc — so its predicate is a
//! strict superset of a plain `.values().find()`; the bucket-order
//! identity above still holds among the non-bundled candidates.)

use aube_lockfile::{DirectDep, LocalSource, LockedPackage, LockfileGraph, without_peers};
use smallvec::SmallVec;
use std::collections::BTreeMap;

use crate::FxHashMap;
use crate::resolve::vulnerable::is_vulnerable;
use crate::semver_util::version_satisfies;

/// Whether both are one package at one version, whatever peers they have. A lockfile
/// doesn't have the version of a folder.
pub(crate) fn is_same_package(a: &LockedPackage, b: &LockedPackage) -> bool {
    let is_same_folder = || {
        let is_folder =
            |pkg: &LockedPackage| matches!(pkg.local_source, Some(LocalSource::Directory(_)));
        is_folder(a) && is_folder(b) && without_peers(&a.dep_path) == without_peers(&b.dep_path)
    };
    a.registry_name() == b.registry_name()
        && (a.version_in_key() == b.version_in_key() || is_same_folder())
}

/// What `lockfile` has for `dep`, a dependency of `project` that is `now` in this resolve,
/// as long as it is the same package, and with `same_specifier` asked for in the same way.
pub(crate) fn kept_dependency<'g>(
    lockfile: &'g LockfileGraph,
    project: &str,
    dep: &DirectDep,
    now: &LockedPackage,
    same_specifier: bool,
) -> Option<&'g LockedPackage> {
    let mut deps = lockfile.importers.get(project)?.iter();
    let before = deps.find(|before| before.name == dep.name)?;
    let is_asked = before.specifier.is_none() || before.specifier == dep.specifier;
    let locked = lockfile.packages.get(&before.dep_path)?;
    ((is_asked || !same_specifier) && is_same_package(locked, now)).then_some(locked)
}

/// Borrowed `name → locked packages` index over an existing lockfile
/// graph. Buckets preserve `BTreeMap::values()` (dep_path) order, so
/// the first matching entry in a bucket is identical to the first
/// match a `graph.packages.values().find(..)` would have returned.
///
/// The single-version case (the overwhelming majority of names in a
/// lockfile) stays inline in the `SmallVec` with no heap allocation;
/// only names with multiple locked versions (`@types/node`,
/// `typescript`, transitively-duplicated utilities) spill to the heap.
pub struct LockedIndex<'a> {
    by_name: FxHashMap<&'a str, SmallVec<[&'a LockedPackage; 1]>>,
    /// The packages behind an alias, by their own name.
    aliased: FxHashMap<&'a str, Vec<&'a LockedPackage>>,
}

impl<'a> LockedIndex<'a> {
    /// Build the index from an optional existing graph. Returns an
    /// empty index when there is no existing lockfile (the cold path),
    /// matching the `existing.and_then(..)` short-circuit at the scan
    /// sites.
    pub fn new(existing: Option<&'a LockfileGraph>) -> Self {
        let mut by_name: FxHashMap<&'a str, SmallVec<[&'a LockedPackage; 1]>> =
            FxHashMap::default();
        let mut aliased: FxHashMap<&'a str, Vec<&'a LockedPackage>> = FxHashMap::default();
        if let Some(graph) = existing {
            // Iterate in BTreeMap (dep_path) order so each bucket's
            // first entry is the first `.values().find(..)` match.
            for pkg in graph.packages.values() {
                by_name.entry(pkg.name.as_str()).or_default().push(pkg);
                if let Some(package) = &pkg.alias_of {
                    aliased.entry(package.as_str()).or_default().push(pkg);
                }
            }
        }
        Self { by_name, aliased }
    }

    fn bucket(&self, name: &str) -> &[&'a LockedPackage] {
        self.by_name
            .get(name)
            .map(SmallVec::as_slice)
            .unwrap_or(&[])
    }

    /// Every locked package called `name`.
    pub fn named(&self, name: &str) -> impl Iterator<Item = &'a LockedPackage> {
        self.bucket(name).iter().copied()
    }

    /// Every variant of `pkg` the lockfile holds, itself included: the same
    /// version bound to different peers.
    pub fn variants(&self, pkg: &LockedPackage) -> impl Iterator<Item = &'a LockedPackage> {
        let version = pkg.version_in_key();
        self.bucket(&pkg.name).iter().copied().filter(move |p| {
            p.version_in_key() == version && p.registry_name() == pkg.registry_name()
        })
    }

    /// Every entry of `package` from a registry, whatever name the lockfile has it under.
    pub fn of_package(&self, package: &str) -> impl Iterator<Item = &'a LockedPackage> {
        let aliased = self.aliased.get(package).into_iter().flatten().copied();
        let named = self.bucket(package).iter().copied();
        let named = named.filter(|pkg| pkg.alias_of.is_none());
        (named.chain(aliased)).filter(|pkg| !pkg.in_bundle && pkg.local_source.is_none())
    }

    /// The package that an edge from `name` to `tail` leads to, where the lockfile has it
    /// under an alias. The edge itself has only the version.
    pub fn alias_target(&self, name: &str, tail: &str) -> Option<&'a str> {
        let mut found = self.bucket(name).iter().copied();
        let found = found.find(|p| p.local_source.is_none() && p.version_in_key() == tail)?;
        found.alias_of.as_deref()
    }

    /// First locked package whose name matches and whose version both
    /// satisfies `range` and is not vulnerable. The vulnerability check
    /// is part of the predicate, so a vulnerable match is *skipped* and
    /// the search continues. This is `try_lockfile_reuse`'s reuse-target
    /// selector (it calls straight through here).
    ///
    /// `inBundle` entries are excluded: a package that ships inside an
    /// ancestor's tarball is materialized from there, never fetched or
    /// linked as a standalone node, so it is not a valid reuse target.
    /// Without the exclusion a legitimate consumer of the same name
    /// could bind to the integrity-less bundled entry (it sorts ahead of
    /// the real standalone entry in nested dep_path order) and fail
    /// offline. The real standalone entry, if any, is selected instead.
    ///
    /// Packages with a source of their own are excluded too: a range binds
    /// to the registry, here as on a fresh resolve. Otherwise a URL or git
    /// package keeps its source after the manifest entry or override that
    /// asked for it is gone, because its version still satisfies the range.
    ///
    /// `is_wanted` tells the packages apart that share the name: an alias (`x` from
    /// `npm:old@1`) shares it with the real `x`, and keeps it when it is given a new
    /// target, and two registries can each have an `x`.
    pub fn find_satisfying(
        &self,
        name: &str,
        range: &str,
        is_wanted: impl Fn(&LockedPackage) -> bool,
        vulnerable_ranges: &BTreeMap<String, Vec<String>>,
    ) -> Option<&'a LockedPackage> {
        self.satisfying(name, range, is_wanted, vulnerable_ranges)
            .next()
    }

    /// The highest version among [`Self::find_satisfying`]'s candidates, and
    /// the first in dep-path order among its peer variants.
    pub fn find_highest_satisfying(
        &self,
        name: &str,
        range: &str,
        is_wanted: impl Fn(&LockedPackage) -> bool,
        vulnerable_ranges: &BTreeMap<String, Vec<String>>,
    ) -> Option<&'a LockedPackage> {
        highest(self.satisfying(name, range, is_wanted, vulnerable_ranges))
    }

    /// The highest version of `package` in `range`, whatever name the lockfile has it under.
    pub fn find_highest_of_package(
        &self,
        package: &str,
        range: &str,
        is_wanted: impl Fn(&LockedPackage) -> bool,
    ) -> Option<&'a LockedPackage> {
        let aliased = self.aliased.get(package).into_iter().flatten().copied();
        let named = self.bucket(package).iter().copied().chain(aliased);
        highest(named.filter(|p| {
            !p.in_bundle
                && p.local_source.is_none()
                && version_satisfies(&p.version, range)
                && is_wanted(p)
        }))
    }

    fn satisfying<'s>(
        &'s self,
        name: &'s str,
        range: &'s str,
        is_wanted: impl Fn(&LockedPackage) -> bool + 's,
        vulnerable_ranges: &'s BTreeMap<String, Vec<String>>,
    ) -> impl Iterator<Item = &'a LockedPackage> + 's {
        self.bucket(name).iter().copied().filter(move |p| {
            !p.in_bundle
                && p.local_source.is_none()
                && version_satisfies(&p.version, range)
                && is_wanted(p)
                && !is_vulnerable(p.registry_name(), &p.version, vulnerable_ranges)
        })
    }

    /// First locked package whose name matches and whose version
    /// satisfies `range`, with NO vulnerability check. Mirrors the
    /// `locked_version` hint scan, which does
    /// `.find(|p| name && satisfies)` then drops the *single* result if
    /// it turns out vulnerable (the caller applies `.filter(..)`) —
    /// so a vulnerable first match is *not* replaced by a later
    /// non-vulnerable one. Returning the candidate (rather than folding
    /// the filter in here) preserves that exact difference.
    pub fn find_first_in_range(
        &self,
        name: &str,
        range: &str,
        is_wanted: impl Fn(&LockedPackage) -> bool,
    ) -> Option<&'a LockedPackage> {
        self.bucket(name)
            .iter()
            .copied()
            .find(|p| version_satisfies(&p.version, range) && is_wanted(p))
    }

    /// Whether the lockfile has `name` at `version`, as a key has it.
    pub fn holds(&self, name: &str, version: &str) -> bool {
        self.bucket(name)
            .iter()
            .any(|p| p.version_in_key() == version)
    }

    /// The specifier behind a hashed local edge (`file+<hash>`, `link+<hash>`),
    /// which is what a reused parent's edge has to be to re-resolve. `None` for
    /// any edge that does not land on a local package.
    pub fn local_specifier(&self, name: &str, tail: &str) -> Option<String> {
        self.local_source(name, tail).map(LocalSource::specifier)
    }

    /// The local source a hashed edge lands on, if it lands on one. Peers do not
    /// change the source, so a suffix on either side does not matter.
    pub fn local_source(&self, name: &str, tail: &str) -> Option<&'a LocalSource> {
        let tail = tail.split('(').next().unwrap_or(tail);
        self.bucket(name)
            .iter()
            .copied()
            .find(|pkg| {
                pkg.dep_path
                    .strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('@'))
                    .and_then(|rest| rest.split('(').next())
                    == Some(tail)
            })
            .and_then(|pkg| pkg.local_source.as_ref())
    }

    /// Integrity of the first locked package matching `name` + a local
    /// source that matches `local` (with the git placeholder-version
    /// allowance). Mirrors `existing_local_source_integrity`.
    pub fn find_local_source_integrity(
        &self,
        name: &str,
        version: &str,
        local: &LocalSource,
    ) -> Option<String> {
        self.bucket(name)
            .iter()
            .copied()
            .find(|pkg| {
                pkg.local_source.as_ref().is_some_and(|old| {
                    local_sources_match_for_integrity(old, local)
                        && (pkg.version == version
                            || matches!((old, local), (LocalSource::Git(_), LocalSource::Git(_)))
                                && pkg.recorded_version().is_none())
                })
            })
            .and_then(|pkg| pkg.integrity.clone())
    }

    /// The locked package a remote tarball URL resolved to, when the
    /// lockfile recorded its integrity.
    pub fn remote_tarball(
        &self,
        name: &str,
        url: &str,
    ) -> Option<(&'a LockedPackage, &'a aube_lockfile::RemoteTarballSource)> {
        self.bucket(name)
            .iter()
            .copied()
            .find_map(|pkg| match &pkg.local_source {
                Some(LocalSource::RemoteTarball(t)) if t.url == url && !t.integrity.is_empty() => {
                    Some((pkg, t))
                }
                _ => None,
            })
    }
}

fn local_sources_match_for_integrity(old: &LocalSource, new: &LocalSource) -> bool {
    match (old, new) {
        (LocalSource::Git(old), LocalSource::Git(new)) => {
            aube_lockfile::git_commits_match(&old.resolved, &new.resolved)
                && old.subpath == new.subpath
        }
        _ => old == new,
    }
}

fn highest<'a>(packages: impl Iterator<Item = &'a LockedPackage>) -> Option<&'a LockedPackage> {
    packages.reduce(|best, p| {
        let higher = match (
            node_semver::Version::parse(&p.version),
            node_semver::Version::parse(&best.version),
        ) {
            (Ok(p), Ok(best)) => p > best,
            _ => p.version > best.version,
        };
        if higher { p } else { best }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::GitSource;

    fn locked(name: &str, version: &str) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            ..Default::default()
        }
    }

    /// The index must select the byte-identical package a
    /// `graph.packages.values().find(..)` would: the FIRST match in
    /// dep_path (BTreeMap) order. Two locked versions of one name —
    /// confirm the index returns the same one the linear scan does
    /// for both the `find_satisfying` and `find_first_in_range` paths.
    #[test]
    fn index_selects_same_package_as_linear_scan() {
        // dep_paths sort lexicographically; `react@17` sorts before
        // `react@18`, so a `>=16` range's first `.values()` match is
        // 17, not 18.
        let graph = LockfileGraph {
            packages: BTreeMap::from([
                ("react@17.0.2".to_string(), locked("react", "17.0.2")),
                ("react@18.2.0".to_string(), locked("react", "18.2.0")),
                ("lodash@4.17.21".to_string(), locked("lodash", "4.17.21")),
            ]),
            ..Default::default()
        };
        let vuln = BTreeMap::new();
        let index = LockedIndex::new(Some(&graph));

        // Reference: the exact linear scan the index replaces.
        let linear = |name: &str, range: &str| {
            graph
                .packages
                .values()
                .find(|p| p.name == name && version_satisfies(&p.version, range))
        };

        for (name, range) in [("react", ">=16"), ("react", "^18"), ("lodash", "^4")] {
            let want = linear(name, range);
            assert_eq!(
                index
                    .find_first_in_range(name, range, |_| true)
                    .map(|p| &p.version),
                want.map(|p| &p.version),
                "find_first_in_range diverged from linear scan for {name}@{range}",
            );
            // With no vulnerable ranges, find_satisfying matches too.
            assert_eq!(
                index
                    .find_satisfying(name, range, |_| true, &vuln)
                    .map(|p| &p.version),
                want.map(|p| &p.version),
                "find_satisfying diverged from linear scan for {name}@{range}",
            );
        }
    }

    /// `h3-v2` here is `h3` under an alias, which no lookup for another package may
    /// find: a new target for the alias, or the `h3-v2` that the registry has.
    #[test]
    fn an_alias_is_found_as_the_package_that_it_is() {
        let aliased = LockedPackage {
            alias_of: Some("h3".to_string()),
            ..locked("h3-v2", "2.0.1")
        };
        let graph = LockfileGraph {
            packages: BTreeMap::from([("h3-v2@2.0.1".to_string(), aliased)]),
            ..Default::default()
        };
        let vuln = BTreeMap::new();
        let index = LockedIndex::new(Some(&graph));
        for (package, expected) in [("h3", true), ("other", false), ("h3-v2", false)] {
            let is_wanted = |p: &LockedPackage| p.registry_name() == package;
            let first = index.find_first_in_range("h3-v2", ">=2", is_wanted);
            let satisfying = index.find_satisfying("h3-v2", ">=2", is_wanted, &vuln);
            assert_eq!(first.is_some(), expected, "first in range, {package}");
            assert_eq!(satisfying.is_some(), expected, "satisfying, {package}");
        }
        let of_h3 = BTreeMap::from([("h3".to_string(), vec!["2.0.1".to_string()])]);
        let vulnerable = index.find_satisfying("h3-v2", ">=2", |_| true, &of_h3);
        assert!(vulnerable.is_none(), "an advisory names the package");
        assert_eq!(index.alias_target("h3-v2", "2.0.1"), Some("h3"));
        assert_eq!(index.alias_target("h3-v2", "2.0.0"), None);
    }

    /// `find_satisfying` skips a vulnerable first match and continues;
    /// `find_first_in_range` does not (the caller post-filters and so
    /// drops it). This difference is load-bearing — the two scan sites
    /// behave differently here.
    #[test]
    fn vulnerable_first_match_skipped_only_by_find_satisfying() {
        let graph = LockfileGraph {
            packages: BTreeMap::from([
                ("pkg@1.0.0".to_string(), locked("pkg", "1.0.0")),
                ("pkg@1.5.0".to_string(), locked("pkg", "1.5.0")),
            ]),
            ..Default::default()
        };
        // 1.0.0 (the first match) is flagged vulnerable.
        let mut vuln = BTreeMap::new();
        vuln.insert("pkg".to_string(), vec!["1.0.0".to_string()]);
        let index = LockedIndex::new(Some(&graph));

        // find_satisfying skips 1.0.0, returns 1.5.0.
        assert_eq!(
            index
                .find_satisfying("pkg", "^1", |_| true, &vuln)
                .map(|p| p.version.as_str()),
            Some("1.5.0"),
        );
        // find_first_in_range still returns 1.0.0 (caller then drops it).
        assert_eq!(
            index
                .find_first_in_range("pkg", "^1", |_| true)
                .map(|p| p.version.as_str()),
            Some("1.0.0"),
        );
    }

    /// Dep-path order puts `7.10.0` and `7.3.8` ahead of `7.5.1`, so only a
    /// version comparison picks `7.10.0`; a vulnerable higher version is
    /// passed over as it is for the first match.
    #[test]
    fn the_highest_satisfying_version_wins_over_dep_path_order() {
        let graph = LockfileGraph {
            packages: BTreeMap::from([
                ("sv@7.10.0".to_string(), locked("sv", "7.10.0")),
                ("sv@7.3.8".to_string(), locked("sv", "7.3.8")),
                ("sv@7.5.1".to_string(), locked("sv", "7.5.1")),
                ("sv@8.0.0".to_string(), locked("sv", "8.0.0")),
            ]),
            ..Default::default()
        };
        let index = LockedIndex::new(Some(&graph));
        let highest = |vuln: &BTreeMap<String, Vec<String>>| {
            index
                .find_highest_satisfying("sv", "^7.0.0", |_| true, vuln)
                .map(|p| p.version.as_str())
        };
        assert_eq!(highest(&BTreeMap::new()), Some("7.10.0"));
        let vuln = BTreeMap::from([("sv".to_string(), vec!["7.10.0".to_string()])]);
        assert_eq!(highest(&vuln), Some("7.5.1"));
    }

    #[test]
    fn empty_index_when_no_existing_graph() {
        let index = LockedIndex::new(None);
        assert!(
            index
                .find_first_in_range("anything", "*", |_| true)
                .is_none()
        );
        let vuln = BTreeMap::new();
        assert!(
            index
                .find_satisfying("anything", "*", |_| true, &vuln)
                .is_none()
        );
    }

    #[test]
    fn find_local_source_integrity_matches_resolved_git_commit() {
        let source = LocalSource::Git(GitSource {
            url: "git+https://github.com/acme/dep.git".to_string(),
            committish: Some("main".to_string()),
            resolved: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            integrity: None,
            subpath: None,
        });
        let graph = LockfileGraph {
            packages: BTreeMap::from([(
                "dep@git+https://github.com/acme/dep.git#abcdef0123456789abcdef0123456789abcdef01"
                    .to_string(),
                LockedPackage {
                    name: "dep".to_string(),
                    version: "1.0.0".to_string(),
                    integrity: Some("sha512-old".to_string()),
                    local_source: Some(source.clone()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let index = LockedIndex::new(Some(&graph));

        assert_eq!(
            index
                .find_local_source_integrity("dep", "1.0.0", &source)
                .as_deref(),
            Some("sha512-old")
        );

        let changed_commit = LocalSource::Git(GitSource {
            resolved: "1111111111111111111111111111111111111111".to_string(),
            ..match source {
                LocalSource::Git(g) => g,
                _ => unreachable!(),
            }
        });
        assert!(
            index
                .find_local_source_integrity("dep", "1.0.0", &changed_commit)
                .is_none()
        );
    }

    #[test]
    fn find_local_source_integrity_matches_git_by_resolved_commit() {
        let old_source = LocalSource::Git(GitSource {
            url: "git+ssh://git@github.com/acme/dep.git".to_string(),
            committish: None,
            resolved: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            integrity: None,
            subpath: Some("packages/dep".to_string()),
        });
        let graph = LockfileGraph {
            packages: BTreeMap::from([(
                "dep@git+ssh://git@github.com/acme/dep.git#abcdef0123456789abcdef0123456789abcdef01"
                    .to_string(),
                LockedPackage {
                    name: "dep".to_string(),
                    version: "1.0.0".to_string(),
                    integrity: Some("sha512-old".to_string()),
                    local_source: Some(old_source),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let resolved_source = LocalSource::Git(GitSource {
            url: "https://github.com/acme/dep.git".to_string(),
            committish: Some("main".to_string()),
            resolved: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            integrity: None,
            subpath: Some("packages/dep".to_string()),
        });
        let index = LockedIndex::new(Some(&graph));

        assert_eq!(
            index
                .find_local_source_integrity("dep", "1.0.0", &resolved_source)
                .as_deref(),
            Some("sha512-old")
        );
    }

    #[test]
    fn find_local_source_integrity_matches_git_abbrev_and_placeholder_version() {
        let old_source = LocalSource::Git(GitSource {
            url: "git+ssh://git@github.com/acme/dep.git".to_string(),
            committish: None,
            resolved: "abcdef0".to_string(),
            integrity: None,
            subpath: None,
        });
        let graph = LockfileGraph {
            packages: BTreeMap::from([(
                "dep@git+ssh://git@github.com/acme/dep.git#abcdef0".to_string(),
                LockedPackage {
                    name: "dep".to_string(),
                    version: "0.0.0".to_string(),
                    version_unrecorded: true,
                    integrity: Some("sha512-old".to_string()),
                    local_source: Some(old_source),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let resolved_source = LocalSource::Git(GitSource {
            url: "https://github.com/acme/dep.git".to_string(),
            committish: Some("main".to_string()),
            resolved: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            integrity: None,
            subpath: None,
        });
        let index = LockedIndex::new(Some(&graph));

        assert_eq!(
            index
                .find_local_source_integrity("dep", "1.0.0", &resolved_source)
                .as_deref(),
            Some("sha512-old")
        );
    }
}
