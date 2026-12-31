//! Which packages a project patches with `patch-package`.
//!
//! The tool isn't part of an install. A script of the project runs it, and it writes into the
//! installed packages in place, so a package that other projects share would change for all of
//! them. An install asks here which packages those are, to keep them in the project with files
//! of their own, and later whether a patch has changed since. Both follow the tool's own rules
//! for its folder and its file names.

use aube_manifest::PackageJson;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// The packages that the projects of an install have patches for. Each project's folder is
/// relative to `root`.
pub(crate) fn patched_packages(
    root: &Path,
    projects: &[(String, PackageJson)],
) -> BTreeSet<String> {
    let folders = projects.iter().map(|(project, _)| project.as_str());
    let folders = with_default_folders(folders, folders_in_scripts(projects));
    folders
        .iter()
        .flat_map(|folder| patches_in(&root.join(folder)))
        .filter_map(|patch| package_of(&patch))
        .collect()
}

/// The folders that the projects' scripts name with `--patch-dir`.
pub(crate) fn folders_in_scripts(projects: &[(String, PackageJson)]) -> BTreeSet<String> {
    let mut folders = BTreeSet::new();
    for (project, manifest) in projects {
        for script in manifest.scripts.values() {
            let words = script.split([' ', '=']).filter(|word| !word.is_empty());
            let mut words = words.map(|word| word.trim_matches(['"', '\'', ';']));
            while words.any(|word| word == "--patch-dir") {
                let folder = words.next().unwrap_or_default();
                if !folder.is_empty() && !Path::new(folder).has_root() {
                    folders.insert(in_project(project, folder));
                }
            }
        }
    }
    folders
}

/// The patches that an install found, for the next one to compare.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    /// See [`folders_in_scripts`].
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    folders: BTreeSet<String>,
    /// A hash of every patch and where it is, empty without one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    hash: String,
}

impl Recorded {
    pub(crate) fn new<'a>(
        root: &Path,
        projects: impl Iterator<Item = &'a str>,
        folders: BTreeSet<String>,
    ) -> Self {
        let mut hasher = blake3::Hasher::new();
        for folder in with_default_folders(projects, folders.clone()) {
            for patch in patches_in(&root.join(&folder)) {
                let path = format!("{folder}/{patch}");
                hasher.update(path.as_bytes());
                hasher.update(b"\x1f");
                hasher.update(&std::fs::read(root.join(&path)).unwrap_or_default());
                hasher.update(b"\x1e");
            }
        }
        let hash = match hasher.count() {
            0 => String::new(),
            _ => hasher.finalize().to_hex().to_string(),
        };
        Self { folders, hash }
    }

    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether a patch was added, edited or removed since. A script that names another folder
    /// counts from the next install on.
    pub(crate) fn is_outdated<'a>(
        &self,
        root: &Path,
        projects: impl Iterator<Item = &'a str>,
    ) -> bool {
        Self::new(root, projects, self.folders.clone()) != *self
    }
}

fn with_default_folders<'a>(
    projects: impl Iterator<Item = &'a str>,
    mut folders: BTreeSet<String>,
) -> BTreeSet<String> {
    folders.extend(projects.map(|project| in_project(project, "patches")));
    folders
}

fn in_project(project: &str, folder: &str) -> String {
    let path = aube_util::path::normalize_lexical(&Path::new(project).join(folder));
    path.to_string_lossy().replace('\\', "/")
}

/// The patches in `folder` and in the folders below it, as paths from there.
fn patches_in(folder: &Path) -> BTreeSet<String> {
    let mut patches = BTreeSet::new();
    let mut unread = vec![String::new()];
    while let Some(below) = unread.pop() {
        let Ok(entries) = std::fs::read_dir(folder.join(&below)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = format!("{below}{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                // `--patch-dir .` would lead through everything that is installed.
                if entry.file_name() != "node_modules" {
                    unread.push(format!("{path}/"));
                }
            } else if path.ends_with(".patch") {
                patches.insert(path);
            }
        }
    }
    patches
}

