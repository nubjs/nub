//! Workspace-level configuration (`pnpm-workspace.yaml` /
//! `aube-workspace.yaml`) read + write.
//!
//! Split into six submodules:
//! - [`config`] — typed `WorkspaceConfig`, parsing, in-memory caches,
//!   and the `config_write_target` rule.
//! - `document` — pnpm 12's shapes and included files, as those settings.
//! - [`members`] — which projects a workspace is made of, by its patterns.
//! - [`edits`] — generic yaml/json edit helpers shared by every
//!   workspace-level mutation.
//! - [`mutations`] — the domain-specific mutations: `allowBuilds`
//!   and `patchedDependencies`.
//! - `yaml_render` — how settings are written as YAML.
//! - `yaml_patch` — optional comment-preserving edits of an existing file.
//!   Enabled by the `workspace-yaml-preserve` feature.
//!
//! The submodules are private; the public API is re-exported from
//! this module so callers continue to use `aube_manifest::workspace::X`.

use aube_util::WorkspaceMembership;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod config;
mod document;
mod edits;
mod members;
mod mutations;
#[cfg(feature = "workspace-yaml-preserve")]
mod yaml_patch;
mod yaml_render;

pub use config::{
    ConfigWriteTarget, JailBuildPermission, SupportedArchitectures, WorkspaceConfig,
    config_write_target, included_files, load_both, load_key, load_raw, load_raw_by_origin,
    read_workspace_yaml, script_shell_in, workspace_yaml_existing, workspace_yaml_names,
    workspace_yaml_target, yaml_setting_counts,
};
pub use document::unenforced_settings;
pub use edits::{
    add_overrides, edit_setting_map, edit_workspace_yaml, extend_manifest_map, extend_pnpm_setting,
    read_workspace_yaml_string_list, remove_map_entry, remove_setting_entry,
    set_workspace_yaml_string_list, upsert_map_entry, workspace_yaml_submap,
};
pub use members::{
    MemberPattern, matches_member_patterns, member_patterns, relative_key, workspace_patterns,
    yarn_1_patterns,
};
pub use mutations::{
    ALLOW_BUILDS_REVIEW_PLACEHOLDER, add_to_allow_builds, remove_workspace_patched_dependency,
    set_allow_builds, upsert_workspace_patched_dependency,
};

/// What makes a directory a workspace's root, and which projects below it are the
/// workspace's, for the package manager being mirrored.
// @lat: [[research/unlisted-projects#Projects a workspace doesn't list#What Nub does]]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceRule {
    /// Whether a `pnpm-workspace.yaml` is one, as [`workspace_yaml_names`] has it.
    pub pnpm_yaml: bool,
    /// Whether a pattern that starts with `!` takes projects out. Yarn 1 ignores it.
    pub exclusions: bool,
    pub membership: WorkspaceMembership,
}

impl WorkspaceRule {
    /// The one the engine context holds.
    pub fn current() -> Self {
        let context = aube_util::engine_context();
        Self {
            pnpm_yaml: context.read_branded_pnpm_config || context.pnpm_yaml_marks_workspaces,
            exclusions: !context.yarn_is_classic,
            membership: context.workspace_membership,
        }
    }

    /// [`Self::current`] for what a yaml holds, which only a pnpm project reads.
    fn reading() -> Self {
        Self {
            pnpm_yaml: aube_util::engine_context().read_branded_pnpm_config,
            ..Self::current()
        }
    }

    /// The root of the workspace the project around `start` belongs to: `start` or an
    /// ancestor holding a workspace yaml, or a `package.json` with a `workspaces` field
    /// (npm / yarn / bun). Uncached.
    ///
    /// The project is the nearest `package.json`. One that a workspace doesn't list may
    /// be none of its projects ([`WorkspaceMembership`]). A directory without a project
    /// of its own is the workspace's.
    ///
    /// Any workspace yaml is a hard boundary, matching pnpm: a file with no
    /// `packages:` list configures a single-package workspace rather than meaning
    /// "keep walking to an enclosing one". The walk is bounded by
    /// [`aube_util::path::project_ancestors`].
    ///
    /// Yarn 2 takes a workspace that another one lists as a part of that one, down to
    /// what it lists itself, unless a `yarn.lock` makes it a project of its own.
    pub fn find_workspace_root(self, start: &Path) -> Option<PathBuf> {
        let root = self.find_root(start, |dir| self.is_root(dir));
        if self.membership != WorkspaceMembership::ListedInTurn {
            return root;
        }
        let around = |root: &PathBuf| {
            let is_part = !root.join("yarn.lock").is_file();
            let is_root = |dir: &Path| dir != root && self.is_root(dir);
            is_part.then(|| self.find_root(root, is_root)).flatten()
        };
        std::iter::successors(root, around).last()
    }

    /// The directory an install run from `start` acts on: the workspace's root, else the
    /// nearest `package.json`. The order matters for a workspace with a yaml and no
    /// `package.json`, below an unrelated project.
    pub fn find_install_root(self, start: &Path) -> Option<PathBuf> {
        self.find_workspace_root(start).or_else(|| {
            let mut above = aube_util::path::project_ancestors(start);
            let project = above.find(|dir| dir.join("package.json").is_file());
            project.map(Path::to_path_buf)
        })
    }

    /// The nearest workspace above `project`, a project that is none of its own: it
    /// installs by itself there, but not outside the workspace's safeguards.
    ///
    /// A yaml in `project` that names no other project makes no difference. pnpm keeps
    /// build approvals, patches and catalogs there, so the first one saved would lift
    /// everything the workspace asks for.
    pub fn enclosing_workspace(self, project: &Path) -> Option<PathBuf> {
        let alone = self.yaml_is_for_one_project(project);
        let is_root = |dir: &Path| self.is_root(dir) && !(alone && dir == project);
        if self.find_root(project, is_root).is_some() {
            return None;
        }
        let mut above = aube_util::path::project_ancestors(project).skip(1);
        above.find(|dir| self.is_root(dir)).map(Path::to_path_buf)
    }

