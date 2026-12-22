//! Catalog-aware helpers shared between `aube add` and `aube install`.
//!
//! Two settings land here:
//! - `catalogMode` governs how `add` writes the manifest specifier for a
//!   package that already appears in the default workspace catalog.
//! - `catalogPrune` trims workspace-yaml catalog entries that
//!   no importer references, after a successful resolve.
//!
//! Both features share the same source of truth (`WorkspaceConfig::catalog`
//! / `catalogs` maps on disk), so the edit-the-yaml plumbing lives here
//! rather than in either command module.

use aube_settings::resolved::CatalogMode;
use miette::WrapErr;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Outcome of matching an `aube add` spec against the default catalog.
#[derive(Debug)]
pub(crate) enum CatalogRewrite {
    /// Write the user's resolved specifier verbatim — either the mode is
    /// `manual`, the package isn't in the catalog, or `prefer` decided
    /// the user's range was incompatible.
    Manual,
    /// Rewrite the manifest entry to `catalog:` (always the default
    /// catalog — named catalogs require an explicit opt-in spec).
    UseDefaultCatalog,
    /// `strict` mode saw a spec that disagrees with the catalog entry.
    /// Propagate as a hard error.
    StrictMismatch {
        pkg: String,
        catalog_range: String,
        user_range: String,
    },
}

/// Decide whether an `add` specifier should be rewritten to a
/// `catalog:` reference. See `CatalogMode` docs in `settings.toml` for
/// the full semantics; this function only considers the *default*
/// catalog since named catalogs (`catalog:<name>`) always require an
/// explicit user opt-in.
pub(crate) fn decide_add_rewrite(
    mode: CatalogMode,
    default_catalog: Option<&BTreeMap<String, String>>,
    pkg_name: &str,
    user_range: &str,
    has_explicit_range: bool,
    resolved_version: &str,
    exclude_from_catalog: bool,
) -> CatalogRewrite {
    if exclude_from_catalog {
        return CatalogRewrite::Manual;
    }
    let Some(catalog) = default_catalog else {
        return CatalogRewrite::Manual;
    };
    let Some(catalog_range) = catalog.get(pkg_name) else {
        return CatalogRewrite::Manual;
    };
    match mode {
        CatalogMode::Manual => CatalogRewrite::Manual,
        CatalogMode::Prefer => {
            if range_compatible(
                user_range,
                has_explicit_range,
                catalog_range,
                resolved_version,
            ) {
                CatalogRewrite::UseDefaultCatalog
            } else {
                CatalogRewrite::Manual
            }
        }
        CatalogMode::Strict => {
            if !has_explicit_range
                || range_compatible(
                    user_range,
                    has_explicit_range,
                    catalog_range,
                    resolved_version,
                )
            {
                CatalogRewrite::UseDefaultCatalog
            } else {
                CatalogRewrite::StrictMismatch {
                    pkg: pkg_name.to_string(),
                    catalog_range: catalog_range.to_string(),
                    user_range: user_range.to_string(),
                }
            }
        }
    }
}

/// Treat the user's range as compatible with the catalog when it is
/// either (a) the exact same string — the common case for projects
/// that already standardized on catalog ranges — or (b) the catalog's
/// range would also accept the version we just resolved, so swapping
/// `catalog:` in won't silently install a different version.
pub(crate) fn range_compatible(
    user_range: &str,
    has_explicit_range: bool,
    catalog_range: &str,
    resolved_version: &str,
) -> bool {
    if !has_explicit_range {
        return true;
    }
    if user_range == catalog_range {
        return true;
    }
    let Ok(catalog_parsed) = aube_semver::parse_range(catalog_range) else {
        return false;
    };
    let Ok(version) = node_semver::Version::parse(resolved_version) else {
        return false;
    };
    catalog_parsed.satisfies_node(&version)
}

