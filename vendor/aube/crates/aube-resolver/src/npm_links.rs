//! npm links a `file:` directory dependency instead of copying it, and when the directory lies
//! inside the project it installs that directory's own dependencies, dev dependencies included,
//! as it does a workspace member's. Its lockfile records both: a `link: true` entry, and the
//! directory's sections under its path. The npm reader turns that into a `link:` package plus an
//! importer at the path; this finds the same directories before a resolve, so the resolver
//! builds the same graph from the manifests. Under `install-links` npm copies most of them, and
//! the resolver takes those as it does in any other project.

use aube_lockfile::npm::links_folder;
use aube_lockfile::{LocalSource, SectionPrecedence};
use aube_manifest::PackageJson;
use aube_workspace::Members;
use std::collections::{BTreeSet, VecDeque};
use std::path::Path;

/// The `file:` directories an npm project links.
#[derive(Debug, Default)]
pub struct LinkedDirectories {
    /// Every linked directory, project-relative, which the resolver links
    /// rather than copies.
    pub links: BTreeSet<String>,
    /// The ones inside the project that are not already importers, with their manifests, to
    /// resolve as importers of their own.
    pub importers: Vec<(String, PackageJson)>,
}

/// The `file:` directories `importers` link, followed through each linked directory inside the
/// project. A directory with no readable `package.json` is left out, so its dependency fails the
/// way it always has. The root's declaration of a member's name is its link to that member,
/// whatever the declaration says, so it is not followed. Each manifest is
/// read with `read`, which lets an install record what the resolve read.
pub fn npm_linked_directories(
    project_root: &Path,
    importers: &[(String, PackageJson)],
    members: &Members,
    read: &(dyn Fn(&Path) -> Option<PackageJson> + Sync),
) -> LinkedDirectories {
    let known: BTreeSet<&str> = importers.iter().map(|(path, _)| path.as_str()).collect();
    // npm has no ignored optional dependencies.
    let ignored: BTreeSet<String> = BTreeSet::new();
    let mut found = LinkedDirectories::default();
    let mut queue: VecDeque<(String, PackageJson)> = importers.iter().cloned().collect();
    while let Some((importer, manifest)) = queue.pop_front() {
        let importer_root = if importer == "." {
            project_root.to_path_buf()
        } else {
            project_root.join(&importer)
        };
        // A name declared in several sections counts once, from the section
        // npm installs it from.
        let root = importer == ".";
        let is_member = |name: &str| root && members.at_npm_root(name).is_some();
        let specs = aube_lockfile::declared_dependencies(
            &manifest,
            &ignored,
            SectionPrecedence::Npm,
            is_member,
        )
        .filter(|dep| !is_member(dep.name))
        .map(|dep| dep.range)
        .filter(|spec| spec.starts_with("file:") || aube_util::pkg::is_path_spec(spec));
        for spec in specs {
            let Some(local @ LocalSource::Directory(_)) = LocalSource::parse(spec, &importer_root)
            else {
                continue;
            };
            let Some(path) = linked_directory_path(&local, &importer_root, project_root) else {
                continue;
            };
            if !known.contains(path.as_str()) && !links_folder(spec, &path) {
                continue;
            }
            let Some(target) = read(&project_root.join(&path).join("package.json")) else {
                continue;
            };
            let target = without_bundled(target);
            if !found.links.insert(path.clone()) {
                continue;
            }
            let inside = path != "."
                && path != ".."
                && !path.starts_with("../")
                && !Path::new(&path).is_absolute();
            if inside && !known.contains(path.as_str()) {
                found.importers.push((path.clone(), target.clone()));
                queue.push_back((path, target));
            }
        }
    }
    found
}

/// A linked directory as npm installs it: without the dependencies its
/// `bundleDependencies` names, which come with the directory. Arborist takes
/// those only from the root and the workspace members (`#problemEdges`).
fn without_bundled(mut manifest: PackageJson) -> PackageJson {
    let Some(bundled) = &manifest.bundled_dependencies else {
        return manifest;
    };
    let names: BTreeSet<String> = bundled
        .names(&manifest.dependencies)
        .into_iter()
        .map(str::to_string)
        .collect();
    for section in [
        &mut manifest.dependencies,
        &mut manifest.dev_dependencies,
        &mut manifest.optional_dependencies,
    ] {
        section.retain(|name, _| !names.contains(name));
    }
    manifest
}

