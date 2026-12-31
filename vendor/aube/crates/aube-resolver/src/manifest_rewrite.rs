//! What becomes of a `package.json` before what it declares is resolved: the project's
//! `packageExtensions`, pnpm 12's `addMissingPeerTypes` and the pnpmfile's `readPackage`,
//! in the order pnpm runs them.
//!
//! A resolve and the comparison of a lockfile with the manifests on disk both read a
//! manifest through here, so neither can expect what the other leaves out. The overrides
//! come later, where it is known what depends on the package.

use crate::package_ext::{apply_package_extensions, selects};
use crate::{DependencyPolicy, Error, ExtensionReach, PackageExtension, ReadPackageHook};
use aube_manifest::PackageJson;
use aube_registry::{PeerDepMeta, VersionMetadata};

/// The manifest of a dependency: a registry's package, or one from an archive, a
/// repository or a copied directory. A linked directory's is never rewritten, as in pnpm.
pub async fn rewrite_dependency(
    mut manifest: VersionMetadata,
    policy: &DependencyPolicy,
    hook: Option<&mut Box<dyn ReadPackageHook>>,
) -> Result<VersionMetadata, Error> {
    apply_package_extensions(&mut manifest, &policy.package_extensions);
    if policy.add_missing_peer_types {
        add_missing_peer_types(&mut manifest);
    }
    if let Some(hook) = hook {
        let label = manifest.name.clone();
        manifest = read_package(hook, manifest, &label).await?;
    }
    // A name in both sections is optional, at the range `dependencies` has for it. So an
    // extension or a hook can make a dependency optional and leave its version alone, as
    // in pnpm.
    for (name, optional) in &mut manifest.optional_dependencies {
        if let Some(range) = manifest.dependencies.remove(name) {
            *optional = range;
        }
    }
    Ok(manifest)
}

/// The manifests of the projects, by importer path, or `None` when nothing rewrites one.
/// Only the lockfile and `node_modules` follow from them: they never go back to disk.
pub async fn rewrite_projects(
    projects: &[(String, PackageJson)],
    policy: &DependencyPolicy,
    mut hook: Option<&mut Box<dyn ReadPackageHook>>,
) -> Result<Option<Vec<(String, PackageJson)>>, Error> {
    let extensions_of = |manifest: &PackageJson| -> Vec<&PackageExtension> {
        let Some(name) = manifest.name.as_deref().filter(|name| !name.is_empty()) else {
            return Vec::new();
        };
        let version = manifest.version.as_deref();
        let extensions = policy.package_extensions.iter();
        extensions
            .filter(|it| it.reach == ExtensionReach::Projects)
            .filter(|it| selects(&it.selector, name, version))
            .collect()
    };
    let is_extended = |(_, manifest): &(String, PackageJson)| !extensions_of(manifest).is_empty();
    if hook.is_none() && !projects.iter().any(is_extended) {
        return Ok(None);
    }
    let mut rewritten = projects.to_vec();
    for (importer, manifest) in &mut rewritten {
        let extensions = extensions_of(manifest);
        if hook.is_none() && extensions.is_empty() {
            continue;
        }
        let label = match manifest.name.as_deref() {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => importer.clone(),
        };
        let mut read = as_version_metadata(manifest, &label)?;
        apply_package_extensions(&mut read, extensions);
        if let Some(hook) = hook.as_deref_mut() {
            read = read_package(hook, read, &label).await?;
        }
        set_dependencies(manifest, read);
    }
    Ok(Some(rewritten))
}

/// pnpm 12's `addMissingPeerTypes`: an optional peer on the types of each peer whose
/// types the package doesn't name itself, by Yarn's rule.
fn add_missing_peer_types(manifest: &mut VersionMetadata) {
    let types: Vec<String> = manifest
        .peer_dependencies
        .keys()
        .filter(|peer| !peer.starts_with("@types/"))
        .map(|peer| match peer.strip_prefix('@') {
            Some(scoped) => format!("@types/{}", scoped.replacen('/', "__", 1)),
            None => format!("@types/{peer}"),
        })
        .filter(|types| {
            !manifest.dependencies.contains_key(types)
                && !manifest.optional_dependencies.contains_key(types)
                && !manifest.peer_dependencies.contains_key(types)
                && !manifest.peer_dependencies_meta.contains_key(types)
        })
        .collect();
    for name in types {
        let optional = PeerDepMeta { optional: true };
        manifest
            .peer_dependencies_meta
            .insert(name.clone(), optional);
        manifest.peer_dependencies.insert(name, "*".to_string());
    }
}

