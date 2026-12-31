//! The publish-time view of a `package.json`, shared by `pack` and `publish`.
//!
//! A manifest carries specifiers that not every installer can resolve
//! (`workspace:`, `catalog:`, `jsr:`) and fields meant for local development
//! that `publishConfig` replaces at publish time. A tarball or packument that
//! ships them verbatim is uninstallable from a registry, so both commands
//! rewrite the manifest first. This mirrors pnpm's `createExportableManifest`
//! (`@pnpm/exportable-manifest`): catalog first, then workspace, then JSR, then
//! the `publishConfig` field overrides.

use aube_manifest::PackageJson;
use aube_registry::config::{NpmConfig, normalize_registry_url_pub};
use aube_util::url::redact_url;
use miette::{Context, miette};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const DEP_FIELDS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];

/// `publishConfig` keys that replace the top-level field of the same name
/// in the published manifest — pnpm's `PUBLISH_CONFIG_WHITELIST`. Keys not
/// listed (`access`, `registry`, `tag`, …) stay under `publishConfig`.
const PUBLISH_CONFIG_OVERRIDES: &[&str] = &[
    "name",
    "bin",
    "engines",
    "type",
    "imports",
    "main",
    "module",
    "typings",
    "types",
    "exports",
    "browser",
    "esnext",
    "es2015",
    "unpkg",
    "umd:main",
    "os",
    "cpu",
    "libc",
    "typesVersions",
];

/// The scripts that run while a package is packed or published, and in none of
/// its installs from a registry: pnpm's `PREPUBLISH_SCRIPTS`.
const PUBLISH_SCRIPTS: [&str; 6] = [
    "prepublishOnly",
    "prepack",
    "prepare",
    "postpack",
    "publish",
    "postpublish",
];

/// Rewrite `manifest_json` (the parsed `package.json` of `project_dir`) into
/// the manifest that gets published. Returns whether anything changed, so a
/// caller can keep the original bytes when nothing did.
pub(crate) fn export_manifest(
    project_dir: &Path,
    manifest_json: &mut serde_json::Value,
) -> miette::Result<bool> {
    // Catalog before workspace: a catalog entry may itself be a
    // `workspace:` or `jsr:` spec, which the later passes then resolve.
    let catalogs = super::pack::rewrite_catalog_dependencies(project_dir, manifest_json)?;
    let workspace = rewrite_workspace_dependencies(project_dir, manifest_json)?;
    let jsr = rewrite_jsr_dependencies(project_dir, manifest_json)?;
    let own = drop_own_fields(project_dir, manifest_json);
    let publish_config = apply_publish_config_overrides(manifest_json);
    Ok(catalogs || workspace || jsr || own || publish_config)
}

/// In a pnpm project, take out what serves only the project's own checkout. npm
/// publishes these fields as written, and so does Nub everywhere else.
fn drop_own_fields(project_dir: &Path, manifest_json: &mut serde_json::Value) -> bool {
    let Some(root) = manifest_json.as_object_mut() else {
        return false;
    };
    if !aube_util::engine_context().read_branded_pnpm_config {
        return false;
    }
    let mut changed = root.shift_remove("pnpm").is_some();
    if super::with_settings_ctx(
        project_dir,
        aube_settings::resolved::skip_manifest_obfuscation,
    ) {
        return changed;
    }
    changed |= root.shift_remove("packageManager").is_some();
    if let Some(scripts) = root.get_mut("scripts").and_then(|v| v.as_object_mut()) {
        let before = scripts.len();
        scripts.retain(|name, _| !PUBLISH_SCRIPTS.contains(&name.as_str()));
        changed |= scripts.len() != before;
    }
    changed
}

