//! The projects of a workspace in one graph, and each of them out of it again.
//!
//! With `sharedWorkspaceLockfile: false` every project has a lockfile of its own, and
//! two of them can lock different dependencies under the same package version. A graph
//! has one entry for a key, so there each gets a key that says what it is:
//! `wrap@1.0.0(deps=…)`. The mark is a suffix in parentheses because a peer context is
//! one, and whatever wants the plain version of a key cuts it at the first of them. No
//! lockfile ever holds a mark: a project taken out of the graph has the keys it was locked
//! under.
//!
//! A store folder is named after the key. So the plain key is for a package that every
//! project locked alike, and no project keeps it where they disagree: an install of one
//! project would put its own copy in the folder that another one's links lead to.

use crate::graph_hash::dependency_cycles;
use crate::{DirectDep, LockedPackage, LockfileGraph, resolve_dep_edge};
use std::collections::{BTreeMap, HashMap};

const MARK: &str = "(deps=";

/// `key`, or the value of an edge, as the project's lockfile has it. Whatever a person or
/// a script reads gets this one.
pub fn locked_key(key: &str) -> &str {
    key.rfind(MARK).map_or(key, |at| &key[..at])
}

/// The key of one of several entries that a single install makes of `key`, told apart by
/// `place`.
pub(crate) fn marked_key(key: &str, place: &str) -> String {
    format!(
        "{key}{MARK}{})",
        &blake3::hash(place.as_bytes()).to_hex()[..16]
    )
}

fn unmark(key: &mut String) {
    key.truncate(locked_key(key).len());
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

/// The mark of each package of `graph`: a hash of all it depends on, so a package has one
/// mark in every workspace, whatever the other projects lock. A cycle has one for all of it.
fn marks(graph: &LockfileGraph) -> HashMap<String, String> {
    let mut marks: HashMap<String, String> = HashMap::new();
    for mut component in dependency_cycles(graph) {
        component.sort_by(|a, b| locked_key(a).cmp(locked_key(b)));
        let edges = |edges: &BTreeMap<String, String>| -> Vec<(String, String, Option<String>)> {
            let edges = edges.iter().map(|(name, edge)| {
                let target = resolve_dep_edge(name, edge, |key| graph.packages.contains_key(key));
                let mark = target.and_then(|key| marks.get(&key).cloned());
                (name.clone(), locked_key(edge).to_string(), mark)
            });
            edges.collect()
        };
        let content: Vec<_> = component
            .iter()
            .map(|key| {
                let pkg = &graph.packages[key];
                let deps = [&pkg.dependencies, &pkg.optional_dependencies].map(edges);
                (locked_key(key), deps, &pkg.integrity)
            })
            .collect();
        let content = serde_json::to_vec(&content).expect("strings serialize");
        let mark = format!("{MARK}{})", &blake3::hash(&content).to_hex()[..16]);
        marks.extend(component.into_iter().map(|key| (key, mark.clone())));
    }
    marks
}

/// Give every key of `graph`, and every edge and direct dependency that leads to one, the
/// mark of its package.
fn mark(graph: &mut LockfileGraph) {
    let marks = marks(graph);
    let packages = std::mem::take(&mut graph.packages);
    for (key, mut pkg) in packages {
        for edges in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
            for (name, edge) in edges {
                let target = resolve_dep_edge(name, edge, |key| marks.contains_key(key));
                unmark(edge);
                edge.push_str(target.map_or("", |key| marks[&key].as_str()));
            }
        }
        pkg.dep_path = format!("{}{}", locked_key(&pkg.dep_path), marks[&key]);
        let key = format!("{}{}", locked_key(&key), marks[&key]);
        graph.packages.insert(key, pkg);
    }
    for dep in graph.importers.values_mut().flatten() {
        if let Some(mark) = marks.get(&dep.dep_path) {
            unmark(&mut dep.dep_path);
            dep.dep_path.push_str(mark);
        }
    }
}

/// The projects of a workspace on their way into one graph.
pub struct ProjectFold {
    graph: LockfileGraph,
    /// Two projects disagree, and until [`Self::finish`] every key has its mark.
    marked: bool,
}

impl ProjectFold {
    /// Start with `graph`, which has what the workspace has once, and may have projects.
    pub fn onto(mut graph: LockfileGraph) -> Self {
        let marked = graph.projects_disagree();
        if marked {
            mark(&mut graph);
        }
        Self { graph, marked }
    }