/// Remove catalog entries from the workspace yaml that the freshly
/// resolved graph didn't reference. Returns the list of `(catalog,
/// package)` pairs that were dropped so the caller can surface a
/// one-line summary.
///
/// Goes through `aube_manifest::workspace::edit_workspace_yaml`, which
/// no-ops the rewrite when the closure produces no structural change —
/// catalog cleanup runs on every install under `catalogPrune`
/// and we don't want to strip user comments on the steady-state pass
/// where every declared entry is still referenced.
pub(crate) fn prune_unused_catalog_entries(
    workspace_path: &Path,
    declared: &BTreeMap<String, BTreeMap<String, String>>,
    used: &BTreeMap<String, BTreeMap<String, aube_lockfile::CatalogEntry>>,
) -> miette::Result<Vec<(String, String)>> {
    let mut unused: Vec<(String, String)> = Vec::new();
    for (cat_name, entries) in declared {
        for pkg in entries.keys() {
            let is_used = used
                .get(cat_name)
                .map(|u| u.contains_key(pkg))
                .unwrap_or(false);
            if !is_used {
                unused.push((cat_name.clone(), pkg.clone()));
            }
        }
    }
    if unused.is_empty() {
        return Ok(unused);
    }

    aube_manifest::workspace::edit_workspace_yaml(workspace_path, |root| {
        for (cat_name, pkg_name) in &unused {
            for field in catalog_fields(cat_name) {
                let map = field
                    .iter()
                    .try_fold(&mut *root, |map, key| map.get_mut(*key)?.as_mapping_mut());
                if let Some(map) = map {
                    map.shift_remove(pkg_name.as_str());
                }
            }
        }
        // Drop now-empty containers so the file doesn't grow meaningless
        // `catalog: {}` / `catalogs:` headers.
        if root
            .get("catalog")
            .and_then(yaml_serde::Value::as_mapping)
            .is_some_and(yaml_serde::Mapping::is_empty)
        {
            root.shift_remove("catalog");
        }
        if let Some(catalogs) = root
            .get_mut("catalogs")
            .and_then(yaml_serde::Value::as_mapping_mut)
        {
            let to_drop: Vec<String> = catalogs
                .iter()
                .filter_map(|(k, v)| {
                    let key = k.as_str()?;
                    match v.as_mapping() {
                        Some(m) if m.is_empty() => Some(key.to_string()),
                        _ => None,
                    }
                })
                .collect();
            for key in to_drop {
                catalogs.shift_remove(key.as_str());
            }
        }
        if root
            .get("catalogs")
            .and_then(yaml_serde::Value::as_mapping)
            .is_some_and(yaml_serde::Mapping::is_empty)
        {
            root.shift_remove("catalogs");
        }
        Ok(())
    })
    .map_err(miette::Report::new)
    .wrap_err_with(|| {
        format!(
            "failed to write {} after catalogPrune",
            workspace_path.display()
        )
    })?;
    Ok(unused)
}

/// One catalog entry queued by `aube add --save-catalog` /
/// `--save-catalog-name`. The writer applies these in a single
/// `edit_workspace_yaml` pass so the file is rewritten at most once
/// per command, preserving comments when nothing structural changed.
#[derive(Debug, Clone)]
pub(crate) struct CatalogUpsert {
    /// Catalog name; [`catalog_fields`] says which field holds it.
    pub catalog: String,
    /// Package name (the manifest key that will reference `catalog:` /
    /// `catalog:<catalog>`).
    pub package: String,
    /// Range to record in the catalog. Already includes any save-prefix
    /// the caller wanted (e.g. `^1.0.0`, `1.2.3`, `~1.0.0`).
    pub range: String,
}

/// One existing catalog entry that `aube update --latest` should replace.
#[derive(Debug, Clone)]
pub(crate) struct CatalogUpdate {
    pub catalog: String,
    pub package: String,
    pub range: String,
}

/// Replace existing catalog entries after update resolution succeeds.
///
/// Unlike [`upsert_catalog_entries`], this never creates a new entry: the
/// manifest's `catalog:` reference was resolved from an existing catalog, so
/// a missing write target means the source changed underneath the update and
/// should fail instead of silently creating a shadowing entry.
pub(crate) fn update_catalog_entries(
    source: &super::CatalogSource,
    entries: &[CatalogUpdate],
) -> miette::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    match source {
        super::CatalogSource::WorkspaceYaml(workspace_path) => {
            update_workspace_yaml_catalog_entries(workspace_path, entries)
        }
        super::CatalogSource::PackageJson { path, namespace } => {
            update_manifest_catalog_entries(path, namespace, entries)
        }
    }
}

