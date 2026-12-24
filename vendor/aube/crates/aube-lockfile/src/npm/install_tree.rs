//! What an install of an npm project puts on disk under the hoisted linker:
//! npm's own tree ([`LockfileGraph::npm_tree`]), less what the graph being
//! installed leaves out.
//!
//! Node resolves an import from where the importing package sits, walking up
//! through `node_modules` directories. A layout planned apart from npm's can
//! therefore hand a consumer another copy than npm's tree does even when every
//! package is present: a copy placed nearer to it shadows the one its edge was
//! resolved to. Installing npm's tree as it stands gives every consumer the
//! copy npm gives it, links included.
//!
//! The graph decides what is installed. `--prod`, `--no-optional` and
//! platform filtering drop packages from it, and an entry is kept only when an
//! edge of what remains reaches it, followed through the tree from where its
//! consumer sits, as Node follows it. `npm ci` omits the same entries, and
//! this also leaves out what nothing reaches (npm's `extraneous`).
//!
//! The same walk is what those filters keep ([`reached`]): npm installs one
//! version at several places when a shallower slot holds another, and each
//! copy resolves its dependencies from where it sits, while the graph records
//! the edges of one copy. A copy only a production package reaches can need a
//! version that, by the graph's edges, only a dev dependency reaches.

use super::layout::{resolve_nested, resolve_nested_by};
use crate::{DirectDep, LocalSource, LockedPackage, LockfileGraph, NpmNode};
use aube_util::collections::FxMap;
use std::collections::{BTreeMap, VecDeque};

/// One `node_modules` entry to install.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallSlot {
    /// The graph packages the entry serves, first the one whose files it
    /// holds. Several when peer contexts split a package npm's tree holds
    /// once; none for a link no package of the graph names.
    pub dep_paths: Vec<String>,
    /// For a link, what it points at as npm records it: a directory relative
    /// to the project (`""` for the root), or the install path of a copy.
    pub link: Option<String>,
}

/// npm's tree as installing `importers` of `graph` (importer paths, `.` for
/// the root) lays it out, by install path, or `None` when the graph records
/// no tree. The root's link to each member under its own name is one of the
/// root's rows, from npm's lockfile and from a resolve alike.
pub fn install_tree<'a>(
    graph: &LockfileGraph,
    importers: impl IntoIterator<Item = &'a str>,
) -> Option<BTreeMap<String, InstallSlot>> {
    walk(
        &graph.importers,
        &graph.packages,
        &graph.npm_tree,
        importers,
    )
}

/// The packages of `packages` that the `importers` rows reach through npm's
/// `tree`, or `None` when there is no tree to follow.
pub(crate) fn reached(
    importers: &BTreeMap<String, Vec<DirectDep>>,
    packages: &BTreeMap<String, LockedPackage>,
    tree: &BTreeMap<String, NpmNode>,
) -> Option<impl Iterator<Item = String>> {
    let slots = walk(
        importers,
        packages,
        tree,
        importers.keys().map(String::as_str),
    )?;
    Some(slots.into_values().flat_map(|slot| slot.dep_paths))
}

impl LockfileGraph {
    /// Whether a copy of `package` in npm's tree finds a `name` there that `fits`. The
    /// package's own edges are those of one copy.
    pub fn an_npm_copy_finds(
        &self,
        package: &str,
        name: &str,
        fits: impl Fn(&LockedPackage) -> bool,
    ) -> bool {
        let package = super::canonical_key_from_dep_path(package);
        let is_copy = |node: &NpmNode| matches!(node, NpmNode::Package(key) if *key == package);
        let mut copies = self.npm_tree.iter().filter(|(_, node)| is_copy(node));
        copies.any(|(at, _)| {
            let slot = resolve_nested(at, name, &self.npm_tree);
            let node = match slot.and_then(|slot| self.npm_tree.get(&slot)) {
                Some(NpmNode::Link(target)) => self.npm_tree.get(target),
                node => node,
            };
            let Some(NpmNode::Package(key)) = node else {
                return false;
            };
            self.packages.get(key).is_some_and(&fits)
        })
    }
}

