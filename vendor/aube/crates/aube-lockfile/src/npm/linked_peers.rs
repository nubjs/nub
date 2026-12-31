//! What a package finds for its peers under npm's `legacy-peer-deps`, as links for the
//! isolated layout.
//!
//! With the setting npm installs nothing for a peer and checks none, so no edge of the
//! graph leads to one. In npm's own layout a package still loads whatever sits under the
//! peer's name on the way up from its place, in any version: what the project depends on,
//! or a copy an unrelated package brought, which npm hoisted. The isolated layout hoists
//! nothing, so a link stands for it there. npm's `install-strategy=linked` does the same.
//!
//! npm can put one version at several places that see different copies, where the graph
//! has one entry for the version. It gets an entry for each such copy here, and then their
//! ordinary dependencies are those of their places too.

use super::install_tree::{InstallSlot, install_tree};
use super::layout::resolve_nested_by;
use super::read::inside_project;
use crate::{DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph, resolve_dep_edge};
use aube_manifest::PackageJson;
use aube_util::collections::FxMap;
use std::collections::{BTreeMap, BTreeSet};

/// Link each package and each project of `graph` to what npm's tree has for the peers it
/// declares. `manifest` is the manifest of an importer. A graph without npm's tree stays
/// as it is.
///
/// `graph` holds what gets installed and nothing else: `npm ci --omit=dev` puts no dev
/// package on disk, so nothing finds one there.
pub fn link_peers<'m>(
    graph: &mut LockfileGraph,
    manifest: impl Fn(&str) -> Option<&'m PackageJson>,
) {
    let importers = graph.importers.keys().map(String::as_str);
    let Some(slots) = install_tree(graph, importers) else {
        return;
    };
    let held = &graph.packages;
    let target = |name: &str, edge: &str| resolve_dep_edge(name, edge, |it| held.contains_key(it));
    let copies = Copies::of(held, &slots);
    let entries = copies.entries();
    let mut directories = BTreeMap::new();
    let mut key_to = |name: &str, found: &Found| match found {
        Found::Copy(copy) => entries.key_of[*copy].clone(),
        Found::Directory(_, Some(key)) => key.to_string(),
        Found::Directory(target, None) => {
            let source = LocalSource::Link(target.into());
            let key = source.dep_path(name);
            let version = manifest(target).and_then(|it| it.version.clone());
            directories
                .entry(key.clone())
                .or_insert_with(|| LockedPackage {
                    name: name.to_string(),
                    version: version.unwrap_or_else(|| "0.0.0".to_string()),
                    dep_path: key.clone(),
                    local_source: Some(source),
                    ..Default::default()
                });
            key
        }
    };

    let mut packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    for &copy in &entries.first_copies {
        let Placed { key, links } = &copies.all[copy];
        let mut pkg = held[*key].clone();
        pkg.dep_path.clone_from(&entries.key_of[copy]);
        for (name, found) in links {
            let to = key_to(name, found);
            let edge = pkg.dependencies.get_mut(*name);
            // An edge that leads there stays as the lockfile's reader spells it.
            let leads_there = |edge: &&mut String| target(name, edge).as_ref() == Some(&to);
            let to = edge_to(name, &to);
            match edge {
                Some(edge) if leads_there(&edge) => {}
                Some(edge) => {
                    edge.clone_from(&to);
                    if let Some(optional) = pkg.optional_dependencies.get_mut(*name) {
                        *optional = to;
                    }
                }
                // An optional edge, so that it requires nothing: npm has none.
                None => {
                    pkg.optional_dependencies
                        .insert(name.to_string(), to.clone());
                    pkg.dependencies.insert(name.to_string(), to);
                }
            }
        }
        packages.insert(entries.key_of[copy].clone(), pkg);
    }

    // A `file:` directory is an importer with no project of its own.
    let folders: BTreeMap<String, &LockedPackage> = (held.values())
        .filter_map(|pkg| match &pkg.local_source {
            Some(LocalSource::Link(path)) => Some((path.to_string_lossy().replace('\\', "/"), pkg)),
            _ => None,
        })
        .collect();
    let mut rows: Vec<(String, DirectDep)> = Vec::new();
    for (importer, deps) in &graph.importers {
        let location = if importer == "." { "" } else { importer };
        let own = manifest(importer).map(|it| &it.peer_dependencies);
        let folder = || Some(&folders.get(importer.as_str())?.peer_dependencies);
        for (name, range) in own.or_else(folder).into_iter().flatten() {
            let found = copies.find(location, name);
            let itself = matches!(&found, Some(Found::Directory(target, _)) if *target == location);
            if itself || deps.iter().any(|dep| dep.name == *name) {
                continue;
            }
            if let Some(found) = found {
                let dep = DirectDep {
                    name: name.clone(),
                    dep_path: key_to(name, &found),
                    dep_type: DepType::Optional,
                    specifier: Some(range.clone()),
                };
                rows.push((importer.clone(), dep));
            }
        }
    }

    // What leads to a version with several entries, and has no place to look from or found
    // nothing there, gets the first of them.
    let first = |key: &str| entries.split.get(key).cloned();
    let mut importers = std::mem::take(&mut graph.importers);
    for (importer, deps) in &mut importers {
        let location = if importer == "." { "" } else { importer };
        for dep in deps {
            if let Some(first) = first(&dep.dep_path) {
                let found = copies.find(location, &dep.name).and_then(|it| match it {
                    Found::Copy(copy) if copies.all[copy].key == dep.dep_path => Some(copy),
                    _ => None,
                });
                dep.dep_path = found.map_or(first, |copy| entries.key_of[copy].clone());
            }
        }
    }
    let placed: BTreeSet<&str> = copies.all.iter().map(|copy| copy.key).collect();
    for (key, pkg) in held {
        if !placed.contains(key.as_str()) {
            packages.insert(key.clone(), pkg.clone());
        }
    }
    if !entries.split.is_empty() {
        for pkg in packages.values_mut() {
            for edges in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
                for (name, edge) in edges {
                    if let Some(first) = target(name, edge).and_then(|key| first(&key)) {
                        *edge = edge_to(name, &first);
                    }
                }
            }
        }
    }
    packages.extend(directories);
    graph.packages = packages;
    for (importer, row) in rows {
        importers.entry(importer).or_default().push(row);
    }
    graph.importers = importers;
}

