//! Which file a package without `exports` is loaded from.
//!
//! Node reads `main`, then `index.js`, and never `module`. The two files a package names
//! there can differ in more than their format: `isobject` exports a function from one and
//! an object holding it from the other. So `main` is what the bundle takes.
//!
//! `module` is the way out for a package whose `main` a bundle can't hold. A UMD file
//! passes `require` to a function, and a `require("./part")` through that parameter is a
//! plain call: nothing says which file it means until it runs.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rolldown::plugin::{
    HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn, HookUsage, Plugin, PluginContext,
    PluginContextResolveOptions,
};
use rolldown_common::ImportKind;
use rolldown_utils::url::clean_url;

use super::absent::package_of;
use super::bundle::{canonicalize_for_bundler, requires_through_a_parameter};
use super::native::resolve_package_root;

/// What the bundler's own resolver reads. [`MainFile`] holds the rest of the rule, so a
/// bundler that takes one needs the other.
pub fn fields() -> Option<Vec<String>> {
    Some(vec!["main".to_string()])
}

#[derive(Debug, Default)]
pub struct MainFile {
    manifests: Mutex<HashMap<PathBuf, Option<Manifest>>>,
    /// Per file a `main` led to, whether a bundle can't hold it.
    unbundlable: Mutex<HashMap<String, bool>>,
}

#[derive(Debug, Clone)]
struct Manifest {
    exports: bool,
    module: Option<PathBuf>,
}

impl MainFile {
    fn manifest(&self, dir: &Path) -> Option<Manifest> {
        let mut known = self.manifests.lock().ok()?;
        if let Some(found) = known.get(dir) {
            return found.clone();
        }
        let found = nub_core::package_json::load::<serde_json::Value>(dir.join("package.json"))
            .ok()
            .map(|manifest| Manifest {
                exports: manifest.get("exports").is_some_and(|map| !map.is_null()),
                module: manifest["module"].as_str().map(|file| dir.join(file)),
            });
        known.insert(dir.to_path_buf(), found.clone());
        found
    }

    /// The package directory `specifier` names, and the `module` file its manifest offers.
    /// `None` when an `exports` map or a file of that name answers instead.
    fn module_file(&self, specifier: &str, importer: &str) -> Option<(PathBuf, PathBuf)> {
        let importer = Path::new(clean_url(importer));
        let dir = if let Some(package) = package_of(specifier) {
            let root = resolve_package_root(importer, package)?;
            if self.manifest(&root)?.exports {
                return None;
            }
            root.join(specifier[package.len()..].trim_start_matches('/'))
        } else if specifier.starts_with('.') {
            importer.parent()?.join(specifier)
        } else {
            return None;
        };
        let module = self.manifest(&dir)?.module?;
        Some((canonicalize_for_bundler(&dir), module))
    }

    fn is_unbundlable(&self, file: &str) -> bool {
        let known = |known: &HashMap<String, bool>| known.get(file).copied();
        if let Some(answer) = self.unbundlable.lock().ok().and_then(|all| known(&all)) {
            return answer;
        }
        let answer = std::fs::read_to_string(clean_url(file))
            .is_ok_and(|source| requires_through_a_parameter(file, &source));
        if let Ok(mut all) = self.unbundlable.lock() {
            all.insert(file.to_string(), answer);
        }
        answer
    }
}

impl Plugin for MainFile {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:main-file")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if !matches!(
            args.kind,
            ImportKind::Import | ImportKind::DynamicImport | ImportKind::Require
        ) {
            return Ok(None);
        }
        let Some((dir, module)) = args
            .importer
            .and_then(|importer| self.module_file(args.specifier, importer))
        else {
            return Ok(None);
        };
        let resolve = async |specifier: &str| {
            let options = PluginContextResolveOptions {
                import_kind: args.kind,
                ..Default::default()
            };
            ctx.resolve(specifier, args.importer, Some(options)).await
        };
        // An alias or a tsconfig path can lead out of the package, and then this isn't the
        // one being loaded.
        if let Ok(main) = resolve(args.specifier).await?
            && (main.external.is_external()
                || !Path::new(main.id.as_str()).starts_with(&dir)
                || !self.is_unbundlable(&main.id))
        {
            return Ok(None);
        }
        let module = resolve(&module.to_string_lossy()).await?;
        Ok(module.ok().map(HookResolveIdOutput::from_resolved_id))
    }
}
