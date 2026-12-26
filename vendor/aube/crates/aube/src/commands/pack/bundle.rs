//! The packages that `bundleDependencies` puts in the tarball.

use super::{Purpose, canonical_root, rewritten_package_json};
use crate::commands::exportable_manifest::export_manifest;
use crate::commands::{
    global_virtual_store_dir_with_ctx, resolve_virtual_store_dir, with_settings_ctx,
};
use crate::diagnostic::IntoDiagnostic;
use aube_manifest::PackageJson;
use miette::Context;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};

/// Packages that need each other in versions that never line up would nest in
/// the tarball without end.
const MAX_DEPTH: usize = 32;

/// An installed package to pack beside the project's own files.
pub(super) struct BundledPackage {
    /// Its directory, with symlinks resolved.
    pub(super) dir: PathBuf,
    pub(super) manifest: PackageJson,
    /// Its exported `package.json`, when that isn't the one on disk.
    pub(super) package_json: Option<Vec<u8>>,
    pub(super) purpose: Purpose,
    /// Its directory in the tarball, such as `node_modules/a/node_modules/b`.
    pub(super) rel: String,
}

/// The dependencies that `bundleDependencies` names and, as in npm, whatever
/// those depend on in turn.
///
/// Each is looked up as Node does it, from the real directory of the package
/// that needs it, so any `node_modules` layout will do. The isolated layout
/// keeps a package's dependencies beside it and not below the project, so
/// where each one goes in the tarball is a question of its own ([`free_slot`]).
pub(super) fn bundled_packages(
    project_dir: &Path,
    manifest: &PackageJson,
    purpose: Purpose,
) -> miette::Result<Vec<BundledPackage>> {
    let names = manifest
        .bundled_dependencies
        .as_ref()
        .map(|bundled| bundled.names(&manifest.dependencies))
        .unwrap_or_default();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let project = canonical_root(project_dir)?;
    let roots = package_roots(project_dir);
    let injected = manifest.dependencies_meta_injected();
    let mut packages = Vec::new();
    let mut missing = Vec::new();
    let mut slots: BTreeMap<Vec<String>, PathBuf> = BTreeMap::new();
    let mut queue: VecDeque<(String, Vec<String>, PathBuf, bool)> = names
        .into_iter()
        .map(|name| {
            let is_injected = injected.contains(name);
            (name.to_string(), Vec::new(), project.clone(), is_injected)
        })
        .collect();
    while let Some((name, parent, from, is_injected)) = queue.pop_front() {
        let Some((found, is_installed)) = find_package(&name, &from, &roots) else {
            if parent.is_empty() && !manifest.optional_dependencies.contains_key(&name) {
                missing.push(name);
            }
            continue;
        };
        // An injected workspace member is a copy of its source. Only what it
        // depends on is found from the copy.
        let source = (is_injected && is_installed)
            .then(|| injected_member(&name, &found, project_dir))
            .flatten();
        let is_installed = is_installed && source.is_none();
        let dir = source.unwrap_or_else(|| found.clone());
        if dir == project {
            continue;
        }
        let taken_by_project = !parent.is_empty()
            && (manifest.dependencies.contains_key(&name)
                || manifest.optional_dependencies.contains_key(&name)
                || manifest.peer_dependencies.contains_key(&name));
        let on_disk = dir.strip_prefix(&project).ok().and_then(package_names);
        let Some(slot) = free_slot(&slots, &name, &parent, &dir, on_disk, taken_by_project) else {
            continue;
        };
        // An installed package was published before. A workspace member is packed
        // like the project.
        let purpose = if is_installed {
            Purpose::Install
        } else {
            purpose
        };
        let package_json = match purpose {
            Purpose::Publish => rewritten_package_json(&dir, export_member)?.map(|(json, _)| json),
            Purpose::Install => None,
        };
        let path = dir.join("package.json");
        let mut bundled = match &package_json {
            Some(json) => PackageJson::from_slice(json)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to parse the exported {}", path.display()))?,
            None => PackageJson::from_path(&path).map_err(miette::Report::new)?,
        };
        if slot.len() < MAX_DEPTH {
            let injected = bundled.dependencies_meta_injected();
            queue.extend(
                bundled
                    .dependencies
                    .keys()
                    .chain(bundled.optional_dependencies.keys())
                    .map(|name| {
                        let is_injected = injected.contains(name);
                        (name.clone(), slot.clone(), found.clone(), is_injected)
                    }),
            );
        }
        // npm packs all of an installed package that `files` covers, and doesn't
        // read its ignore file.
        if is_installed && !bundled.extra.get("files").is_some_and(|f| f.is_array()) {
            let everything = serde_json::json!(["."]);
            bundled.extra.insert("files".to_string(), everything);
        }
        packages.push(BundledPackage {
            rel: slot
                .iter()
                .map(|name| format!("node_modules/{name}"))
                .collect::<Vec<_>>()
                .join("/"),
            manifest: bundled,
            package_json,
            purpose,
            dir: dir.clone(),
        });
        slots.insert(slot, dir);
    }
    if purpose == Purpose::Publish && !missing.is_empty() {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_BUNDLED_DEPENDENCY_NOT_INSTALLED,
            "{}: bundled dependencies are not installed, so the tarball lacks them: {}. Run `{}` and pack again",
            manifest.name.as_deref().unwrap_or("package.json"),
            missing.join(", "),
            aube_util::cmd("install"),
        );
    }
    Ok(packages)
}

