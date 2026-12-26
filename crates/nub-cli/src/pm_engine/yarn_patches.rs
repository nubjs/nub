//! Yarn 2+ has the project's patches in its ranges, `patch:foo@npm%3A1.0.0#~/foo.patch`, for a
//! dependency or in `resolutions`. No other package manager reads these. pnpm, Bun, npm 12,
//! and Nub go by `patchedDependencies`, which has each file by the package's name and version.
//! So `nub pm use` puts the range from within in the place of each, and the file there.

use super::present::carry;
use super::use_align::{FilesBefore, shown};
use anyhow::{Result, anyhow, bail};
use aube_lockfile::LockfileGraph;
use aube_lockfile::yarn::{Unpatched, split_resolution, unpatched};
use aube_util::pkg::split_name_spec;
use nub_core::pm::resolve::edit_manifest_at;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const RESOLUTIONS: &str = "resolutions";

pub(super) struct YarnPatches {
    /// The files from the project's root, by `name@version`.
    pub(super) files: BTreeMap<String, String>,
    /// The projects with such ranges.
    pub(super) projects: Vec<PathBuf>,
    /// The entries of `resolutions` that patch nothing.
    pub(super) unused: Vec<String>,
}

impl YarnPatches {
    /// The patches of the project at `root`, for a switch to `target`. `locked` is its
    /// `yarn.lock` where that one is converted, which says which version a patch is of. Without
    /// it each patch needs an exact one. `before` gets the manifests that [`write_ranges`]
    /// changes.
    pub(super) fn plan(
        root: &Path,
        target: &str,
        locked: Option<&LockfileGraph>,
        before: &mut FilesBefore,
    ) -> Result<Option<Self>> {
        let mut patches = Self {
            files: BTreeMap::new(),
            projects: Vec::new(),
            unused: Vec::new(),
        };
        if let Some(graph) = locked {
            graph
                .check_for_stacked_patches()
                .map_err(|why| anyhow!(why))?;
            patches.files.clone_from(&graph.patched_dependencies);
        }
        let mut left = Vec::new();
        let members = aube_workspace::find_workspace_packages(root).map_err(carry)?;
        let members = members.into_iter().filter(|dir| dir != root);
        for dir in std::iter::once(root.to_path_buf()).chain(members) {
            let path = dir.join("package.json");
            let Ok(Value::Object(mut manifest)) = nub_core::package_json::load(&path) else {
                continue;
            };
            let taken = take_patches(&mut manifest, &from_root(root, &dir));
            if taken.is_empty() {
                continue;
            }
            for patch in &taken {
                let place = format!("{}: {}", shown(root, &path), patch.place);
                match patches.add(patch, target, locked.is_some()) {
                    Ok(true) => {}
                    Ok(false) => patches.unused.push(place),
                    Err(why) => left.push(format!("{place} ({why})")),
                }
            }
            before.add(path);
            patches.projects.push(dir);
        }
        for (package, file) in &patches.files {
            if file.starts_with("../") || Path::new(file).is_absolute() {
                left.push(format!("{package} ({file} is outside the project)"));
            } else if !root.join(file).is_file() {
                left.push(format!("{package} ({file} doesn't exist)"));
            }
        }
        let catalogs = aube_manifest::workspace::YarnCatalogs::load(root).by_name();
        for (name, range) in catalogs.into_values().flatten() {
            if range.starts_with("patch:") {
                left.push(format!(
                    ".yarnrc.yml: {name} in a catalog (only package.json can have a patch)"
                ));
            }
        }
        if !left.is_empty() {
            bail!(
                "nub can't carry these patches over from Yarn to {target}:\n  {}",
                left.join("\n  ")
            );
        }
        let has_any = !patches.files.is_empty() || !patches.projects.is_empty();
        Ok(has_any.then_some(patches))
    }

    /// Add what `patch` patches, unless the `yarn.lock` with these `files` said that already.
    /// `false` if it patches nothing there.
    fn add(&mut self, patch: &Patched, target: &str, is_locked: bool) -> Result<bool, String> {
        let Unpatched { source, files } = &patch.package;
        let (name, range) = registry_package(source);
        let file = match &files[..] {
            // Yarn's own.
            [] => return Ok(true),
            [file] => file,
            _ => return Err("a package can only have one patch".into()),
        };
        if is_locked {
            let is_this = |(package, locked): (&String, &String)| {
                locked == file && split_name_spec(package).0 == name
            };
            return match self.files.iter().any(is_this) {
                false if !patch.place.starts_with(RESOLUTIONS) => {
                    Err("yarn.lock doesn't have it, run `yarn install` first".into())
                }
                is_used => Ok(is_used),
            };
        }
        let Some(version) = range.filter(|it| is_exact(it)) else {
            return Err("without a yarn.lock it needs an exact version".into());
        };
        // npm finds a package by its folder.
        let name = if target == "npm" { &patch.name } else { name };
        let other = self.files.insert(format!("{name}@{version}"), file.clone());
        match other.filter(|other| other != file) {
            Some(other) => Err(format!("{name}@{version} has {other} as well")),
            None => Ok(true),
        }
    }
}

/// Write the manifests of the `projects` in `root` without `patch:`.
pub(super) fn write_ranges(root: &Path, projects: &[PathBuf]) -> Result<()> {
    for dir in projects {
        edit_manifest_at(dir, |manifest| {
            take_patches(manifest, &from_root(root, dir));
        })?;
        let path = shown(root, &dir.join("package.json"));
        println!("  {path}: ranges written without Yarn's `patch:`");
    }
    Ok(())
}

/// A range of a manifest that had a patch.
struct Patched {
    /// The field and the key in it.
    place: String,
    /// The name of the dependency, which an alias has instead of the package's.
    name: String,
    package: Unpatched,
}