    /// [`Self::enclosing_workspace`] and the ones around that, the nearest first.
    pub fn enclosing_workspaces(self, project: &Path) -> Vec<PathBuf> {
        let nearest = self.enclosing_workspace(project);
        std::iter::successors(nearest, |dir| self.enclosing_workspace(dir)).collect()
    }

    /// Whether `dir` has a workspace yaml that names no project but the one there.
    fn yaml_is_for_one_project(self, dir: &Path) -> bool {
        self.yaml(dir).is_some_and(|yaml| {
            config::packages_in(dir, yaml)
                .is_ok_and(|listed| listed.iter().all(|it| matches!(it.as_str(), "." | "./")))
        })
    }

    /// Whether every project is one by itself, the workspace's root included.
    fn is_ignored(self) -> bool {
        self.membership == WorkspaceMembership::NoProject
    }

    fn is_root(self, dir: &Path) -> bool {
        let manifest = dir.join("package.json");
        self.yaml(dir).is_some() || (manifest.is_file() && package_json_has_workspaces(&manifest))
    }

    fn yaml(self, dir: &Path) -> Option<PathBuf> {
        config::yaml_in(dir, self.pnpm_yaml)
    }

    fn find_root(self, start: &Path, is_root: impl Fn(&Path) -> bool) -> Option<PathBuf> {
        use WorkspaceMembership::{EveryProject, ListedByAny, ListedInTurn};
        if self.is_ignored() {
            return None;
        }
        let mut project: Option<&Path> = None;
        for dir in aube_util::path::project_ancestors(start) {
            if is_root(dir) {
                // pnpm knows a workspace by its yaml alone, so there "every project" is
                // every one below that file.
                let by_yaml = self.yaml(dir).is_some();
                let belongs = (by_yaml && self.membership == EveryProject)
                    || project.is_none_or(|project| self.lists_project(dir, project));
                if belongs {
                    return Some(dir.to_path_buf());
                }
                let goes_on = matches!(self.membership, ListedByAny | ListedInTurn);
                if by_yaml || !goes_on {
                    return None;
                }
            }
            if project.is_none() && dir.join("package.json").is_file() {
                project = Some(dir);
            }
        }
        None
    }
}

/// [`WorkspaceRule::find_workspace_root`] by the engine context's rule.
pub fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    WorkspaceRule::current().find_workspace_root(start)
}

/// [`find_workspace_root`] by the workspace yaml alone, for what only that file
/// holds (catalogs, settings).
pub fn find_workspace_yaml_root(start: &Path) -> Option<PathBuf> {
    let rule = WorkspaceRule::reading();
    rule.find_root(start, |dir| rule.yaml(dir).is_some())
}

/// [`WorkspaceRule::enclosing_workspace`] by the engine context's rule.
pub fn enclosing_workspace(project: &Path) -> Option<PathBuf> {
    WorkspaceRule::current().enclosing_workspace(project)
}

/// [`WorkspaceRule::enclosing_workspaces`] by the engine context's rule.
pub fn enclosing_workspaces(project: &Path) -> Vec<PathBuf> {
    WorkspaceRule::current().enclosing_workspaces(project)
}

/// The catalogs Yarn 4.10 and later keep in `.yarnrc.yml`, in pnpm's shape.
#[derive(Debug, Default, serde::Deserialize)]
pub struct YarnCatalogs {
    #[serde(default)]
    pub catalog: BTreeMap<String, String>,
    #[serde(default)]
    pub catalogs: BTreeMap<String, BTreeMap<String, String>>,
}

impl YarnCatalogs {
    /// What the `.yarnrc.yml` in `dir` holds. A missing or unreadable one holds
    /// none: the rest of the file is Yarn's own.
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(".yarnrc.yml"))
            .ok()
            .and_then(|content| yaml_serde::from_str(&content).ok())
            .unwrap_or_default()
    }

    /// The entries of each catalog, `catalog` as `default`.
    pub fn by_name(self) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut catalogs = self.catalogs;
        if !self.catalog.is_empty() {
            let default = catalogs.entry("default".to_string()).or_default();
            default.extend(self.catalog);
        }
        catalogs
    }

    /// The range a `catalog:` spec names for `package`, as Yarn reads it: `catalog`
    /// and `catalogs.default` are two catalogs.
    pub fn range(&self, spec: &str, package: &str) -> Option<&String> {
        match spec.strip_prefix("catalog:")? {
            "" => self.catalog.get(package),
            name => self.catalogs.get(name)?.get(package),
        }
    }

    /// Each package that `catalog` and `catalogs.default` give different ranges,
    /// with both. Nub, pnpm and Bun have one catalog of the two, so only a Yarn
    /// project can hold it.
    pub fn split_defaults(&self) -> impl Iterator<Item = (&String, &String, &String)> {
        let named = self.catalogs.get("default").into_iter().flatten();
        named.filter_map(|(package, named)| {
            let default = self.catalog.get(package).filter(|range| *range != named)?;
            Some((package, default, named))
        })
    }

    /// Why no other package manager can take these catalogs, when none can.
    pub fn split_default_error(&self) -> Option<String> {
        let (package, default, named) = self.split_defaults().next()?;
        Some(format!(
            ".yarnrc.yml gives {package} two ranges, {default} in `catalog` and {named} in `catalogs.default`, which only Yarn keeps apart. Rename `default` under `catalogs`, and `catalog:default` where package.json files use it."
        ))
    }
}