fn walk<'g, 'a>(
    rows: &'g BTreeMap<String, Vec<DirectDep>>,
    packages: &'g BTreeMap<String, LockedPackage>,
    tree: &'g BTreeMap<String, NpmNode>,
    importers: impl IntoIterator<Item = &'a str>,
) -> Option<BTreeMap<String, InstallSlot>> {
    if tree.is_empty() {
        return None;
    }
    // The graph's packages by the key the tree names them by. An install
    // makes this walk several times, each looking up every edge of every
    // copy, so it hashes what it looks up.
    let mut by_key: FxMap<String, Vec<&str>> = FxMap::default();
    for dep_path in packages.keys() {
        by_key
            .entry(super::canonical_key_from_dep_path(dep_path))
            .or_default()
            .push(dep_path);
    }
    let mut walk = Walk {
        packages: packages
            .iter()
            .map(|(key, pkg)| (key.as_str(), pkg))
            .collect(),
        tree: tree.iter().map(|(at, node)| (at.as_str(), node)).collect(),
        by_key,
        out: FxMap::default(),
        queue: VecDeque::new(),
    };

    for importer in importers {
        if let Some((importer, _)) = rows.get_key_value(importer) {
            let location = if importer == "." { "" } else { importer };
            walk.queue.push_back((location, None));
        }
    }

    while let Some((location, consumer)) = walk.queue.pop_front() {
        let edges: Vec<(&str, Option<&str>)> = match consumer {
            None => {
                let importer = if location.is_empty() { "." } else { location };
                rows.get(importer)
                    .into_iter()
                    .flatten()
                    .map(|dep| (dep.name.as_str(), Some(dep.dep_path.as_str())))
                    .collect()
            }
            Some(dep_path) => {
                let Some(&pkg) = walk.packages.get(dep_path) else {
                    continue;
                };
                if matches!(pkg.local_source, Some(LocalSource::Link(_))) {
                    continue;
                }
                pkg.dependencies
                    .iter()
                    // A bundled dependency ships in the package's tarball.
                    .filter(|(name, _)| !pkg.bundled_dependencies.contains(name))
                    .map(|(name, tail)| {
                        let packages = &walk.packages;
                        let child =
                            crate::resolve_dep_edge(name, tail, |key| packages.contains_key(key));
                        let child = child.and_then(|key| packages.get_key_value(key.as_str()));
                        (name.as_str(), child.map(|(key, _)| *key))
                    })
                    .collect()
            }
        };
        for (name, dep_path) in edges {
            let tree = &walk.tree;
            let at = resolve_nested_by(location, name, |path| tree.contains_key(path));
            let Some((&at, _)) = at.and_then(|at| tree.get_key_value(at.as_str())) else {
                continue;
            };
            if !walk.reach(at, dep_path) {
                return None;
            }
        }
    }
    let out = walk.out.into_iter();
    Some(out.map(|(at, slot)| (at.to_string(), slot)).collect())
}

struct Walk<'g> {
    packages: FxMap<&'g str, &'g LockedPackage>,
    tree: FxMap<&'g str, &'g NpmNode>,
    by_key: FxMap<String, Vec<&'g str>>,
    out: FxMap<&'g str, InstallSlot>,
    /// Consumers whose edges are still to follow: where each sits, and the
    /// graph package it is, or `None` for an importer.
    queue: VecDeque<(&'g str, Option<&'g str>)>,
}

