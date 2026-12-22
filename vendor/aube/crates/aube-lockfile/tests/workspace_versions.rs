//! A workspace whose projects each want another version of one package reads back
//! from a lockfile as it was written.

use aube_lockfile::{
    DepType, DirectDep, LockedPackage, LockfileGraph, LockfileKind, parse_lockfile_with_kind,
    write_lockfile_as,
};
use aube_manifest::PackageJson;
use std::collections::BTreeMap;

/// Each project, the range it declares and the version it has locked. Only the first
/// one's version can be at the root of `node_modules`.
const PROJECTS: [(&str, &str, &str); 3] = [
    (".", "^3.0.0", "3.1.0"),
    ("packages/a", "^2.0.0", "2.1.0"),
    ("packages/b", "^1.0.0", "1.1.0"),
];

/// The `leaf` of each project.
fn locked(graph: &LockfileGraph) -> BTreeMap<&str, &str> {
    let leaf = |deps: &[DirectDep]| {
        let dep = deps.iter().find(|dep| dep.name == "leaf")?;
        Some(graph.packages.get(&dep.dep_path)?.version.as_str())
    };
    let projects = graph.importers.iter();
    projects
        .map(|(project, deps)| (project.as_str(), leaf(deps).unwrap_or("none")))
        .collect()
}

#[test]
fn a_lockfile_keeps_each_projects_own_version() {
    let mut graph = LockfileGraph::default();
    for (project, range, version) in PROJECTS {
        let dep_path = format!("leaf@{version}");
        graph.importers.insert(
            project.to_string(),
            vec![DirectDep {
                name: "leaf".to_string(),
                dep_path: dep_path.clone(),
                dep_type: DepType::Production,
                specifier: Some(range.to_string()),
            }],
        );
        graph.packages.insert(
            dep_path.clone(),
            LockedPackage {
                name: "leaf".to_string(),
                version: version.to_string(),
                integrity: Some(format!("sha512-{}==", "A".repeat(86))),
                dep_path,
                ..Default::default()
            },
        );
    }

    for kind in LockfileKind::ALL {
        // The yarn writers list the root's ranges alone.
        if matches!(kind, LockfileKind::Yarn | LockfileKind::YarnBerry) {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        for (project, range, version) in PROJECTS {
            let mut manifest = serde_json::json!({
                "name": format!("project-{version}"),
                "version": "1.0.0",
                "dependencies": { "leaf": range },
            });
            if project == "." {
                manifest["workspaces"] = serde_json::json!(["packages/*"]);
            }
            let project = dir.path().join(project);
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join("package.json"), manifest.to_string()).unwrap();
        }
        let manifest = PackageJson::from_path(&dir.path().join("package.json")).unwrap();

        write_lockfile_as(dir.path(), &graph, &manifest, kind).unwrap();
        let (read, _) = parse_lockfile_with_kind(dir.path(), &manifest).unwrap();
        assert_eq!(locked(&read), locked(&graph), "{kind:?}");
    }
}
