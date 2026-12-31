//! A git dependency can ask for a package by its name in the repository's own
//! workspace, `repo.git#workspace=ui`, which only Yarn 2+ reads. Installing the
//! repository's root in its place would be a different package, so it is refused.

use crate::Error;
use crate::local_source::source_matches_declaration;
use aube_lockfile::{
    LocalSource, LockedPackage, LockfileGraph, SectionPrecedence, declared_dependencies,
    git_workspace_name, with_declared_subpath,
};
use aube_manifest::PackageJson;
use aube_util::overrides::{Segment, target};
use aube_util::pkg::catalog_name;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Context attached to a `GitWorkspaceName` error.
#[derive(Debug, Clone)]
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
/// it is read from what led to the package: the dependency's range, or an override in
/// its place.
pub fn refuse_locked_git_workspace_names(
    graph: &LockfileGraph,
    project_dir: &Path,
) -> Result<(), Error> {
    fn from_repository(package: &LockedPackage) -> Option<&LocalSource> {
        let source = package.local_source.as_ref()?;
        matches!(source, LocalSource::Git(_) | LocalSource::RemoteTarball(_)).then_some(source)
    }
    if !graph
        .packages
        .values()
        .any(|package| from_repository(package).is_some())
    {
        return Ok(());
    }
    let held = |key: &str| graph.packages.get(key).and_then(from_repository);
    let manifest_of = |importer: &str| {
        PackageJson::from_path(&project_dir.join(importer).join("package.json")).ok()
    };
    let of_project = manifest_of(".").map(|manifest| manifest.overrides_map());
    let overrides: Vec<(Segment, &String)> = graph
        .overrides
        .iter()
        .chain(of_project.iter().flatten())
        .filter_map(|(key, spec)| Some((target(key)?, spec)))
        .collect();
    let refuse = |spec: &str, importer: &str, held: Option<&LocalSource>| {
        // Older versions wrote the root even where the specifier has a `cwd=` too.
        let is_held = held.is_some_and(|held| {
            source_matches_declaration(&with_declared_subpath(held.clone(), spec), spec)
        });
        match GitWorkspaceDetails::of(spec, importer, &[]) {
            Some(details) if is_held => Err(Error::GitWorkspaceName(Box::new(details))),
            _ => Ok(()),
        }
    };
    let no_ignored = BTreeSet::new();
    for (importer, dependencies) in &graph.importers {
        // The reader of Yarn 2+'s lockfile keeps no ranges, so take them as it does.
        let unrecorded = dependencies
            .iter()
            .any(|dep| dep.specifier.is_none() && held(&dep.dep_path).is_some());
        let manifest = unrecorded.then(|| manifest_of(importer)).flatten();
        let declared: BTreeMap<&String, &String> = manifest
            .iter()
            .flat_map(|manifest| {
                let yarn = SectionPrecedence::YarnBerry;
                declared_dependencies(manifest, &no_ignored, yarn, |_| false)
            })
            .map(|dep| (dep.name, dep.range))
            .collect();
        for dep in dependencies {
            let own = dep.specifier.as_ref();
            let own = own.or_else(|| declared.get(&dep.name).copied());
            for spec in names_asked(graph, &overrides, &dep.name, own) {
                refuse(spec, importer, held(&dep.dep_path))?;
            }
        }
    }
    for package in graph.packages.values() {
        for (name, edge) in &package.dependencies {
            let own = package.declared_dependencies.get(name);
            for spec in names_asked(graph, &overrides, name, own) {
                let target = graph.edge_target(name, edge);
                refuse(spec, "", target.and_then(|key| held(&key)))?;
            }
        }
    }
    Ok(())
}

/// The specifiers with a workspace name that can have led to what is locked for the
/// dependency `name`: its `own`, or that of an override, or the catalog entry behind it.
fn names_asked<'a>(
    graph: &'a LockfileGraph,
    overrides: &'a [(Segment, &'a String)],
    name: &'a str,
    own: Option<&'a String>,
) -> impl Iterator<Item = &'a String> {
    let replaced = overrides
        .iter()
        .filter(move |(target, _)| target.names(name));
    own.into_iter()
        .chain(replaced.map(|(_, spec)| *spec))
        .map(move |spec| {
            let entry =
                catalog_name(spec).and_then(|catalog| graph.catalogs.get(catalog)?.get(name));
            entry.map_or(spec, |entry| &entry.specifier)
        })
        .filter(|spec| git_workspace_name(spec).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{CatalogEntry, DepType, DirectDep};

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
        let mut graph = lockfile(&root, Some("catalog:"));
        let entry = CatalogEntry {
            specifier: SPEC.to_string(),
            version: "1.0.0".to_string(),
        };
        let catalog = BTreeMap::from([("ui".to_string(), entry)]);
        graph.catalogs.insert("default".to_string(), catalog);
        assert!(refused(&graph).is_some(), "a catalog entry");
        let mut graph = locked.clone();
        let host = LockedPackage {
            dependencies: BTreeMap::from([("ui".to_string(), "1.0.0".to_string())]),
            declared_dependencies: BTreeMap::from([("ui".to_string(), SPEC.to_string())]),
            ..Default::default()
        };
        graph.packages.insert("host@1.0.0".to_string(), host);
        assert!(refused(&graph).is_some(), "a package's dependency");
        declare(dir.path(), "resolutions");
        assert!(refused(&locked).is_some(), "an override in package.json");
        // Without what the override is for, the root is there for something else.
        let mut graph = lockfile(&root, Some(&root));
        for dep in graph.importers.values_mut().flatten() {
            dep.name = "mono".to_string();
        }
        assert_eq!(refused(&graph), None, "an override that nothing uses");
        std::fs::remove_file(dir.path().join("package.json")).unwrap();

        // Yarn 2+'s lockfile is read without specifiers.
        let unrecorded = lockfile(&root, None);
        assert_eq!(refused(&unrecorded), None);
        declare(&app, "devDependencies");
        assert!(refused(&unrecorded).is_some(), "package.json");
        // It is locked under the development range where there are two.
        for (production, development, is_refused) in [(&*root, SPEC, true), (SPEC, &*root, false)] {
            let manifest = format!(
                r#"{{"dependencies":{{"ui":"{production}"}},"devDependencies":{{"ui":"{development}"}}}}"#
            );
            std::fs::write(app.join("package.json"), manifest).unwrap();
            assert_eq!(refused(&unrecorded).is_some(), is_refused, "{development}");
        }

        // Something else is locked: an override's pick, or the package's directory.
        for held in [
            "https://example.com/ui.tgz",
            &format!("{root}&path:/packages/ui"),
        ] {
            assert_eq!(refused(&lockfile(held, Some(SPEC))), None, "{held}");
        }
    }
}
