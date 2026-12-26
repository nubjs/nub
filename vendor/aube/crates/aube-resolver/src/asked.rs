//! Whether each dependency in an npm lockfile is locked to what is asked for now.
//!
//! `package-lock.json` has the range each package declares and no overrides. So an
//! override that was added, changed, or removed shows only in a package that neither the
//! override in effect nor, without one, the declared range can have picked. npm compares
//! them the same way (`Edge.satisfiedBy` in Arborist), at every place of its tree that the
//! root leads to. It doesn't go through a link. So below a workspace package or a linked
//! folder, it compares only what that one itself declares.

use crate::local_source::{is_declared_source, is_non_registry_specifier};
use crate::{FxHashMap, FxHashSet};
use aube_lockfile::npm::{JudgedFinds, NpmTree, location};
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph, Projects, SectionPrecedence};
use aube_util::overrides::{
    self, Above, Blocks, OverrideMap, OverrideRule, OverrideSelection, compile,
};
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::cell::LazyCell;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The overrides in effect.
#[derive(Clone, Copy)]
pub(crate) struct Overrides<'a> {
    pub(crate) rules: &'a [OverrideRule],
    pub(crate) selection: OverrideSelection,
    /// The project's folder, where a path in an override starts.
    pub(crate) root: &'a Path,
}

/// What a project or a package says of one of its dependencies.
#[derive(Clone, Copy)]
pub(crate) struct Declared<'a> {
    pub(crate) name: &'a str,
    pub(crate) range: &'a str,
    /// Only an override can say what a peer is. npm installs one that is out of range too
    /// (`--legacy-peer-deps`).
    pub(crate) is_peer: bool,
}

impl<'r> Overrides<'r> {
    /// What is asked for in place of `locked`, unless that can be it, and the nested
    /// overrides in force below it.
    pub(crate) fn wanted<'a>(
        &'a self,
        declared: Declared<'a>,
        locked: &LockedPackage,
        above: Above<'_>,
    ) -> (Option<&'a str>, Blocks) {
        let Declared {
            name,
            range,
            is_peer,
        } = declared;
        let asked = overrides::Declared::new(name, range, None);
        let (rule, below) = (self.selection).enter_rule(self.rules, asked, above);
        let value = rule.and_then(|rule| Some((rule, rule.replacement.as_deref()?)));
        let Some((rule, value)) = value else {
            let wanted = !is_peer && !can_stand_for(locked, range, None);
            return (wanted.then_some(range), below);
        };
        // npm leaves a version that a key's range doesn't name, though the declared range
        // meets the key's.
        let outside_key = || {
            let key = rule.target.version_req.as_deref();
            key.is_some_and(|key| !can_stand_for(locked, key, None))
                && can_stand_for(locked, range, None)
        };
        let wanted = !can_stand_for(locked, value, Some(self.root)) && !outside_key();
        (wanted.then_some(value), below)
    }

    /// Whether an override of `name`, wherever it is in force, rules out `locked`.
    pub(crate) fn can_rule_out(&self, name: &str, locked: &LockedPackage) -> bool {
        let rules = self.rules.iter().filter(|rule| rule.target.names(name));
        let mut wanted = rules.filter_map(|rule| rule.replacement.as_deref());
        wanted.any(|wanted| !can_stand_for(locked, wanted, Some(self.root)))
    }

    /// What the projects lead to in npm's tree. `blocks` are the nested overrides in force in
    /// each of `projects`.
    ///
    /// A peer that something depends on is under the overrides of that alone, as in a resolve,
    /// which links it once all dependencies are picked. In npm, the overrides of whoever has
    /// the peer reach it as well.
    pub(crate) fn places<'g>(
        self,
        graph: &'g LockfileGraph,
        projects: &BTreeMap<String, (String, String)>,
        blocks: &BTreeMap<String, Blocks>,
    ) -> Places<'r, 'g> {
        let below = |declared: Declared<'_>, above: Above<'_>| {
            let Declared { name, range, .. } = declared;
            (self.selection).enter_as_npm(self.rules, name, range, above)
        };
        let tree = graph.npm_tree_by_place();
        let outside = Blocks::default();
        let mut queue: Vec<(&str, Blocks, bool)> = Vec::new();
        let mut peers: Vec<(&str, Blocks, bool)> = Vec::new();
        for (importer, rows) in &graph.importers {
            let above = Above {
                parents: projects.get(importer).map_or(&[], std::slice::from_ref),
                blocks: blocks.get(importer).unwrap_or(&outside),
            };
            let is_root = importer == ".";
            for row in rows {
                let found = tree.finds(location(importer), &row.name);
                if let Some(((place, ..), range)) = found.zip(row.specifier.as_deref()) {
                    let declared = Declared {
                        name: &row.name,
                        range,
                        is_peer: false,
                    };
                    queue.push((place, below(declared, above), is_root));
                }
            }
        }
        let mut places: FxHashMap<&str, Place<'g>> = FxHashMap::default();
        loop {
            let depended_on = queue.pop();
            let is_peer = depended_on.is_none();
            let Some((at, mut blocks, is_below_root)) = depended_on.or_else(|| peers.pop()) else {
                break;
            };
            if is_peer && let Some(known) = places.get(at) {
                blocks = known.blocks.clone();
            }
            let place = match places.entry(at) {
                Entry::Vacant(entry) => {
                    let Some(place) = Place::new(graph, &tree, at, blocks, is_below_root) else {
                        continue;
                    };
                    entry.insert(place)
                }
                Entry::Occupied(entry) => {
                    let place = entry.into_mut();
                    let joined = place.blocks.join(&blocks);
                    if joined == place.blocks && place.is_below_root >= is_below_root {
                        continue;
                    }
                    place.blocks = joined;
                    place.is_below_root |= is_below_root;
                    place
                }
            };
            let above = place.above(&place.blocks);
            for find in &place.finds {
                let queue = if find.declared.is_peer {
                    &mut peers
                } else {
                    &mut queue
                };
                let blocks = below(find.declared, above);
                queue.push((find.place, blocks, place.is_below_root));
            }
        }
        Places {
            overrides: self,
            tree,
            places,
        }
    }
}

/// The packages of npm's tree that the projects lead to, by install path.
pub(crate) struct Places<'a, 'g> {
    overrides: Overrides<'a>,
    tree: NpmTree<'g>,
    places: FxHashMap<&'g str, Place<'g>>,
}

struct Place<'g> {
    key: &'g str,
    package: &'g LockedPackage,
    /// The package as an override's selector has it.
    ident: [(String, String); 1],
    finds: Vec<Find<'g>>,
    /// The nested overrides in force here, as npm tells them apart.
    blocks: Blocks,
    /// Whether the root leads here, and not only a link.
    is_below_root: bool,
}

