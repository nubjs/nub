//! Where `bun.lock` puts each package of a graph.
//!
//! Bun walks a workspace breadth first and puts a package into the topmost folder,
//! unless one on the way there has another version of it: then it goes right below its
//! dependent. So the version on top is the first one met, and everything that needs
//! another gets a copy. Which one is met first changes with the packages above it, and
//! what a peer may share has changed between Bun's releases.
//!
//! So a write starts from the places that the lockfile records, and Bun's rule is for
//! what isn't there yet. A copy that moves to the top gives every dependent of the old
//! one an entry, thousands of lines for one new package. A recorded place is given up
//! where nothing finds the package there any more, or where the copy above it is gone
//! or became the same package ([`is_out_of_place`]).

use crate::npm::canonical_child;
use crate::{BunPlace, Error, LocalSource, LockedPackage};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

/// The canonical key of a package by its place: the names of the folders it is in, and
/// its own.
pub(super) type Places = BTreeMap<Vec<String>, String>;

/// The section that lists a dependency, in the order Bun goes through them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Section {
    Dev,
    Optional,
    Production,
    Peer,
}

/// A dependency of the workspace's root, each of its projects included.
pub(super) struct Root {
    pub name: String,
    pub key: String,
}

/// The place of everything that `roots` lead to.
///
/// Two versions that depend on each other in turn (`a@1` on `b@1`, that on `a@2`, on
/// `b@2`, on `a@1`) would nest forever, and a tree without links can't hold them: they
/// are an error for the file at `path`.
pub(super) fn place(
    path: &Path,
    canonical: &BTreeMap<String, &LockedPackage>,
    roots: &[Root],
    recorded: &Places,
    project_section: impl Fn(&str, &str) -> Option<Section>,
) -> Result<Places, Error> {
    let mut walk = Walk {
        path,
        canonical,
        roots,
        project_section: &project_section,
        needed: BTreeSet::new(),
    };
    walk.needed = walk.needed();
    let locked = recorded
        .iter()
        .filter(|(_, key)| canonical.contains_key(*key));
    let mut kept: Places = locked.map(|(at, key)| (at.clone(), key.clone())).collect();
    // Giving up a place can free the one above for a copy that others can share.
    loop {
        let (places, reached) = walk.run(&kept)?;
        let before = kept.len();
        kept.retain(|at, key| reached.contains(at) && !is_out_of_place(at, key, recorded, &places));
        if kept.len() == before {
            return Ok(places);
        }
    }
}

/// Whether the recorded copy at `at` is there only for what used to be above it: the
/// package itself is above it now, or nothing is, and Bun would put it there. One that
/// Bun has left below the same package, or below none, keeps its place: Bun 1.5 does so
/// for a package that would find another copy of its peer higher up.
fn is_out_of_place(at: &[String], key: &str, recorded: &Places, places: &Places) -> bool {
    let (name, folder) = at.split_last().expect("a place has a name");
    let above = |places| match folder.split_last() {
        Some((_, folder)) => nearest(places, folder, name).map(|(_, key)| key),
        None => Some(key),
    };
    let now = above(places);
    now != above(recorded) && now.is_none_or(|now| now == key)
}

/// Where a package in `folder` finds `name`, and what it finds there.
fn nearest<'p>(
    places: &'p Places,
    folder: &[String],
    name: &str,
) -> Option<(&'p Vec<String>, &'p str)> {
    let mut at = [folder, &[name.to_string()]].concat();
    loop {
        if let Some((at, key)) = places.get_key_value(&at) {
            return Some((at, key));
        }
        at.pop();
        *at.last_mut()? = name.to_string();
    }
}

struct Walk<'a> {
    path: &'a Path,
    canonical: &'a BTreeMap<String, &'a LockedPackage>,
    roots: &'a [Root],
    project_section: &'a dyn Fn(&str, &str) -> Option<Section>,
    /// What something other than an optional peer leads to. Such a peer brings nothing with
    /// it, but the graph may have a package for no other reason, which Bun places in its turn.
    needed: BTreeSet<String>,
}

struct Dependency<'a> {
    section: Section,
    name: &'a str,
    key: String,
    /// The version range of a peer.
    range: Option<&'a str>,
    is_optional_peer: bool,
}

