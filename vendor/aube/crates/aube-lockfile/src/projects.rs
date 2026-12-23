//! The projects of a workspace in one graph, and each of them out of it again.
//!
//! With `sharedWorkspaceLockfile: false` every project has a lockfile of its own, and
//! two of them can lock different dependencies under the same package version. A graph
//! has one entry for a key, so the second gets a key that says what it depends on:
//! `wrap@1.0.0(deps=…)` beside the first project's `wrap@1.0.0`. The mark is a suffix in
//! parentheses because a peer context is one, and whatever wants the plain version of
//! a key cuts it at the first of them. No lockfile ever holds a mark: a project taken out
//! of the graph has the keys it was locked under.

use crate::graph_hash::dependency_cycles;
use crate::{DirectDep, LockedPackage, LockfileGraph, resolve_dep_edge};
use std::collections::{BTreeMap, HashMap, HashSet};

const MARK: &str = "(deps=";

/// `key`, or the value of an edge, as the project's lockfile has it. Whatever a person or
/// a script reads gets this one.
pub fn locked_key(key: &str) -> &str {
    key.rfind(MARK).map_or(key, |at| &key[..at])
}

/// Sorts the importer paths of a workspace into the order its projects are folded in: the
/// root, whose lockfile is read first, then by path. The first project to lock a version
/// keeps the plain key, and a store folder is named after the key, so every command has
/// to fold in one order.
pub fn fold_order(importer: &str) -> (bool, &str) {
    (importer != ".", importer)
}

/// What sets two entries of one key apart: the edges, and the content they lead away
/// from, so that a project never gets an archive its lockfile doesn't vouch for.
fn locked_content(
    pkg: &LockedPackage,
) -> (
    &BTreeMap<String, String>,
    &BTreeMap<String, String>,
    Option<&str>,
) {
    (
        &pkg.dependencies,
        &pkg.optional_dependencies,
        pkg.integrity.as_deref(),
    )
}