fn update_workspace_yaml_catalog_entries(
    workspace_path: &Path,
    entries: &[CatalogUpdate],
) -> miette::Result<()> {
    aube_manifest::workspace::edit_workspace_yaml(workspace_path, |root| {
        for entry in entries {
            let CatalogUpdate {
                catalog,
                package,
                range,
            } = entry;
            let map = workspace_yaml_catalog(root, catalog, package, workspace_path)?;
            let key = yaml_serde::Value::String(package.clone());
            let Some(value) = map.get_mut(&key) else {
                return Err(aube_manifest::Error::YamlParse(
                    workspace_path.to_path_buf(),
                    format!("catalog `{catalog}` has no entry for `{package}`"),
                ));
            };
            *value = yaml_serde::Value::String(range.clone());
        }
        Ok(())
    })
    .map_err(miette::Report::new)
    .wrap_err_with(|| format!("failed to write {} after update", workspace_path.display()))?;
    Ok(())
}

fn update_manifest_catalog_entries(
    manifest_path: &Path,
    namespace: &str,
    entries: &[CatalogUpdate],
) -> miette::Result<()> {
    super::update_manifest_json_object(manifest_path, |root| {
        let config = match namespace {
            "" => Some(root),
            _ => root
                .get_mut(namespace)
                .and_then(serde_json::Value::as_object_mut),
        };
        let config = config.ok_or_else(|| {
            miette::miette!(
                code = aube_codes::errors::ERR_AUBE_MANIFEST_PARSE,
                "`{namespace}` must be an object"
            )
        })?;
        for entry in entries {
            let entries = manifest_catalog(config, &entry.catalog, &entry.package)?;
            let value = entries.get_mut(&entry.package).ok_or_else(|| {
                miette::miette!(
                    code = aube_codes::errors::ERR_AUBE_UNKNOWN_CATALOG_ENTRY,
                    "catalog `{}` has no entry for `{}`",
                    entry.catalog,
                    entry.package
                )
            })?;
            *value = serde_json::Value::String(entry.range.clone());
        }
        Ok(())
    })
    .wrap_err_with(|| format!("failed to write {} after update", manifest_path.display()))
}

/// Upsert a batch of catalog entries into the workspace yaml. Existing
/// entries are NEVER overwritten — pnpm's `--save-catalog` treats the
/// catalog as the source of truth and lets the caller fall back to the
/// manual specifier when the entry exists. So this function only
/// inserts; same-key skips fall through silently.
///
/// Goes through `edit_workspace_yaml`, which no-ops the rewrite when
/// the closure produces no structural change. Empty `entries` is a
/// no-op.
pub(crate) fn upsert_catalog_entries(
    workspace_path: &Path,
    entries: &[CatalogUpsert],
) -> miette::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    aube_manifest::workspace::edit_workspace_yaml(workspace_path, |root| {
        for entry in entries {
            let CatalogUpsert {
                catalog,
                package,
                range,
            } = entry;
            let map = workspace_yaml_catalog(root, catalog, package, workspace_path)?;
            map.entry(yaml_serde::Value::String(package.clone()))
                .or_insert_with(|| yaml_serde::Value::String(range.clone()));
        }
        Ok(())
    })
    .map_err(miette::Report::new)
    .wrap_err_with(|| {
        format!(
            "failed to write {} after --save-catalog",
            workspace_path.display()
        )
    })?;
    Ok(())
}

/// Where `--save-catalog` / `--save-catalog-name` entries are written.
/// Identity-selected: an embedder whose active incumbent does not read
/// the pnpm-named workspace YAML (nub identity, any non-pnpm incumbent)
/// must not write the catalog there — the next resolve would not read it
/// back — so the catalog lands in the neutral `workspaces.catalog(s)`
/// field of package.json instead.
pub(crate) enum CatalogWriteTarget {
    /// pnpm incumbent, or standalone aube's default: the workspace YAML
    /// is the canonical catalog home.
    WorkspaceYaml(PathBuf),
    /// nub identity / non-pnpm incumbent: `workspaces.catalog(s)` in the
    /// workspace-root package.json — catalog-discovery source 1, the same
    /// neutral field `nub pm use nub` migrates catalogs into. A bun workspace
    /// with top-level catalogs gets the entry there: one under `workspaces`
    /// would make bun ignore all of them.
    Manifest { path: PathBuf, top_level: bool },
}