/// The value of an edge named `name` that leads to `key`.
fn edge_to(name: &str, key: &str) -> String {
    let tail = key.strip_prefix(name).and_then(|it| it.strip_prefix('@'));
    tail.unwrap_or(key).to_string()
}

/// A package at one place of npm's tree.
struct Placed<'g> {
    /// Its key in the graph.
    key: &'g str,
    /// What it finds from there under the names of its dependencies and peers.
    links: Vec<(&'g str, Found<'g>)>,
}

/// The class of a copy, or a name or directory.
type Lead<'g> = Result<usize, &'g str>;

/// What Node finds under a name.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Found<'g> {
    /// An index into [`Copies::all`].
    Copy(usize),
    /// A directory that is linked, and the package of the graph that stands for it.
    Directory(&'g str, Option<&'g str>),
}

struct Copies<'g> {
    /// In the order of their places.
    all: Vec<Placed<'g>>,
    /// The copy at each install path, a link to a directory included where the graph has
    /// a package of its own for it.
    at: FxMap<&'g str, usize>,
    slots: &'g BTreeMap<String, InstallSlot>,
}

impl<'g> Copies<'g> {
    fn of(
        packages: &'g BTreeMap<String, LockedPackage>,
        slots: &'g BTreeMap<String, InstallSlot>,
    ) -> Self {
        let mut copies = Copies {
            all: Vec::new(),
            at: FxMap::default(),
            slots,
        };
        // From where each looks, which for a folder is the folder.
        let mut locations: Vec<&str> = Vec::new();
        for (at, slot) in slots {
            let Some((key, pkg)) =
                (slot.dep_paths.first()).and_then(|dep_path| packages.get_key_value(dep_path))
            else {
                continue;
            };
            let location = match &slot.link {
                None => at.as_str(),
                Some(target)
                    if matches!(pkg.local_source, Some(LocalSource::Directory(_)))
                        && inside_project(target) =>
                {
                    target
                }
                Some(_) => continue,
            };
            copies.at.insert(at, copies.all.len());
            copies.all.push(Placed {
                key,
                links: Vec::new(),
            });
            locations.push(location);
        }
        for (copy, location) in locations.into_iter().enumerate() {
            let pkg = &packages[copies.all[copy].key];
            let dependencies = pkg.dependencies.keys().filter_map(|name| {
                // A folder that the graph's edge leads to is the same from everywhere.
                let found = copies.find(location, name);
                Some((name, found.filter(|it| matches!(it, Found::Copy(_)))?))
            });
            let declared: BTreeSet<&String> = (pkg.peer_dependencies.keys())
                .chain(pkg.peer_dependencies_meta.keys())
                .filter(|name| **name != pkg.name && !pkg.dependencies.contains_key(*name))
                .collect();
            let peers = declared.into_iter().filter_map(|name| {
                let found = copies.find(location, name);
                Some((name, found.filter(|it| *it != Found::Copy(copy))?))
            });
            // A bundled name is the tarball's, and the graph's edge says what stands in if
            // the tarball turns out to lack it.
            let links = dependencies
                .chain(peers)
                .filter(|(name, _)| !pkg.lists_as_bundled(name))
                .map(|(name, found)| (name.as_str(), found))
                .collect();
            copies.all[copy].links = links;
        }
        copies
    }

