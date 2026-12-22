//! The order `aube run -r` and `aube exec -r` run a list of packages in, over
//! the edges between the listed ones (see [`crate::graph`]).

use crate::graph::{Catalogs, ProjectGraph, Sections, components, waves};
use crate::selector::{SelectedPackage, manifests};
use std::collections::{BTreeMap, BTreeSet};

fn dependencies(packages: &[SelectedPackage]) -> BTreeMap<usize, BTreeSet<usize>> {
    let graph = ProjectGraph::new(&manifests(packages), &Catalogs::default(), Sections::All);
    (0..packages.len())
        .map(|idx| (idx, graph.dependencies(idx).clone()))
        .collect()
}

/// `packages` with every one after those it depends on. Independent packages,
/// and the members of a cycle, keep their given order.
pub fn topological_sort(packages: Vec<SelectedPackage>) -> Vec<SelectedPackage> {
    let dependencies = dependencies(&packages);
    for cycle in components(&dependencies).iter().filter(|c| c.len() > 1) {
        let names: Vec<&str> = cycle
            .iter()
            .map(|&idx| packages[idx].name.as_deref().unwrap_or("<unnamed>"))
            .collect();
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_WORKSPACE_TOPO_CYCLE,
            packages = names.join(", "),
            "workspace dependency cycle detected; its members run in listing order",
        );
    }
    let mut slots: Vec<Option<SelectedPackage>> = packages.into_iter().map(Some).collect();
    waves(&dependencies)
        .into_iter()
        .flatten()
        .map(|idx| slots[idx].take().expect("a project is in one wave"))
        .collect()
}

/// For each package, the positions of the ones it has to wait for. Members of
/// one cycle wait for nothing of each other, or a parallel run would hang with
/// each holding for the next.
pub fn compute_prereq_indices(packages: &[SelectedPackage]) -> Vec<Vec<usize>> {
    let mut dependencies = dependencies(packages);
    for cycle in components(&dependencies) {
        for idx in &cycle {
            if let Some(dependencies) = dependencies.get_mut(idx) {
                dependencies.retain(|dependency| !cycle.contains(dependency));
            }
        }
    }
    dependencies
        .into_values()
        .map(|dependencies| dependencies.into_iter().collect())
        .collect()
}

/// Transpose a prereq adjacency: if `prereqs[i]` lists `j` (i waits on
/// j), the result has `out[j]` listing `i` (j waits on i). Used by the
/// bounded-parallel path under `--reverse` so dependents finish before
/// their deps — the teardown semantics pnpm advertises. Without this,
/// reversing the slice alone leaves the barrier still enforcing
/// forward dep order.
pub fn transpose_prereqs(prereqs: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); prereqs.len()];
    for (i, deps) in prereqs.iter().enumerate() {
        for &j in deps {
            out[j].push(i);
        }
    }
    for edges in &mut out {
        edges.sort_unstable();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_manifest::PackageJson;
    use std::path::PathBuf;

    fn pkg(name: &str, deps: &[&str]) -> SelectedPackage {
        SelectedPackage {
            name: Some(name.to_string()),
            version: None,
            private: false,
            dir: PathBuf::from(name),
            manifest: PackageJson {
                name: Some(name.to_string()),
                dependencies: deps
                    .iter()
                    .map(|dep| (dep.to_string(), "*".to_string()))
                    .collect(),
                ..PackageJson::default()
            },
        }
    }

    #[test]
    fn a_cycle_keeps_its_place_and_its_members_do_not_wait_for_each_other() {
        let packages = || {
            vec![
                pkg("app", &["a"]),
                pkg("a", &["b"]),
                pkg("b", &["a", "base"]),
                pkg("base", &["base"]),
            ]
        };
        let order: Vec<_> = topological_sort(packages())
            .into_iter()
            .map(|p| p.name.unwrap())
            .collect();
        assert_eq!(order, ["base", "a", "b", "app"]);
        assert_eq!(
            compute_prereq_indices(&packages()),
            [vec![1], vec![], vec![3], vec![]]
        );
    }

    #[test]
    fn transpose_prereqs_swaps_edge_direction() {
        // app(0) depends on left(1) and right(2); both depend on shared(3).
        let forward = vec![vec![1, 2], vec![3], vec![3], vec![]];
        assert_eq!(
            transpose_prereqs(&forward),
            [vec![], vec![0], vec![0], vec![1, 2]]
        );
    }
}