/// Resolve (and validate) where queued catalog entries must land,
/// WITHOUT mutating anything. Callers resolve this BEFORE writing the
/// dependent manifest, so a `--save-catalog` that cannot land its entry
/// fails before rewriting a manifest to an unresolvable `catalog:`
/// reference (issue #369: nub identity wrote the catalog to a
/// pnpm-named YAML it then refused to read, leaving `package.json`
/// mutated but unresolvable).
pub(crate) fn resolve_catalog_write_target(cwd: &Path) -> miette::Result<CatalogWriteTarget> {
    // `read_branded_pnpm_config` is the exact gate deciding whether the
    // pnpm-named workspace YAML is a read surface. When it is (pnpm
    // incumbent, or standalone aube's default) the YAML is the catalog
    // home — unchanged. When it is not, `workspace_yaml_names()` drops
    // that YAML from every read, so a catalog written there is invisible
    // and must live in `workspaces.catalog` in package.json.
    if aube_util::engine_context().read_branded_pnpm_config {
        let yaml_root = crate::dirs::find_workspace_yaml_root(cwd)
            .or_else(|| crate::dirs::find_workspace_root(cwd))
            .unwrap_or_else(|| cwd.to_path_buf());
        return Ok(CatalogWriteTarget::WorkspaceYaml(
            aube_manifest::workspace::workspace_yaml_target(&yaml_root),
        ));
    }
    let manifest_root = crate::dirs::find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let manifest_path = manifest_root.join("package.json");
    // The catalog is written into an EXISTING package.json. Require it in
    // the pre-flight so the apply (which runs AFTER the dependent manifest
    // is written) cannot fail on a missing target and leave a dangling
    // `catalog:` reference behind — this keeps the #369 guarantee from
    // silently depending on the embedder's `workspace_yaml`/root-discovery
    // shape.
    if !manifest_path.is_file() {
        return Err(miette::miette!(
            "cannot save to a catalog: no package.json found at the workspace root ({})",
            manifest_root.display()
        ));
    }
    // A bare-string `workspaces` cannot carry the object-form `catalog`
    // key. Reject up front so the pre-flight fails before any manifest
    // mutation rather than half-way through.
    let manifest = crate::commands::load_manifest(&manifest_path)?;
    if matches!(
        manifest.workspaces,
        Some(aube_manifest::Workspaces::String(_))
    ) {
        return Err(miette::miette!(
            "cannot save to a catalog: package.json#workspaces is a bare string; \
             convert it to an array or object form to hold a `workspaces.catalog`"
        ));
    }
    Ok(CatalogWriteTarget::Manifest {
        top_level: super::catalog_discovery::top_level_catalogs(&manifest).is_some(),
        path: manifest_path,
    })
}

/// Apply queued catalog entries to a pre-resolved [`CatalogWriteTarget`].
pub(crate) fn apply_catalog_upserts(
    target: &CatalogWriteTarget,
    entries: &[CatalogUpsert],
) -> miette::Result<()> {
    match target {
        CatalogWriteTarget::WorkspaceYaml(path) => upsert_catalog_entries(path, entries),
        CatalogWriteTarget::Manifest { path, top_level } => {
            upsert_catalog_entries_in_manifest(path, *top_level, entries)
        }
    }
}

/// Insert-only upsert of catalog entries into the neutral
/// `workspaces.catalog(s)` object of a package.json, or its `top_level`
/// `catalog(s)` (see [`CatalogWriteTarget::Manifest`]), preserving the
/// file's top-level key order via [`update_manifest_json_object`]
/// (indentation is re-normalized, as with every aube manifest edit).
/// Mirrors [`upsert_catalog_entries`]' never-overwrite semantics.
/// Normalizes an array-form `workspaces` into the object form (packages
/// preserved) so it can carry a catalog — the same shape `nub pm use
/// nub` writes.
fn upsert_catalog_entries_in_manifest(
    manifest_path: &Path,
    top_level: bool,
    entries: &[CatalogUpsert],
) -> miette::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    crate::commands::update_manifest_json_object(manifest_path, |obj| {
        let holder = if top_level {
            obj
        } else {
            workspaces_object(obj)?
        };
        for entry in entries {
            let CatalogUpsert {
                catalog,
                package,
                range,
            } = entry;
            manifest_catalog(holder, catalog, package)?
                .entry(package.clone())
                .or_insert_with(|| serde_json::Value::String(range.clone()));
        }
        Ok(())
    })
    .wrap_err_with(|| {
        format!(
            "failed to write {} after --save-catalog",
            manifest_path.display()
        )
    })
}