/// Rewrite every `jsr:` specifier into the alias of the npm package that JSR
/// serves it as, which any installer can read.
fn rewrite_jsr_dependencies(
    project_dir: &Path,
    manifest_json: &mut serde_json::Value,
) -> miette::Result<bool> {
    let mut changed = false;
    for field in DEP_FIELDS {
        let Some(deps) = manifest_json
            .get_mut(field)
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        for (key, value) in deps.iter_mut() {
            let Some(spec) = value.as_str() else {
                continue;
            };
            let parsed = aube_registry::jsr::parse_jsr_spec(key, spec).map_err(|reason| {
                miette!(
                    "{} declares `{key}` in `{field}`, which cannot be published: {reason}",
                    project_dir.join("package.json").display(),
                )
            })?;
            let Some(jsr) = parsed else {
                continue;
            };
            let range = jsr.range.map(|range| format!("@{range}"));
            let exported = format!("npm:{}{}", jsr.npm_name, range.unwrap_or_default());
            *value = serde_json::Value::String(exported);
            changed = true;
        }
    }
    Ok(changed)
}

/// The name `manifest` is published under.
pub(crate) fn published_name(manifest: &PackageJson) -> miette::Result<String> {
    let manifest_name = manifest
        .name
        .as_deref()
        .ok_or_else(|| miette!("package.json has no `name`"))?;
    Ok(manifest
        .extra
        .get("publishConfig")
        .and_then(|value| value.as_object())
        .and_then(|config| config.get("name"))
        .and_then(|value| value.as_str())
        .unwrap_or(manifest_name)
        .to_string())
}

/// Where a package is published to.
pub(crate) struct PublishRegistry {
    pub(crate) url: String,
    /// What sets the registry of the package's scope, where that decided.
    pub(crate) scope_set_in: Option<&'static str>,
}

/// The registry that `name` is published to. `manifest` is its `package.json`,
/// where that is at hand.
///
/// A registry that is set for the scope, in `publishConfig` or in the
/// configuration, comes before `--registry`, as in npm, pnpm 10, 11 and 12: a
/// private package must not reach another registry because of an option meant for
/// the rest of a workspace. An option that repeats `publishConfig.registry` changes
/// nothing.
pub(crate) fn publish_registry(
    manifest: Option<&PackageJson>,
    name: &str,
    typed: Option<&str>,
    config: &NpmConfig,
) -> PublishRegistry {
    let publish_config = manifest.and_then(|manifest| manifest.extra.get("publishConfig"));
    let named = |key: &str| {
        publish_config?
            .get(key)?
            .as_str()
            .filter(|url| !url.is_empty())
    };
    let scope = name.split_once('/').map(|(scope, _)| scope);
    let scope = scope.filter(|scope| scope.starts_with('@'));
    let own = scope.and_then(|scope| named(&format!("{scope}:registry")));
    // The route that installs of `jsr:` packages take is no place to publish to.
    let configured = scope
        .and_then(|scope| config.scoped_registry(scope))
        .filter(|url| *url != aube_registry::jsr::JSR_DEFAULT_REGISTRY);
    let general = named("registry").map(normalize_registry_url_pub);
    let typed = typed.filter(|url| general != Some(normalize_registry_url_pub(url)));
    let (url, scope_set_in) = match (own, typed, configured) {
        (Some(own), ..) => (own, Some("`publishConfig`")),
        (None, Some(_), Some(configured)) => (configured, Some("the configuration")),
        (None, Some(typed), None) => (typed, None),
        (None, None, _) => {
            let url = general.as_deref();
            (url.unwrap_or_else(|| config.registry_for(name)), None)
        }
    };
    PublishRegistry {
        url: normalize_registry_url_pub(url),
        scope_set_in,
    }
}

/// Stops where `registry` is no address, as npm and pnpm do. A variable that is empty
/// or missing in `registry=${VAR}` must not send a package anywhere else.
pub(crate) fn ensure_registry_address(registry: &str) -> miette::Result<()> {
    let is_address = |url: reqwest::Url| matches!(url.scheme(), "http" | "https");
    if reqwest::Url::parse(registry).is_ok_and(is_address) {
        return Ok(());
    }
    let what = match registry {
        "/" => "the `registry` setting is empty".to_string(),
        other => format!("`{}` is not the address of a registry", redact_url(other)),
    };
    Err(miette!(
        help = "set `registry` to the address of a registry, or pass `--registry <url>`",
        "{what}"
    ))
}