/// The path npm records for the `file:` directory `local` that the project at
/// `importer_root` declares: relative to the project, even when the specifier
/// is absolute. Discovery and the resolver both key a linked directory by it.
pub fn linked_directory_path(
    local: &LocalSource,
    importer_root: &Path,
    project_root: &Path,
) -> Option<String> {
    let path = local.rebase(importer_root, project_root).path()?.to_owned();
    Some(LocalSource::Link(path).pnpm_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(json: &str) -> PackageJson {
        serde_json::from_str(json).unwrap()
    }

    fn from_disk(path: &Path) -> Option<PackageJson> {
        PackageJson::from_path(path).ok()
    }

    #[test]
    fn follows_file_directories_inside_the_project_only() {
        let root = tempfile::tempdir().unwrap();
        let write = |rel: &str, json: &str| {
            let dir = root.path().join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), json).unwrap();
        };
        let app = root.path().join("app");
        write(
            "app/dep",
            r#"{"name":"dep","devDependencies":{"leaf":"file:./leaf","up":"file:../../outside"}}"#,
        );
        write("app/dep/leaf", r#"{"name":"leaf"}"#);
        write(
            "outside",
            r#"{"name":"up","dependencies":{"x":"file:./x"}}"#,
        );
        write("outside/x", r#"{"name":"x"}"#);
        std::fs::write(app.join("pkg.tgz"), b"").unwrap();
        let root_manifest = manifest(
            r#"{"dependencies":{"dep":"file:./dep","gone":"file:./missing","tar":"file:./pkg.tgz"}}"#,
        );

        let found = npm_linked_directories(
            &app,
            &[(".".to_string(), root_manifest)],
            &Members::default(),
            &from_disk,
        );

        assert_eq!(
            found.links.iter().map(String::as_str).collect::<Vec<_>>(),
            ["../outside", "dep", "dep/leaf"]
        );
        assert_eq!(
            found
                .importers
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            ["dep", "dep/leaf"]
        );
    }

    #[test]
    fn leaves_a_linked_directory_s_bundled_dependencies_to_it() {
        let root = tempfile::tempdir().unwrap();
        for (dir, json) in [
            (
                "dep",
                r#"{"name":"dep","dependencies":{"alpha":"1.0.0","gamma":"1.0.0","leaf":"file:./leaf"},"bundleDependencies":["alpha","leaf"]}"#,
            ),
            ("dep/leaf", r#"{"name":"leaf"}"#),
        ] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
            std::fs::write(root.path().join(dir).join("package.json"), json).unwrap();
        }
        let root_manifest = manifest(r#"{"dependencies":{"dep":"file:./dep"}}"#);

        let found = npm_linked_directories(
            root.path(),
            &[(".".to_string(), root_manifest)],
            &Members::default(),
            &from_disk,
        );

        assert_eq!(found.links.iter().collect::<Vec<_>>(), ["dep"]);
        let [(path, dep)] = found.importers.as_slice() else {
            panic!("{:?}", found.importers);
        };
        assert_eq!(path, "dep");
        assert_eq!(dep.dependencies.keys().collect::<Vec<_>>(), ["gamma"]);
    }

    #[test]
    fn follows_only_the_section_npm_installs() {
        let root = tempfile::tempdir().unwrap();
        for (dir, json) in [
            (
                "old",
                r#"{"name":"a","dependencies":{"child":"file:./child"}}"#,
            ),
            ("selected", r#"{"name":"a","version":"2.0.0"}"#),
        ] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
            std::fs::write(root.path().join(dir).join("package.json"), json).unwrap();
        }
        let root_manifest = manifest(
            r#"{"dependencies":{"a":"file:./old"},"optionalDependencies":{"a":"file:./selected"}}"#,
        );

        let found = npm_linked_directories(
            root.path(),
            &[(".".to_string(), root_manifest)],
            &Members::default(),
            &from_disk,
        );

        assert_eq!(
            found.links.iter().map(String::as_str).collect::<Vec<_>>(),
            ["selected"]
        );
    }

    #[test]
    fn follows_the_root_s_link_to_a_member() {
        let root = tempfile::tempdir().unwrap();
        for (dir, json) in [
            ("packages/a", r#"{"name":"a"}"#),
            ("other", r#"{"name":"a","version":"2.0.0"}"#),
        ] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
            std::fs::write(root.path().join(dir).join("package.json"), json).unwrap();
        }
        let root_manifest = manifest(
            r#"{"dependencies":{"a":"file:./other"},"devDependencies":{"a":"file:./packages/a"}}"#,
        );

        let projects = [
            (".".to_string(), root_manifest),
            ("packages/a".to_string(), manifest(r#"{"name":"a"}"#)),
        ];

        let members = Members::new(&projects, ".");
        let found = npm_linked_directories(root.path(), &projects, &members, &from_disk);

        assert!(found.links.is_empty(), "{:?}", found.links);
        assert!(found.importers.is_empty());
    }

    #[test]
    fn keys_an_absolute_directory_by_its_path_in_the_project() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("abs")).unwrap();
        std::fs::write(root.path().join("abs/package.json"), r#"{"name":"abs"}"#).unwrap();
        let spec = format!("file:{}", root.path().join("abs").display());
        let root_manifest: PackageJson =
            serde_json::from_value(serde_json::json!({ "dependencies": { "abs": spec } })).unwrap();

        let found = npm_linked_directories(
            root.path(),
            &[(".".to_string(), root_manifest)],
            &Members::default(),
            &from_disk,
        );

        assert_eq!(
            found.links.iter().map(String::as_str).collect::<Vec<_>>(),
            ["abs"]
        );
        assert_eq!(
            found
                .importers
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            ["abs"]
        );
    }
}