    /// The projects so far, with a mark on every key once two of them disagree.
    pub fn so_far(&self) -> &LockfileGraph {
        &self.graph
    }

    /// Take over the header of `project`, or what both have of it after the first. It is
    /// for a workspace whose root has no lockfile.
    pub fn share_header(&mut self, project: &LockfileGraph) {
        if self.graph.importers.is_empty() {
            self.graph = project.header();
        } else {
            self.graph.keep_shared_header(project);
        }
    }

    /// Add `project`, its importers under the names they have in this graph, with what its
    /// own lockfile has for them.
    pub fn add(&mut self, mut project: LockfileGraph) {
        if !self.marked {
            let mut packages = project.packages.iter();
            self.marked = packages.any(|(key, pkg)| {
                let held = self.graph.packages.get(key);
                held.is_some_and(|held| locked_content(held) != locked_content(pkg))
            });
            if self.marked {
                mark(&mut self.graph);
            }
        }
        if self.marked {
            mark(&mut project);
        }
        // Exhaustive, so that a field added to the graph is sorted here as well.
        let LockfileGraph {
            importers,
            required_peers,
            recorded_projects,
            packages,
            catalogs,
            times,
            mut skipped_optional_dependencies,
            is_unfinished,
            workspace_extra_fields,
            // One for the workspace, which this graph has.
            settings: _,
            overrides: _,
            package_extensions_checksum: _,
            pnpmfile_checksum: _,
            ignored_optional_dependencies: _,
            patched_dependencies: _,
            patched_dependency_hashes: _,
            stacked_patches: _,
            unlocked_resolutions: _,
            trusted_dependencies: _,
            registries_in_keys,
            // Of a workspace, which `project` isn't.
            unlinked_members: _,
            nested_peers,
            // Of one lockfile alone, see below.
            npm_tree: _,
            kept_npm_copies: _,
            bun_file: _,
            // Stay in the project's lockfile, and the next write takes them from it.
            runtimes: _,
            extra_fields: _,
            npm_header: _,
            bun_config_version: _,
            bun_lockfile_version: _,
        } = project;
        // The tree of one lockfile has no place for another one's packages, so the
        // linker plans one for all of them.
        self.graph.npm_tree.clear();
        self.graph.kept_npm_copies.clear();
        self.graph.bun_file = Default::default();
        self.graph.registries_in_keys |= registries_in_keys;
        self.graph.is_unfinished |= is_unfinished;
        self.graph.nested_peers.extend(nested_peers);
        self.graph.importers.extend(importers);
        self.graph.required_peers.extend(required_peers);
        self.graph.recorded_projects.extend(recorded_projects);
        self.graph
            .workspace_extra_fields
            .extend(workspace_extra_fields);
        for (key, pkg) in packages {
            self.graph.packages.entry(key).or_insert(pkg);
        }
        for (catalog, entries) in catalogs {
            let held = self.graph.catalogs.entry(catalog).or_default();
            for (name, entry) in entries {
                held.entry(name).or_insert(entry);
            }
        }
        for (key, time) in times {
            self.graph.times.entry(key).or_insert(time);
        }
        self.graph
            .skipped_optional_dependencies
            .append(&mut skipped_optional_dependencies);
    }

    /// The graph of all of them. A package has its mark where two projects disagree on
    /// it, and nowhere else.
    pub fn finish(self) -> LockfileGraph {
        let mut graph = self.graph;
        if !self.marked {
            return graph;
        }
        let packages = std::mem::take(&mut graph.packages);
        let mut variants: HashMap<String, usize> = HashMap::new();
        for key in packages.keys() {
            *variants.entry(locked_key(key).to_string()).or_default() += 1;
        }
        let apart = |key: &str| variants.get(locked_key(key)).is_some_and(|n| *n > 1);
        // An edge of a package that every project locked alike stays as its lockfile has
        // it. Another holds a key, what follows the name in one, or the URL of a git or
        // tarball package, which can't carry a suffix.
        let lead = |name: &str, edge: &mut String| {
            let mark = edge.split_off(locked_key(edge).len());
            let target = resolve_dep_edge(name, edge, |key| variants.contains_key(key));
            if let Some(target) = target.filter(|key| !mark.is_empty() && apart(key)) {
                if *edge != target {
                    let tail = target
                        .strip_prefix(name)
                        .and_then(|it| it.strip_prefix('@'));
                    *edge = tail.unwrap_or(&target).to_string();
                }
                edge.push_str(&mark);
            }
        };
        for (mut key, mut pkg) in packages {
            for edges in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
                edges.iter_mut().for_each(|(name, edge)| lead(name, edge));
            }
            if !apart(&key) {
                unmark(&mut key);
                unmark(&mut pkg.dep_path);
            }
            graph.packages.insert(key, pkg);
        }
        for dep in graph.importers.values_mut().flatten() {
            if !apart(&dep.dep_path) {
                unmark(&mut dep.dep_path);
            }
        }
        graph
    }
}