/// The `workspaces` of a package.json in the object form, which alone can hold
/// a catalog.
fn workspaces_object(
    obj: &mut serde_json::Map<String, serde_json::Value>,
) -> miette::Result<&mut serde_json::Map<String, serde_json::Value>> {
    let ws = obj
        .entry("workspaces")
        .or_insert_with(|| serde_json::json!({ "packages": [] }));
    match ws {
        // Array (membership-only) form -> object form, packages kept.
        serde_json::Value::Array(_) => {
            let packages = std::mem::take(ws);
            *ws = serde_json::json!({ "packages": packages });
        }
        // Guarded in resolve_catalog_write_target; keep the invariant
        // local in case a caller reaches here by another path.
        serde_json::Value::String(_) => {
            return Err(miette::miette!(
                "package.json#workspaces is a bare string and cannot hold a catalog"
            ));
        }
        _ => {}
    }
    ws.as_object_mut().ok_or_else(|| {
        miette::miette!("package.json#workspaces must be an object to hold a catalog")
    })
}

/// The fields that may hold a catalog. pnpm and bun read the default one from
/// `catalog` and from `catalogs.default`; pnpm rejects a file with both.
pub(crate) fn catalog_fields(catalog: &str) -> Vec<Vec<&str>> {
    let mut fields = vec![vec!["catalogs", catalog]];
    if catalog == "default" {
        fields.insert(0, vec!["catalog"]);
    }
    fields
}

/// The field an entry goes to: one that lists it, or else one that is there.
fn catalog_field(catalog: &str, lists: impl Fn(&[&str]) -> Option<bool>) -> Vec<&str> {
    let mut fields = catalog_fields(catalog);
    fields.sort_by_key(|field| std::cmp::Reverse(lists(field)));
    fields.swap_remove(0)
}

/// Get-or-create the catalog of a package.json object that takes `package`.
fn manifest_catalog<'a>(
    holder: &'a mut serde_json::Map<String, serde_json::Value>,
    catalog: &str,
    package: &str,
) -> miette::Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    let field = catalog_field(catalog, |field| lists(holder, field, package));
    field.into_iter().try_fold(holder, manifest_catalog_submap)
}

/// Whether the catalog under `field` has the package; `None` without one there.
pub(crate) fn lists(
    holder: &serde_json::Map<String, serde_json::Value>,
    field: &[&str],
    package: &str,
) -> Option<bool> {
    let mut keys = field.iter();
    let entries = keys.try_fold(holder, |map, key| map.get(*key)?.as_object())?;
    Some(entries.contains_key(package))
}

/// [`manifest_catalog`] for a workspace yaml.
fn workspace_yaml_catalog<'a>(
    root: &'a mut yaml_serde::Mapping,
    catalog: &str,
    package: &str,
    path: &Path,
) -> Result<&'a mut yaml_serde::Mapping, aube_manifest::Error> {
    let field = catalog_field(catalog, |field| {
        let mut keys = field.iter();
        let entries = keys.try_fold(&*root, |map, key| map.get(*key)?.as_mapping())?;
        Some(entries.contains_key(package))
    });
    field
        .into_iter()
        .try_fold(root, |map, key| workspace_yaml_submap(map, key, path))
}

/// Get-or-create a nested JSON object under `key`, erroring when an
/// existing value is a non-object.
fn manifest_catalog_submap<'a>(
    obj: &'a mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> miette::Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    match obj
        .entry(key.to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
    {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(miette::miette!(
            "the `{key}` of package.json must be an object"
        )),
    }
}