impl<'g> Walk<'g> {
    /// Keep the entry at `at`, which an edge naming `dep_path` reaches.
    /// `false` when the tree is not one npm writes.
    fn reach(&mut self, mut at: &'g str, dep_path: Option<&'g str>) -> bool {
        if let Some(NpmNode::Link(target)) = self.tree.get(at).copied() {
            let slot = self.out.entry(at).or_default();
            slot.link = Some(target.clone());
            match self.tree.get(target.as_str()) {
                // A link to a copy above, which npm writes where nesting a
                // package under itself would loop: the edge lands on the copy.
                Some(NpmNode::Package(_)) => at = target,
                Some(NpmNode::Link(_)) => return false,
                // A directory. An importer has rows of its own, and a copied
                // folder inside the project depends on what its package does.
                None => {
                    let local = dep_path.and_then(|dep_path| {
                        let pkg = self.packages.get(dep_path)?;
                        Some((dep_path, pkg.local_source.as_ref()?))
                    });
                    if let Some((dep_path, source)) = local
                        && !slot.dep_paths.iter().any(|held| held == dep_path)
                    {
                        slot.dep_paths.push(dep_path.to_string());
                        if matches!(source, LocalSource::Directory(_))
                            && super::read::inside_project(target)
                        {
                            self.queue.push_back((target, Some(dep_path)));
                        }
                    }
                    return true;
                }
            }
        }
        let Some(NpmNode::Package(key)) = self.tree.get(at).copied() else {
            return true;
        };
        // A package the graph does not install, such as a dev dependency's
        // under `--prod`, is left out.
        let Some(installed) = self.by_key.get(key.as_str()) else {
            return true;
        };
        let dep_path = dep_path
            .filter(|dep_path| super::canonical_key_from_dep_path(dep_path) == *key)
            .unwrap_or(installed[0]);
        let slot = self.out.entry(at).or_default();
        if !slot.dep_paths.iter().any(|held| held == dep_path) {
            slot.dep_paths.push(dep_path.to_string());
            self.queue.push_back((at, Some(dep_path)));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DepType, DirectDep, LockedPackage};

    fn link(target: &str) -> InstallSlot {
        InstallSlot {
            dep_paths: Vec::new(),
            link: Some(target.to_string()),
        }
    }

    fn package(dep_path: &str) -> InstallSlot {
        InstallSlot {
            dep_paths: vec![dep_path.to_string()],
            link: None,
        }
    }

    /// A member imports a sibling member by version, and the member's
    /// dependency `odd@2.0.0` a registry `number@4.0.0`: npm 11 nests that
    /// copy under `odd`, since at `packages/a/node_modules/number` it would
    /// shadow the root's link for `a`.
    #[test]
    fn installs_the_tree_npm_s_lockfile_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package-lock.json");
        let registry = |version: &str, number: Option<&str>| {
            let deps = number.map_or(String::new(), |number| {
                format!(r#", "dependencies": {{ "number": "{number}" }}"#)
            });
            format!(r#"{{ "version": "{version}", "integrity": "sha512-x"{deps} }}"#)
        };
        let lock = format!(
            r#"{{
                "name": "root", "lockfileVersion": 3, "requires": true,
                "packages": {{
                    "": {{ "name": "root", "workspaces": ["packages/*"], "dependencies": {{ "odd": "3.0.1" }} }},
                    "node_modules/a": {{ "resolved": "packages/a", "link": true }},
                    "node_modules/number": {{ "resolved": "packages/number", "link": true }},
                    "node_modules/odd": {},
                    "node_modules/odd/node_modules/number": {},
                    "packages/a": {{ "version": "1.0.0", "dependencies": {{ "number": "99.0.0", "odd": "2.0.0" }} }},
                    "packages/a/node_modules/odd": {},
                    "packages/a/node_modules/odd/node_modules/number": {},
                    "packages/number": {{ "version": "99.0.0" }}
                }}
            }}"#,
            registry("3.0.1", Some("6.0.0")),
            registry("6.0.0", None),
            registry("2.0.0", Some("4.0.0")),
            registry("4.0.0", None),
        );
        std::fs::write(&path, lock).unwrap();
        let graph = super::super::parse(&path, &aube_manifest::PackageJson::default()).unwrap();
        // What a link serves is the reader's to name.
        let tree = install_tree(&graph, [".", "packages/a", "packages/number"]).map(|mut tree| {
            for slot in tree.values_mut().filter(|slot| slot.link.is_some()) {
                slot.dep_paths.clear();
            }
            tree
        });
        assert_eq!(
            tree,
            Some(BTreeMap::from([
                ("node_modules/a".to_string(), link("packages/a")),
                ("node_modules/number".to_string(), link("packages/number")),
                ("node_modules/odd".to_string(), package("odd@3.0.1")),
                (
                    "node_modules/odd/node_modules/number".to_string(),
                    package("number@6.0.0")
                ),
                (
                    "packages/a/node_modules/odd".to_string(),
                    package("odd@2.0.0")
                ),
                (
                    "packages/a/node_modules/odd/node_modules/number".to_string(),
                    package("number@4.0.0")
                ),
            ]))
        );
    }