/// The package that a patch is for: `left-pad+1.3.0.patch`, `@babel+core+7.0.0.patch`, or
/// `parent++child+1.0.0.patch`. The names that pnpm, Yarn and Bun give their patches have no
/// `+<version>`. They patch a copy of their own.
fn package_of(patch: &str) -> Option<String> {
    let name = patch.strip_suffix(".patch")?;
    let innermost = name.rsplit("++").next()?;
    let parts = innermost.split('+').map(str::trim);
    let parts: Vec<_> = parts.filter(|part| !part.is_empty()).collect();
    let version = parts.iter().position(|part| starts_with_version(part))?;
    match parts[..version] {
        [name] => Some(name.to_string()),
        [scope, name] => Some(format!("{scope}/{name}")),
        _ => None,
    }
}

fn starts_with_version(part: &str) -> bool {
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut numbers = part.splitn(3, '.');
    numbers.next().is_some_and(is_number)
        && numbers.next().is_some_and(is_number)
        && numbers
            .next()
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_names_its_package_as_the_tool_reads_it() {
        for (patch, package) in [
            ("left-pad+1.3.0.patch", Some("left-pad")),
            ("@babel+core+7.0.0-beta.1.patch", Some("@babel/core")),
            ("left-pad+1.3.0.dev.patch", Some("left-pad")),
            ("left-pad+1.3.0+001+initial.patch", Some("left-pad")),
            ("parent++@scope+child+1.0.0.patch", Some("@scope/child")),
            ("@scope/child+1.0.0.patch", Some("@scope/child")),
            // A package's build metadata has a `+` too.
            ("left-pad+1.3.0+build.5.patch", Some("left-pad")),
            // pnpm's and Bun's, Yarn's, and others.
            ("left-pad@1.3.0.patch", None),
            ("left-pad-npm-1.3.0-0f4b6a1c2d.patch", None),
            ("fix-the-build.patch", None),
            ("left-pad+next.patch", None),
            ("left-pad+1.3.0.diff", None),
        ] {
            assert_eq!(package_of(patch).as_deref(), package, "{patch}");
        }
    }

    fn project(folder: &str, script: &str) -> (String, PackageJson) {
        let manifest = serde_json::json!({ "scripts": { "postinstall": script } });
        (
            folder.to_string(),
            serde_json::from_value(manifest).unwrap(),
        )
    }

    #[test]
    fn every_project_has_a_folder_and_a_script_can_name_another() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        };
        write("patches/in-root+1.0.0.patch");
        write("patches/web/@scope/below+1.0.0.patch");
        write("patches/node_modules/installed+1.0.0.patch");
        write("packages/app/patches/in-member+1.0.0.patch");
        write("packages/other/patches/of-no-project+1.0.0.patch");
        write("shared/named+1.0.0.patch");
        write("packages/app/quoted/quoted+1.0.0.patch");
        let projects = [
            project(".", "patch-package --patch-dir=./shared/"),
            project(
                "packages/app",
                "patch-package && patch-package --patch-dir 'quoted'; patch-package --patch-dir",
            ),
        ];
        let packages = patched_packages(root.path(), &projects);
        let packages: Vec<_> = packages.iter().map(String::as_str).collect();
        assert_eq!(
            packages,
            [
                "in-member",
                "in-root",
                "named",
                "quoted",
                "web/@scope/below"
            ]
        );
    }

    #[test]
    fn a_later_patch_is_noticed_in_every_folder() {
        let root = tempfile::tempdir().unwrap();
        let projects = [project(".", ""), project("app", "x --patch-dir ../shared")];
        let dirs = || [".", "app/"].into_iter();
        let record = || Recorded::new(root.path(), dirs(), folders_in_scripts(&projects));
        // What a state from before this record says.
        assert!(!Recorded::default().is_outdated(root.path(), dirs()));
        assert!(Recorded::new(root.path(), dirs(), BTreeSet::new()).is_empty());
        for folder in ["patches", "app/patches", "shared"] {
            let folder = root.path().join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            let patch = folder.join("left-pad+1.3.0.patch");
            for content in ["added", "edited"] {
                let before = record();
                assert!(!before.is_outdated(root.path(), dirs()));
                std::fs::write(&patch, content).unwrap();
                assert!(before.is_outdated(root.path(), dirs()), "{patch:?}");
            }
            let before = record();
            std::fs::write(folder.join("README.md"), "").unwrap();
            assert!(!before.is_outdated(root.path(), dirs()));
        }
    }
}
