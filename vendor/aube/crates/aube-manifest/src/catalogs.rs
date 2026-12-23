//! The catalogs of a workspace, from every file that can hold one.

use crate::workspace::{self, YarnCatalogs};
use crate::{PackageJson, Workspaces};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Type alias for the catalog map the resolver consumes — outer key is
/// the catalog name (`default` for the unnamed catalog), inner map goes
/// from package name to version range. Read an entry with [`catalog_range`]: in
/// a Yarn project `catalog:` and `catalog:default` can name different ranges.
pub type CatalogMap = BTreeMap<String, BTreeMap<String, String>>;

/// The range a `catalog:` / `catalog:<name>` spec names for `package`; `None`
/// for any other spec or a missing entry.
pub fn catalog_range<'a>(spec: &str, package: &str, catalogs: &'a CatalogMap) -> Option<&'a str> {
    let entry = |name: &str| catalogs.get(name)?.get(package);
    entry(spec.strip_prefix("catalog:")?)
        .or_else(|| entry(aube_util::pkg::catalog_name(spec)?))
        .map(String::as_str)
}

/// Merge `default_cat` / `named_cats` into `out`. Later calls overwrite
/// earlier entries — callers invoke this in ascending precedence order
/// so the highest-priority source lands last.
fn merge_catalog_source(
    out: &mut CatalogMap,
    default_cat: &BTreeMap<String, String>,
    named_cats: &CatalogMap,
) {
    if !default_cat.is_empty() {
        let entry = out.entry("default".to_string()).or_default();
        for (k, v) in default_cat {
            entry.insert(k.clone(), v.clone());
        }
    }
    for (name, entries) in named_cats {
        let bucket = out.entry(name.clone()).or_default();
        for (k, v) in entries {
            bucket.insert(k.clone(), v.clone());
        }
    }
}

/// The catalogs of a bun workspace that has them at the top level of its
/// package.json rather than under `workspaces`.
pub fn top_level_catalogs(manifest: &PackageJson) -> Option<Workspaces> {
    let honored = aube_util::engine_context().read_bun_config;
    honored.then(|| manifest.top_level_catalogs()).flatten()
}

/// Pull the bun-style `workspaces.catalog` / `workspaces.catalogs` and
/// pnpm-style `pnpm.catalog` / `pnpm.catalogs` out of a single
/// package.json and merge them into `out`. Precedence within one
/// manifest: `pnpm.*` wins over `workspaces.*`.
fn merge_manifest_catalogs(out: &mut CatalogMap, manifest: &PackageJson) {
    let top_level = top_level_catalogs(manifest);
    if let Some(ws) = top_level.as_ref().or(manifest.workspaces.as_ref()) {
        merge_catalog_source(out, ws.catalog(), ws.catalogs());
    }
    merge_catalog_source(out, &manifest.pnpm_catalog(), &manifest.pnpm_catalogs());
}

/// Add the entries of `dir`'s `.yarnrc.yml` that no other source names, and say
/// whether there were any.
fn fill_in_yarnrc_catalogs(out: &mut CatalogMap, dir: &Path) -> bool {
    let mut filled = false;
    for (name, entries) in YarnCatalogs::load(dir).by_name() {
        let catalog = out.entry(name).or_default();
        for (package, range) in entries {
            catalog.entry(package).or_insert_with(|| {
                filled = true;
                range
            });
        }
    }
    filled
}

/// Discover catalog entries from every supported source and merge them
/// into a single map for the resolver.
///
/// Sources, in ascending precedence (later overrides earlier on a per-
/// entry basis):
/// 1. `workspaces.catalog` / `workspaces.catalogs` in the project-root
///    `package.json` (bun style), or in a bun project the top-level fields.
/// 2. `pnpm.catalog` / `pnpm.catalogs` in the project-root `package.json`.
/// 3. Same two fields from the workspace-root `package.json` when it's
///    a different file (monorepo subpackage installs). The workspace
///    root is the nearest ancestor with either a `pnpm-workspace.yaml` /
///    `aube-workspace.yaml` or a `package.json` carrying a `workspaces`
///    field — bun / npm / yarn projects use the latter and have no yaml.
/// 4. `catalog:` / `catalogs:` in the `.yarnrc.yml` at the project root
///    and (when distinct) the workspace root — yarn's catalog feature
///    (yarn 4.10+), same on-disk shape as pnpm's, different file. Outside a
///    Yarn project the file is left over from one, and only fills in entries
///    that no other source names, after (5).
/// 5. `catalog:` / `catalogs:` in the nearest `pnpm-workspace.yaml` /
///    `aube-workspace.yaml` walking up from `project_root`.
///
/// Walking up matters for monorepos where `aube install` runs from a
/// subpackage — without it, the loader only looks at `project_root`
/// and misses the root workspace's catalogs entirely.
pub fn discover_catalogs(project_root: &Path) -> Result<CatalogMap, crate::Error> {
    Ok(discover(project_root)?.0)
}

