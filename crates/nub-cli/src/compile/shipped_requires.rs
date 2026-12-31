//! What TypeScript that is compiled to CommonJS imports from a package that ships as files.
//!
//! Such a file has a `require` for each `import`. A name is a property of what the package
//! exports then, and `undefined` where there is none, and the default is `exports.default` of
//! a package that was compiled from an ES module. An `import` that is left for Node has none
//! of that: it knows the names that a scan of the file finds, and one that isn't among them
//! ends the program before its first line. So the import leads to a module of its own, which
//! `require`s the package, and the bundler treats that like any CommonJS file in the bundle.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, HookUsage, Plugin, PluginContext, PluginContextResolveOptions,
    SharedLoadPluginContext,
};
use rolldown_common::{ImportKind, ModuleType, ResolvedExternal};
use rolldown_utils::url::clean_url;

use super::absent::package_of;
use super::bundle::{is_es_package, requires_es_modules};
use super::main_file::Emits;
use super::native::resolve_package_root;

/// In front of a specifier, the id of the module that `require`s it.
const REQUIRED: &str = "\0nub-required:";

/// Whether `id` is such a module, which is CommonJS.
pub(super) fn is_one(id: &str) -> bool {
    id.starts_with(REQUIRED)
}

#[derive(Debug)]
pub(super) struct ShippedRequires {
    pub(super) emits: Arc<Emits>,
    pub(super) target_node: Option<(u64, u64, u64)>,
}

impl ShippedRequires {
    /// Whether Node can `require` the package. One that it can't stays an `import`.
    fn can_require(&self, package: &str, importer: &str) -> bool {
        requires_es_modules(self.target_node)
            || resolve_package_root(Path::new(importer), package)
                .is_none_or(|root| !is_es_package(&root))
    }
}

impl Plugin for ShippedRequires {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:shipped-requires")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        let Some(importer) = args.importer else {
            return Ok(None);
        };
        if is_one(importer) {
            return Ok(Some(HookResolveIdOutput {
                id: args.specifier.into(),
                external: Some(ResolvedExternal::Bool(true)),
                ..Default::default()
            }));
        }
        let Some(package) = package_of(args.specifier) else {
            return Ok(None);
        };
        let required = match args.kind {
            ImportKind::Import => self.emits.of(importer).is_some(),
            ImportKind::DynamicImport => self
                .emits
                .of(importer)
                .is_some_and(|emit| emit.requires_dynamic),
            _ => false,
        };
        if !required || !self.can_require(package, clean_url(importer)) {
            return Ok(None);
        }
        let options = PluginContextResolveOptions {
            import_kind: args.kind,
            ..Default::default()
        };
        let found = ctx
            .resolve(args.specifier, args.importer, Some(options))
            .await?;
        // One that `--external` names has another id, by which it is looked up when the
        // program runs.
        let ships = found
            .is_ok_and(|found| found.external.is_external() && found.id.as_str() == args.specifier);
        let builtin = nub_phantom_core::builtins::is_builtin(args.specifier);
        Ok((ships && !builtin)
            .then(|| HookResolveIdOutput::from_id(format!("{REQUIRED}{}", args.specifier))))
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let Some(specifier) = args.id.strip_prefix(REQUIRED) else {
            return Ok(None);
        };
        let specifier = serde_json::to_string(specifier)?;
        Ok(Some(HookLoadOutput {
            code: format!("module.exports = require({specifier});\n").into(),
            module_type: Some(ModuleType::Js),
            ..Default::default()
        }))
    }
}