/// What a package finds in npm's tree for one of its dependencies.
#[derive(Clone, Copy)]
struct Find<'g> {
    declared: Declared<'g>,
    /// No place in the tree for a folder.
    place: &'g str,
    key: &'g str,
    locked: &'g LockedPackage,
}

impl<'g> Place<'g> {
    fn new(
        graph: &'g LockfileGraph,
        tree: &NpmTree<'g>,
        at: &str,
        blocks: Blocks,
        is_below_root: bool,
    ) -> Option<Self> {
        let (_, key, package) = tree.at(at)?;
        // npm installs nothing for what a package lists as bundled.
        let own = package.dependencies.iter();
        let own = own.filter(|(name, _)| !package.lists_as_bundled(name));
        let finds = own.filter_map(|(name, edge)| {
            let own = package.declared_dependencies.get(name);
            let range = own.or_else(|| package.peer_dependencies.get(name))?;
            // The tree has a link where a folder is, and the folder itself outside.
            let folder = || {
                let key = graph.edge_target(name, edge)?;
                let (key, locked) = graph.packages.get_key_value(&key)?;
                let is_folder = matches!(locked.local_source, Some(LocalSource::Link(_)));
                is_folder.then_some((&**key, &**key, locked))
            };
            let (place, key, locked) = tree.finds(at, name).or_else(folder)?;
            let declared = Declared {
                name,
                range,
                is_peer: own.is_none(),
            };
            (!locked.in_bundle).then_some(Find {
                declared,
                place,
                key,
                locked,
            })
        });
        Some(Self {
            key,
            package,
            ident: [(package.name.clone(), package.version.clone())],
            finds: finds.collect(),
            blocks,
            is_below_root,
        })
    }

    fn above<'a>(&'a self, blocks: &'a Blocks) -> Above<'a> {
        Above {
            parents: &self.ident,
            blocks,
        }
    }
}

impl<'g> Places<'_, 'g> {
    /// What is asked for in place of what the package at `place` finds, unless that can be it.
    ///
    /// Where paths with different overrides meet at a package, a version that one of them asks
    /// for is enough. The lockfile has one copy for them all, and npm leaves it as well. So is
    /// one that a resolve would pick again, for another copy of the package.
    fn unasked(&self, place: &Place<'g>, find: &Find<'g>, as_npm_ci: bool) -> Option<&str> {
        let wanted = |blocks: &Blocks| {
            let above = place.above(blocks);
            self.overrides.wanted(find.declared, find.locked, above).0
        };
        let asked = wanted(&place.blocks)?;
        let is_asked = place.blocks.apart().any(|one| wanted(&one).is_none())
            || wanted(&self.resolved(place.key)).is_none()
            || as_npm_ci && self.npm_drops(place, find) && wanted(&Blocks::NONE).is_none();
        (!is_asked).then_some(asked)
    }

    /// The nested overrides that a resolve gives all copies of the package `key`, since it
    /// resolves a package once.
    fn resolved(&self, key: &str) -> Blocks {
        let copies = self.places.values().filter(|place| place.key == key);
        copies.fold(Blocks::NONE, |all, copy| all.join(&copy.blocks.holding()))
    }

    /// Whether what the package at `place` finds is what `npm ci` goes for.
    fn is_asked_at_npm_ci(&self, place: &Place<'g>, find: &Find<'g>) -> bool {
        self.unasked(place, find, true).is_none_or(|wanted| {
            let by_shrinkwrap = self.is_shrinkwrapped(find.place);
            npm_ci_leaves(find.locked, wanted, find.declared.range, by_shrinkwrap)
        })
    }

    /// Whether the package at `place`, or one above it, is marked as published with a
    /// shrinkwrap.
    fn is_shrinkwrapped(&self, place: &str) -> bool {
        let above = place.match_indices("/node_modules/").map(|(end, _)| end);
        let mut packages = above
            .chain([place.len()])
            .map(|end| self.tree.at(&place[..end]));
        packages.any(|found| found.is_some_and(|(.., package)| package.has_shrinkwrap))
    }

    /// What `npm ci` installs where `at` finds a version that isn't asked for, unless it
    /// refuses the lockfile. `fits` tells whether another copy is what is asked for there.
    ///
    /// npm places the right version as high as it can and compares the tree with the lockfile
    /// afterwards. A right copy above the wrong one is in both. The wrong one goes if that
    /// is newer and right for all that find the wrong one, and else it stays. One that is
    /// newer than what is asked for stays as well, because what npm places above it is left
    /// without a use.
    fn installed_by_npm_ci(
        &self,
        at: &str,
        find: &Find<'g>,
        wanted: &str,
        fits: impl Fn(&Find<'g>) -> bool,
    ) -> Option<Installed<'g>> {
        let holder = find.place.strip_suffix(find.declared.name);
        let is_own = holder.and_then(|it| it.strip_suffix("/node_modules/")) == Some(at);
        let Some((place, key, locked)) = self.tree.finds_above(find.place) else {
            let stays = is_own && is_newer_than(find.locked, wanted);
            return stays.then_some(Installed::Locked);
        };
        let above = Find {
            place,
            key,
            locked,
            ..*find
        };
        if !fits(&above) {
            return None;
        }
        let places = self.places.values();
        let finds = places.flat_map(|place| place.finds.iter().map(move |it| (place, it)));
        let mut same = finds.filter(|(_, it)| it.place == find.place);
        let fits_all = same.all(|(place, it)| {
            let instead = Find {
                declared: it.declared,
                ..above
            };
            self.is_asked_at_npm_ci(place, &instead)
        });
        let version = |locked: &LockedPackage| aube_semver::Version::parse(&locked.version);
        let is_newer = version(locked) > version(find.locked);
        let is_same_package = locked.registry_name() == find.locked.registry_name();
        if fits_all && is_newer && is_same_package {
            return Some(Installed::OneAbove(find.place));
        }
        is_own.then_some(Installed::Locked)
    }

    /// Whether npm goes by none of the nested overrides that meet at `place`. It does if there
    /// are different ones and they can agree on a version.
    fn npm_drops(&self, place: &Place<'g>, find: &Find<'g>) -> bool {
        let Declared { name, range, .. } = find.declared;
        let Overrides {
            rules, selection, ..
        } = self.overrides;
        let blocks: Vec<Blocks> = place.blocks.apart().collect();
        let asked = overrides::Declared::new(name, range, None);
        let picked = blocks
            .iter()
            .filter_map(|one| selection.pick(rules, asked, place.above(one)));
        let ranges: Vec<_> = picked
            .filter_map(|value| aube_semver::parse_range(value).ok())
            .collect();
        let agree = |one: &aube_semver::Range| ranges.iter().all(|other| one.intersects(other));
        blocks.len() > 1 && ranges.iter().all(agree)
    }

    /// Whether another copy of the package at `place` has what it declares.
    fn another_copy_fits(&self, place: &Place<'g>, find: &Find<'g>) -> bool {
        let Declared { name, range, .. } = find.declared;
        let copies = self.places.values().filter(|other| other.key == place.key);
        let mut finds = copies.flat_map(|copy| &copy.finds);
        finds.any(|it| it.declared.name == name && can_stand_for(it.locked, range, None))
    }

    /// Whether each package has what is asked for, of those an override can move and those that
    /// npm repairs. npm repairs no version out of its range below a link.
    pub(crate) fn judged_finds(&self) -> JudgedFinds<'g> {
        let mut judged = JudgedFinds::new();
        for (at, place) in &self.places {
            let from_registry = |find: &&Find| find.locked.local_source.is_none();
            for find in place.finds.iter().filter(from_registry) {
                let Declared {
                    name,
                    range,
                    is_peer,
                } = find.declared;
                let unasked = self.unasked(place, find, false);
                let is_asked = unasked.is_none_or(|it| it == range && !place.is_below_root);
                if !is_asked || !is_peer && self.overrides.can_rule_out(name, find.locked) {
                    let edge = judged.entry([place.key, name, find.key]).or_default();
                    edge.insert(at, is_asked);
                }
            }
        }
        judged
    }
}