/// Inner-mapping accessor mirroring `aube-manifest::workspace::workspace_yaml_submap`,
/// duplicated here so this crate doesn't have to re-export the private helper.
/// Errors when the key exists but isn't a mapping.
fn workspace_yaml_submap<'a>(
    map: &'a mut yaml_serde::Mapping,
    key: &str,
    path: &Path,
) -> Result<&'a mut yaml_serde::Mapping, aube_manifest::Error> {
    let entry = map
        .entry(yaml_serde::Value::String(key.to_string()))
        .or_insert_with(|| yaml_serde::Value::Mapping(yaml_serde::Mapping::new()));
    entry.as_mapping_mut().ok_or_else(|| {
        aube_manifest::Error::YamlParse(path.to_path_buf(), format!("`{key}` must be a mapping"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_catalog() -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("lodash".into(), "^4.17.0".into());
        m.insert("react".into(), "^18.2.0".into());
        m
    }

    #[test]
    fn manual_mode_never_rewrites() {
        let cat = default_catalog();
        let r = decide_add_rewrite(
            CatalogMode::Manual,
            Some(&cat),
            "lodash",
            "^4.17.0",
            true,
            "4.17.21",
            false,
        );
        assert!(matches!(r, CatalogRewrite::Manual));
    }

    #[test]
    fn prefer_rewrites_matching_range() {
        let cat = default_catalog();
        let r = decide_add_rewrite(
            CatalogMode::Prefer,
            Some(&cat),
            "lodash",
            "^4.17.0",
            true,
            "4.17.21",
            false,
        );
        assert!(matches!(r, CatalogRewrite::UseDefaultCatalog));
    }

    #[test]
    fn prefer_falls_back_on_incompatible_range() {
        let cat = default_catalog();
        let r = decide_add_rewrite(
            CatalogMode::Prefer,
            Some(&cat),
            "lodash",
            "^3.0.0",
            true,
            "3.10.0",
            false,
        );
        assert!(matches!(r, CatalogRewrite::Manual));
    }

    #[test]
    fn strict_errors_on_conflicting_range() {
        let cat = default_catalog();
        let r = decide_add_rewrite(
            CatalogMode::Strict,
            Some(&cat),
            "lodash",
            "^3.0.0",
            true,
            "3.10.0",
            false,
        );
        assert!(matches!(r, CatalogRewrite::StrictMismatch { .. }));
    }

    #[test]
    fn prefer_rewrites_when_range_implicit() {
        // `aube add lodash` with no version: `range_compatible`
        // short-circuits on `!has_explicit_range`, so `prefer` should
        // rewrite to `catalog:` the same way `strict` does. Captured so
        // a future change to `range_compatible` can't silently flip the
        // bare-add case back to manual mode.
        let cat = default_catalog();
        let r = decide_add_rewrite(
            CatalogMode::Prefer,
            Some(&cat),
            "lodash",
            "latest",
            false,
            "4.17.21",
            false,
        );
        assert!(matches!(r, CatalogRewrite::UseDefaultCatalog));
    }

    #[test]
    fn strict_rewrites_when_range_implicit() {
        let cat = default_catalog();
        let r = decide_add_rewrite(
            CatalogMode::Strict,
            Some(&cat),
            "lodash",
            "latest",
            false,
            "4.17.21",
            false,
        );
        assert!(matches!(r, CatalogRewrite::UseDefaultCatalog));
    }

    #[test]
    fn no_catalog_entry_always_manual() {
        let cat = default_catalog();
        for mode in [
            CatalogMode::Manual,
            CatalogMode::Prefer,
            CatalogMode::Strict,
        ] {
            let r = decide_add_rewrite(mode, Some(&cat), "axios", "^1.0.0", true, "1.6.0", false);
            assert!(matches!(r, CatalogRewrite::Manual), "mode={mode:?}");
        }
    }

    #[test]
    fn exclude_flag_short_circuits() {
        let cat = default_catalog();
        let r = decide_add_rewrite(
            CatalogMode::Strict,
            Some(&cat),
            "lodash",
            "^4.17.0",
            true,
            "4.17.21",
            true,
        );
        assert!(matches!(r, CatalogRewrite::Manual));
    }

    #[test]
    fn prune_drops_unused_default_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(
            &path,
            "catalog:\n  is-odd: ^3.0.1\n  is-even: ^1.0.0\ncatalogs:\n  evens:\n    is-even: ^1.0.0\n",
        )
        .unwrap();

        let mut declared = BTreeMap::new();
        let mut default = BTreeMap::new();
        default.insert("is-odd".to_string(), "^3.0.1".to_string());
        default.insert("is-even".to_string(), "^1.0.0".to_string());
        declared.insert("default".to_string(), default);
        let mut evens = BTreeMap::new();
        evens.insert("is-even".to_string(), "^1.0.0".to_string());
        declared.insert("evens".to_string(), evens);

        let mut used: BTreeMap<String, BTreeMap<String, aube_lockfile::CatalogEntry>> =
            BTreeMap::new();
        used.entry("default".to_string()).or_default().insert(
            "is-odd".to_string(),
            aube_lockfile::CatalogEntry {
                specifier: "^3.0.1".into(),
                version: "3.0.1".into(),
            },
        );

        let dropped = prune_unused_catalog_entries(&path, &declared, &used).unwrap();
        assert_eq!(
            dropped,
            vec![
                ("default".to_string(), "is-even".to_string()),
                ("evens".to_string(), "is-even".to_string()),
            ]
        );

        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert!(rewritten.contains("is-odd"), "expected is-odd retained");
        assert!(
            !rewritten.contains("is-even"),
            "expected is-even pruned from {rewritten}"
        );
        assert!(
            !rewritten.contains("catalogs:"),
            "empty named catalog container should be removed: {rewritten}"
        );
    }

    #[test]
    fn prune_preserves_comments_when_dropping_one_entry() {
        // Cleanup of an unused catalog entry must keep `# ...`
        // annotations on the catalog entries that survive — the whole
        // reason aube routes catalog rewrites through
        // `edit_workspace_yaml` is so the daily install (which runs
        // `catalogPrune`) doesn't silently strip comments off
        // the entries the user took the time to document.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        std::fs::write(
            &path,
            "\
# default catalog for the monorepo
catalog:
  # is-odd: keep, used by tooling
  is-odd: ^3.0.1
  # is-even: legacy, slated for removal
  is-even: ^1.0.0
",
        )
        .unwrap();

        let mut declared = BTreeMap::new();
        let mut default = BTreeMap::new();
        default.insert("is-odd".to_string(), "^3.0.1".to_string());
        default.insert("is-even".to_string(), "^1.0.0".to_string());
        declared.insert("default".to_string(), default);

        let mut used: BTreeMap<String, BTreeMap<String, aube_lockfile::CatalogEntry>> =
            BTreeMap::new();
        used.entry("default".to_string()).or_default().insert(
            "is-odd".to_string(),
            aube_lockfile::CatalogEntry {
                specifier: "^3.0.1".into(),
                version: "3.0.1".into(),
            },
        );

        prune_unused_catalog_entries(&path, &declared, &used).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("# default catalog for the monorepo"),
            "header comment lost:\n{written}"
        );
        assert!(
            written.contains("# is-odd: keep, used by tooling"),
            "surviving annotation lost:\n{written}"
        );
        // Entry's key:value line is gone. The `# is-even: legacy ...`
        // annotation stays on its own line — preserving stray user text
        // is a feature, not a bug, and the alternative (heuristically
        // hunting for "owner" comments) would risk eating real ones.
        assert!(
            !written.contains("is-even: ^1.0.0"),
            "pruned entry value still present:\n{written}"
        );
    }

    #[test]
    fn prune_noop_when_all_entries_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-workspace.yaml");
        let original = "catalog:\n  is-odd: ^3.0.1\n";
        std::fs::write(&path, original).unwrap();

        let mut declared = BTreeMap::new();
        let mut default = BTreeMap::new();
        default.insert("is-odd".to_string(), "^3.0.1".to_string());
        declared.insert("default".to_string(), default);

        let mut used: BTreeMap<String, BTreeMap<String, aube_lockfile::CatalogEntry>> =
            BTreeMap::new();
        used.entry("default".to_string()).or_default().insert(
            "is-odd".to_string(),
            aube_lockfile::CatalogEntry {
                specifier: "^3.0.1".into(),
                version: "3.0.1".into(),
            },
        );

        let dropped = prune_unused_catalog_entries(&path, &declared, &used).unwrap();
        assert!(dropped.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    fn upsert(catalog: &str, package: &str, range: &str) -> CatalogUpsert {
        CatalogUpsert {
            catalog: catalog.into(),
            package: package.into(),
            range: range.into(),
        }
    }

    fn write_pkg(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("package.json");
        std::fs::write(&path, body).unwrap();
        path
    }

    // The regression home for issue #369: under nub identity the catalog
    // must land in `workspaces.catalog(s)` in package.json (a surface the
    // resolver reads), not a pnpm-named yaml it refuses to read.
    #[test]
    fn manifest_upsert_adds_default_catalog_preserving_packages() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pkg(
            dir.path(),
            r#"{"name":"root","workspaces":{"packages":["apps/*"]}}"#,
        );
        upsert_catalog_entries_in_manifest(
            &path,
            false,
            &[upsert("default", "@types/node", "^26.1.0")],
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["workspaces"]["packages"], serde_json::json!(["apps/*"]));
        assert_eq!(v["workspaces"]["catalog"]["@types/node"], "^26.1.0");
    }

    #[test]
    fn manifest_upsert_normalizes_array_workspaces_to_object() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pkg(dir.path(), r#"{"name":"root","workspaces":["apps/*"]}"#);
        upsert_catalog_entries_in_manifest(
            &path,
            false,
            &[upsert("default", "left-pad", "^1.3.0")],
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["workspaces"]["packages"], serde_json::json!(["apps/*"]));
        assert_eq!(v["workspaces"]["catalog"]["left-pad"], "^1.3.0");
    }

    // One under `workspaces` would make bun ignore the top-level catalog.
    #[test]
    fn manifest_upsert_extends_a_top_level_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pkg(
            dir.path(),
            r#"{"workspaces":["apps/*"],"catalog":{"react":"^18.2.0"}}"#,
        );
        let entries = [
            upsert("default", "left-pad", "^1.3.0"),
            upsert("types", "@types/node", "^26.1.0"),
        ];
        upsert_catalog_entries_in_manifest(&path, true, &entries).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "workspaces": ["apps/*"],
                "catalog": { "react": "^18.2.0", "left-pad": "^1.3.0" },
                "catalogs": { "types": { "@types/node": "^26.1.0" } }
            })
        );
    }

    // A second default catalog is an error in pnpm, and a second entry one in bun.
    #[test]
    fn the_default_catalog_is_edited_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let update = [CatalogUpdate {
            catalog: "default".to_string(),
            package: "a".to_string(),
            range: "^2.0.0".to_string(),
        }];
        for (before, after) in [
            (
                serde_json::json!({ "catalogs": { "default": { "a": "^1.0.0" } } }),
                serde_json::json!({ "catalogs": { "default": { "a": "^2.0.0", "b": "^1.0.0" } } }),
            ),
            (
                serde_json::json!({ "catalog": { "c": "1" }, "catalogs": { "default": { "a": "^1.0.0" } } }),
                serde_json::json!({ "catalog": { "c": "1", "b": "^1.0.0" }, "catalogs": { "default": { "a": "^2.0.0" } } }),
            ),
        ] {
            let manifest = write_pkg(dir.path(), &format!(r#"{{"workspaces":{before}}}"#));
            let yaml = dir.path().join("pnpm-workspace.yaml");
            std::fs::write(&yaml, yaml_serde::to_string(&before).unwrap()).unwrap();
            let namespace = "workspaces".to_string();
            let sources = [
                crate::commands::CatalogSource::PackageJson {
                    path: manifest.clone(),
                    namespace,
                },
                crate::commands::CatalogSource::WorkspaceYaml(yaml.clone()),
            ];
            for source in sources {
                update_catalog_entries(&source, &update).unwrap();
            }
            let add = [upsert("default", "b", "^1.0.0")];
            upsert_catalog_entries_in_manifest(&manifest, false, &add).unwrap();
            upsert_catalog_entries(&yaml, &add).unwrap();

            let read = |path: &Path| std::fs::read_to_string(path).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(&read(&manifest)).unwrap();
            assert_eq!(manifest["workspaces"], after);
            let yaml: serde_json::Value = yaml_serde::from_str(&read(&yaml)).unwrap();
            assert_eq!(yaml, after);
        }
    }

    // Insert-only: an existing entry is never overwritten, mirroring the
    // yaml writer — a re-run with a different range is a no-op.
    #[test]
    fn manifest_upsert_is_insert_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pkg(
            dir.path(),
            r#"{"workspaces":{"packages":["a/*"],"catalog":{"react":"^18.2.0"}}}"#,
        );
        upsert_catalog_entries_in_manifest(&path, false, &[upsert("default", "react", "^19.0.0")])
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["workspaces"]["catalog"]["react"], "^18.2.0");
    }

    #[test]
    fn manifest_upsert_named_catalog_nests_under_catalogs() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pkg(dir.path(), r#"{"workspaces":{"packages":["a/*"]}}"#);
        upsert_catalog_entries_in_manifest(
            &path,
            false,
            &[upsert("types", "@types/node", "^26.1.0")],
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["workspaces"]["catalogs"]["types"]["@types/node"],
            "^26.1.0"
        );
    }
}