fn apply_publish_config_overrides(manifest_json: &mut serde_json::Value) -> bool {
    let Some(root) = manifest_json.as_object_mut() else {
        return false;
    };
    let Some(config) = root
        .get_mut("publishConfig")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    // In `publishConfig`'s own key order, which is where pnpm appends them;
    // `retain` keeps the remaining keys in order too.
    let is_override = |key: &str| PUBLISH_CONFIG_OVERRIDES.contains(&key);
    let overrides: Vec<(String, serde_json::Value)> = config
        .iter()
        .filter(|(key, _)| is_override(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    config.retain(|key, _| !is_override(key));
    if overrides.is_empty() {
        return false;
    }
    if config.is_empty() {
        root.shift_remove("publishConfig");
    }
    root.extend(overrides);
    true
}

/// Rewrite every `workspace:` specifier into the range a registry consumer
/// would install. Member discovery is lazy, so a manifest without
/// `workspace:` specs never reads the workspace.
pub(crate) fn rewrite_workspace_dependencies(
    project_dir: &Path,
    manifest_json: &mut serde_json::Value,
) -> miette::Result<bool> {
    let manifest_path = project_dir.join("package.json");
    let Some(root) = manifest_json.as_object_mut() else {
        return Ok(false);
    };
    let mut members: Option<WorkspaceMembers> = None;
    let mut changed = false;
    for field in DEP_FIELDS {
        let peer = field == "peerDependencies";
        let Some(deps) = root
            .get_mut(field)
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        for (key, value) in deps.iter_mut() {
            let Some(spec) = value.as_str() else {
                continue;
            };
            // pnpm finds the protocol anywhere in a peer range
            // (`^1.0.0 || workspace:>`) but only as a prefix elsewhere.
            let carries_protocol = if peer {
                spec.contains("workspace:")
            } else {
                aube_util::pkg::is_workspace_spec(spec)
            };
            if !carries_protocol {
                continue;
            }
            if members.is_none() {
                members = Some(WorkspaceMembers::discover(project_dir)?);
            }
            let members = members.as_ref().expect("members discovered above");
            let exported = export_workspace_spec(key, spec, peer, project_dir, members)
                .map_err(|reason| {
                    miette!(
                        code = aube_codes::errors::ERR_AUBE_WORKSPACE_PKG_NOT_FOUND,
                        help = "a published manifest cannot carry `workspace:`; every such dependency must name a workspace member with a `version`",
                        "{} declares `{key}: {spec}` in `{field}`, which cannot be published: {reason}",
                        manifest_path.display(),
                    )
                })?;
            *value = serde_json::Value::String(exported);
            changed = true;
        }
    }
    Ok(changed)
}

/// Name → version of every workspace member, the workspace root included
/// (install lets members depend on the root with `workspace:*` too).
struct WorkspaceMembers {
    root: Option<PathBuf>,
    versions: HashMap<String, Option<String>>,
}

impl WorkspaceMembers {
    fn discover(project_dir: &Path) -> miette::Result<Self> {
        let Some(root) = crate::dirs::find_workspace_root(project_dir) else {
            return Ok(Self {
                root: None,
                versions: HashMap::new(),
            });
        };
        let member_dirs = aube_workspace::find_workspace_packages(&root)
            .map_err(miette::Report::new)
            .wrap_err("failed to discover workspace packages")?;
        let mut versions: HashMap<String, Option<String>> = HashMap::new();
        for dir in std::iter::once(root.clone()).chain(member_dirs) {
            let manifest_path = dir.join("package.json");
            if !manifest_path.is_file() {
                continue;
            }
            let manifest = PackageJson::from_path(&manifest_path).map_err(miette::Report::new)?;
            let Some(name) = manifest.name else {
                continue;
            };
            // Same tie-break as pnpm's workspace lookup: a later duplicate
            // only replaces an earlier one that had no version.
            let slot = versions.entry(name).or_insert(None);
            if slot.is_none() {
                *slot = manifest.version;
            }
        }
        Ok(Self {
            root: Some(root),
            versions,
        })
    }

    fn version(&self, name: &str) -> Result<&str, String> {
        match self.versions.get(name) {
            Some(Some(version)) => Ok(version.as_str()),
            Some(None) => Err(format!("workspace package `{name}` has no `version` field")),
            None => match &self.root {
                Some(root) => Err(format!(
                    "`{name}` is not a package in the workspace at {}",
                    root.display()
                )),
                None => Err(format!("`{name}` cannot be resolved outside a workspace")),
            },
        }
    }
}

/// The `^` / `~` a sentinel range keeps, or `None` when `range` is an
/// explicit range that publishes as written.
fn sentinel_operator(range: &str) -> Option<&'static str> {
    match range {
        "" | "*" => Some(""),
        "^" => Some("^"),
        "~" => Some("~"),
        _ => None,
    }
}

fn export_workspace_spec(
    key: &str,
    spec: &str,
    peer: bool,
    project_dir: &Path,
    members: &WorkspaceMembers,
) -> Result<String, String> {
    use aube_util::pkg::WorkspaceSpec;
    let Some(parsed) = aube_util::pkg::parse_workspace_spec(spec) else {
        // Only a peer range reaches here: the protocol sits mid-range.
        return export_peer_range(key, spec, members);
    };
    match parsed {
        WorkspaceSpec::Path(rel) => {
            let (name, version) = read_path_member(&project_dir.join(rel))?;
            Ok(if name == key {
                version
            } else {
                format!("npm:{name}@{version}")
            })
        }
        // pnpm resolves an aliased sentinel inside `peerDependencies`
        // differently from every other field: 10.x through 11.24 publish
        // `workspace:a@~` as `1.2.3a@~` (not a valid range), later 11.x as
        // `npm:a@*`, which drops the operator the author wrote. Peers take
        // the same path as dependencies here, giving `npm:a@~1.2.3`.
        WorkspaceSpec::Alias { name, range } => {
            let version = members.version(name)?;
            Ok(match sentinel_operator(range) {
                Some(op) if name == key => format!("{op}{version}"),
                Some(op) => format!("npm:{name}@{op}{version}"),
                None => format!("npm:{name}@{range}"),
            })
        }
        WorkspaceSpec::Range(_) if peer => export_peer_range(key, spec, members),
        WorkspaceSpec::Range(range) => {
            let version = members.version(key)?;
            Ok(match sentinel_operator(range) {
                Some(op) => format!("{op}{version}"),
                None => range.to_string(),
            })
        }
    }
}

/// pnpm's peer rewrite (`resolvePeerWorkspaceSemver`): the first
/// `workspace:` in the range, with an optional comparator and no version
/// after it, becomes that comparator plus the member's version
/// (`workspace:>= || ^3` → `>=4.5.6 || ^3`); with a version after it, the
/// protocol is just dropped.
fn export_peer_range(key: &str, spec: &str, members: &WorkspaceMembers) -> Result<String, String> {
    let version = members.version(key)?;
    let Some(at) = spec.find("workspace:") else {
        return Ok(spec.to_string());
    };
    let tail = &spec[at + "workspace:".len()..];
    let op_len = [">=", "<=", "^", "~", "*", ">", "<"]
        .iter()
        .find(|op| tail.starts_with(**op))
        .map_or(0, |op| op.len());
    let (op, rest) = tail.split_at(op_len);
    let has_version = rest
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || matches!(c, 'x' | 'X' | '*'));
    if has_version {
        return Ok(format!("{}{tail}", &spec[..at]));
    }
    let op = if op == "*" { "" } else { op };
    Ok(format!("{}{op}{version}{rest}", &spec[..at]))
}