/// The manifest a workspace member is bundled with: the one it would be
/// published with, except for `devDependencies`. Nobody installs those from a
/// bundled package, so a range there that can't be exported does no harm.
fn export_member(dir: &Path, manifest: &mut serde_json::Value) -> miette::Result<bool> {
    let had_dev = manifest
        .as_object_mut()
        .is_some_and(|root| root.shift_remove("devDependencies").is_some());
    Ok(export_manifest(dir, manifest)? || had_dev)
}

/// Where the package `name` goes in the tarball so that `parent`, the names on
/// the way to the package that needs it, finds it there. `None` when it already
/// finds this same package, which is also what ends a cycle.
///
/// The place it has on disk comes first, so an npm layout is packed as it is.
/// The next choice is the top, unless the project itself would then get this
/// package for one of its own dependencies, and the last is under the parent.
fn free_slot(
    slots: &BTreeMap<Vec<String>, PathBuf>,
    name: &str,
    parent: &[String],
    dir: &Path,
    on_disk: Option<Vec<String>>,
    taken_by_project: bool,
) -> Option<Vec<String>> {
    let mut free = Vec::new();
    for depth in (0..=parent.len()).rev() {
        let mut slot = parent[..depth].to_vec();
        slot.push(name.to_string());
        match slots.get(&slot) {
            Some(occupant) if occupant == dir => return None,
            Some(_) => break,
            None => free.push(slot),
        }
    }
    if let Some(on_disk) = on_disk
        && free.contains(&on_disk)
    {
        return Some(on_disk);
    }
    if !taken_by_project && free.last().is_some_and(|slot| slot.len() == 1) {
        return free.pop();
    }
    free.into_iter().next()
}

/// The directory Node resolves `name` to from the package at `from`, when it
/// is in one of `roots`, and whether an install put the package there. A link to
/// a workspace member leads to its source.
fn find_package(name: &str, from: &Path, roots: &[PathBuf]) -> Option<(PathBuf, bool)> {
    aube_linker::validate_package_link_name(name).ok()?;
    let below_root = |dir: &Path| {
        roots
            .iter()
            .find_map(|root| dir.strip_prefix(root).ok().map(Path::to_path_buf))
    };
    let dir = from
        .ancestors()
        .take_while(|dir| below_root(dir).is_some())
        .filter(|dir| !dir.ends_with("node_modules"))
        .map(|dir| dir.join("node_modules").join(name))
        .find(|dir| dir.join("package.json").is_file())?
        .canonicalize()
        .ok()?;
    let is_installed = below_root(&dir)?.iter().any(|name| name == "node_modules");
    Some((dir, is_installed))
}

/// The source of the workspace member `name`, when `dir` is the copy that an
/// install makes of it for a package that lists it as injected. Those copies are
/// in the project's own virtual store.
fn injected_member(name: &str, dir: &Path, project_dir: &Path) -> Option<PathBuf> {
    let workspace = crate::dirs::find_workspace_root(project_dir)?;
    let store = with_settings_ctx(&workspace, |ctx| resolve_virtual_store_dir(ctx, &workspace));
    if !dir.starts_with(store.canonicalize().ok()?) {
        return None;
    }
    let members = aube_workspace::find_workspace_packages(&workspace).ok()?;
    std::iter::once(workspace)
        .chain(members)
        .find(|member| {
            PackageJson::from_path(&member.join("package.json"))
                .is_ok_and(|manifest| manifest.name.as_deref() == Some(name))
        })?
        .canonicalize()
        .ok()
}

/// Where a bundled package may be packed from: the project's workspace, and
/// the stores an install links `node_modules` to.
fn package_roots(project_dir: &Path) -> Vec<PathBuf> {
    let workspace =
        crate::dirs::find_workspace_root(project_dir).unwrap_or_else(|| project_dir.to_path_buf());
    let (store, global_store) = with_settings_ctx(&workspace, |ctx| {
        (
            resolve_virtual_store_dir(ctx, &workspace),
            global_virtual_store_dir_with_ctx(&workspace, ctx),
        )
    });
    [workspace, store, global_store]
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .collect()
}