/// `manifest` as the `readPackage` hook returns it.
///
/// Edits to the dependency maps stand. The name, the version and the fields that come with
/// the package's files are given back: pnpm takes a hook that returns no more than the maps.
async fn read_package(
    hook: &mut Box<dyn ReadPackageHook>,
    manifest: VersionMetadata,
    label: &str,
) -> Result<VersionMetadata, Error> {
    let before = VersionMetadata {
        dependencies: Default::default(),
        dev_dependencies: Default::default(),
        optional_dependencies: Default::default(),
        peer_dependencies: Default::default(),
        peer_dependencies_meta: Default::default(),
        ..manifest.clone()
    };
    let after = hook
        .read_package(manifest)
        .await
        .map_err(|e| Error::Registry(label.to_string(), format!("readPackage hook: {e}")))?;
    if after.name != before.name || after.version != before.version {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_HOOK_IDENTITY_REWRITTEN,
            "[pnpmfile] readPackage rewrote {}@{} identity to {}@{}; \
                     aube ignores identity edits",
            before.name,
            before.version,
            after.name,
            after.version,
        );
    }
    Ok(VersionMetadata {
        name: before.name,
        version: before.version,
        dist: before.dist,
        os: before.os,
        cpu: before.cpu,
        libc: before.libc,
        bundled_dependencies: before.bundled_dependencies,
        has_install_script: before.has_install_script,
        has_prepare_script: before.has_prepare_script,
        version_missing: before.version_missing,
        deprecated: before.deprecated,
        ..after
    })
}

/// A project's manifest as the hook and the extensions take one, which is as a registry
/// serves it. A project can be without the name and the version those always have.
fn as_version_metadata(manifest: &PackageJson, label: &str) -> Result<VersionMetadata, Error> {
    let failed = |e: serde_json::Error| {
        Error::Registry(
            label.to_string(),
            format!("failed to read the project's manifest for its rewrites: {e}"),
        )
    };
    let mut value = serde_json::to_value(manifest).map_err(failed)?;
    for (field, missing) in [("name", ""), ("version", "0.0.0")] {
        if !value.get(field).is_some_and(serde_json::Value::is_string) {
            value[field] = missing.into();
        }
    }
    let read = serde_json::from_value(value).map_err(failed)?;
    Ok(VersionMetadata {
        version_missing: manifest.version.is_none(),
        ..read
    })
}