/// Shape-only check for a `package.json`'s `workspaces` field, skipping the
/// full `PackageJson` parse for every ancestor in the walk. An object without
/// `packages` (a Yarn 1 member setting only `nohoist`) names no workspace, and
/// Yarn 1 walks on past it to the root (`findWorkspaceRoot`).
fn package_json_has_workspaces(path: &Path) -> bool {
    #[derive(serde::Deserialize)]
    struct ShapeOnly {
        #[serde(default)]
        workspaces: Option<serde_json::Value>,
    }
    aube_util::package_json::load::<ShapeOnly>(path).is_ok_and(|s| match s.workspaces {
        Some(serde_json::Value::Object(ws)) => ws.contains_key("packages"),
        Some(serde_json::Value::Null) | None => false,
        Some(_) => true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Yarn 1 member may set only `nohoist` in `workspaces` (cypress's
    /// packages/eslint-config). It parses, names no packages, writes back as
    /// it was, and is no workspace root: the walk goes on to the real one. An
    /// object naming none of the known keys still fails.
    #[test]
    fn a_nohoist_only_member_parses_and_is_not_a_root() {
        let root = tempfile::tempdir().unwrap();
        let member = root.path().join("packages/eslint-config");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{"private":true,"workspaces":{"packages":["packages/*"]}}"#,
        )
        .unwrap();
        std::fs::write(
            member.join("package.json"),
            r#"{"name":"m","workspaces":{"nohoist":["x","x/**"]}}"#,
        )
        .unwrap();
        let workspaces = crate::PackageJson::from_path(&member.join("package.json"))
            .unwrap()
            .workspaces
            .unwrap();
        assert!(workspaces.patterns().is_empty());
        assert_eq!(
            serde_json::to_value(&workspaces).unwrap(),
            serde_json::json!({ "nohoist": ["x", "x/**"] })
        );
        assert_eq!(
            find_workspace_root(&member),
            Some(root.path().to_path_buf())
        );

        let typo = root.path().join("typo");
        std::fs::create_dir_all(&typo).unwrap();
        std::fs::write(
            typo.join("package.json"),
            r#"{"name":"t","workspaces":{"pacakges":["a"]}}"#,
        )
        .unwrap();
        assert!(crate::PackageJson::from_path(&typo.join("package.json")).is_err());
    }

    /// Each row is what the package managers with that rule do, run in that folder:
    /// the one their install acts on, and the workspace around it when it is another.
    #[test]
    fn a_workspace_holds_the_projects_it_lists() {
        use WorkspaceMembership::*;
        let write = |root: &Path, files: &[(&str, &str)]| {
            for (path, text) in files {
                let path = root.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
        };
        let by_manifest = tempfile::tempdir().unwrap();
        let by_yaml = tempfile::tempdir().unwrap();
        for root in [&by_manifest, &by_yaml] {
            write(
                root.path(),
                &[
                    ("packages/a/package.json", "{}"),
                    ("packages/a/demo/package.json", "{}"),
                    ("tools/x/package.json", "{}"),
                    ("tools/x/src/index.js", ""),
                    ("docs/index.md", ""),
                    ("node_modules/dep/package.json", "{}"),
                    ("group/m/package.json", r#"{"workspaces":["libs/*"]}"#),
                    ("group/m/app/package.json", "{}"),
                    ("group/m/other/package.json", "{}"),
                ],
            );
        }
        let workspaces = r#"["packages/*","group/*","group/*/app"]"#;
        write(
            by_manifest.path(),
            &[("package.json", &format!(r#"{{"workspaces":{workspaces}}}"#))],
        );
        write(
            by_yaml.path(),
            &[
                ("package.json", "{}"),
                ("pnpm-workspace.yaml", &format!("packages: {workspaces}\n")),
            ],
        );
        let nested = "group/m";
        for (start, listed_by_nearest, listed_by_any) in [
            ("", ("", None), ("", None)),
            ("docs", ("", None), ("", None)),
            ("packages/a", ("", None), ("", None)),
            (
                "packages/a/demo",
                ("packages/a/demo", Some("")),
                ("packages/a/demo", Some("")),
            ),
            ("tools/x", ("tools/x", Some("")), ("tools/x", Some(""))),
            ("tools/x/src", ("tools/x", Some("")), ("tools/x", Some(""))),
            (
                "node_modules/dep",
                ("node_modules/dep", Some("")),
                ("node_modules/dep", Some("")),
            ),
            (nested, (nested, None), (nested, None)),
            ("group/m/app", ("group/m/app", Some(nested)), ("", None)),
            (
                "group/m/other",
                ("group/m/other", Some(nested)),
                ("group/m/other", Some(nested)),
            ),
        ] {
            let check = |root: &Path, membership, (project, around): (&str, Option<&str>)| {
                let rule = WorkspaceRule {
                    pnpm_yaml: true,
                    exclusions: true,
                    membership,
                };
                let what = format!("{membership:?} in {start:?}");
                let acted_on = rule.find_install_root(&root.join(start)).unwrap();
                assert_eq!(acted_on, root.join(project), "{what}");
                let enclosing = rule.enclosing_workspace(&acted_on);
                assert_eq!(enclosing, around.map(|dir| root.join(dir)), "{what}");
            };
            check(by_manifest.path(), ListedByNearest, listed_by_nearest);
            check(by_manifest.path(), ListedByAny, listed_by_any);
            let in_turn = match start == nested {
                true => ("", None),
                false => listed_by_any,
            };
            check(by_manifest.path(), ListedInTurn, in_turn);
            let alone = match start {
                "packages/a" | "group/m" => (start, Some("")),
                _ => listed_by_nearest,
            };
            check(by_manifest.path(), NoProject, alone);
            // pnpm knows no workspace but a yaml's, so before it looked at the list it
            // took in what lies below that file, and nothing below another root.
            check(by_manifest.path(), EveryProject, listed_by_nearest);
            let nearest = if start.starts_with(nested) {
                nested
            } else {
                ""
            };
            if start != "group/m/app" && start != "group/m/other" {
                check(by_yaml.path(), EveryProject, (nearest, None));
            }
        }

        let nested = by_manifest.path().join(nested);
        std::fs::write(nested.join("yarn.lock"), "").unwrap();
        let rule = WorkspaceRule {
            pnpm_yaml: false,
            exclusions: true,
            membership: ListedInTurn,
        };
        assert_eq!(rule.find_install_root(&nested), Some(nested));
    }

    /// pnpm makes a yaml in the project to save a build approval, a patch or a catalog.
    #[test]
    fn a_yaml_for_one_project_lifts_no_safeguard() {
        use WorkspaceMembership::*;
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for (path, text) in [
            ("package.json", "{}"),
            ("pnpm-workspace.yaml", "packages: [packages/*]\n"),
            ("alone/package.json", "{}"),
            ("alone/pnpm-workspace.yaml", "allowBuilds: { a: true }\n"),
            ("alone/below/package.json", "{}"),
            ("whole/package.json", "{}"),
            ("whole/pnpm-workspace.yaml", "packages: [libs/*]\n"),
            ("whole/below/package.json", "{}"),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        for (membership, project, around) in [
            (ListedByNearest, "alone", &[""][..]),
            (ListedByNearest, "alone/below", &["alone", ""]),
            (ListedByNearest, "whole", &[]),
            (ListedByNearest, "whole/below", &["whole"]),
            // Without a yaml of its own it would be the workspace's.
            (EveryProject, "alone", &[]),
            (NoProject, "whole", &[""]),
        ] {
            let rule = WorkspaceRule {
                pnpm_yaml: true,
                exclusions: true,
                membership,
            };
            let project = root.join(project);
            let what = format!("{membership:?} in {}", project.display());
            assert_eq!(
                rule.find_install_root(&project),
                Some(project.clone()),
                "{what}"
            );
            let around: Vec<_> = around.iter().map(|dir| root.join(dir)).collect();
            assert_eq!(rule.enclosing_workspaces(&project), around, "{what}");
        }
    }

    #[test]
    fn test_empty_config() {
        let config: WorkspaceConfig = yaml_serde::from_str("{}").unwrap();
        assert!(config.packages.is_empty());
        assert!(config.enable_global_virtual_store.is_none());
    }

    #[test]
    fn test_packages_only() {
        let yaml = r#"
packages:
  - 'packages/*'
  - 'apps/*'
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(config.packages, vec!["packages/*", "apps/*"]);
    }

    #[test]
    fn test_settings() {
        let yaml = r#"
packages:
  - 'packages/*'
enableGlobalVirtualStore: true
shamefullyHoist: false
packageImportMethod: hardlink
storeDir: /tmp/my-store
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(config.packages, vec!["packages/*"]);
        assert_eq!(config.enable_global_virtual_store, Some(true));
        assert_eq!(config.shamefully_hoist, Some(false));
        assert_eq!(config.package_import_method, Some("hardlink".to_string()));
        assert_eq!(config.store_dir, Some("/tmp/my-store".to_string()));
    }

    #[test]
    fn test_link_workspace_packages_deep() {
        let yaml = r#"
packages:
  - 'packages/*'
linkWorkspacePackages: deep
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(
            config
                .link_workspace_packages
                .as_ref()
                .and_then(yaml_serde::Value::as_str),
            Some("deep")
        );
    }

    #[test]
    fn test_catalog() {
        let yaml = r#"
catalog:
  chalk: ^4.1.2
  lodash: ^4.17.21
catalogs:
  react16:
    react: ^16.7.0
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(config.catalog.get("chalk").unwrap(), "^4.1.2");
        assert_eq!(
            config
                .catalogs
                .get("react16")
                .unwrap()
                .get("react")
                .unwrap(),
            "^16.7.0"
        );
    }

    #[test]
    fn test_overrides() {
        let yaml = r#"
overrides:
  foo: 1.0.0
  bar: npm:baz@^2
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(config.overrides.get("foo").unwrap(), "1.0.0");
        assert_eq!(config.overrides.get("bar").unwrap(), "npm:baz@^2");
    }

    #[test]
    fn test_supported_architectures() {
        let yaml = r#"
supportedArchitectures:
  os: ["current", "linux"]
  cpu: ["current", "x64"]
  libc: ["glibc"]
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        let sa = config.supported_architectures.as_ref().unwrap();
        assert_eq!(sa.os, vec!["current", "linux"]);
        assert_eq!(sa.cpu, vec!["current", "x64"]);
        assert_eq!(sa.libc, vec!["glibc"]);
        assert!(!sa.is_empty());
    }

    #[test]
    fn test_ignored_optional_dependencies() {
        let yaml = r#"
ignoredOptionalDependencies:
  - fsevents
  - dtrace-provider
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(
            config.ignored_optional_dependencies,
            vec!["fsevents", "dtrace-provider"]
        );
    }

    #[test]
    fn test_patched_dependencies() {
        // pnpm v10 lets users declare patches in pnpm-workspace.yaml so
        // they can annotate each patch with YAML comments explaining
        // WHY the patch exists — something package.json's JSON syntax
        // can't host. Parse shape matches `pnpm.patchedDependencies`.
        let yaml = r#"
patchedDependencies:
  "is-positive@3.1.0": patches/is-positive@3.1.0.patch
  "@scope/pkg@1.0.0": patches/scope-pkg.patch
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(
            config
                .patched_dependencies
                .get("is-positive@3.1.0")
                .unwrap(),
            "patches/is-positive@3.1.0.patch"
        );
        assert_eq!(
            config.patched_dependencies.get("@scope/pkg@1.0.0").unwrap(),
            "patches/scope-pkg.patch"
        );
    }

    #[test]
    fn test_load_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = WorkspaceConfig::load(dir.path()).unwrap();
        assert!(config.packages.is_empty());
    }

    #[test]
    fn test_load_from_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'src/*'\nenableGlobalVirtualStore: false\n",
        )
        .unwrap();
        let config = WorkspaceConfig::load(dir.path()).unwrap();
        assert_eq!(config.packages, vec!["src/*"]);
        assert_eq!(config.enable_global_virtual_store, Some(false));
    }

    #[test]
    fn aube_workspace_preferred_over_pnpm_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("aube-workspace.yaml"),
            "packages:\n  - 'aube/*'\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'pnpm/*'\n",
        )
        .unwrap();
        let config = WorkspaceConfig::load(dir.path()).unwrap();
        assert_eq!(config.packages, vec!["aube/*"]);
    }

    #[test]
    fn add_to_allow_builds_writes_to_package_json_when_no_yaml() {
        // No yaml on disk, no `pnpm` namespace in package.json: the
        // setting lands under `aube.allowBuilds` per the shared
        // `config_write_target` rule. Tests for the existing-yaml
        // branch live in `add_to_allow_builds_writes_to_existing_pnpm_workspace`
        // and `add_to_allow_builds_writes_to_aube_file_when_present`.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"solo","version":"0.0.0"}"#,
        )
        .unwrap();
        let path =
            add_to_allow_builds(dir.path(), &["esbuild".to_string(), "sharp".to_string()]).unwrap();
        assert_eq!(path, dir.path().join("package.json"));
        let raw = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["aube"]["allowBuilds"]["esbuild"], true);
        assert_eq!(parsed["aube"]["allowBuilds"]["sharp"], true);
        // Existing manifest keys are preserved.
        assert_eq!(parsed["name"], "solo");
        // No yaml file should have been created.
        assert!(!dir.path().join("aube-workspace.yaml").exists());
        assert!(!dir.path().join("pnpm-workspace.yaml").exists());
    }

    #[test]
    fn add_to_allow_builds_writes_to_existing_pnpm_workspace() {
        // Pin the backward-compat behavior: a project that
        // already ships `pnpm-workspace.yaml` (e.g. migrated
        // from pnpm) keeps mutating the existing file in
        // place rather than spawning a parallel
        // `aube-workspace.yaml`. Without this, an `aube
        // approve-builds` run would silently fork the config
        // into two files.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"solo","version":"0.0.0"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'pnpm/*'\n",
        )
        .unwrap();
        let path = add_to_allow_builds(dir.path(), &["esbuild".to_string()]).unwrap();
        assert_eq!(path, dir.path().join("pnpm-workspace.yaml"));
        assert!(!dir.path().join("aube-workspace.yaml").exists());
    }

    #[test]
    fn add_to_allow_builds_flips_existing_workspace_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "allowBuilds:\n  esbuild: false\n",
        )
        .unwrap();
        add_to_allow_builds(dir.path(), &["sharp".to_string(), "esbuild".to_string()]).unwrap();
        let config = WorkspaceConfig::load(dir.path()).unwrap();
        assert!(matches!(
            config.allow_builds.get("esbuild"),
            Some(yaml_serde::Value::Bool(true))
        ));
        assert!(matches!(
            config.allow_builds.get("sharp"),
            Some(yaml_serde::Value::Bool(true))
        ));
    }

    #[test]
    fn allow_builds_raw_round_trips_review_placeholder_from_yaml() {
        // Regression: `yaml_serde::to_string(Value::String(...))` wraps
        // the payload (quotes if needed, trailing newline, etc.). If
        // `allow_builds_raw` re-rendered yaml strings, the round-trip
        // would mutate the canonical placeholder string and the read
        // side wouldn't recognize it — every install would emit a
        // spurious `UnsupportedValue` warning.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            format!("allowBuilds:\n  esbuild: \"{ALLOW_BUILDS_REVIEW_PLACEHOLDER}\"\n"),
        )
        .unwrap();
        let config = WorkspaceConfig::load(dir.path()).unwrap();
        let raw = config.allow_builds_raw();
        assert_eq!(
            raw.get("esbuild"),
            Some(&crate::AllowBuildRaw::Other(
                ALLOW_BUILDS_REVIEW_PLACEHOLDER.to_string()
            ))
        );
    }

    #[test]
    fn add_to_allow_builds_appends_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\nallowBuilds:\n  esbuild: true\n",
        )
        .unwrap();
        add_to_allow_builds(dir.path(), &["sharp".to_string(), "esbuild".to_string()]).unwrap();
        let config = WorkspaceConfig::load(dir.path()).unwrap();
        assert_eq!(config.packages, vec!["packages/*"]);
        assert!(matches!(
            config.allow_builds.get("esbuild"),
            Some(yaml_serde::Value::Bool(true))
        ));
        assert!(matches!(
            config.allow_builds.get("sharp"),
            Some(yaml_serde::Value::Bool(true))
        ));
        let on_disk = std::fs::read_to_string(dir.path().join("pnpm-workspace.yaml")).unwrap();
        assert!(on_disk.contains("\n  esbuild: true"), "got:\n{on_disk}");
        assert!(on_disk.contains("\n  sharp: true"), "got:\n{on_disk}");
    }

    #[test]
    fn add_to_allow_builds_writes_to_aube_file_when_present() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("aube-workspace.yaml"),
            "packages:\n  - 'a/*'\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'p/*'\n",
        )
        .unwrap();
        let path = add_to_allow_builds(dir.path(), &["esbuild".to_string()]).unwrap();
        assert_eq!(path, dir.path().join("aube-workspace.yaml"));
        let pnpm = std::fs::read_to_string(dir.path().join("pnpm-workspace.yaml")).unwrap();
        assert!(!pnpm.contains("allowBuilds"));
    }

    #[test]
    fn pnpm_workspace_used_when_aube_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'pnpm/*'\n",
        )
        .unwrap();
        let config = WorkspaceConfig::load(dir.path()).unwrap();
        assert_eq!(config.packages, vec!["pnpm/*"]);
    }

    #[test]
    fn test_unknown_fields_captured() {
        let yaml = r#"
someNewField: true
anotherSetting: value
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert!(config.extra.contains_key("someNewField"));
    }

    #[test]
    fn update_config_deserializes_ignore_dependencies() {
        let yaml = r#"
updateConfig:
  ignoreDependencies:
    - is-odd
"#;
        let config: WorkspaceConfig = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(
            config
                .update_config
                .as_ref()
                .map(|u| u.ignore_dependencies.as_slice()),
            Some(["is-odd".to_string()].as_slice())
        );
    }

    #[test]
    fn upsert_workspace_patched_dependency_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        upsert_workspace_patched_dependency(
            &path,
            "is-positive@3.1.0",
            "patches/is-positive@3.1.0.patch",
        )
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("patchedDependencies:"));
        assert!(written.contains("is-positive@3.1.0"));
        assert!(written.contains("patches/is-positive@3.1.0.patch"));
    }

    #[test]
    fn upsert_workspace_patched_dependency_preserves_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(&path, "packages:\n  - 'pkgs/*'\noverrides:\n  foo: 1.0.0\n").unwrap();
        upsert_workspace_patched_dependency(&path, "bar@2.0.0", "patches/bar@2.0.0.patch").unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("packages:"));
        assert!(written.contains("- 'pkgs/*'") || written.contains("- pkgs/*"));
        assert!(written.contains("overrides:"));
        assert!(written.contains("foo:"));
        assert!(written.contains("patchedDependencies:"));
        assert!(written.contains("bar@2.0.0"));
    }

    #[test]
    fn remove_workspace_patched_dependency_drops_empty_map() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(
            &path,
            "patchedDependencies:\n  \"a@1.0.0\": patches/a@1.0.0.patch\n",
        )
        .unwrap();
        let removed = remove_workspace_patched_dependency(&path, "a@1.0.0").unwrap();
        assert!(removed);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("patchedDependencies"));
    }

    #[test]
    fn remove_workspace_patched_dependency_missing_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(
            &path,
            "patchedDependencies:\n  \"a@1.0.0\": patches/a@1.0.0.patch\n",
        )
        .unwrap();
        let removed = remove_workspace_patched_dependency(&path, "missing@9.9.9").unwrap();
        assert!(!removed);
    }

    #[test]
    fn remove_workspace_patched_dependency_does_not_rewrite_when_key_absent() {
        // yaml_serde's round-trip drops comments. `aube patch-remove`
        // calls remove on both the workspace yaml and package.json
        // regardless of where the patch lives, so a no-op remove must
        // not touch the file (and lose the user's comments).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "# top-level comment\npatchedDependencies:\n  # patch annotation\n  \"a@1.0.0\": patches/a@1.0.0.patch\n";
        std::fs::write(&path, original).unwrap();
        let removed = remove_workspace_patched_dependency(&path, "missing@9.9.9").unwrap();
        assert!(!removed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn upsert_workspace_patched_dependency_does_not_rewrite_when_value_unchanged() {
        // Same comment-preservation argument as the remove case: an
        // idempotent re-record after editing the patch file should not
        // strip yaml comments.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "# top-level comment\npatchedDependencies:\n  # patch annotation\n  \"a@1.0.0\": patches/a@1.0.0.patch\n";
        std::fs::write(&path, original).unwrap();
        upsert_workspace_patched_dependency(&path, "a@1.0.0", "patches/a@1.0.0.patch").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn add_to_allow_builds_does_not_rewrite_when_already_approved() {
        // Re-approving an already-approved name must leave the file
        // (and its yaml comments) untouched. `aube approve-builds` calls
        // into this path on every invocation, so steady-state runs must
        // not strip comments.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "# why we trust this build\nallowBuilds:\n  # esbuild ships native bindings\n  esbuild: true\n";
        std::fs::write(&path, original).unwrap();
        let written = add_to_allow_builds(dir.path(), &["esbuild".to_string()]).unwrap();
        assert_eq!(written, path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn edit_workspace_yaml_preserves_comments_on_no_op() {
        // Direct test of the shared helper: a closure that doesn't
        // mutate the parsed structure must leave the file byte-equal,
        // including comments yaml_serde would otherwise strip.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "# header comment\npackages:\n  # workspace globs\n  - 'pkgs/*'\n";
        std::fs::write(&path, original).unwrap();
        edit_workspace_yaml(&path, |_map| Ok(())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn edit_workspace_yaml_writes_when_structure_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(&path, "packages:\n  - 'pkgs/*'\n").unwrap();
        edit_workspace_yaml(&path, |map| {
            map.insert(
                yaml_serde::Value::String("foo".to_string()),
                yaml_serde::Value::String("bar".to_string()),
            );
            Ok(())
        })
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("foo: bar"));
    }

    #[test]
    fn edit_workspace_yaml_invalidates_loaded_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aube-workspace.yaml");
        std::fs::write(&path, "catalog:\n  is-odd: 0.1.2\n").unwrap();

        let before = WorkspaceConfig::load(dir.path()).unwrap();
        assert_eq!(
            before.catalog.get("is-odd").map(String::as_str),
            Some("0.1.2")
        );

        edit_workspace_yaml(&path, |map| {
            let catalog = map
                .get_mut(yaml_serde::Value::String("catalog".to_string()))
                .and_then(yaml_serde::Value::as_mapping_mut)
                .unwrap();
            catalog.insert(
                yaml_serde::Value::String("is-odd".to_string()),
                yaml_serde::Value::String("3.0.1".to_string()),
            );
            Ok(())
        })
        .unwrap();

        let after = WorkspaceConfig::load(dir.path()).unwrap();
        assert_eq!(
            after.catalog.get("is-odd").map(String::as_str),
            Some("3.0.1")
        );
    }

    #[test]
    fn a_workspace_yaml_written_after_a_lookup_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let packages = || {
            let typed = WorkspaceConfig::load(dir.path()).unwrap().packages;
            let key: Option<Vec<String>> = load_key(dir.path(), "packages").unwrap();
            assert_eq!(key.unwrap_or_default(), typed);
            typed
        };
        assert!(packages().is_empty());
        let path = dir.path().join("aube-workspace.yaml");
        std::fs::write(&path, "packages:\n  - a\n").unwrap();
        assert_eq!(packages(), ["a"]);
        std::fs::write(&path, "packages:\n  - a\n  - b\n").unwrap();
        assert_eq!(packages(), ["a", "b"]);
        std::fs::remove_file(&path).unwrap();
        assert!(packages().is_empty());
    }

    #[cfg(feature = "workspace-yaml-preserve")]
    #[test]
    fn edit_workspace_yaml_preserves_comments_around_unchanged_keys() {
        // The whole point of patching the source: a structural
        // change to one key must not strip comments attached to keys
        // the closure didn't touch. Without a comment-preserving
        // backend, the previous yaml_serde round-trip would erase
        // every `# ...` line on any non-no-op edit.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "\
# header explaining the workspace
packages:
  # globs we ship
  - 'pkgs/*'
allowBuilds:
  # esbuild ships native bindings
  esbuild: true
";
        std::fs::write(&path, original).unwrap();
        edit_workspace_yaml(&path, |map| {
            let allow_builds = workspace_yaml_submap(map, "allowBuilds", &path)?;
            allow_builds.insert(
                yaml_serde::Value::String("sharp".to_string()),
                yaml_serde::Value::Bool(true),
            );
            Ok(())
        })
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("# header explaining the workspace"),
            "header comment lost:\n{written}"
        );
        assert!(
            written.contains("# globs we ship"),
            "sequence comment lost:\n{written}"
        );
        assert!(
            written.contains("# esbuild ships native bindings"),
            "annotation comment lost:\n{written}"
        );
        assert!(
            written.contains("sharp: true"),
            "new entry not added:\n{written}"
        );
    }

    #[cfg(feature = "workspace-yaml-preserve")]
    #[test]
    fn upsert_workspace_patched_dependency_preserves_comments_on_real_change() {
        // patch-commit on a workspace yaml that already documents
        // existing patches with `# ...` annotations: the new entry
        // lands at the end and the original annotations stay put.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "\
patchedDependencies:
  # a is patched because of upstream bug #123
  \"a@1.0.0\": patches/a@1.0.0.patch
";
        std::fs::write(&path, original).unwrap();
        upsert_workspace_patched_dependency(&path, "b@2.0.0", "patches/b@2.0.0.patch").unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("# a is patched because of upstream bug #123"),
            "annotation comment lost:\n{written}"
        );
        assert!(written.contains("b@2.0.0"), "new entry missing:\n{written}");
    }

    #[test]
    fn add_to_allow_builds_merges_with_quoted_existing_key() {
        // Repro for a bats failure: the workspace yaml's existing
        // entry uses a quoted key (`"@pnpm.e2e/install-script-example"`).
        // Adding a new entry must produce a parse-able file regardless
        // of how the existing key was quoted.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "allowBuilds:\n  \"@pnpm.e2e/install-script-example\": true\n",
        )
        .unwrap();
        add_to_allow_builds(
            dir.path(),
            &["@pnpm.e2e/pre-and-postinstall-scripts-example".to_string()],
        )
        .unwrap();
        let written = std::fs::read_to_string(dir.path().join("pnpm-workspace.yaml")).unwrap();
        let _config: WorkspaceConfig = yaml_serde::from_str(&written)
            .unwrap_or_else(|e| panic!("written yaml fails to parse: {e}\n{written}"));
        assert!(
            written.contains("@pnpm.e2e/install-script-example"),
            "existing entry lost:\n{written}"
        );
        assert!(
            written.contains("@pnpm.e2e/pre-and-postinstall-scripts-example"),
            "new entry missing:\n{written}"
        );
    }

    #[test]
    fn upsert_workspace_patched_dependency_does_not_quote_unreserved_at_keys() {
        // Cursor bot follow-up: `b@2.0.0` and `is-positive@3.1.0` are
        // valid YAML plain scalars (the `@` is reserved only when it
        // *starts* a scalar). Earlier revisions of `scalar_key_str`
        // quoted them anyway, producing `"b@2.0.0": ...` style entries
        // that drifted from the rest of the file. Guard the unquoted
        // form on the wire.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        upsert_workspace_patched_dependency(&path, "b@2.0.0", "patches/b@2.0.0.patch").unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("\n  b@2.0.0: patches/b@2.0.0.patch"),
            "expected unquoted plain-scalar key:\n{written}"
        );
    }

    #[test]
    fn upsert_workspace_patched_dependency_quotes_leading_at_keys() {
        // The complement of the above: a key that *starts* with `@`
        // (scoped npm package) must be quoted — leading `@` is a YAML
        // reserved indicator and would otherwise produce a parse
        // error on read.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        upsert_workspace_patched_dependency(&path, "@scope/pkg@1.0.0", "patches/scope-pkg.patch")
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        // Round-trip through the typed parser as the soundness check.
        let parsed: WorkspaceConfig = yaml_serde::from_str(&written)
            .unwrap_or_else(|e| panic!("written yaml fails to parse: {e}\n{written}"));
        assert_eq!(
            parsed
                .patched_dependencies
                .get("@scope/pkg@1.0.0")
                .map(String::as_str),
            Some("patches/scope-pkg.patch"),
            "scoped key did not round-trip:\n{written}"
        );
    }

    #[test]
    fn edit_workspace_yaml_adds_nested_mapping_under_existing_parent() {
        // Same shape as the top-level case below, but the new
        // sub-mapping (`my-catalog`) lands under an *existing*
        // `catalogs:` block, one level deeper than its siblings.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(&path, "catalogs:\n  evens:\n    is-even: ^1.0.0\n").unwrap();
        edit_workspace_yaml(&path, |map| {
            let catalogs = workspace_yaml_submap(map, "catalogs", &path)?;
            let named = workspace_yaml_submap(catalogs, "my-catalog", &path)?;
            named.insert(
                yaml_serde::Value::String("is-even".to_string()),
                yaml_serde::Value::String("^1.0.0".to_string()),
            );
            Ok(())
        })
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let parsed: WorkspaceConfig = yaml_serde::from_str(&written).unwrap_or_else(|e| {
            panic!("written yaml fails to parse as WorkspaceConfig: {e}\n{written}")
        });
        assert_eq!(
            parsed
                .catalogs
                .get("evens")
                .and_then(|m| m.get("is-even"))
                .unwrap(),
            "^1.0.0"
        );
        assert_eq!(
            parsed
                .catalogs
                .get("my-catalog")
                .and_then(|m| m.get("is-even"))
                .unwrap(),
            "^1.0.0"
        );
    }

    #[test]
    fn edit_workspace_yaml_adds_nested_mapping_and_round_trips() {
        // Repro for a bats failure: `aube add --save-catalog-name=my-catalog`
        // against a workspace yaml that already declares the default
        // `catalog:` map should append a *new* `catalogs:` block whose
        // value is a nested mapping (catalogs.my-catalog.<pkg>: <range>).
        // The write must produce yaml that parses back as
        // `catalogs: { <name>: { <pkg>: <range> } }`, not as a string.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(&path, "catalog:\n  is-odd: ^3.0.1\n").unwrap();
        edit_workspace_yaml(&path, |map| {
            let catalogs = workspace_yaml_submap(map, "catalogs", &path)?;
            let named = workspace_yaml_submap(catalogs, "my-catalog", &path)?;
            named.insert(
                yaml_serde::Value::String("is-even".to_string()),
                yaml_serde::Value::String("^1.0.0".to_string()),
            );
            Ok(())
        })
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let parsed: WorkspaceConfig = yaml_serde::from_str(&written).unwrap_or_else(|e| {
            panic!("written yaml fails to parse as WorkspaceConfig: {e}\n{written}")
        });
        assert_eq!(parsed.catalog.get("is-odd").unwrap(), "^3.0.1");
        assert_eq!(
            parsed
                .catalogs
                .get("my-catalog")
                .and_then(|m| m.get("is-even"))
                .unwrap(),
            "^1.0.0"
        );
    }

    #[test]
    fn edit_workspace_yaml_adds_sequence_value_as_block_style() {
        // Greptile/cursor follow-up: `render_entry`'s catch-all arm
        // would inline a sequence value as `key: - a\n- b\n` when
        // run through the default scalar path. The new entry must
        // emit block-style so a re-parse round-trips through the
        // typed `packages` field on `WorkspaceConfig`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(&path, "shamefullyHoist: true\n").unwrap();
        edit_workspace_yaml(&path, |map| {
            let packages = vec![
                yaml_serde::Value::String("pkgs/*".to_string()),
                yaml_serde::Value::String("apps/*".to_string()),
            ];
            map.insert(
                yaml_serde::Value::String("packages".to_string()),
                yaml_serde::Value::Sequence(packages),
            );
            Ok(())
        })
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let parsed: WorkspaceConfig = yaml_serde::from_str(&written).unwrap_or_else(|e| {
            panic!("written yaml fails to parse as WorkspaceConfig: {e}\n{written}")
        });
        assert_eq!(parsed.packages, vec!["pkgs/*", "apps/*"]);
        assert_eq!(parsed.shamefully_hoist, Some(true));
    }

    #[test]
    fn edit_workspace_yaml_replaces_scalar_with_nested_mapping() {
        // Greptile follow-up: when a key changes from a scalar value
        // (or any non-mapping shape) to a non-empty sub-mapping, the
        // children go on lines of their own below the key.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(&path, "shamefullyHoist: true\nplaceholder: legacy\n").unwrap();
        edit_workspace_yaml(&path, |map| {
            let mut nested = yaml_serde::Mapping::new();
            nested.insert(
                yaml_serde::Value::String("react".to_string()),
                yaml_serde::Value::String("^18".to_string()),
            );
            map.insert(
                yaml_serde::Value::String("placeholder".to_string()),
                yaml_serde::Value::Mapping(nested),
            );
            Ok(())
        })
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let doc: yaml_serde::Value = yaml_serde::from_str(&written)
            .unwrap_or_else(|e| panic!("written yaml fails to parse: {e}\n{written}"));
        let placeholder = doc
            .as_mapping()
            .and_then(|m| m.get("placeholder"))
            .and_then(|v| v.as_mapping())
            .unwrap_or_else(|| panic!("placeholder did not round-trip as a mapping:\n{written}"));
        assert_eq!(
            placeholder.get("react").and_then(|v| v.as_str()),
            Some("^18"),
            "scalar -> mapping replacement lost child:\n{written}"
        );
    }

    #[cfg(feature = "workspace-yaml-preserve")]
    #[test]
    fn remove_workspace_patched_dependency_preserves_comments_on_real_remove() {
        // Removing one patch entry from a multi-entry list must keep
        // the surviving entries' annotation comments intact.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "\
patchedDependencies:
  # a is patched because of upstream bug #123
  \"a@1.0.0\": patches/a@1.0.0.patch
  # b is patched for a build issue
  \"b@2.0.0\": patches/b@2.0.0.patch
";
        std::fs::write(&path, original).unwrap();
        let removed = remove_workspace_patched_dependency(&path, "a@1.0.0").unwrap();
        assert!(removed);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("# b is patched for a build issue"),
            "surviving annotation lost:\n{written}"
        );
        assert!(
            !written.contains("a@1.0.0"),
            "removed entry still present:\n{written}"
        );
    }

    #[test]
    fn workspace_yaml_string_list_read_set_roundtrip_and_preserve() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(&path, "packages:\n  - 'src/*'\n").unwrap();

        // Absent key reads empty.
        assert!(read_workspace_yaml_string_list(&path, "minimumReleaseAgeExclude").is_empty());

        // Set creates the sequence key; read returns it; unrelated keys survive.
        set_workspace_yaml_string_list(
            &path,
            "minimumReleaseAgeExclude",
            &["caniuse-lite@1.0.0".to_string(), "vite@6.0.0".to_string()],
        )
        .unwrap();
        assert_eq!(
            read_workspace_yaml_string_list(&path, "minimumReleaseAgeExclude"),
            vec!["caniuse-lite@1.0.0", "vite@6.0.0"]
        );
        let cfg = WorkspaceConfig::load(dir.path()).unwrap();
        assert_eq!(
            cfg.minimum_release_age_exclude.as_deref(),
            Some(["caniuse-lite@1.0.0".to_string(), "vite@6.0.0".to_string()].as_slice())
        );
        assert!(
            std::fs::read_to_string(&path).unwrap().contains("src/*"),
            "packages lost"
        );

        // Replace semantics: set overwrites the whole sequence (canonical form).
        set_workspace_yaml_string_list(
            &path,
            "minimumReleaseAgeExclude",
            &["caniuse-lite@1.0.0 || 2.0.0".to_string()],
        )
        .unwrap();
        assert_eq!(
            read_workspace_yaml_string_list(&path, "minimumReleaseAgeExclude"),
            vec!["caniuse-lite@1.0.0 || 2.0.0"]
        );
    }
}