    /// What Node finds under `name` from `location`.
    fn find(&self, location: &str, name: &str) -> Option<Found<'g>> {
        let at = resolve_nested_by(location, name, |path| self.slots.contains_key(path))?;
        let slot = &self.slots[&at];
        // A link can lead to a copy above.
        let copy = self.at.get(at.as_str());
        let copy = copy.or_else(|| self.at.get(slot.link.as_deref()?));
        if let Some(copy) = copy {
            return Some(Found::Copy(*copy));
        }
        let target = slot.link.as_deref().filter(|target| !target.is_empty())?;
        let package = slot.dep_paths.first().map(String::as_str);
        Some(Found::Directory(target, package))
    }

    /// Sort the copies into the entries the graph needs: two copies of a version share one
    /// if all they find, and all that finds in turn, is the same.
    fn entries(&self) -> Entries {
        let mut classes: FxMap<&str, usize> = FxMap::default();
        let mut class_of: Vec<usize> = Vec::with_capacity(self.all.len());
        for copy in &self.all {
            let next = classes.len();
            class_of.push(*classes.entry(copy.key).or_insert(next));
        }
        let mut count = classes.len();
        while count < self.all.len() {
            let mut finer: FxMap<(usize, Vec<Lead<'_>>), usize> = FxMap::default();
            let next: Vec<usize> = (self.all.iter().zip(&class_of))
                .map(|(copy, class)| {
                    // The names are those of the version, but a copy can find fewer.
                    let finds = copy.links.iter().flat_map(|(name, found)| {
                        let found = match found {
                            Found::Copy(found) => Ok(class_of[*found]),
                            Found::Directory(target, _) => Err(*target),
                        };
                        [Err(*name), found]
                    });
                    let next = finer.len();
                    *finer.entry((*class, finds.collect())).or_insert(next)
                })
                .collect();
            class_of = next;
            if finer.len() == count {
                break;
            }
            count = finer.len();
        }

        let mut first_of: FxMap<usize, usize> = FxMap::default();
        let mut first_copies: Vec<usize> = Vec::new();
        let mut by_key: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (copy, class) in class_of.iter().enumerate() {
            first_of.entry(*class).or_insert_with(|| {
                first_copies.push(copy);
                by_key.entry(self.all[copy].key).or_default().push(copy);
                copy
            });
        }
        let mut key_of: Vec<String> = Vec::with_capacity(self.all.len());
        let place_of: FxMap<usize, &str> = self.at.iter().map(|(at, copy)| (*copy, *at)).collect();
        for (copy, class) in class_of.iter().enumerate() {
            let key = self.all[copy].key;
            key_of.push(if by_key[key].len() == 1 {
                key.to_string()
            } else {
                crate::projects::marked_key(key, place_of[&first_of[class]])
            });
        }
        let split = by_key.into_iter().filter(|(_, copies)| copies.len() > 1);
        let split = split.map(|(key, copies)| (key.to_string(), key_of[copies[0]].clone()));
        Entries {
            split: split.collect(),
            key_of,
            first_copies,
        }
    }
}

struct Entries {
    /// The key of each copy's entry.
    key_of: Vec<String>,
    /// The copy each entry is made from.
    first_copies: Vec<usize>,
    /// The versions with several entries, and the first of each.
    split: BTreeMap<String, String>,
}