/// Whether npm takes `locked` for a dependency on `spec`. It goes by the version alone,
/// whatever package has it, unless `spec` names one or a source. A tag could have been
/// anything. A path is compared if `from`, the folder it starts at, is given.
pub(crate) fn can_stand_for(locked: &LockedPackage, spec: &str, from: Option<&Path>) -> bool {
    let spec = spec.trim();
    if is_non_registry_specifier(spec) {
        let root = from.unwrap_or(Path::new(""));
        let asked = LocalSource::declared(spec, root, root);
        let Some((held, asked)) = locked.local_source.as_ref().zip(asked) else {
            return false;
        };
        return match (held.path(), asked.path()) {
            (Some(_), Some(_)) => from.is_none_or(|root| held.has_path_of(&asked, root)),
            (None, None) => is_declared_source(held, &asked),
            _ => false,
        };
    }
    let range = match parse_npm_spec(spec) {
        Some(NpmSpec::Alias { name, .. }) if name != locked.registry_name() => return false,
        Some(NpmSpec::Alias { range, .. }) => range.unwrap_or("*"),
        Some(NpmSpec::Range(range)) => range,
        None => spec,
    };
    let version = locked.recorded_version();
    version.is_none_or(|version| aube_lockfile::may_admit(range, version))
}

/// How an npm lockfile differs from what the projects ask for.
#[derive(Debug, PartialEq, Eq)]
pub struct Unasked {
    /// The first dependency that is locked to something else, which a resolve repairs.
    pub reason: String,
    pub at_npm_ci: AtNpmCi,
}

/// What `npm ci` does with such a lockfile.
#[derive(Debug, PartialEq, Eq)]
pub enum AtNpmCi {
    /// It stops, for this reason.
    Refuses(String),
    /// It installs what is locked. Only at these install paths, the next copy above takes the
    /// place of the one that is there.
    Installs(BTreeSet<String>),
}

/// The versions that `spec` asks for, whatever package it names.
fn range_of(spec: &str) -> Option<&str> {
    match parse_npm_spec(spec) {
        _ if is_non_registry_specifier(spec) => None,
        Some(NpmSpec::Alias { range, .. }) => Some(range.unwrap_or("*")),
        Some(NpmSpec::Range(range)) => Some(range),
        None => Some(spec),
    }
}

/// Whether the version of `locked` is one that `spec` asks for, whatever package that names.
fn has_version_of(locked: &LockedPackage, spec: &str) -> bool {
    range_of(spec).is_some_and(|range| {
        let version = locked.recorded_version();
        version.is_none_or(|version| aube_lockfile::may_admit(range, version))
    })
}

/// Whether `locked` is newer than anything that `spec` asks for.
fn is_newer_than(locked: &LockedPackage, spec: &str) -> bool {
    let from_locked = aube_semver::parse_range(&format!(">={}", locked.version));
    let asked = range_of(spec).and_then(|range| aube_semver::parse_range(range).ok());
    asked
        .zip(from_locked.ok())
        .is_some_and(|(asked, from_locked)| !asked.intersects(&from_locked))
}

/// Whether `npm ci` leaves `locked` although the override gives `wanted`, or without one the
/// declared `range`. npm 11 and older apply no override to what a published shrinkwrap pins.
/// npm 12 does, and it no longer marks such a package in the lockfile.
fn npm_ci_leaves(locked: &LockedPackage, wanted: &str, range: &str, by_shrinkwrap: bool) -> bool {
    has_version_of(locked, wanted) || by_shrinkwrap && has_version_of(locked, range)
}

/// A dependency that is locked to something else than is asked for.
struct Wrong<'a> {
    /// What it is locked to, for a peer.
    peer: Option<&'a str>,
    reason: String,
    /// What `npm ci` installs, where it doesn't refuse the lockfile.
    installed: Option<Installed<'a>>,
}

enum Installed<'a> {
    /// What is locked.
    Locked,
    /// The next copy above this install path.
    OneAbove(&'a str),
}