    /// What a filtered graph no longer installs is left out of npm's tree
    /// with all it alone reaches, and an edge that lands on a link to a copy
    /// above lands on that copy.
    #[test]
    fn leaves_out_what_the_graph_does_not_install() {
        let pkg = |name: &str, deps: &[(&str, &str)]| LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dep_path: format!("{name}@1.0.0"),
            dependencies: deps
                .iter()
                .map(|(name, version)| (name.to_string(), version.to_string()))
                .collect(),
            ..Default::default()
        };
        let direct = |name: &str, dep_type| DirectDep {
            name: name.to_string(),
            dep_path: format!("{name}@1.0.0"),
            dep_type,
            specifier: None,
        };
        let mut graph = LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![
                direct("x", DepType::Production),
                direct("tool", DepType::Dev),
            ],
        );
        for pkg in [
            pkg("x", &[("y", "1.0.0")]),
            pkg("y", &[("x", "1.0.0")]),
            pkg("tool", &[("helper", "1.0.0")]),
            pkg("helper", &[]),
        ] {
            graph.packages.insert(pkg.dep_path.clone(), pkg);
        }
        let node = |key: &str| NpmNode::Package(key.to_string());
        graph.npm_tree = BTreeMap::from([
            ("node_modules/x".to_string(), node("x@1.0.0")),
            ("node_modules/x/node_modules/y".to_string(), node("y@1.0.0")),
            (
                "node_modules/x/node_modules/y/node_modules/x".to_string(),
                NpmNode::Link("node_modules/x".to_string()),
            ),
            ("node_modules/tool".to_string(), node("tool@1.0.0")),
            ("node_modules/helper".to_string(), node("helper@1.0.0")),
        ]);
        let production = graph.filter_deps(|dep| dep.dep_type != DepType::Dev);
        assert_eq!(
            install_tree(&production, ["."]),
            Some(BTreeMap::from([
                ("node_modules/x".to_string(), package("x@1.0.0")),
                (
                    "node_modules/x/node_modules/y".to_string(),
                    package("y@1.0.0")
                ),
                (
                    "node_modules/x/node_modules/y/node_modules/x".to_string(),
                    link("node_modules/x")
                ),
            ]))
        );
        assert_eq!(install_tree(&graph, ["."]).map(|tree| tree.len()), Some(5));
    }

    /// npm installs `x@1.0.0` twice, and the graph keeps the edges of the dev
    /// copy, whose `y` is its neighbour `y@1.1.0`. The production copy's `y`
    /// is the top `y@1.0.0`, which by the graph's edges only a dev dependency
    /// reaches; a production filter keeps it.
    #[test]
    fn a_filter_keeps_what_a_copy_reaches_through_the_tree() {
        let pkg = |spec: &str, deps: &[(&str, &str)]| {
            let (name, version) = spec.rsplit_once('@').unwrap();
            LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path: spec.to_string(),
                dependencies: deps
                    .iter()
                    .map(|(name, version)| (name.to_string(), version.to_string()))
                    .collect(),
                ..Default::default()
            }
        };
        let direct = |spec: &str, dep_type| DirectDep {
            name: spec.rsplit_once('@').unwrap().0.to_string(),
            dep_path: spec.to_string(),
            dep_type,
            specifier: None,
        };
        let mut graph = LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![
                direct("p@1.0.0", DepType::Production),
                direct("x@2.0.0", DepType::Production),
                direct("c@1.0.0", DepType::Dev),
                direct("d@1.0.0", DepType::Dev),
            ],
        );
        for pkg in [
            pkg("p@1.0.0", &[("x", "1.0.0")]),
            pkg("x@1.0.0", &[("y", "1.1.0")]),
            pkg("x@2.0.0", &[]),
            pkg("y@1.0.0", &[]),
            pkg("y@1.1.0", &[]),
            pkg("c@1.0.0", &[("y", "1.0.0")]),
            pkg("d@1.0.0", &[("x", "1.0.0"), ("y", "1.1.0")]),
        ] {
            graph.packages.insert(pkg.dep_path.clone(), pkg);
        }
        let node = |key: &str| NpmNode::Package(key.to_string());
        graph.npm_tree = [
            ("node_modules/c", node("c@1.0.0")),
            ("node_modules/d", node("d@1.0.0")),
            ("node_modules/d/node_modules/x", node("x@1.0.0")),
            ("node_modules/d/node_modules/y", node("y@1.1.0")),
            ("node_modules/p", node("p@1.0.0")),
            ("node_modules/p/node_modules/x", node("x@1.0.0")),
            ("node_modules/x", node("x@2.0.0")),
            ("node_modules/y", node("y@1.0.0")),
        ]
        .into_iter()
        .map(|(at, node)| (at.to_string(), node))
        .collect();

        let production = graph.filter_deps(|dep| dep.dep_type != DepType::Dev);
        assert_eq!(
            install_tree(&production, ["."]),
            Some(BTreeMap::from([
                ("node_modules/p".to_string(), package("p@1.0.0")),
                (
                    "node_modules/p/node_modules/x".to_string(),
                    package("x@1.0.0")
                ),
                ("node_modules/x".to_string(), package("x@2.0.0")),
                ("node_modules/y".to_string(), package("y@1.0.0")),
            ]))
        );
    }
}