impl LockfileGraph {
    /// Add `project`, its importers under the names they have in this graph, with what its
    /// own lockfile has for them. A package that is locked differently here already gets a
    /// key of its own, and so does what depends on it. Projects that agree share their
    /// packages.
    pub fn fold_project(&mut self, mut project: LockfileGraph) {
        for (catalog, entries) in std::mem::take(&mut project.catalogs) {
            let held = self.catalogs.entry(catalog).or_default();
            for (name, entry) in entries {
                held.entry(name).or_insert(entry);
            }
        }
        for (key, time) in std::mem::take(&mut project.times) {
            self.times.entry(key).or_insert(time);
        }
        self.skipped_optional_dependencies
            .append(&mut project.skipped_optional_dependencies);

        let locked_apart = |(key, pkg): (&String, &LockedPackage)| {
            let held = self.packages.get(key);
            held.is_some_and(|held| locked_content(held) != locked_content(pkg))
        };
        if !project.packages.iter().any(locked_apart) {
            self.importers.extend(project.importers);
            for (key, pkg) in project.packages {
                self.packages.entry(key).or_insert(pkg);
            }
            return;
        }

        let components = dependency_cycles(&project);
        let LockfileGraph {
            importers,
            mut packages,
            ..
        } = project;
        let keys: HashSet<String> = packages.keys().cloned().collect();
        let mut marks: HashMap<String, String> = HashMap::new();
        for component in components {
            let mut members: Vec<(String, LockedPackage)> = component
                .into_iter()
                .filter_map(|key| packages.remove_entry(&key))
                .collect();
            members.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, pkg) in &mut members {
                mark_edges(pkg, &keys, &marks);
            }
            let keeps_its_key = members.iter().all(|(key, pkg)| {
                let held = self.packages.get(key);
                held.is_none_or(|held| locked_content(held) == locked_content(pkg))
            });
            if !keeps_its_key {
                let content: Vec<_> = members
                    .iter()
                    .map(|(key, pkg)| (key, locked_content(pkg)))
                    .collect();
                let content = serde_json::to_vec(&content).expect("strings serialize");
                let mark = format!("{MARK}{})", &blake3::hash(&content).to_hex()[..16]);
                let own: HashMap<String, String> = members
                    .iter()
                    .map(|(key, _)| (key.clone(), mark.clone()))
                    .collect();
                for (key, pkg) in &mut members {
                    mark_edges(pkg, &keys, &own);
                    key.push_str(&mark);
                    pkg.dep_path.push_str(&mark);
                }
                marks.extend(own);
            }
            for (key, pkg) in members {
                self.packages.entry(key).or_insert(pkg);
            }
        }
        for (importer, mut deps) in importers {
            for dep in &mut deps {
                if let Some(mark) = marks.get(&dep.dep_path) {
                    dep.dep_path.push_str(mark);
                }
            }
            self.importers.insert(importer, deps);
        }
    }

    /// Whether two projects of this graph locked one package version differently.
    pub fn projects_disagree(&self) -> bool {
        self.packages.keys().any(|key| key.contains(MARK))
    }

    /// The project `importer` alone, with the packages it reaches.
    pub fn project(&self, importer: &str) -> Option<LockfileGraph> {
        let mut alone = self.subset_to_importer(importer, |_| true)?;
        alone.rename_importer(".", importer);
        Some(alone)
    }

    /// What `pass` makes of each project alone, in one graph again.
    pub fn map_projects<E>(
        mut self,
        mut pass: impl FnMut(LockfileGraph) -> Result<LockfileGraph, E>,
    ) -> Result<LockfileGraph, E> {
        let projects = LockfileGraph {
            importers: std::mem::take(&mut self.importers),
            packages: std::mem::take(&mut self.packages),
            ..Default::default()
        };
        let mut order: Vec<&str> = projects.importers.keys().map(String::as_str).collect();
        order.sort_by_key(|importer| fold_order(importer));
        for project in order {
            let project = projects.project(project).expect("an importer of the graph");
            self.fold_project(pass(project)?);
        }
        Ok(self)
    }

    /// The direct dependencies `deps` of one project and what they reach, under the keys
    /// its own lockfile has for them.
    pub(crate) fn take_out(
        &self,
        mut deps: Vec<DirectDep>,
    ) -> (Vec<DirectDep>, BTreeMap<String, LockedPackage>) {
        let reached = self.transitive_closure(deps.iter().map(|dep| dep.dep_path.as_str()));
        let mut packages = self.packages_restricted_to(&reached);
        if packages.keys().any(|key| key.contains(MARK)) {
            // The marked ones last: an edge that leads nowhere in the project's own
            // lockfile can reach another project's entry of the same key.
            let (marked, plain): (Vec<_>, Vec<_>) = std::mem::take(&mut packages)
                .into_iter()
                .partition(|(key, _)| key.contains(MARK));
            for (key, mut pkg) in plain.into_iter().chain(marked) {
                for edge in pkg
                    .dependencies
                    .values_mut()
                    .chain(pkg.optional_dependencies.values_mut())
                {
                    edge.truncate(locked_key(edge).len());
                }
                pkg.dep_path.truncate(locked_key(&pkg.dep_path).len());
                packages.insert(locked_key(&key).to_string(), pkg);
            }
            for dep in &mut deps {
                dep.dep_path.truncate(locked_key(&dep.dep_path).len());
            }
        }
        (deps, packages)
    }
}