/// `["a", "@s/b"]` for `node_modules/a/node_modules/@s/b`, and `None` for a
/// path of any other shape.
fn package_names(rel: &Path) -> Option<Vec<String>> {
    let mut parts = rel.components().map(|part| match part {
        Component::Normal(name) => name.to_str(),
        _ => None,
    });
    let mut names = Vec::new();
    while let Some(part) = parts.next() {
        if part? != "node_modules" {
            return None;
        }
        let name = parts.next()??;
        names.push(match name.starts_with('@') {
            true => format!("{name}/{}", parts.next()??),
            false => name.to_string(),
        });
    }
    (!names.is_empty()).then_some(names)
}

#[cfg(test)]
mod tests {
    use super::super::{Purpose, collect_files};
    use super::bundled_packages;
    use serde_json::{Value, json};
    use std::path::Path;

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// What is packed under `node_modules` for a project with this manifest.
    fn packed(project: &Path, mut manifest: Value) -> Vec<String> {
        manifest["name"] = json!("fx");
        write(&project.join("package.json"), &manifest.to_string());
        let manifest = serde_json::from_value(manifest).unwrap();
        let bundled = bundled_packages(project, &manifest, Purpose::Publish).unwrap();
        collect_files(project, &manifest, Purpose::Publish, &bundled)
            .unwrap()
            .into_keys()
            .filter_map(|rel| Some(rel.strip_prefix("node_modules/")?.to_string()))
            .collect()
    }

    /// The same for packages that hold nothing but a manifest, given by their
    /// directory. `links` are symlinks, with the path each one has on disk.
    fn packed_from(
        manifest: Value,
        packages: &[(&str, Value)],
        links: &[(&str, &str)],
    ) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        for (package, manifest) in packages {
            let path = dir.path().join(package).join("package.json");
            write(&path, &manifest.to_string());
        }
        for (link, target) in links {
            let link = dir.path().join(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            aube_linker::create_dir_link(&dir.path().join(target), &link).unwrap();
        }
        packed(dir.path(), manifest)
            .into_iter()
            .map(|rel| rel.trim_end_matches("/package.json").to_string())
            .collect()
    }

    #[test]
    fn bundled_packages_come_with_what_they_depend_on() {
        let none = || json!({});
        let bundles_top =
            || json!({ "dependencies": { "top": "1" }, "bundleDependencies": ["top"] });
        let top = || {
            json!({
                "dependencies": { "leaf": "1" },
                "optionalDependencies": { "opt": "1", "not-installed": "1" },
                "peerDependencies": { "peer": "1" },
                "devDependencies": { "dev": "1" },
            })
        };
        let hoisted = [
            ("node_modules/top", top()),
            ("node_modules/leaf", none()),
            ("node_modules/opt", none()),
            ("node_modules/peer", none()),
            ("node_modules/dev", none()),
        ];
        assert_eq!(
            packed_from(bundles_top(), &hoisted, &[]),
            ["leaf", "opt", "top"]
        );

        let nested = [
            ("node_modules/top", top()),
            ("node_modules/top/node_modules/leaf", none()),
            ("node_modules/leaf", none()),
        ];
        assert_eq!(
            packed_from(bundles_top(), &nested, &[]),
            ["top/node_modules/leaf", "top"]
        );

        let cycle = [
            ("node_modules/a", json!({ "dependencies": { "@s/b": "1" } })),
            ("node_modules/@s/b", json!({ "dependencies": { "a": "1" } })),
        ];
        let all = json!({ "dependencies": { "a": "1" }, "bundleDependencies": true });
        assert_eq!(packed_from(all, &cycle, &[]), ["@s/b", "a"]);
        let none_of_them = json!({ "dependencies": { "a": "1" }, "bundleDependencies": false });
        assert_eq!(packed_from(none_of_them, &cycle, &[]), [""; 0]);
    }

