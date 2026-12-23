use aube_util::NamedRegistries;
use miette::{Context, IntoDiagnostic};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CatalogSource {
    WorkspaceYaml(std::path::PathBuf),
    PackageJson {
        path: std::path::PathBuf,
        /// The field that holds the catalogs, or `""` for the top level.
        namespace: String,
    },
}

pub(crate) use aube_manifest::catalogs::{CatalogMap, top_level_catalogs};

/// [`aube_manifest::catalogs::discover_catalogs`]. Every command that builds a `Resolver`
/// threads this map through `Resolver::with_catalogs`; otherwise the resolver hard-fails
/// any `catalog:` dep with `UnknownCatalog(Entry)`.
pub(crate) fn discover_catalogs(project_root: &std::path::Path) -> miette::Result<CatalogMap> {
    aube_manifest::catalogs::discover_catalogs(project_root)
        .into_diagnostic()
        .wrap_err("failed to load workspace config")
}

/// [`discover_catalogs`] for an install, which says when it takes an entry from
/// the `.yarnrc.yml` of a project that no longer is Yarn's.
pub(crate) fn discover_catalogs_for_install(
    project_root: &std::path::Path,
) -> miette::Result<CatalogMap> {
    let (catalogs, left_over) = aube_manifest::catalogs::discover(project_root)
        .into_diagnostic()
        .wrap_err("failed to load workspace config")?;
    if let Some(dir) = left_over {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_CATALOG_IN_YARNRC,
            "{} has catalog entries, which only Yarn reads. `nub pm use nub` or `nub pm use bun` moves them to package.json; `nub pm use pnpm` moves them to pnpm-workspace.yaml.",
            dir.join(".yarnrc.yml").display()
        );
    }
    Ok(catalogs)
}

/// Convenience alias preserved for existing call sites; forwards to
/// [`discover_catalogs`] so every command sees the same merged view.
pub(crate) fn load_workspace_catalogs(cwd: &std::path::Path) -> miette::Result<CatalogMap> {
    discover_catalogs(cwd)
}

/// pnpm's built-in `gh:` alias → the GitHub Packages npm registry. A user
/// `namedRegistries.gh` entry overrides it (GHES repoints `gh` at an
/// enterprise host).
const BUILTIN_GH_REGISTRY: &str = "https://npm.pkg.github.com/";

/// A `namedRegistries` alias URL is accepted only when it's an absolute
/// http(s) URL — mirrors pnpm's `new URL(url)` + `http:`/`https:` protocol
/// check, catching the common typo of a bare host (`npm.work.example.com`).
/// The scheme-prefix form is dependency-free and sufficient: a truly
/// malformed-but-schemed URL surfaces later at fetch time.
fn is_valid_named_registry_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    matches!(rest, Some(authority) if !authority.is_empty())
}

/// The registries that the pnpm project at `project_root` can name, for
/// [`aube_util::EngineContext::named_registries`]: `gh`, which pnpm has built in, then the
/// `namedRegistries` of pnpm's global `config.yaml`, then those of the workspace yaml. A
/// later one takes the place of an earlier one of that name. pnpm fails on an address
/// that isn't one; here a warning drops the entry.
pub fn discover_named_registries(project_root: &std::path::Path) -> NamedRegistries {
    let mut found = BTreeMap::from([("gh".to_string(), BUILTIN_GH_REGISTRY.to_string())]);
    let global = super::load_global_config_yaml();
    let global = global.get("namedRegistries").and_then(|entries| {
        yaml_serde::from_value::<BTreeMap<String, String>>(entries.clone()).ok()
    });
    let yaml_dir = crate::dirs::find_workspace_yaml_root(project_root);
    let yaml_dir = yaml_dir.as_deref().unwrap_or(project_root);
    let workspace = aube_manifest::workspace::load_both(yaml_dir);
    let workspace = workspace.map(|(config, _)| config.named_registries);
    for (alias, url) in [global, workspace.ok()].into_iter().flatten().flatten() {
        if is_valid_named_registry_url(&url) {
            found.insert(alias, url);
        } else {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_INVALID_NAMED_REGISTRY_URL,
                "namedRegistries alias '{alias}' maps to '{url}', which is not a valid http(s) URL — dropping it",
            );
        }
    }
    found.into_iter().collect()
}

