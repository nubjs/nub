//! What TypeScript that is compiled to CommonJS imports from a package that ships as files.
//!
//! Such a file has a `require` for each `import`. A name is a property of what the package
//! exports then, and `undefined` where there is none, and the default is `exports.default` of
//! a package that was compiled from an ES module. An `import` that is left for Node has none
//! of that: it knows the names that a scan of the file finds, and one that isn't among them
//! ends the program before its first line. So the import leads to a module of its own, which
//! `require`s the package, and the bundler treats that like any CommonJS file in the bundle.
//!
//! The imports of Node's own modules stay, but for the names that only stand for types, such
//! as `IncomingHttpHeaders` of `http`. `emitDecoratorMetadata` writes the type of a decorated
//! parameter into the program, so there it asks whether such a name has a value.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use nub_phantom_core::builtins::is_builtin;
use oxc_ast::ast::{ImportDeclarationSpecifier, Statement};
use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, HookTransformArgs, HookTransformOutput, HookTransformOutputMap,
    HookTransformReturn, HookUsage, Plugin, PluginContext, PluginContextResolveOptions,
    SharedLoadPluginContext, SharedTransformPluginContext,
};
use rolldown_common::{ImportKind, ModuleType, ResolvedExternal};
use rolldown_utils::url::clean_url;

use super::absent::package_of;
use super::bundle::{
    SourceEdit, apply_source_inserts, blanked, is_es_package, requires_es_modules,
};
use super::main_file::Emits;
use super::native::resolve_package_root;
use super::parsed::Parsed;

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

    fn require_builtin_types(&self, file: &str, source: &str) -> Option<String> {
        // A decorator, and TypeScript that is compiled to CommonJS.
        if !source.contains('@') || self.emits.of(file).is_none() {
            return None;
        }
        let parsed = Parsed::read(file, source)?;
        let names = parsed.names();
        let mut edits = Vec::new();
        for statement in &parsed.program().body {
            let Statement::ImportDeclaration(it) = statement else {
                continue;
            };
            if it.import_kind.is_type() || !is_builtin(&it.source.value) {
                continue;
            }
            for one in it.specifiers.iter().flatten() {
                let ImportDeclarationSpecifier::ImportSpecifier(one) = one else {
                    continue;
                };
                let mut uses = names
                    .get_resolved_references(one.local.symbol_id())
                    .peekable();
                if uses.peek().is_none() || uses.any(|it| it.is_value()) {
                    continue;
                }
                // Stays in the list as a type that nothing uses.
                let mut left = blanked(source, one.span);
                let unused = format!("type {} as __nub_{}", one.imported, one.local.name);
                left.text.insert_str(0, &unused);
                edits.push(left);
                let text = &source[one.span.start as usize..one.span.end as usize];
                let from = serde_json::to_string(&format!("{REQUIRED}{}", it.source.value)).ok()?;
                let import = format!("import {{ {text} }} from {from};").replace('\n', " ");
                edits.push(SourceEdit::insert(it.span.start as usize, import));
            }
        }
        (!edits.is_empty()).then(|| apply_source_inserts(source, edits))
    }
}

impl Plugin for ShippedRequires {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:shipped-requires")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::Transform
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
        if is_one(args.specifier) {
            return Ok(Some(HookResolveIdOutput::from_id(args.specifier)));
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
        let builtin = is_builtin(args.specifier);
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

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let code = self.require_builtin_types(clean_url(args.id), args.code);
        Ok(code.map(|code| HookTransformOutput {
            code: Some(code),
            // No line moves.
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}