    /// An isolated `node_modules` has a package's dependencies beside it. In
    /// the tarball each has to be where the package that needs it finds it.
    #[test]
    fn an_isolated_layout_is_packed_as_node_resolves_it() {
        const TOP: &str = "node_modules/.store/top@1/node_modules/top";
        const LEAF: &str = "node_modules/.store/leaf@1/node_modules/leaf";
        const OTHER_LEAF: &str = "node_modules/.store/leaf@2/node_modules/leaf";
        let packages = [
            (TOP, json!({ "dependencies": { "leaf": "1" } })),
            (LEAF, json!({})),
            (OTHER_LEAF, json!({})),
        ];
        let links = [
            ("node_modules/top", TOP),
            ("node_modules/.store/top@1/node_modules/leaf", LEAF),
            ("node_modules/leaf", OTHER_LEAF),
        ];
        let manifest = |dependencies: Value, bundled: Value| json!({ "dependencies": dependencies, "bundleDependencies": bundled });

        let only_top = manifest(json!({ "top": "1" }), json!(["top"]));
        assert_eq!(
            packed_from(only_top.clone(), &packages, &links[..2]),
            ["leaf", "top"]
        );

        // The project's own `leaf` is another one, whether or not it is packed.
        let both = json!({ "top": "1", "leaf": "2" });
        let one_bundled = manifest(both.clone(), json!(["top"]));
        assert_eq!(
            packed_from(one_bundled, &packages, &links),
            ["top/node_modules/leaf", "top"]
        );
        let mut peer = only_top;
        peer["peerDependencies"] = json!({ "leaf": "2" });
        assert_eq!(
            packed_from(peer, &packages, &links[..2]),
            ["top/node_modules/leaf", "top"]
        );
        let both_bundled = manifest(both, json!(["top", "leaf"]));
        assert_eq!(
            packed_from(both_bundled, &packages, &links),
            ["leaf", "top/node_modules/leaf", "top"]
        );
    }

    #[test]
    fn the_files_field_does_not_change_what_is_bundled() {
        let installed = [
            ("node_modules/dep", json!({})),
            ("node_modules/other", json!({})),
        ];
        for files in [
            json!(["index.js"]),
            json!(["*", "!node_modules"]),
            json!(["node_modules/other"]),
        ] {
            let manifest = json!({ "files": files, "bundleDependencies": ["dep"] });
            assert_eq!(packed_from(manifest, &installed, &[]), ["dep"], "{files}");
        }
    }

    #[test]
    fn an_installed_package_is_packed_as_it_was_published() {
        let dir = tempfile::tempdir().unwrap();
        for file in [
            ".env",
            ".npmignore",
            ".npmrc",
            "README.md",
            "cert.pem",
            "lib/a.js",
            "lib/a.js.orig",
            "lib/package-lock.json",
            "main.js",
            "node_modules/undeclared/package.json",
            "package-lock.json",
        ] {
            write(&dir.path().join("node_modules/dep").join(file), "lib\n");
        }
        let packed = |manifest: Value| {
            let path = dir.path().join("node_modules/dep/package.json");
            write(&path, &manifest.to_string());
            packed(dir.path(), json!({ "bundledDependencies": ["dep"] }))
                .into_iter()
                .map(|rel| rel.trim_start_matches("dep/").to_string())
                .collect::<Vec<_>>()
        };
        let own = [
            "lib/a.js",
            "lib/package-lock.json",
            "main.js",
            "package.json",
        ];
        assert_eq!(
            packed(json!({})),
            [&[".env", ".npmignore", "README.md", "cert.pem"][..], &own].concat()
        );
        assert_eq!(
            packed(json!({ "files": ["lib"], "main": "main.js" })),
            [&["README.md"][..], &own].concat()
        );
    }

    /// A workspace member is linked from its source, so it is packed by the
    /// rules it would be published by.
    #[test]
    fn a_workspace_member_is_packed_as_it_would_be_published() {
        let dir = tempfile::tempdir().unwrap();
        let (app, ui) = (
            dir.path().join("packages/app"),
            dir.path().join("packages/ui"),
        );
        write(
            &dir.path().join("package.json"),
            r#"{ "workspaces": ["packages/*"] }"#,
        );
        write(
            &ui.join("package.json"),
            r#"{ "dependencies": { "leaf": "1" } }"#,
        );
        write(&ui.join(".npmignore"), "test\n");
        write(&ui.join("index.js"), "");
        write(&ui.join("test/index.js"), "");
        write(&ui.join(".env"), "");
        write(&dir.path().join("node_modules/leaf/package.json"), "{}");
        std::fs::create_dir_all(app.join("node_modules")).unwrap();
        aube_linker::create_dir_link(&ui, &app.join("node_modules/ui")).unwrap();
        assert_eq!(
            packed(&app, json!({ "bundleDependencies": ["ui"] })),
            ["leaf/package.json", "ui/index.js", "ui/package.json"]
        );
    }

    #[test]
    fn a_name_that_leads_out_of_the_workspace_is_not_packed() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        for package in ["outside", "node_modules/above", "project/node_modules/in"] {
            write(&dir.path().join(package).join("package.json"), "{}");
        }
        aube_linker::create_dir_link(
            &dir.path().join("outside"),
            &project.join("node_modules/linked"),
        )
        .unwrap();
        let names = json!(["linked", "above", "../../outside", "in/../in", "", "in"]);
        assert_eq!(
            packed(&project, json!({ "bundleDependencies": names })),
            ["in/package.json"]
        );
    }
}