fn read_path_member(dir: &Path) -> Result<(String, String), String> {
    let manifest_path = dir.join("package.json");
    if !manifest_path.is_file() {
        return Err(format!("no package.json at {}", dir.display()));
    }
    let manifest = PackageJson::from_path(&manifest_path).map_err(|e| e.to_string())?;
    let name = manifest
        .name
        .ok_or_else(|| format!("{} has no `name` field", manifest_path.display()))?;
    let version = manifest
        .version
        .ok_or_else(|| format!("{} has no `version` field", manifest_path.display()))?;
    Ok((name, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// A workspace whose members cover the plain, scoped, and aliased
    /// targets, plus a catalog entry that is itself a `workspace:` spec.
    fn workspace() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            &root.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\ncatalog:\n  b: workspace:~\n  is-number: ^7.0.0\n",
        );
        write(
            &root.join("package.json"),
            r#"{"name":"root","private":true}"#,
        );
        write(
            &root.join("packages/a/package.json"),
            r#"{"name":"a","version":"1.2.3"}"#,
        );
        write(
            &root.join("packages/b/package.json"),
            r#"{"name":"b","version":"0.4.0"}"#,
        );
        write(
            &root.join("packages/ui/package.json"),
            r#"{"name":"@scope/ui","version":"3.4.5"}"#,
        );
        tmp
    }

    /// Write `manifest` as `dir/package.json`, then export it.
    fn export(dir: &Path, manifest: serde_json::Value) -> miette::Result<serde_json::Value> {
        write(&dir.join("package.json"), &manifest.to_string());
        let mut manifest = manifest;
        export_manifest(dir, &mut manifest)?;
        Ok(manifest)
    }

    #[test]
    fn workspace_and_catalog_specs_become_registry_ranges_in_every_field() {
        let tmp = workspace();
        let consumer = tmp.path().join("packages/consumer");
        let out = export(
            &consumer,
            serde_json::json!({
                "name": "consumer",
                "version": "1.0.0",
                "dependencies": {
                    "a": "workspace:*",
                    "@scope/ui": "workspace:^",
                    "card": "workspace:a@*",
                    "scoped": "workspace:@scope/ui@~",
                    "a-range": "workspace:a@^1.0.0",
                    "by-path": "workspace:../ui",
                    "is-number": "catalog:",
                    "b": "catalog:",
                },
                "devDependencies": {"a": "workspace:~", "@scope/ui": "workspace:^3.0.0"},
                "optionalDependencies": {"a": "workspace:a@^"},
                "peerDependencies": {
                    "a": "workspace:^",
                    "a-tilde": "workspace:a@~",
                    "@scope/ui": "workspace:>= || ^1.0.0",
                    "b": "^0.1.0 || workspace:>",
                },
            }),
        )
        .unwrap();
        assert_eq!(
            out["dependencies"],
            serde_json::json!({
                "a": "1.2.3",
                "@scope/ui": "^3.4.5",
                "card": "npm:a@1.2.3",
                "scoped": "npm:@scope/ui@~3.4.5",
                "a-range": "npm:a@^1.0.0",
                "by-path": "npm:@scope/ui@3.4.5",
                "is-number": "^7.0.0",
                "b": "~0.4.0",
            })
        );
        assert_eq!(
            out["devDependencies"],
            serde_json::json!({"a": "~1.2.3", "@scope/ui": "^3.0.0"})
        );
        assert_eq!(
            out["optionalDependencies"],
            serde_json::json!({"a": "^1.2.3"})
        );
        assert_eq!(
            out["peerDependencies"],
            serde_json::json!({
                "a": "^1.2.3",
                "a-tilde": "npm:a@~1.2.3",
                "@scope/ui": ">=3.4.5 || ^1.0.0",
                "b": "^0.1.0 || >0.4.0",
            })
        );
    }

    #[test]
    fn a_registry_named_for_the_scope_comes_before_every_other() {
        let own = "https://own.example.com/npm/";
        let (typed, general) = ("https://typed.example.com/", "https://general.example.com/");
        let configured = "https://configured.example.com/";
        let mut config = NpmConfig {
            registry: "https://default.example.com/".to_string(),
            ..NpmConfig::default()
        };
        let scope = ("@private".to_string(), configured.to_string());
        config.scoped_registries.extend([scope]);
        let registry = |name: &str, publish_config: serde_json::Value, typed: Option<&str>| {
            let manifest = serde_json::json!({ "name": name, "publishConfig": publish_config });
            let manifest = PackageJson::from_slice(manifest.to_string().as_bytes()).unwrap();
            publish_registry(Some(&manifest), name, typed, &config).url
        };
        let both = || serde_json::json!({ "@acme:registry": own, "registry": general });
        assert_eq!(registry("@acme/ui", both(), None), own);
        assert_eq!(registry("@acme/ui", both(), Some(typed)), own);
        let unslashed = serde_json::json!({ "@acme:registry": own.trim_end_matches('/') });
        assert_eq!(registry("@acme/ui", unslashed, None), own);
        // Another scope, and no scope.
        for name in ["@other/ui", "ui", "acme/ui"] {
            assert_eq!(registry(name, both(), Some(typed)), typed, "{name}");
            assert_eq!(registry(name, both(), None), general, "{name}");
        }
        let none = || serde_json::json!({ "access": "public" });
        assert_eq!(registry("@acme/ui", none(), None), config.registry);
        // A scope that the configuration has a registry for.
        assert_eq!(registry("@private/ui", none(), None), configured);
        assert_eq!(registry("@private/ui", none(), Some(typed)), configured);
        assert_eq!(registry("@private/ui", both(), Some(typed)), configured);
        assert_eq!(registry("@private/ui", both(), None), general);
        // The option repeats `publishConfig.registry`.
        assert_eq!(registry("@private/ui", both(), Some(general)), general);
        let unslashed = general.trim_end_matches('/');
        assert_eq!(registry("@private/ui", both(), Some(unslashed)), general);
        let key = serde_json::json!({ "@private:registry": own });
        assert_eq!(registry("@private/ui", key, Some(typed)), own);
    }

    #[test]
    fn workspace_spec_naming_a_non_member_is_an_error() {
        let tmp = workspace();
        let consumer = tmp.path().join("packages/consumer");
        let err = export(
            &consumer,
            serde_json::json!({"name": "consumer", "dependencies": {"missing": "workspace:*"}}),
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("`missing: workspace:*`")
                && message.contains("not a package in the workspace"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn jsr_specs_become_aliases_of_their_npm_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            &root.join("pnpm-workspace.yaml"),
            "catalog:\n  '@std/path': jsr:^1.1.0\n",
        );
        let out = export(
            root,
            serde_json::json!({
                "name": "app",
                "dependencies": {"@std/fs": "jsr:^1.0.0", "@std/path": "catalog:", "left": "1"},
                "devDependencies": {"yaml": "jsr:@std/yaml"},
                "optionalDependencies": {"toml": "jsr:@std/toml@next"},
                "peerDependencies": {"@std/fs": "jsr:1"},
            }),
        );
        assert_eq!(
            out.unwrap(),
            serde_json::json!({
                "name": "app",
                "dependencies": {
                    "@std/fs": "npm:@jsr/std__fs@^1.0.0",
                    "@std/path": "npm:@jsr/std__path@^1.1.0",
                    "left": "1",
                },
                "devDependencies": {"yaml": "npm:@jsr/std__yaml"},
                "optionalDependencies": {"toml": "npm:@jsr/std__toml@next"},
                "peerDependencies": {"@std/fs": "npm:@jsr/std__fs@1"},
            })
        );
        let unscoped = serde_json::json!({"name": "app", "dependencies": {"fs": "jsr:^1.0.0"}});
        let error = export(root, unscoped).unwrap_err().to_string();
        assert!(
            error.contains("`fs` in `dependencies`") && error.contains("jsr:@scope/name"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn publish_config_fields_replace_top_level_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let out = export(
            tmp.path(),
            serde_json::json!({
                "name": "local",
                "main": "src/index.ts",
                "publishConfig": {"name": "published", "main": "dist/index.js", "access": "public"},
            }),
        )
        .unwrap();
        assert_eq!(
            out,
            serde_json::json!({
                "name": "published",
                "main": "dist/index.js",
                "publishConfig": {"access": "public"},
            })
        );
    }
}