/// Put what each patch in `manifest` is of in its place. `dir` is the project's directory
/// from the root, which is the only one whose `resolutions` Yarn reads.
fn take_patches(manifest: &mut Map<String, Value>, dir: &str) -> Vec<Patched> {
    let mut taken = Vec::new();
    let mut take = |field: &str, key: &str, name: &str, range: &mut Value| {
        let patch = range.as_str().filter(|range| range.starts_with("patch:"));
        let Some(package) = patch.and_then(|patch| unpatched(&format!("{name}@{patch}"), dir))
        else {
            return false;
        };
        *range = plain_range(name, &package.source, dir).into();
        taken.push(Patched {
            place: format!("{field}.{key}"),
            name: name.to_string(),
            package,
        });
        true
    };
    for field in ["dependencies", "devDependencies", "optionalDependencies"] {
        let ranges = manifest.get_mut(field).and_then(Value::as_object_mut);
        for (name, range) in ranges.into_iter().flatten() {
            take(field, name, name, range);
        }
    }
    if dir == "."
        && let Some(Value::Object(rules)) = manifest.get_mut(RESOLUTIONS)
    {
        rules.retain(|key, range| {
            let (name, asked) = split_name_spec(split_resolution(key).1);
            // Where it asks for the same range, it was only there for the patch.
            !take(RESOLUTIONS, key, name, range) || asked.map(plain) != range.as_str()
        });
        if rules.is_empty() {
            manifest.shift_remove(RESOLUTIONS);
        }
    }
    taken
}

/// The name and the range that `source` has in the registry. It can have the alias in front:
/// `foo@npm:bar@1.0.0`.
fn registry_package(source: &str) -> (&str, Option<&str>) {
    let (name, range) = split_name_spec(source);
    let range = range.map(plain);
    match range.and_then(|range| range.strip_prefix("npm:")) {
        Some(package) => split_name_spec(package),
        None => (name, range),
    }
}

/// The range of `source`, a package that Yarn patches, for the dependency `name` of the
/// project in `dir`.
fn plain_range(name: &str, source: &str, dir: &str) -> String {
    let (package, range) = split_name_spec(source);
    let range = plain(range.unwrap_or("*"));
    match range.strip_prefix("file:") {
        // Yarn takes it from the root.
        Some(path) if dir != "." => {
            let up = "../".repeat(dir.split('/').count());
            format!("file:{up}{}", path.trim_start_matches("./"))
        }
        None if package != name && !range.contains(':') => format!("npm:{package}@{range}"),
        _ => range.to_string(),
    }
}

/// `range` without what only Yarn puts around one: `npm:` in front of a version, and
/// `::locator=…` behind.
fn plain(range: &str) -> &str {
    let range = range.split("::").next().unwrap_or_default();
    match range.strip_prefix("npm:") {
        Some(version) if split_name_spec(version).1.is_none() => version,
        _ => range,
    }
}

fn is_exact(range: &str) -> bool {
    node_semver::Version::parse(range).is_ok()
}

fn from_root(root: &Path, dir: &Path) -> String {
    match shown(root, dir) {
        root if root.is_empty() => ".".into(),
        dir => dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_patch_leaves_the_range_of_what_it_patches() {
        let (exact, alias) = (
            "patch:foo@npm%3A1.0.0#~/a.patch",
            "patch:bar@npm%3A1.0.0#~/a.patch",
        );
        let archive = "patch:foo@file%3A./foo.tgz#./a.patch";
        for (dir, field, name, patch, left) in [
            (".", "dependencies", "foo", exact, Some("1.0.0")),
            // Yarn reads both of these too.
            (
                ".",
                "dependencies",
                "foo",
                "patch:foo@^1.0.0#a.patch",
                Some("^1.0.0"),
            ),
            (
                ".",
                "devDependencies",
                "foo",
                "patch:foo@npm:^1.0.0#a.patch",
                Some("^1.0.0"),
            ),
            (".", "dependencies", "foo", alias, Some("npm:bar@1.0.0")),
            (
                ".",
                "dependencies",
                "foo",
                "patch:foo@npm%3A@acme/bar@1.0.0#~/a.patch",
                Some("npm:@acme/bar@1.0.0"),
            ),
            (".", "dependencies", "foo", archive, Some("file:./foo.tgz")),
            (
                "packages/a",
                "dependencies",
                "foo",
                archive,
                Some("file:../../foo.tgz"),
            ),
            (
                ".",
                "dependencies",
                "foo",
                "patch:foo@https%3A//example.com/foo.tgz#~/a.patch",
                Some("https://example.com/foo.tgz"),
            ),
            // Another range than the dependents' stays, and an entry that is only there for
            // the patch goes.
            (".", "resolutions", "foo", exact, Some("1.0.0")),
            (".", "resolutions", "foo@npm:^1.0.0", exact, Some("1.0.0")),
            (".", "resolutions", "parent/foo@npm:1.0.0", exact, None),
            (".", "resolutions", "foo@1.0.0", exact, None),
            (
                ".",
                "resolutions",
                "foo@npm:1.0.0",
                alias,
                Some("npm:bar@1.0.0"),
            ),
            // Yarn doesn't read a member's.
            ("packages/a", "resolutions", "foo", exact, Some(exact)),
        ] {
            let mut manifest = Map::from_iter([(field.to_string(), json!({ name: patch }))]);
            take_patches(&mut manifest, dir);
            let read = manifest.get(field).map(|ranges| ranges[name].clone());
            assert_eq!(
                read,
                left.map(Value::from),
                "{dir}: {field}.{name}: {patch}"
            );
        }
    }
}