/// Give a project's manifest the dependency maps of `rewritten`.
fn set_dependencies(manifest: &mut PackageJson, rewritten: VersionMetadata) {
    manifest.dependencies = rewritten.dependencies;
    manifest.dev_dependencies = rewritten.dev_dependencies;
    manifest.optional_dependencies = rewritten.optional_dependencies;
    manifest.peer_dependencies = rewritten.peer_dependencies;
    // `PackageJson` keeps this one among the fields it has no slot for.
    if rewritten.peer_dependencies_meta.is_empty() {
        manifest.extra.remove("peerDependenciesMeta");
    } else if let Ok(meta) = serde_json::to_value(&rewritten.peer_dependencies_meta) {
        manifest
            .extra
            .insert("peerDependenciesMeta".to_string(), meta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;

    /// A `readPackage` hook in this process, where the real one is a `node` child.
    struct MockHook<F>(F);

    impl<F> ReadPackageHook for MockHook<F>
    where
        F: FnMut(VersionMetadata) -> Result<VersionMetadata, String> + Send,
    {
        fn read_package<'a>(
            &'a mut self,
            pkg: VersionMetadata,
        ) -> Pin<Box<dyn Future<Output = Result<VersionMetadata, String>> + Send + 'a>> {
            let out = (self.0)(pkg);
            Box::pin(async move { out })
        }
    }

    fn manifest(json: serde_json::Value) -> PackageJson {
        serde_json::from_value(json).unwrap()
    }

    async fn hooked(
        projects: &[(String, PackageJson)],
        hook: impl FnMut(VersionMetadata) -> Result<VersionMetadata, String> + Send + 'static,
    ) -> Result<Vec<(String, PackageJson)>, Error> {
        let mut hook: Box<dyn ReadPackageHook> = Box::new(MockHook(hook));
        let rewritten = rewrite_projects(projects, &Default::default(), Some(&mut hook)).await?;
        Ok(rewritten.expect("a hook rewrites"))
    }

    #[tokio::test]
    async fn a_hook_edits_each_project_by_its_name() {
        let named = |path: &str, name: &str| {
            let json = serde_json::json!({ "name": name });
            (path.to_string(), manifest(json))
        };
        let projects = [
            named(".", "root"),
            named("packages/app", "app"),
            named("packages/lib", "lib"),
        ];
        let rewritten = hooked(&projects, |mut pkg| {
            if pkg.name == "app" {
                let link = "link:../lib".to_string();
                pkg.dependencies.insert("@scope/lib".to_string(), link);
            }
            Ok(pkg)
        })
        .await
        .unwrap();
        assert_eq!(rewritten[1].1.dependencies["@scope/lib"], "link:../lib");
        assert!(rewritten[0].1.dependencies.is_empty());
        assert!(rewritten[2].1.dependencies.is_empty());
    }

    /// Workspace roots are often without a name and a version.
    #[tokio::test]
    async fn a_hook_edits_a_project_without_a_name() {
        let projects = [(".".to_string(), PackageJson::default())];
        let rewritten = hooked(&projects, |mut pkg| {
            let version = "1.0.0".to_string();
            pkg.dependencies.insert("marker".to_string(), version);
            Ok(pkg)
        })
        .await
        .unwrap();
        assert_eq!(rewritten[0].1.dependencies["marker"], "1.0.0");
        assert_eq!(rewritten[0].1.name, None);
    }

    #[tokio::test]
    async fn a_hooks_error_names_the_project() {
        let projects = [(".".to_string(), manifest(serde_json::json!({"name": "x"})))];
        let error = hooked(&projects, |_| Err("boom".to_string())).await;
        match error.unwrap_err() {
            Error::Registry(name, message) => {
                assert_eq!(name, "x");
                assert!(message.contains("readPackage hook"), "{message}");
                assert!(message.contains("boom"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_hook_changes_no_name_or_version() {
        let projects = [(
            ".".to_string(),
            manifest(serde_json::json!({"name": "own"})),
        )];
        let rewritten = hooked(&projects, |mut pkg| {
            pkg.name = "other".to_string();
            pkg.version = "9.9.9".to_string();
            let version = "3.0.1".to_string();
            pkg.dependencies.insert("is-odd".to_string(), version);
            Ok(pkg)
        })
        .await
        .unwrap();
        assert_eq!(rewritten[0].1.name.as_deref(), Some("own"));
        assert_eq!(rewritten[0].1.version, None);
        assert_eq!(rewritten[0].1.dependencies["is-odd"], "3.0.1");
    }

    #[tokio::test]
    async fn an_extension_rewrites_a_project_only_where_it_reaches_projects() {
        let mut projects = [(
            ".".to_string(),
            manifest(serde_json::json!({
                "name": "app",
                "version": "1.2.0",
                "dependencies": { "kept": "^1.0.0" },
            })),
        )];
        let extend = async |projects: &[(String, PackageJson)], selector: &str, reach| {
            let extension = PackageExtension {
                selector: selector.to_string(),
                dependencies: [("kept", "^2.0.0"), ("added", "^1.0.0")]
                    .map(|(name, range)| (name.to_string(), range.to_string()))
                    .into(),
                peer_dependencies: [("host".to_string(), "*".to_string())].into(),
                peer_dependencies_meta: [("host".to_string(), PeerDepMeta { optional: true })]
                    .into(),
                reach,
                ..Default::default()
            };
            let policy = DependencyPolicy {
                package_extensions: vec![extension],
                ..Default::default()
            };
            rewrite_projects(projects, &policy, None).await.unwrap()
        };
        let reach = ExtensionReach::Projects;
        let rewritten = extend(&projects, "app@^1.0.0", reach).await.unwrap();
        let app = &rewritten[0].1;
        assert_eq!(app.dependencies["kept"], "^1.0.0");
        assert_eq!(app.dependencies["added"], "^1.0.0");
        assert_eq!(app.peer_dependencies["host"], "*");
        assert_eq!(
            app.extra["peerDependenciesMeta"]["host"]["optional"],
            serde_json::json!(true)
        );
        let database = extend(&projects, "app@^1.0.0", ExtensionReach::Dependencies).await;
        assert!(database.is_none());
        assert!(extend(&projects, "app@^2.0.0", reach).await.is_none());

        projects[0].1.version = None;
        assert!(extend(&projects, "app@*", reach).await.is_none());
        assert!(extend(&projects, "app", reach).await.is_some());
    }

    #[tokio::test]
    async fn each_peer_without_types_gets_an_optional_peer_on_them() {
        let package = manifest(serde_json::json!({
            "name": "plugin",
            "devDependencies": { "@types/dev": "*" },
            "dependencies": { "@types/own": "^1.0.0" },
            "peerDependencies": {
                "@babel/core": "^7.0.0",
                "@types/node": "*",
                "dev": "*",
                "own": "*",
            },
        }));
        let policy = DependencyPolicy {
            add_missing_peer_types: true,
            ..Default::default()
        };
        let package = VersionMetadata::from_package_json(package);
        let rewritten = rewrite_dependency(package, &policy, None).await.unwrap();
        let peers: Vec<&str> = (rewritten.peer_dependencies.keys())
            .map(String::as_str)
            .collect();
        let types = ["@types/babel__core", "@types/dev"];
        let declared = ["@babel/core", "@types/node", "dev", "own"];
        let mut expected = [types.as_slice(), &declared].concat();
        expected.sort();
        assert_eq!(peers, expected);
        for name in types {
            assert_eq!(rewritten.peer_dependencies[name], "*");
            assert!(rewritten.peer_dependencies_meta[name].optional);
        }
    }
}