/// How `graph`, read from npm's lockfile, differs from what `projects` ask for.
///
/// `npm ci` compares what each project declares and what the root's packages find. It goes by
/// the version, whatever package has it.
pub fn unasked_dependency(
    graph: &LockfileGraph,
    projects: Projects<'_>,
    workspace_overrides: &OverrideMap,
    selection: OverrideSelection,
) -> Option<Unasked> {
    let (_, root) = projects.manifests.iter().find(|(path, _)| path == ".")?;
    let rules = compile(&aube_lockfile::effective_overrides(
        root,
        workspace_overrides,
        &BTreeMap::new(),
    ));
    let overrides = Overrides {
        rules: &rules,
        selection,
        root: projects.root,
    };
    let npm = SectionPrecedence::Npm;
    let linked = aube_lockfile::linked_directories(projects, npm);
    let blocks = aube_lockfile::project_blocks(&rules, selection, projects, npm);
    let members: BTreeSet<&str> = projects.manifests.iter().map(|(path, _)| &**path).collect();
    // Which project is linked where is no question of versions. A package comes with what it
    // bundles.
    let is_settled = |locked: &LockedPackage| match &locked.local_source {
        Some(link @ LocalSource::Link(_)) => {
            members.contains(&*normalize_dep_path(&link.path_posix()))
        }
        _ => locked.in_bundle,
    };
    // A peer that something else depends on is what that asks for, if it still does.
    let mut depended_on: FxHashSet<&str> = FxHashSet::default();
    let reason = |owner: &str, declared: Declared<'_>, locked: &LockedPackage, wanted: &str| {
        let (name, version) = (declared.name, &locked.version);
        match wanted == declared.range {
            true => format!("{owner} asks for {name} {wanted}, but the lockfile has {version}"),
            false => {
                format!(
                    "an override asks for {name} {wanted} in {owner}, but the lockfile has {version}"
                )
            }
        }
    };

    let (ignored, outside) = (BTreeSet::new(), Blocks::default());
    let idents: BTreeMap<String, (String, String)> = projects
        .manifests
        .iter()
        .chain(&linked)
        .filter_map(|(path, manifest)| {
            let ident = aube_lockfile::project_ident(path, manifest, selection)?;
            Some((path.clone(), ident))
        })
        .collect();
    let places = overrides.places(graph, &idents, &blocks);
    let mut wrong: Vec<Wrong> = Vec::new();
    for (path, manifest) in projects.manifests.iter().chain(&linked) {
        let above = Above {
            parents: idents.get(path).map_or(&[], std::slice::from_ref),
            blocks: blocks.get(path).unwrap_or(&outside),
        };
        let declared: BTreeMap<&str, &str> =
            aube_lockfile::declared_dependencies(manifest, &ignored, npm, |_| false)
                .map(|dep| (dep.name.as_str(), dep.range.as_str()))
                .collect();
        for dep in graph.importers.get(path).into_iter().flatten() {
            let locked = graph.packages.get(&dep.dep_path);
            let Some(locked) = locked.filter(|locked| !is_settled(locked)) else {
                continue;
            };
            let own = declared.get(dep.name.as_str()).copied();
            let peer = || {
                manifest
                    .peer_dependencies
                    .get(&dep.name)
                    .map(String::as_str)
            };
            let Some(range) = own.or_else(peer) else {
                continue;
            };
            let declared = Declared {
                name: &dep.name,
                range,
                is_peer: own.is_none(),
            };
            let leaves = |locked: &LockedPackage, wanted: &str| {
                npm_ci_leaves(locked, wanted, range, locked.has_shrinkwrap)
            };
            let (wanted, _) = overrides.wanted(declared, locked, above);
            let is_left = wanted.is_none_or(|it| leaves(locked, it));
            if own.is_some() && is_left {
                depended_on.insert(&dep.dep_path);
            }
            let Some(wanted) = wanted else {
                continue;
            };
            let installed = || {
                let at = location(path);
                let found = places.tree.finds(at, declared.name);
                let (place, key, _) = found.filter(|(_, key, _)| *key == dep.dep_path)?;
                let find = Find {
                    declared,
                    place,
                    key,
                    locked,
                };
                places.installed_by_npm_ci(at, &find, wanted, |it| {
                    let (wanted, _) = overrides.wanted(declared, it.locked, above);
                    wanted.is_none_or(|wanted| leaves(it.locked, wanted))
                })
            };
            wrong.push(Wrong {
                peer: own.is_none().then_some(&*dep.dep_path),
                reason: reason(aube_lockfile::project_label(path), declared, locked, wanted),
                installed: match is_left {
                    true => Some(Installed::Locked),
                    false => installed(),
                },
            });
        }
    }

    let rows = graph.importers.values().flatten();
    // What only a further copy of a package leads to has no record that a resolve would change.
    let recorded = LazyCell::new(|| {
        let rows = rows.map(|row| &*row.dep_path);
        graph.closure_along(rows, |package, name| !package.lists_as_bundled(name))
    });
    let mut below: Vec<(&str, Wrong)> = Vec::new();
    for (at, place) in &places.places {
        for find in place.finds.iter().filter(|it| !is_settled(it.locked)) {
            let Declared {
                name,
                range,
                is_peer,
            } = find.declared;
            let wanted = places.unasked(place, find, false);
            let is_left = wanted.is_none() || places.is_asked_at_npm_ci(place, find);
            if !is_peer && is_left {
                depended_on.insert(find.key);
            }
            let Some(wanted) = wanted.filter(|_| !places.tree.is_shipped_to(at, name)) else {
                continue;
            };
            // npm repairs no version out of its range below a link, and Nub only one that no
            // copy of the package has right.
            let is_record = || recorded.contains(place.key);
            if wanted == range
                && !place.is_below_root
                && (places.another_copy_fits(place, find) || !is_record())
            {
                continue;
            }
            let owner = place.package.spec_key();
            let wrong = Wrong {
                peer: is_peer.then_some(find.key),
                reason: reason(&owner, find.declared, find.locked, wanted),
                installed: match is_left || !place.is_below_root {
                    true => Some(Installed::Locked),
                    false => places.installed_by_npm_ci(at, find, wanted, |it| {
                        places.is_asked_at_npm_ci(place, it)
                    }),
                },
            };
            below.push((at, wrong));
        }
    }
    below.sort_by_key(|(at, _)| *at);
    wrong.extend(below.into_iter().map(|(_, it)| it));
    wrong.retain(|it| it.peer.is_none_or(|peer| !depended_on.contains(peer)));
    let instead = wrong.iter().filter_map(|it| match it.installed {
        Some(Installed::OneAbove(place)) => Some(place.to_string()),
        _ => None,
    });
    let refused = wrong.iter().find(|it| it.installed.is_none());
    Some(Unasked {
        reason: wrong.first()?.reason.clone(),
        at_npm_ci: match refused {
            Some(it) => AtNpmCi::Refuses(it.reason.clone()),
            None => AtNpmCi::Installs(instead.collect()),
        },
    })
}

/// An optional dependency that npm's lockfile has no package for.
#[derive(Debug, PartialEq, Eq)]
pub struct MissingOptional {
    /// The key of the package that declares it.
    pub package: String,
    pub name: String,
    pub range: String,
    /// Whether the root leads to that package, and not only a link. `npm ci` looks at no other.
    pub is_below_root: bool,
}