/// The catalogs, and the directory of a `.yarnrc.yml` that filled in for a
/// source of the project's own package manager.
pub fn discover(project_root: &Path) -> Result<(CatalogMap, Option<PathBuf>), crate::Error> {
    let mut out = CatalogMap::new();

    // (1)+(2): project-root package.json catalogs.
    let project_manifest_path = project_root.join("package.json");
    let project_manifest = PackageJson::from_path(&project_manifest_path).ok();
    if let Some(m) = &project_manifest {
        merge_manifest_catalogs(&mut out, m);
    }

    // (3): workspace-root package.json catalogs, if the workspace root
    // sits above the project root. We resolve the workspace root from
    // either marker — yaml first (pnpm convention), then `workspaces`
    // field (bun / npm / yarn convention) — so a subpackage install in
    // a non-pnpm monorepo still picks up the root catalog.
    let workspace_yaml_dir = aube_util::path::project_ancestors(project_root)
        .find(|dir| workspace::workspace_yaml_existing(dir).is_some());
    let workspace_root_dir = workspace::find_workspace_root(project_root);
    if let Some(dir) = &workspace_root_dir
        && dir != project_root
        && let Ok(m) = PackageJson::from_path(&dir.join("package.json"))
    {
        merge_manifest_catalogs(&mut out, &m);
    }

    // (3b): yarn-style `.yarnrc.yml` catalogs (yarn 4.10+). Read at the
    // project root and, when distinct, the workspace root — yarn's catalog
    // is a project-level config that a subpackage install must still see.
    // Lower precedence than the pnpm/aube workspace yaml below (which never
    // co-exists with a yarn project in practice, but ordering keeps the
    // pnpm-native source authoritative if both somehow appear).
    let workspace_root = workspace_root_dir.as_deref();
    let yarnrc_dirs = [
        Some(project_root),
        workspace_root.filter(|dir| *dir != project_root),
    ];
    let is_yarn = aube_util::engine_context().read_yarn_config;
    if is_yarn {
        for dir in yarnrc_dirs.into_iter().flatten() {
            let yarn = YarnCatalogs::load(dir);
            merge_catalog_source(&mut out, &yarn.catalog, &yarn.catalogs);
            // `default` has the ranges of `catalogs.default`. The others are
            // under the empty name, where only `catalog:` finds them.
            for (package, unnamed, _) in yarn.split_defaults() {
                let entries = out.entry(String::new()).or_default();
                entries.insert(package.clone(), unnamed.clone());
            }
        }
    }

    // (4): workspace yaml catalogs, highest precedence. Loaded from the
    // walk-up directory when present, else from `project_root`.
    let yaml_dir = workspace_yaml_dir.unwrap_or(project_root);
    let catalog = workspace::load_key(yaml_dir, "catalog")?;
    let catalogs = workspace::load_key(yaml_dir, "catalogs")?;
    merge_catalog_source(
        &mut out,
        &catalog.unwrap_or_default(),
        &catalogs.unwrap_or_default(),
    );

    // The workspace root's file outranks a member's here too.
    let mut left_over = None;
    if !is_yarn {
        for dir in yarnrc_dirs.into_iter().flatten().rev() {
            if fill_in_yarnrc_catalogs(&mut out, dir) {
                left_over.get_or_insert_with(|| dir.to_path_buf());
            }
        }
    }

    out.retain(|_, v| !v.is_empty());
    Ok((out, left_over))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `.yarnrc.yml`'s default + named catalogs (yarn 4.10+) are discovered,
    /// keyed identically to the pnpm dialect (`default` for the unnamed
    /// catalog), so the resolver resolves `catalog:` / `catalog:<name>` deps
    /// in a yarn project without a `pnpm-workspace.yaml` in sight.
    #[test]
    fn discovers_yarnrc_default_and_named_catalogs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"y","dependencies":{"react":"catalog:","lodash":"catalog:legacy"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".yarnrc.yml"),
            "catalog:\n  react: ^18.3.1\ncatalogs:\n  legacy:\n    lodash: ^4.17.21\n",
        )
        .unwrap();

        let cats = discover_catalogs(dir.path()).unwrap();
        assert_eq!(
            cats.get("default").unwrap().get("react").unwrap(),
            "^18.3.1"
        );
        assert_eq!(
            cats.get("legacy").unwrap().get("lodash").unwrap(),
            "^4.17.21"
        );
    }

    /// Left behind by a switch from Yarn, the file is the last place an entry
    /// comes from. In a Yarn project it is the place.
    #[test]
    fn a_left_over_yarnrc_only_fills_in_catalog_entries() {
        let _serial = YARN_CONFIG.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"y","workspaces":{"catalog":{"react":"^19.0.0"}}}"#,
        )
        .unwrap();
        let yarnrc = |text: &str| std::fs::write(dir.path().join(".yarnrc.yml"), text).unwrap();
        let react = |catalogs: &CatalogMap| catalogs["default"]["react"].clone();

        yarnrc("catalog:\n  react: ^18.3.1\n  lodash: ^4.17.21\n");
        let (catalogs, left_over) = discover(dir.path()).unwrap();
        assert_eq!(react(&catalogs), "^19.0.0");
        assert_eq!(catalogs["default"]["lodash"], "^4.17.21");
        assert_eq!(left_over.as_deref(), Some(dir.path()));

        aube_util::update_engine_context(|c| c.read_yarn_config = true);
        let as_yarn = discover(dir.path());
        aube_util::update_engine_context(|c| c.read_yarn_config = false);
        let (catalogs, left_over) = as_yarn.unwrap();
        assert_eq!(react(&catalogs), "^18.3.1");
        assert_eq!(left_over, None);

        yarnrc("catalog:\n  react: ^18.3.1\n");
        assert_eq!(discover(dir.path()).unwrap().1, None);
    }

    /// Serializes the tests that read `.yarnrc.yml` against the one that turns
    /// the process-global `read_yarn_config` on.
    static YARN_CONFIG: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A `.yarnrc.yml` with only non-catalog yarn config (the common case —
    /// registries, plugins) contributes nothing and never aborts discovery.
    #[test]
    fn yarnrc_without_catalogs_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), r#"{"name":"y"}"#).unwrap();
        std::fs::write(
            dir.path().join(".yarnrc.yml"),
            "nodeLinker: node-modules\nnpmRegistryServer: \"https://registry.npmjs.org\"\n",
        )
        .unwrap();

        assert!(discover_catalogs(dir.path()).unwrap().is_empty());
    }
}