fn manifest_catalog_source(
    path: &std::path::Path,
    catalog: &str,
    package: &str,
) -> Option<CatalogSource> {
    let json: serde_json::Value = aube_util::package_json::load(path).ok()?;
    let root = json.as_object()?;
    let mut source = None;
    let id = aube_util::embedder();
    let manifest = aube_manifest::PackageJson::from_path(path).ok()?;
    let workspaces = match top_level_catalogs(&manifest) {
        Some(_) => "",
        None => "workspaces",
    };
    let namespaces = std::iter::once(workspaces)
        .chain(id.compatible_names.iter().copied())
        .chain((!id.manifest_namespace.is_empty()).then_some(id.manifest_namespace));
    for namespace in namespaces {
        let config = match namespace {
            "" => Some(root),
            _ => root.get(namespace).and_then(serde_json::Value::as_object),
        };
        let Some(config) = config else {
            continue;
        };
        let mut fields = super::catalogs::catalog_fields(catalog).into_iter();
        if fields.any(|field| super::catalogs::lists(config, &field, package) == Some(true)) {
            source = Some(CatalogSource::PackageJson {
                path: path.to_path_buf(),
                namespace: namespace.to_string(),
            });
        }
    }
    source
}

/// Locate the highest-precedence source that supplied one catalog entry.
pub(crate) fn catalog_entry_source(
    project_root: &std::path::Path,
    catalog: &str,
    package: &str,
) -> Option<CatalogSource> {
    let project_manifest = project_root.join("package.json");
    let mut source = manifest_catalog_source(&project_manifest, catalog, package);
    let workspace_root = crate::dirs::find_workspace_root(project_root);
    if let Some(root) = &workspace_root
        && root != project_root
        && let Some(root_source) =
            manifest_catalog_source(&root.join("package.json"), catalog, package)
    {
        source = Some(root_source);
    }

    let yaml_dir = crate::dirs::find_workspace_yaml_root(project_root);
    if let Some(dir) = yaml_dir
        && let Some(path) = aube_manifest::workspace::workspace_yaml_existing(&dir)
        && let Ok(config) = aube_manifest::workspace::WorkspaceConfig::load(&dir)
    {
        let unnamed = (catalog == "default").then_some(&config.catalog);
        let mut catalogs = unnamed.into_iter().chain(config.catalogs.get(catalog));
        if catalogs.any(|entries| entries.contains_key(package)) {
            source = Some(CatalogSource::WorkspaceYaml(path));
        }
    }
    source
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_an_entry_in_either_field_of_the_default_catalog() {
        for fields in [
            r#""catalog": {"a": "1"}"#,
            r#""catalogs": {"default": {"a": "1"}}"#,
        ] {
            for (file, content) in [
                ("package.json", format!(r#"{{"workspaces": {{{fields}}}}}"#)),
                ("pnpm-workspace.yaml", format!("{{{fields}}}")),
            ] {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("package.json"), "{}").unwrap();
                std::fs::write(dir.path().join(file), &content).unwrap();
                let source = |package| catalog_entry_source(dir.path(), "default", package);
                assert!(source("a").is_some(), "{file}: {content}");
                assert!(source("b").is_none(), "{file}: {content}");
            }
        }
    }

    #[test]
    fn a_workspace_names_registries_beside_pnpms_own() {
        let dir = tempfile::tempdir().unwrap();
        let url = |alias: &str| {
            let registries = discover_named_registries(dir.path());
            registries.get(alias).map(|registry| registry.url.clone())
        };
        std::fs::write(dir.path().join("package.json"), r#"{"name":"x"}"#).unwrap();
        assert!(url("gh").is_some());
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "namedRegistries:\n  \
             work: https://npm.work.example/\n  \
             gh: https://ghe.example/\n  \
             bad: npm.work.example\n",
        )
        .unwrap();
        assert_eq!(url("gh").as_deref(), Some("https://ghe.example/"));
        assert_eq!(url("work").as_deref(), Some("https://npm.work.example/"));
        assert_eq!(url("bad"), None);
    }
}