/// What `graph`, read from npm's lockfile, lacks of the optional dependencies of its packages.
///
/// npm leaves out what the registry doesn't have. It also leaves out what a project's
/// `node_modules` lacks if it writes the lockfile from that, which is every package for
/// another platform (npm/cli#4828). The file doesn't tell which of the two it was.
pub fn missing_optionals(graph: &LockfileGraph) -> Vec<MissingOptional> {
    let at_root = |name: &String| graph.npm_tree.contains_key(&format!("node_modules/{name}"));
    let finds_all = |it: &LockedPackage| it.declared_optional.iter().all(at_root);
    if graph.npm_tree.is_empty() || graph.packages.values().all(finds_all) {
        return Vec::new();
    }
    let overrides = Overrides {
        rules: &[],
        selection: OverrideSelection::NPM,
        root: Path::new(""),
    };
    let places = overrides.places(graph, &BTreeMap::new(), &BTreeMap::new());
    let mut missing: BTreeMap<(&str, &str), bool> = BTreeMap::new();
    for (at, place) in &places.places {
        for name in &place.package.declared_optional {
            let is_there = places.tree.has(at, name)
                || place.package.lists_as_bundled(name)
                || places.tree.is_shipped_to(at, name);
            if !is_there {
                *missing.entry((place.key, name)).or_default() |= place.is_below_root;
            }
        }
    }
    let missing = missing
        .into_iter()
        .filter_map(|((key, name), is_below_root)| {
            Some(MissingOptional {
                package: key.to_string(),
                name: name.to_string(),
                range: graph.packages[key].declared_dependencies.get(name)?.clone(),
                is_below_root,
            })
        });
    missing.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LOCK: &str = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": { "name": "app", "dependencies": { "mid": "^1.0.0", "wrap": "^1.0.0" } },
    "node_modules/deep": { "version": "1.2.0", "integrity": "sha512-deep==" },
    "node_modules/host": { "version": "1.0.0", "integrity": "sha512-host==", "peer": true },
    "node_modules/mid": {
      "version": "1.0.0",
      "integrity": "sha512-mid==",
      "dependencies": { "deep": "^1.0.0" }
    },
    "node_modules/wrap": {
      "version": "1.0.0",
      "integrity": "sha512-wrap==",
      "dependencies": { "mid": "^1.0.0" },
      "peerDependencies": { "host": "^1.0.0" }
    }
  }
}"#;

    #[derive(Clone, Copy)]
    enum Install {
        Plain,
        Frozen,
    }
    use Install::{Frozen, Plain};

    /// What `lock` lacks for a project with these dependencies and `overrides`.
    fn unasked(lock: &str, dependencies: &str, overrides: serde_json::Value) -> Option<String> {
        unasked_in(Plain, lock, dependencies, overrides)
    }

    fn unasked_in(
        install: Install,
        lock: &str,
        dependencies: &str,
        overrides: serde_json::Value,
    ) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package-lock.json"), lock).unwrap();
        let names = dependencies.split(' ');
        let dependencies: BTreeMap<&str, &str> = names.map(|name| (name, "^1.0.0")).collect();
        let root = json!({ "name": "app", "dependencies": dependencies, "overrides": overrides });
        let projects = [(".".to_string(), serde_json::from_value(root).unwrap())];
        unasked_of(&projects, install, dir.path())
    }

    /// The same where the workspace package `one` has the dependencies.
    fn unasked_below_a_link(
        install: Install,
        lock: &str,
        overrides: serde_json::Value,
    ) -> Option<String> {
        let own = r#""dependencies": { "mid": "^1.0.0", "wrap": "^1.0.0" }"#;
        let linked = format!(
            r#""workspaces": ["one"] }},
    "one": {{ "version": "1.0.0", {own} }},
    "node_modules/one": {{ "resolved": "one", "link": true"#
        );
        assert!(lock.contains(own));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package-lock.json"),
            lock.replace(own, &linked),
        )
        .unwrap();
        let dependencies = json!({ "mid": "^1.0.0", "wrap": "^1.0.0" });
        let root = json!({ "name": "app", "workspaces": ["one"], "overrides": overrides });
        let one = json!({ "name": "one", "version": "1.0.0", "dependencies": dependencies });
        let projects = [(".", root), ("one", one)]
            .map(|(path, it)| (path.to_string(), serde_json::from_value(it).unwrap()));
        unasked_of(&projects, install, dir.path())
    }

    fn unasked_of(
        projects: &[(String, aube_manifest::PackageJson)],
        install: Install,
        dir: &Path,
    ) -> Option<String> {
        let found = found(projects, dir)?;
        match (install, found.at_npm_ci) {
            (Plain, _) => Some(found.reason),
            (Frozen, AtNpmCi::Refuses(reason)) => Some(reason),
            (Frozen, AtNpmCi::Installs(_)) => None,
        }
    }

    fn found(projects: &[(String, aube_manifest::PackageJson)], dir: &Path) -> Option<Unasked> {
        let graph = aube_lockfile::parse_lockfile(dir, &projects[0].1).unwrap();
        unasked_dependency(
            &graph,
            Projects::unlinked(projects),
            &OverrideMap::new(),
            OverrideSelection::NPM,
        )
    }

    /// A lockfile with these packages, by path: `a/b@1.0.0` is a `b` below `a`, and
    /// `b=c@1.0.0` is `c` as `b`. Each comes with what it depends on, and one with a `!` is
    /// part of the archive of the package that holds it.
    fn lock_of(root: &str, packages: &[(&str, &str)]) -> String {
        let ranges = |of: &str| -> BTreeMap<String, String> {
            let each = of.split_whitespace().map(|it| it.split_once('@').unwrap());
            each.map(|(name, range)| (name.to_string(), range.to_string()))
                .collect()
        };
        let mut entries = BTreeMap::from([(
            String::new(),
            json!({ "name": "app", "dependencies": ranges(root) }),
        )]);
        for (spec, dependencies) in packages {
            let (path, version) = spec.rsplit_once('@').unwrap();
            let (path, package) = path.split_once('=').unwrap_or((path, ""));
            let names = path.split('/').map(|name| name.trim_start_matches('!'));
            let place: Vec<String> = names.map(|name| format!("node_modules/{name}")).collect();
            let mut entry = json!({ "version": version, "dependencies": ranges(dependencies) });
            if path.contains('!') {
                entry["inBundle"] = true.into();
            }
            if !package.is_empty() {
                entry["name"] = package.into();
            }
            entries.insert(place.join("/"), entry);
        }
        json!({ "lockfileVersion": 3, "packages": entries }).to_string()
    }

    #[test]
    fn a_missing_optional_dependency_is_found_at_each_place() {
        let missing = |packages: serde_json::Value| {
            let lock = json!({ "lockfileVersion": 3, "packages": packages }).to_string();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package-lock.json"), lock).unwrap();
            let graph = aube_lockfile::parse_lockfile(dir.path(), &Default::default()).unwrap();
            let missing = missing_optionals(&graph).into_iter();
            let named = missing.map(|it| (it.package, it.name, it.range, it.is_below_root));
            named.collect::<Vec<_>>()
        };
        let root = json!({ "dependencies": { "a": "1.0.0", "tool": "1.0.0" } });
        let a = json!({ "version": "1.0.0", "dependencies": { "tool": "2.0.0" } });
        let tool = |version: &str| {
            let optional = json!({ "bin": "^1.0.0" });
            json!({ "version": version, "optionalDependencies": optional })
        };
        let bin = json!({ "version": "1.0.0", "optional": true });
        let of = |version: &str, is_below_root| {
            let named = ("bin".to_string(), "^1.0.0".to_string());
            (format!("tool@{version}"), named.0, named.1, is_below_root)
        };
        let two = |more: &str, entry: &serde_json::Value| {
            json!({
                "": root, "node_modules/a": a, "node_modules/tool": tool("1.0.0"),
                "node_modules/a/node_modules/tool": tool("2.0.0"), more: entry,
            })
        };
        let within = |tool: &str| format!("{tool}/node_modules/bin");
        assert_eq!(missing(two("node_modules/bin", &bin)), []);
        let own = within("node_modules/tool");
        assert_eq!(missing(two(&own, &bin)), [of("2.0.0", true)]);
        let own = within("node_modules/a/node_modules/tool");
        assert_eq!(missing(two(&own, &bin)), [of("1.0.0", true)]);

        // A workspace package leads to it, or takes its place.
        let workspace = |more: &str, entry: serde_json::Value| {
            json!({
                "": { "workspaces": ["one"] },
                "one": { "version": "1.0.0", "dependencies": { "tool": "1.0.0" } },
                "node_modules/one": { "resolved": "one", "link": true },
                "node_modules/tool": tool("1.0.0"),
                more: entry,
            })
        };
        assert_eq!(missing(workspace("other", json!({}))), [of("1.0.0", false)]);
        let link = json!({ "resolved": "one", "link": true });
        assert_eq!(missing(workspace("node_modules/bin", link)), []);

        // What the archive of `tool` has is there, listed or not.
        let bundles = |field: &str, names: serde_json::Value, more: serde_json::Value| {
            let mut tool = tool("1.0.0");
            tool[field] = names;
            json!({ "": { "dependencies": { "tool": "1.0.0" } }, "node_modules/tool": tool,
                "node_modules/tool/node_modules/bin": more })
        };
        let shipped = json!({ "version": "1.0.0", "inBundle": true, "optional": true });
        let listed = bundles("bundleDependencies", json!(["bin"]), shipped.clone());
        assert_eq!(missing(listed.clone()), []);
        let mut unlisted = listed;
        let packages = unlisted.as_object_mut().unwrap();
        packages.shift_remove("node_modules/tool/node_modules/bin");
        assert_eq!(missing(unlisted), []);
        let holder = json!({ "version": "1.0.0", "bundleDependencies": ["bin"],
            "dependencies": { "bin": "^1.0.0", "tool": "1.0.0" } });
        let beside = json!({
            "": { "dependencies": { "holder": "1.0.0" } },
            "node_modules/holder": holder,
            "node_modules/holder/node_modules/bin": shipped,
            "node_modules/holder/node_modules/tool": tool("1.0.0"),
        });
        assert_eq!(missing(beside), []);
    }

    #[test]
    fn a_dependency_no_override_in_effect_can_have_picked_is_found() {
        let of_mid = |wanted: &str| {
            let locked = "in mid@1.0.0, but the lockfile has 1.2.0";
            Some(format!("an override asks for deep {wanted} {locked}"))
        };
        let of_wrap =
            "an override asks for host 2.0.0 in wrap@1.0.0, but the lockfile has 1.0.0".to_string();
        for (overrides, expected) in [
            (json!({}), None),
            (json!({ "deep": "2.0.0" }), of_mid("2.0.0")),
            (json!({ "deep": "^1.1.0" }), None),
            (json!({ "deep": "latest" }), None),
            // By a key's range, npm goes for the version that is there.
            (json!({ "deep@1": "2.0.0" }), of_mid("2.0.0")),
            (json!({ "deep@1.1.0": "2.0.0" }), None),
            (json!({ "deep@2": "3.0.0" }), None),
            (json!({ "deep": "npm:other@1" }), of_mid("npm:other@1")),
            (json!({ "deep": "acme/deep" }), of_mid("acme/deep")),
            (json!({ "deep": "file:./deep" }), of_mid("file:./deep")),
            (json!({ "mid": { "deep": "2.0.0" } }), of_mid("2.0.0")),
            // The project has the same `mid`, and `wrap` asks for more there.
            (json!({ "wrap": { "deep": "2.0.0" } }), of_mid("2.0.0")),
            (json!({ "host": "2.0.0" }), Some(of_wrap)),
        ] {
            let found = unasked(LOCK, "mid wrap", overrides.clone());
            assert_eq!(found, expected, "{overrides}");
            let found = unasked_below_a_link(Plain, LOCK, overrides.clone());
            assert_eq!(found, expected, "{overrides}, below a workspace package");
            // npm goes by the version, whatever package has it.
            let by_npm = expected.filter(|_| overrides != json!({ "deep": "npm:other@1" }));
            let found = unasked_in(Frozen, LOCK, "mid wrap", overrides.clone());
            assert_eq!(found, by_npm, "{overrides}, by `npm ci`");
            let found = unasked_below_a_link(Frozen, LOCK, overrides);
            assert_eq!(found, None, "`npm ci` doesn't go through a link");
        }
        let own = json!({ "mid": "2.0.0" });
        let of_project = |project: &str| {
            let locked = "but the lockfile has 1.0.0";
            Some(format!(
                "an override asks for mid 2.0.0 in {project}, {locked}"
            ))
        };
        let found = unasked_in(Frozen, LOCK, "mid wrap", own.clone());
        assert_eq!(found, of_project("the root project"));
        let found = unasked_below_a_link(Frozen, LOCK, own);
        assert_eq!(found, of_project("one"));
        let below_wrap = unasked(LOCK, "wrap", json!({ "wrap": { "deep": "2.0.0" } }));
        assert_eq!(below_wrap, of_mid("2.0.0"));
        // A second `mid` finds another `deep`, and that one a `leaf` of its own.
        let copy = LOCK.replace(
            r#""node_modules/wrap": {"#,
            r#""node_modules/wrap/node_modules/deep": {
      "version": "1.1.0",
      "dependencies": { "leaf": "^1.0.0" }
    },
    "node_modules/wrap/node_modules/leaf": { "version": "2.0.0" },
    "node_modules/wrap/node_modules/mid": {
      "version": "1.0.0",
      "integrity": "sha512-mid==",
      "dependencies": { "deep": "^1.0.0" }
    },
    "node_modules/wrap": {"#,
        );
        let locked = "but the lockfile has";
        let of_copy = format!("an override asks for deep 1.2.0 in mid@1.0.0, {locked} 1.1.0");
        let of_leaf = format!("deep@1.1.0 asks for leaf ^1.0.0, {locked} 2.0.0");
        let below_copy = format!("an override asks for leaf 1.0.0 in deep@1.1.0, {locked} 2.0.0");
        for (overrides, expected, below_a_link) in [
            // A resolve doesn't get to what only a further copy leads to, and npm leaves it below
            // a link.
            (json!({}), Some(&of_leaf), None),
            (json!({ "deep": "^1.1.0" }), Some(&of_leaf), None),
            (json!({ "deep": "1.2.0" }), Some(&of_leaf), Some(&of_copy)),
            (
                json!({ "leaf": "1.0.0" }),
                Some(&below_copy),
                Some(&below_copy),
            ),
            // The project's `mid` has what is asked for there, and the other one here.
            (
                json!({ "wrap": { "deep": "1.1.0" }, "leaf": "2.0.0" }),
                None,
                None,
            ),
            (
                json!({ "wrap": { "deep": "1.2.0" }, "leaf": "2.0.0" }),
                Some(&of_copy),
                Some(&of_copy),
            ),
        ] {
            let found = unasked(&copy, "mid wrap", overrides.clone());
            assert_eq!(found.as_ref(), expected, "{overrides}");
            let found = unasked_below_a_link(Plain, &copy, overrides.clone());
            assert_eq!(found.as_ref(), below_a_link, "{overrides}, below a link");
        }
        // The project's own `host` is the peer too, and no override moves that.
        let wrap = r#""wrap": "^1.0.0" }"#;
        let provided = LOCK.replace(wrap, &wrap.replace(" }", r#", "host": "^1.0.0" }"#));
        let of_wrap = json!({ "wrap": { "host": "2.0.0" } });
        assert_eq!(unasked(&provided, "mid wrap host", of_wrap), None);
        // `mid` ships its own `deep`, which npm lists only where it has unpacked `mid`.
        let mid = r#""integrity": "sha512-mid==","#;
        let bundled = LOCK.replace(mid, &format!(r#"{mid} "bundleDependencies": ["deep"],"#));
        let of_deep = json!({ "deep": "2.0.0" });
        assert_eq!(unasked(&bundled, "mid wrap", of_deep), None);
        // And here it ships one for the `leaf` that it lists, which npm doesn't tell apart.
        let packages = [
            ("mid@1.0.0", "leaf@^1.0.0 deep@^1.0.0"),
            ("mid/!leaf@1.0.0", "deep@^1.0.0"),
            ("mid/!deep@1.0.0", ""),
            ("deep@2.0.0", ""),
        ];
        let lock = lock_of("mid@^1.0.0", &packages);
        let mid = r#""node_modules/mid":{"#;
        let lock = lock.replace(mid, &format!(r#"{mid}"bundleDependencies":["leaf"],"#));
        assert_eq!(unasked(&lock, "mid", json!({})), None);
    }

    #[test]
    fn a_frozen_install_leaves_what_a_published_shrinkwrap_pins() {
        let lock = |mark: &str| {
            format!(
                r#"{{
  "lockfileVersion": 3,
  "packages": {{
    "": {{ "name": "app", "dependencies": {{ "tool": "^1.0.0" }} }},
    "node_modules/tool": {{ "version": "1.0.0", {mark} "dependencies": {{ "mid": "^1.0.0" }} }},
    "node_modules/tool/node_modules/mid": {{
      "version": "1.0.0",
      "dependencies": {{ "deep": "^1.0.0" }}
    }},
    "node_modules/tool/node_modules/deep": {{ "version": "1.2.0" }}
  }}
}}"#
            )
        };
        let refuses = |mark: &str, overrides: serde_json::Value| {
            unasked_in(Frozen, &lock(mark), "tool", overrides).is_some()
        };
        let mark = r#""hasShrinkwrap": true,"#;
        for (overrides, without_mark) in [
            (json!({ "deep": "2.0.0" }), true),
            (json!({ "tool": { "deep": "2.0.0" } }), true),
            (json!({ "deep": "^1.1.0" }), false),
        ] {
            assert_eq!(refuses("", overrides.clone()), without_mark, "{overrides}");
            assert!(!refuses(mark, overrides.clone()), "{overrides}");
        }
    }

    /// Measured on npm 11.21 and 12.2.
    #[test]
    fn a_frozen_install_takes_a_projects_wrong_copy_where_npm_ci_does() {
        let lock = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "app", "workspaces": ["one"] },
    "node_modules/one": { "resolved": "one", "link": true },
    "one": { "dependencies": { "deep": "^1.0.0" } },
    "one/node_modules/deep": { "version": "1.2.0" }
  }
}"#;
        let beside = |version: &str| {
            let at_root =
                format!(r#""node_modules/deep": {{ "version": "{version}" }}, "one": {{"#);
            lock.replace(r#""one": {"#, &at_root)
        };
        let taken = |lock: &str, section: &str, wanted: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package-lock.json"), lock).unwrap();
            let root =
                json!({ "name": "app", "workspaces": ["one"], "overrides": { "deep": wanted } });
            let one = json!({ "name": "one", section: { "deep": "^1.0.0" } });
            let projects = [(".", root), ("one", one)]
                .map(|(path, it)| (path.to_string(), serde_json::from_value(it).unwrap()));
            match found(&projects, dir.path()).map(|it| it.at_npm_ci) {
                None => "as it is",
                Some(AtNpmCi::Refuses(_)) => "no",
                Some(AtNpmCi::Installs(places)) if places.is_empty() => "with the wrong copy",
                Some(AtNpmCi::Installs(_)) => "with the root's copy",
            }
        };
        let kept = "with the wrong copy";
        for (wanted, alone, beside_older, beside_newer) in [
            ("1.1.0", kept, "no", "no"),
            ("1.0.0", kept, kept, "no"),
            ("^1.1.0", "as it is", "as it is", "as it is"),
            ("2.0.0", "no", "no", "with the root's copy"),
            // npm goes by the version, whatever package has it.
            ("npm:other@^1.0.0", kept, kept, kept),
            ("npm:other@3", "no", "no", "no"),
            ("acme/deep", "no", "no", "no"),
        ] {
            for section in ["dependencies", "peerDependencies"] {
                let found = [lock, &beside("1.0.0"), &beside("2.0.0")];
                let found = found.map(|lock| taken(lock, section, wanted));
                let expected = [alone, beside_older, beside_newer];
                assert_eq!(found, expected, "{wanted}, {section}");
            }
        }
    }

    /// Measured on npm 11.21 and 12.2, as the last one.
    #[test]
    fn a_frozen_install_takes_a_packages_wrong_copy_where_npm_ci_does() {
        let (kept, above) = ("with the wrong copy", "with the one above");
        for (root, packages, expected) in [
            (
                "pin@1.0.0 u@1.1.0",
                &[
                    ("pin@1.0.0", "u@1.1.0"),
                    ("pin/u@1.0.0", ""),
                    ("u@1.1.0", ""),
                ][..],
                above,
            ),
            // The same version of another package.
            (
                "pin@1.0.0 u@npm:alt@1.1.0",
                &[
                    ("pin@1.0.0", "u@1.1.0"),
                    ("pin/u@1.0.0", ""),
                    ("u=alt@1.1.0", ""),
                ],
                kept,
            ),
            // Newer than anything that `pin` asks for.
            (
                "pin@1.0.0",
                &[("pin@1.0.0", "u@1.1.0"), ("pin/u@2.0.0", "")],
                kept,
            ),
            // The same in the package above `pin`, where npm finds it in the way.
            (
                "top@1.0.0",
                &[
                    ("top@1.0.0", "pin@1.0.0"),
                    ("top/pin@1.0.0", "u@1.1.0"),
                    ("top/u@2.0.0", ""),
                ],
                "no",
            ),
            // `hold` needs the one that is wrong for `pin`.
            (
                "hold@1.0.0 u@1.1.0",
                &[
                    ("hold@1.0.0", "pin@1.0.0 u@1.0.0"),
                    ("hold/pin@1.0.0", "u@1.1.0"),
                    ("hold/u@1.0.0", ""),
                    ("u@1.1.0", ""),
                ],
                "no",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let lock = lock_of(root, packages);
            std::fs::write(dir.path().join("package-lock.json"), &lock).unwrap();
            let read: serde_json::Value = serde_json::from_str(&lock).unwrap();
            let root = serde_json::from_value(read["packages"][""].clone()).unwrap();
            let found = found(&[(".".to_string(), root)], dir.path()).unwrap();
            let found = match found.at_npm_ci {
                AtNpmCi::Refuses(_) => "no",
                AtNpmCi::Installs(places) if places.is_empty() => kept,
                AtNpmCi::Installs(_) => above,
            };
            assert_eq!(found, expected, "{lock}");
        }
    }

    /// npm goes by none of the nested overrides that meet at a package if they can agree on a
    /// version. A resolve goes by the first declared, and it gives all copies of a package the
    /// same.
    #[test]
    fn a_frozen_install_goes_by_the_overrides_that_npm_goes_by_where_they_meet() {
        let shared = [("a@1.0.0", "w@^1.0.0"), ("b@1.0.0", "w@^1.0.0")];
        let one = [("w@1.0.0", "u@^1.0.0")];
        let two = [("w@1.0.0", "u@^1.0.0"), ("b/w@1.0.0", "u@^1.0.0")];
        let third = [
            ("c@1.0.0", "w@^1.0.0"),
            ("w@1.0.0", "u@^1.0.0"),
            ("b/w@1.0.0", "u@^1.0.0"),
        ];
        for (packages, overrides, locked, frozen, plain) in [
            (
                &one[..],
                json!({ "a": { "u": "1.2.0" }, "b": { "u": "~1.2.0" } }),
                "u@1.3.0",
                true,
                false,
            ),
            (
                &one,
                json!({ "a": { "u": "1.2.0" }, "b": { "u": "1.1.0" } }),
                "u@1.3.0",
                false,
                false,
            ),
            (
                &one,
                json!({ "a": { "u": "1.2.0" }, "b": { "u": "1.1.0" } }),
                "u@1.1.0",
                true,
                true,
            ),
            (
                &one,
                json!({ "a": { "u": "1.2.0" } }),
                "u@1.3.0",
                false,
                false,
            ),
            // `b` holds nothing, but to npm it's another one, since it is overridden itself.
            (
                &one,
                json!({ "a": { "u": "1.2.0" }, "b": "1.0.0" }),
                "u@1.3.0",
                true,
                true,
            ),
            // What the other `w` asks for.
            (
                &two,
                json!({ "a": { "u": "2.0.0" } }),
                "u@2.0.0",
                true,
                true,
            ),
            (
                &third,
                json!({ "u": "1.3.0", "a": { "u": "1.2.0" }, "c": "1.0.0" }),
                "u@1.2.0",
                true,
                true,
            ),
        ] {
            let packages = [&shared[..], packages, &[(locked, "")]].concat();
            let lock = lock_of("a@^1.0.0 b@^1.0.0 c@^1.0.0", &packages);
            let taken = [Frozen, Plain]
                .map(|install| unasked_in(install, &lock, "a b c", overrides.clone()).is_none());
            assert_eq!(taken, [frozen, plain], "{locked}, {overrides}");
        }
    }

    #[test]
    fn a_peer_is_under_the_overrides_of_what_depends_on_it() {
        let lock = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "app", "dependencies": { "wrap": "^1.0.0", "host": "^1.0.0" } },
    "node_modules/deep": { "version": "1.2.0" },
    "node_modules/host": { "version": "1.0.0", "dependencies": { "deep": "^1.0.0" } },
    "node_modules/wrap": { "version": "1.0.0", "peerDependencies": { "host": "^1.0.0" } }
  }
}"#;
        let below_wrap = json!({ "wrap": { "deep": "1.1.0" } });
        let found = unasked(lock, "host wrap", below_wrap.clone());
        assert_eq!(found, None);
        let alone = lock.replace(r#", "host": "^1.0.0" } },"#, " } },");
        let found = unasked(&alone, "wrap", below_wrap);
        let of_host = "an override asks for deep 1.1.0 in host@1.0.0, but the lockfile has 1.2.0";
        assert_eq!(found.as_deref(), Some(of_host));
    }

    /// Of an override that is gone, the lockfile has only the package.
    #[test]
    fn a_dependency_out_of_its_declared_range_is_found() {
        let moved = LOCK.replace("1.2.0", "2.0.0");
        let wrong = "mid@1.0.0 asks for deep ^1.0.0, but the lockfile has 2.0.0".to_string();
        assert_eq!(unasked(&moved, "mid wrap", json!({})), Some(wrong.clone()));
        assert_eq!(
            unasked(&moved, "mid wrap", json!({ "deep": "2.0.0" })),
            None
        );
        // Below a link, npm leaves a copy like that, and Nub does if another one of the package
        // has the right version.
        let copy = r#""node_modules/wrap/node_modules/deep": { "version": "1.2.0" },
    "node_modules/wrap/node_modules/mid": {
      "version": "1.0.0",
      "dependencies": { "deep": "^1.0.0" }
    },
    "node_modules/wrap": {"#;
        let twice = moved.replace(r#""node_modules/wrap": {"#, copy);
        assert_eq!(unasked(&twice, "mid wrap", json!({})), Some(wrong));
        assert_eq!(unasked_below_a_link(Plain, &twice, json!({})), None);
        let of_deep = unasked(&twice, "mid wrap", json!({ "deep": "1.2.0" }));
        let of_override =
            "an override asks for deep 1.2.0 in mid@1.0.0, but the lockfile has 2.0.0";
        assert_eq!(of_deep.as_deref(), Some(of_override));
        // npm installs a peer out of its range with `--legacy-peer-deps`.
        let host = r#""node_modules/host": { "version": "1.0.0""#;
        let peer = LOCK.replace(host, &host.replace("1.0.0", "2.0.0"));
        assert_eq!(unasked(&peer, "mid wrap", json!({})), None);
        // And it takes any package of that name whose version is in range.
        let alias = LOCK.replace(r#""1.2.0","#, r#""1.2.0", "name": "other","#);
        assert_eq!(unasked(&alias, "mid wrap", json!({})), None);
    }
}