/// Lead the edges of `pkg`, a package of the project that has `keys`, to the marked key of
/// each target in `marks`.
fn mark_edges(pkg: &mut LockedPackage, keys: &HashSet<String>, marks: &HashMap<String, String>) {
    if marks.is_empty() {
        return;
    }
    for (name, edge) in pkg
        .dependencies
        .iter_mut()
        .chain(pkg.optional_dependencies.iter_mut())
    {
        let target = resolve_dep_edge(name, edge, |key| keys.contains(key));
        let Some((target, mark)) = target.and_then(|key| {
            let mark = marks.get(&key)?;
            Some((key, mark))
        }) else {
            continue;
        };
        // An edge holds a key, what follows the name in one, or the URL of a git or
        // tarball package, which can't carry a suffix.
        if *edge != target {
            let tail = target
                .strip_prefix(name.as_str())
                .and_then(|rest| rest.strip_prefix('@'));
            *edge = tail.unwrap_or(&target).to_string();
        }
        edge.push_str(mark);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph_hash::compute_graph_hashes;
    use crate::{DepType, LocalSource};

    /// The lockfile of the project `importer`, which depends on `direct`. A package is
    /// `name@version` and its edges are `name@version` too.
    fn lockfile(importer: &str, direct: &[&str], packages: &[(&str, &[&str])]) -> LockfileGraph {
        let split = |spec: &str| {
            let (name, version) = spec.rsplit_once('@').expect("name@version");
            (name.to_string(), version.to_string())
        };
        let direct = direct.iter().map(|spec| DirectDep {
            name: split(spec).0,
            dep_path: spec.to_string(),
            dep_type: DepType::Production,
            specifier: None,
        });
        let packages = packages.iter().map(|(spec, edges)| {
            let (name, version) = split(spec);
            let pkg = LockedPackage {
                name,
                version,
                integrity: Some(format!("sha512-{spec}")),
                dependencies: edges.iter().map(|edge| split(edge)).collect(),
                dep_path: spec.to_string(),
                ..Default::default()
            };
            (spec.to_string(), pkg)
        });
        LockfileGraph {
            importers: [(importer.to_string(), direct.collect())].into(),
            packages: packages.collect(),
            ..Default::default()
        }
    }

    fn fold(projects: &[&LockfileGraph]) -> LockfileGraph {
        let mut together = LockfileGraph::default();
        for project in projects {
            together.fold_project((*project).clone());
        }
        together
    }

    /// Every package `importer` loads, as its plain key.
    fn loads(graph: &LockfileGraph, importer: &str) -> Vec<String> {
        let direct = graph.importers[importer].iter();
        let reached = graph.transitive_closure(direct.map(|dep| dep.dep_path.as_str()));
        let mut keys: Vec<_> = reached.iter().map(|key| locked_key(key).into()).collect();
        keys.sort();
        keys
    }

    fn assert_comes_back(graph: &LockfileGraph, importer: &str, locked: &LockfileGraph) {
        let back = graph.project(importer).expect("the project");
        let of = |graph: &LockfileGraph| format!("{:#?}", (&graph.importers, &graph.packages));
        assert_eq!(of(&back), of(locked), "{importer}");
    }

    #[test]
    fn a_project_keeps_the_versions_its_own_lockfile_has() {
        let of = |importer: &str, dep: &str| {
            let packages: &[(&str, &[&str])] = &[
                (dep, &[]),
                ("wrap@1.0.0", &[dep]),
                ("top@1.0.0", &["wrap@1.0.0"]),
            ];
            lockfile(importer, &["top@1.0.0"], packages)
        };
        let (a, b, c) = (
            of("a", "dep@1.0.0"),
            of("b", "dep@1.1.0"),
            of("c", "dep@1.1.0"),
        );
        let graph = fold(&[&a, &b, &c]);

        assert_eq!(loads(&graph, "a"), ["dep@1.0.0", "top@1.0.0", "wrap@1.0.0"]);
        assert_eq!(loads(&graph, "b"), ["dep@1.1.0", "top@1.0.0", "wrap@1.0.0"]);
        assert!(graph.projects_disagree());
        // Two of `dep`, and `wrap` and `top` for `a` and for `b` and `c` together.
        assert_eq!(graph.packages.len(), 6, "{:?}", graph.packages.keys());
        for (importer, locked) in [("a", &a), ("b", &b), ("c", &c)] {
            assert_comes_back(&graph, importer, locked);
        }

        // In the shared store the copies have folders of their own, and each has the
        // name it has in a workspace where the other isn't.
        let folder = |graph: &LockfileGraph, importer: &str| {
            let hashes = compute_graph_hashes(graph, &|_| false, None);
            hashes.hashed_dep_path(&graph.importers[importer][0].dep_path)
        };
        assert_ne!(folder(&graph, "a"), folder(&graph, "b"));
        assert_eq!(folder(&graph, "a"), folder(&a, "a"));
        assert_eq!(folder(&graph, "b"), folder(&b, "b"));
    }

    #[test]
    fn projects_that_agree_share_every_package() {
        let packages: &[(&str, &[&str])] = &[("dep@1.0.0", &[]), ("wrap@1.0.0", &["dep@1.0.0"])];
        let a = lockfile("a", &["wrap@1.0.0"], packages);
        let b = lockfile("b", &["wrap@1.0.0"], packages);
        let graph = fold(&[&a, &b]);
        assert!(!graph.projects_disagree());
        assert_eq!(graph.packages.len(), 2);
    }

    #[test]
    fn a_cycle_is_told_apart_as_a_whole() {
        let of = |importer: &str, dep: &str| {
            let packages: &[(&str, &[&str])] = &[
                (dep, &[]),
                ("x@1.0.0", &["y@1.0.0"]),
                ("y@1.0.0", &["x@1.0.0", dep]),
            ];
            lockfile(importer, &["x@1.0.0"], packages)
        };
        let (a, b) = (of("a", "dep@1.0.0"), of("b", "dep@1.1.0"));
        let graph = fold(&[&a, &b]);
        assert_eq!(loads(&graph, "a"), ["dep@1.0.0", "x@1.0.0", "y@1.0.0"]);
        assert_eq!(loads(&graph, "b"), ["dep@1.1.0", "x@1.0.0", "y@1.0.0"]);
        assert_comes_back(&graph, "a", &a);
        assert_comes_back(&graph, "b", &b);

        let folder = |graph: &LockfileGraph| {
            let hashes = compute_graph_hashes(graph, &|_| false, None);
            hashes.hashed_dep_path(&graph.importers["b"][0].dep_path)
        };
        assert_eq!(folder(&graph), folder(&b));
    }

    #[test]
    fn a_project_gets_the_archive_its_own_lockfile_vouches_for() {
        let a = lockfile("a", &["dep@1.0.0"], &[("dep@1.0.0", &[])]);
        let mut b = lockfile("b", &["dep@1.0.0"], &[("dep@1.0.0", &[])]);
        b.packages.get_mut("dep@1.0.0").unwrap().integrity = Some("sha512-other".into());
        let graph = fold(&[&a, &b]);
        let integrity = |importer: &str| {
            let pkg = &graph.packages[&graph.importers[importer][0].dep_path];
            pkg.integrity.clone().unwrap()
        };
        assert_eq!(integrity("a"), "sha512-dep@1.0.0");
        assert_eq!(integrity("b"), "sha512-other");
    }

    // The pnpm reader leaves the URL of a tarball in the edge, which has no room for a
    // mark.
    #[test]
    fn an_edge_that_is_a_url_leads_to_the_projects_own_copy() {
        let url = "https://example.com/lib.tgz";
        let of = |importer: &str, dep: &str| {
            let packages: &[(&str, &[&str])] = &[(dep, &[]), ("wrap@1.0.0", &[])];
            let mut graph = lockfile(importer, &["wrap@1.0.0"], packages);
            let source = LocalSource::parse(url, std::path::Path::new("")).expect("a tarball");
            let mut lib = graph.packages[dep].clone();
            lib.dep_path = source.dep_path("lib");
            lib.name = "lib".into();
            lib.local_source = Some(source);
            lib.dependencies = [("dep".to_string(), graph.packages[dep].version.clone())].into();
            graph.packages.insert(lib.dep_path.clone(), lib);
            let wrap = graph.packages.get_mut("wrap@1.0.0").unwrap();
            wrap.dependencies.insert("lib".into(), url.into());
            graph
        };
        let (a, b) = (of("a", "dep@1.0.0"), of("b", "dep@1.1.0"));
        let graph = fold(&[&a, &b]);
        for (importer, dep) in [("a", "dep@1.0.0"), ("b", "dep@1.1.0")] {
            let loads = loads(&graph, importer);
            let deps: Vec<_> = loads.iter().filter(|it| it.starts_with("dep@")).collect();
            assert_eq!(deps, [dep], "{importer} loads {loads:?}");
        }
    }
}