impl Walk<'_> {
    /// Places everything, starting from what is `kept`. Also returns the places that
    /// something finds its dependency at.
    fn run(&self, kept: &Places) -> Result<(Places, BTreeSet<Vec<String>>), Error> {
        let mut places = kept.clone();
        let mut reached: BTreeSet<Vec<String>> = BTreeSet::new();
        let mut queue: VecDeque<Vec<String>> = VecDeque::new();
        for root in self.roots {
            if self.canonical.contains_key(&root.key) {
                let at = vec![root.name.clone()];
                places.insert(at.clone(), root.key.clone());
                if reached.insert(at.clone()) {
                    queue.push_back(at);
                }
            }
        }
        while let Some(folder) = queue.pop_front() {
            let own_key = places[&folder].clone();
            let Some(pkg) = self.canonical.get(&own_key).copied() else {
                continue;
            };
            self.check_nesting(&places, &folder)?;
            // What `bun.lock` has of the package's tarball is beneath it from the start.
            for bundled in &pkg.bun_bundled {
                let at = [folder.as_slice(), &bundled.path].concat();
                places.insert(at.clone(), bundled.package.clone());
                reached.insert(at);
            }
            for dep in self.dependencies(&own_key, pkg) {
                let found = nearest(&places, &folder, dep.name)
                    .filter(|(at, key)| self.meets(&dep, at, key))
                    .map(|(at, _)| at.clone());
                let at = if self.stays_below(&dep) {
                    if self.is_inside_itself(&places, &folder, &dep) {
                        continue;
                    }
                    let at = [folder.as_slice(), &[dep.name.to_string()]].concat();
                    places.insert(at.clone(), dep.key);
                    at
                } else if let Some(at) = found {
                    at
                } else if dep.is_optional_peer && self.needed.contains(&dep.key) {
                    continue;
                } else {
                    let at = free_place(&places, &folder, dep.name);
                    places.insert(at.clone(), dep.key);
                    at
                };
                if reached.insert(at.clone()) {
                    queue.push_back(at);
                }
            }
        }
        Ok((places, reached))
    }

    fn needed(&self) -> BTreeSet<String> {
        let mut needed = BTreeSet::new();
        let mut queue: Vec<String> = self.roots.iter().map(|root| root.key.clone()).collect();
        while let Some(key) = queue.pop() {
            let Some(pkg) = self.canonical.get(&key) else {
                continue;
            };
            if needed.insert(key.clone()) {
                let dependencies = self.dependencies(&key, pkg).into_iter();
                let others = dependencies.filter(|dep| !dep.is_optional_peer);
                queue.extend(others.map(|dep| dep.key));
            }
        }
        needed
    }

    /// The dependencies of `pkg` in Bun's order: section by section, by name.
    fn dependencies<'p>(&self, own_key: &str, pkg: &'p LockedPackage) -> Vec<Dependency<'p>> {
        let edges = pkg.dependencies.iter();
        let edges = edges.filter(|(name, _)| pkg.has_place_in_bun_lock(name));
        let mut dependencies: Vec<_> = edges
            .filter_map(|(name, tail)| {
                let section = (self.project_section)(own_key, name).unwrap_or_else(|| {
                    if !pkg.declares_dependency(name) {
                        Section::Peer
                    } else if pkg.optional_dependencies.contains_key(name) {
                        Section::Optional
                    } else {
                        Section::Production
                    }
                });
                let is_peer = section == Section::Peer;
                let meta = pkg.peer_dependencies_meta.get(name);
                Some(Dependency {
                    section,
                    name,
                    key: canonical_child(self.canonical, name, tail)?,
                    range: pkg
                        .peer_dependencies
                        .get(name)
                        .filter(|_| is_peer)
                        .map(String::as_str),
                    is_optional_peer: is_peer && meta.is_some_and(|meta| meta.optional),
                })
            })
            .collect();
        dependencies.sort_by_key(|dep| (dep.section, dep.name));
        dependencies
    }

    /// Whether the package `key` at `at` is what `dep` finds and takes. A peer takes any
    /// version in its range, and whatever the root depends on.
    fn meets(&self, dep: &Dependency<'_>, at: &[String], key: &str) -> bool {
        if key == dep.key {
            return true;
        }
        let Some(range) = dep.range else {
            return false;
        };
        let is_of_the_root = || at.len() == 1 && self.roots.iter().any(|it| it.name == at[0]);
        let is_in_range = |pkg: &&&LockedPackage| {
            pkg.local_source.is_none()
                && aube_semver::Range::parse_loose(range)
                    .is_some_and(|range| range.satisfies_str(&pkg.version))
        };
        self.canonical.get(key).filter(is_in_range).is_some() || is_of_the_root()
    }

    /// Whether Bun never hoists what `dep` leads to: a folder that it copies is right
    /// below whatever depends on it. Only a peer is met from above, and so is the folder
    /// inside itself.
    fn stays_below(&self, dep: &Dependency<'_>) -> bool {
        let pkg = self.canonical.get(&dep.key);
        dep.section != Section::Peer
            && pkg.is_some_and(|it| matches!(it.local_source, Some(LocalSource::Directory(_))))
    }

    fn is_inside_itself(&self, places: &Places, folder: &[String], dep: &Dependency<'_>) -> bool {
        (0..folder.len())
            .any(|at| folder[at] == dep.name && places.get(&folder[..=at]) == Some(&dep.key))
    }

    /// Stops at packages that would nest in each other without an end. What each of them
    /// sees of the others is settled after one round, so the third would be the same.
    fn check_nesting(&self, places: &Places, folder: &[String]) -> Result<(), Error> {
        let above = (1..=folder.len()).filter_map(|depth| places.get(&folder[..depth]));
        let above: Vec<&str> = above.map(String::as_str).collect();
        let repeated = (1..=above.len() / 2).find_map(|length| {
            let (rest, last) = above.split_at(above.len() - length);
            rest.ends_with(last).then_some(last)
        });
        match repeated {
            Some(cycle) => Err(Error::DependencyCycle {
                path: self.path.to_path_buf(),
                cycle: [cycle, &cycle[..1]].concat().join(" > "),
            }),
            None => Ok(()),
        }
    }
}