impl LockfileGraph {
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
    pub fn map_projects(
        mut self,
        mut pass: impl FnMut(LockfileGraph) -> LockfileGraph,
    ) -> LockfileGraph {
        let projects = LockfileGraph {
            importers: std::mem::take(&mut self.importers),
            packages: std::mem::take(&mut self.packages),
            // The length of a peer suffix counts them.
            patched_dependency_hashes: self.patched_dependency_hashes.clone(),
            ..Default::default()
        };
        let mut together = ProjectFold::onto(self);
        for project in projects.importers.keys() {
            let project = projects.project(project).expect("an importer of the graph");
            together.add(pass(project));
        }
        together.finish()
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
            for (mut key, mut pkg) in std::mem::take(&mut packages) {
                for edges in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
                    edges.values_mut().for_each(unmark);
                }
                unmark(&mut pkg.dep_path);
                unmark(&mut key);
                packages.insert(key, pkg);
            }
            for dep in &mut deps {
                unmark(&mut dep.dep_path);
            }
        }
        (deps, packages)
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
        let mut together = ProjectFold::onto(LockfileGraph::default());
        for project in projects {
            together.add((*project).clone());
        }
        together.finish()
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

        // An install of one project leaves the store folders of the others to them: a key
        // is the same whichever project comes first and whatever another one locks, and
        // the plain one, which they had while they agreed, is taken by none.
        let key = |graph: &LockfileGraph, importer: &str| {
            let deps = &graph.importers[importer];
            deps[0].dep_path.clone()
        };
        let other = fold(&[&c, &of("a", "dep@1.2.0"), &b]);
        assert_eq!(key(&graph, "b"), key(&other, "b"));
        assert_ne!(key(&graph, "a"), key(&other, "a"));
        assert!(!graph.packages.contains_key("top@1.0.0"));
        // One more project, or each of them alone, goes into a graph that has the others.
        let mut again = ProjectFold::onto(graph.clone());
        again.add(of("d", "dep@1.0.0"));
        let again = again.finish();
        assert_eq!(again.packages.len(), 6, "{:?}", again.packages.keys());
        assert_eq!(key(&again, "d"), key(&graph, "a"));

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

        // So they do where another project locks something else apart.
        let packages: &[(&str, &[&str])] = &[("x@1.0.0", &["dep@1.0.0"]), packages[0]];
        let other: &[(&str, &[&str])] = &[("x@1.0.0", &["dep@1.1.0"]), ("dep@1.1.0", &[])];
        let c = lockfile("c", &["x@1.0.0"], packages);
        let d = lockfile("d", &["x@1.0.0"], other);
        let graph = fold(&[&a, &c, &d, &b]);
        assert_eq!(graph.importers["a"][0].dep_path, "wrap@1.0.0");
        assert_eq!(graph.packages.len(), 5, "{:?}", graph.packages.keys());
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

        // Where the projects agree on the tarball, the edge stays as it is.
        let lib = |importer: &str, dep: &str| {
            let mut graph = of(importer, "dep@1.0.0");
            let version = dep.rsplit_once('@').unwrap().1;
            let mut own = graph.packages["dep@1.0.0"].clone();
            own.name = "own".into();
            own.dep_path = "own@1.0.0".into();
            own.dependencies = [("x".to_string(), version.to_string())].into();
            graph.packages.insert(own.dep_path.clone(), own);
            graph
        };
        let graph = fold(&[&lib("a", "x@1.0.0"), &lib("b", "x@1.1.0")]);
        assert!(graph.projects_disagree());
        assert_eq!(graph.packages["wrap@1.0.0"].dependencies["lib"], url);
    }
}
