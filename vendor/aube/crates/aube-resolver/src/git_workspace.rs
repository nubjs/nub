//! A git dependency can ask for a package by its name in the repository's own
//! workspace, `repo.git#workspace=ui`, which only Yarn 2+ reads. Installing the
//! repository's root in its place would be a different package, so it is refused.

use crate::Error;
use crate::local_source::source_matches_declaration;
use aube_lockfile::{LocalSource, LockfileGraph, git_workspace_name, with_declared_subpath};
use aube_manifest::PackageJson;
use std::path::Path;

/// Context attached to a `GitWorkspaceName` error.
#[derive(Debug)]
pub struct GitWorkspaceDetails {
    /// Without a login.
    pub spec: String,
    pub workspace: String,
    pub importer: String,
    pub ancestors: Vec<(String, String)>,
}

impl GitWorkspaceDetails {
    pub(crate) fn of(spec: &str, importer: &str, ancestors: &[(String, String)]) -> Option<Self> {
        Some(Self {
            workspace: git_workspace_name(spec)?,
            spec: aube_util::url::redact_url(spec),
            importer: importer.to_string(),
            ancestors: ancestors.to_vec(),
        })
    }
}

/// Refuse the `graph` of a lockfile that holds a repository's root for a dependency
/// that asks for a package in it by name. A locked package doesn't keep that name, so
/// it is read from whatever declares one: the lockfile, or the package.json files in
/// `project_dir` where the reader keeps no specifiers, as for Yarn 2+.
pub fn refuse_locked_git_workspace_names(
    graph: &LockfileGraph,
    project_dir: &Path,
) -> Result<(), Error> {
    let git: Vec<&LocalSource> = graph
        .packages
        .values()
        .filter_map(|package| package.local_source.as_ref())
        .filter(|source| matches!(source, LocalSource::Git(_) | LocalSource::RemoteTarball(_)))
        .collect();
    if git.is_empty() {
        return Ok(());
    }
    let refuse = |spec: &str, importer: &str| {
        let Some(details) = GitWorkspaceDetails::of(spec, importer, &[]) else {
            return Ok(());
        };
        // Older versions wrote the root even where the specifier has a `cwd=` too.
        let is_held = git.iter().any(|&held| {
            source_matches_declaration(&with_declared_subpath(held.clone(), spec), spec)
        });
        match is_held {
            true => Err(Error::GitWorkspaceName(Box::new(details))),
            false => Ok(()),
        }
    };
    let manifest_of = |importer: &str| {
        PackageJson::from_path(&project_dir.join(importer).join("package.json")).ok()
    };
    for (importer, dependencies) in &graph.importers {
        let unrecorded = dependencies.iter().any(|dep| dep.specifier.is_none());
        let manifest = unrecorded.then(|| manifest_of(importer)).flatten();
        for dep in dependencies {
            let declared = || {
                let manifest = manifest.as_ref()?;
                let sections = [
                    &manifest.dependencies,
                    &manifest.dev_dependencies,
                    &manifest.optional_dependencies,
                ];
                sections.iter().find_map(|section| section.get(&dep.name))
            };
            if let Some(spec) = dep.specifier.as_ref().or_else(declared) {
                refuse(spec, importer)?;
            }
        }
    }
    for package in graph.packages.values() {
        for spec in package.declared_dependencies.values() {
            refuse(spec, "")?;
        }
    }
    // An override or a catalog entry stands in for what declares it.
    let overrides = manifest_of(".").map(|manifest| manifest.overrides_map());
    for spec in graph
        .overrides
        .values()
        .chain(overrides.iter().flat_map(|it| it.values()))
    {
        refuse(spec, "")?;
    }
    for entry in graph.catalogs.values().flat_map(|catalog| catalog.values()) {
        refuse(&entry.specifier, "")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{CatalogEntry, DepType, DirectDep, LockedPackage};
    use std::collections::BTreeMap;

    const SPEC: &str = "https://me:token@git.example.com/mono.git#workspace=ui&head=main";

    fn lockfile(held: &str, specifier: Option<&str>) -> LockfileGraph {
        let dep_path = "ui@1.0.0".to_string();
        LockfileGraph {
            importers: BTreeMap::from([(
                "packages/app".to_string(),
                vec![DirectDep {
                    name: "ui".to_string(),
                    dep_path: dep_path.clone(),
                    dep_type: DepType::Dev,
                    specifier: specifier.map(str::to_string),
                }],
            )]),
            packages: BTreeMap::from([(
                dep_path,
                LockedPackage {
                    name: "ui".to_string(),
                    local_source: LocalSource::parse(held, Path::new("")),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        }
    }

    #[test]
    fn a_locked_root_is_refused_wherever_the_name_is_declared() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("packages/app");
        std::fs::create_dir_all(&app).unwrap();
        let declare = |dir: &Path, field: &str| {
            let manifest = format!(r#"{{"{field}":{{"ui":"{SPEC}"}}}}"#);
            std::fs::write(dir.join("package.json"), manifest).unwrap();
        };
        let commit = "4ff48cec099f0514c3e9bbca18706c9c21122bfb";
        let root = format!("https://me:token@git.example.com/mono.git#{commit}");
        let refused = |graph: &LockfileGraph| {
            refuse_locked_git_workspace_names(graph, dir.path())
                .err()
                .map(|e| e.to_string())
        };

        let message = refused(&lockfile(&root, Some(SPEC))).expect("the specifier");
        assert!(
            message.contains("`ui`") && !message.contains("token"),
            "{message}"
        );
        let nested = SPEC.replace("#", "#cwd=packages/kit&");
        for held in [root.clone(), format!("{root}&path:/packages/kit")] {
            assert!(refused(&lockfile(&held, Some(&nested))).is_some(), "{held}");
        }

        let locked = lockfile(&root, Some("^1.0.0"));
        assert_eq!(refused(&locked), None);
        let mut graph = locked.clone();
        graph.overrides.insert("ui".to_string(), SPEC.to_string());
        assert!(refused(&graph).is_some(), "an override in the lockfile");
        let mut graph = locked.clone();
        let entry = CatalogEntry {
            specifier: SPEC.to_string(),
            version: "1.0.0".to_string(),
        };
        let catalog = BTreeMap::from([("ui".to_string(), entry)]);
        graph.catalogs.insert("default".to_string(), catalog);
        assert!(refused(&graph).is_some(), "a catalog entry");
        let mut graph = locked.clone();
        let host = LockedPackage {
            declared_dependencies: BTreeMap::from([("ui".to_string(), SPEC.to_string())]),
            ..Default::default()
        };
        graph.packages.insert("host@1.0.0".to_string(), host);
        assert!(refused(&graph).is_some(), "a package's dependency");
        declare(dir.path(), "resolutions");
        assert!(refused(&locked).is_some(), "an override in package.json");
        std::fs::remove_file(dir.path().join("package.json")).unwrap();

        // Yarn 2+'s lockfile is read without specifiers.
        let unrecorded = lockfile(&root, None);
        assert_eq!(refused(&unrecorded), None);
        declare(&app, "devDependencies");
        assert!(refused(&unrecorded).is_some(), "package.json");

        // Something else is locked: an override's pick, or the package's directory.
        for held in [
            "https://example.com/ui.tgz",
            &format!("{root}&path:/packages/ui"),
        ] {
            assert_eq!(refused(&lockfile(held, Some(SPEC))), None, "{held}");
        }
    }
}