/// Where a package in `folder` gets a copy of `name` that it can't share: on top, or
/// right below itself where something on the way has another version.
fn free_place(places: &Places, folder: &[String], name: &str) -> Vec<String> {
    match nearest(places, folder, name) {
        Some(_) => [folder, &[name.to_string()]].concat(),
        None => vec![name.to_string()],
    }
}

/// What a lockfile has at each of its `places`, by path. `scopes` are those of the
/// projects that don't hold their name.
pub(super) fn recorded<'g>(
    places: &'g BTreeMap<String, BunPlace>,
    scopes: &[&str],
) -> BTreeMap<Vec<String>, &'g BunPlace> {
    let path_of = |key: &str| {
        let scope = scopes.iter().find_map(|scope| {
            let rest = key.strip_prefix(*scope)?.strip_prefix('/')?;
            Some((scope.to_string(), rest))
        });
        match scope {
            Some((scope, rest)) => [vec![scope], super::source::names_in(rest)].concat(),
            None => super::source::names_in(key),
        }
    };
    places.iter().map(|(key, it)| (path_of(key), it)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PeerDepMeta;

    /// The places of `packages`, each with what it is bound to. `opt:` marks an optional
    /// dependency, `peer:` a peer that takes the same major, `opt-peer:` one that may be
    /// missing. Paths are written `a/b@1.0.0`, for the copy of `b` right below `a`.
    fn placed(roots: &str, packages: &[(&str, &str)], recorded: &str) -> String {
        let split = |spec: &str| {
            let (name, version) = spec.split_once('@').expect("name@version");
            (name.to_string(), version.to_string())
        };
        let mut locked: BTreeMap<String, LockedPackage> = BTreeMap::new();
        for (spec, needs) in packages {
            let (name, version) = split(spec);
            let mut pkg = LockedPackage {
                name,
                version,
                dep_path: spec.to_string(),
                declared_dependencies_known: true,
                ..Default::default()
            };
            for need in needs.split_whitespace() {
                let (kind, need) = need.split_once(':').unwrap_or(("", need));
                let (name, version) = split(need);
                let range = format!("^{version}");
                pkg.dependencies.insert(name.clone(), version.clone());
                match kind {
                    "" => drop(pkg.declared_dependencies.insert(name, range)),
                    "opt" => {
                        pkg.declared_dependencies.insert(name.clone(), range);
                        pkg.optional_dependencies.insert(name, version);
                    }
                    _ => {
                        let optional = kind == "opt-peer";
                        let meta = PeerDepMeta { optional };
                        pkg.peer_dependencies.insert(name.clone(), range);
                        pkg.peer_dependencies_meta.insert(name, meta);
                    }
                }
            }
            locked.insert(spec.to_string(), pkg);
        }
        let canonical = locked.iter().map(|(key, pkg)| (key.clone(), pkg)).collect();
        let roots = roots.split_whitespace().map(|spec| Root {
            name: split(spec).0,
            key: spec.to_string(),
        });
        let recorded = recorded.split_whitespace().map(|at| {
            let names: Vec<String> = at
                .split('@')
                .next()
                .unwrap()
                .split('/')
                .map(str::to_string)
                .collect();
            let key = at.rsplit('/').next().unwrap().to_string();
            (names, key)
        });
        let places = place(
            Path::new("bun.lock"),
            &canonical,
            &roots.collect::<Vec<_>>(),
            &recorded.collect(),
            |_, _| None,
        );
        let places = places.unwrap().into_iter().map(|(at, key)| {
            let (_, folder) = at.split_last().unwrap();
            [folder, &[key]].concat().join("/")
        });
        places.collect::<Vec<_>>().join(" ")
    }

    /// Where Bun puts them in a new lockfile. The packages of one folder come before those
    /// below, and optional dependencies before the others.
    #[test]
    fn the_first_version_that_is_met_goes_on_top() {
        let packages = [
            ("a@1.0.0", "b@1.0.0 opt:c@1.0.0"),
            ("b@1.0.0", "x@1.0.0"),
            ("c@1.0.0", "x@2.0.0"),
            ("x@1.0.0", ""),
            ("x@2.0.0", ""),
        ];
        let places = placed("a@1.0.0", &packages, "");
        assert_eq!(places, "a@1.0.0 b@1.0.0 b/x@1.0.0 c@1.0.0 x@2.0.0");
    }

    /// The copy on top is another one than a new lockfile would have. A package that comes
    /// in gets what it needs and moves nothing.
    #[test]
    fn a_package_stays_where_the_lockfile_has_it() {
        let packages = [
            ("a@1.0.0", "x@1.0.0"),
            ("b@1.0.0", "x@2.0.0"),
            ("new@1.0.0", "x@1.0.0 y@1.0.0"),
            ("x@1.0.0", ""),
            ("x@2.0.0", ""),
            ("y@1.0.0", ""),
        ];
        let locked = "a@1.0.0 a/x@1.0.0 b@1.0.0 x@2.0.0";
        assert_eq!(placed("a@1.0.0 b@1.0.0", &packages, locked), locked);
        assert_eq!(
            placed("a@1.0.0 b@1.0.0 new@1.0.0", &packages, locked),
            "a@1.0.0 a/x@1.0.0 b@1.0.0 new@1.0.0 new/x@1.0.0 x@2.0.0 y@1.0.0"
        );
        // A copy that nothing needs stays as well. Bun would drop it.
        let twice = "a@1.0.0 a/x@1.0.0 x@1.0.0";
        assert_eq!(placed("a@1.0.0 x@1.0.0", &packages, twice), twice);
    }

    /// A copy was nested for the one above it. It goes once that is the same package, and
    /// moves up once that is gone.
    #[test]
    fn a_copy_goes_with_the_reason_for_it() {
        let packages = [
            ("a@1.0.0", "x@1.0.0"),
            ("x@1.0.0", "y@1.0.0"),
            ("x@2.0.0", ""),
            ("y@1.0.0", ""),
        ];
        let locked = "a@1.0.0 a/x@1.0.0 a/x/y@1.0.0 x@2.0.0 y@2.0.0";
        let on_top = "a@1.0.0 x@1.0.0 y@1.0.0";
        assert_eq!(placed("a@1.0.0 x@1.0.0", &packages, locked), on_top);
        assert_eq!(placed("a@1.0.0", &packages, locked), on_top);
    }

    #[test]
    fn a_peer_shares_the_copy_that_it_finds() {
        let packages = [
            ("a@1.0.0", "peer:x@1.0.0"),
            ("b@1.0.0", "x@1.5.0"),
            ("c@1.0.0", "x@2.0.0"),
            ("o@1.0.0", "opt-peer:x@1.0.0"),
            ("x@1.0.0", ""),
            ("x@1.5.0", ""),
            ("x@2.0.0", ""),
        ];
        let places = |roots: &str| placed(roots, &packages, "");
        // In range, and out of it where the project itself has it.
        assert_eq!(places("b@1.0.0 a@1.0.0"), "a@1.0.0 b@1.0.0 x@1.5.0");
        assert_eq!(places("x@2.0.0 a@1.0.0"), "a@1.0.0 x@2.0.0");
        // The version of some package is none for the peer.
        assert_eq!(
            places("c@1.0.0 a@1.0.0"),
            "a@1.0.0 a/x@1.0.0 c@1.0.0 x@2.0.0"
        );
        // An optional one is there if the lockfile has it, and then on top if it can be.
        assert_eq!(places("o@1.0.0"), "o@1.0.0 x@1.0.0");
        assert_eq!(
            places("o@1.0.0 c@1.0.0"),
            "c@1.0.0 c/x@2.0.0 o@1.0.0 x@1.0.0"
        );
        assert_eq!(
            places("c@1.0.0 o@1.0.0"),
            "c@1.0.0 o@1.0.0 o/x@1.0.0 x@2.0.0"
        );
        // It gets no copy of a version that is elsewhere.
        let packages = [&packages[..], &[("d@1.0.0", "x@1.0.0")]].concat();
        assert_eq!(
            placed("c@1.0.0 d@1.0.0 o@1.0.0", &packages, ""),
            "c@1.0.0 d@1.0.0 d/x@1.0.0 o@1.0.0 x@2.0.0"
        );
    }
}
