//! What an `import()` gives, where the chunk made for the file can't say it.
//!
//! The names a chunk exports are fixed when it is written. The names of a CommonJS file are
//! known when it has run, so a module that passes them on with `export * from` has them for
//! a static import, and an `import()` of it finds none. There the call leads to a module
//! whose one export is the object that a static `import * as all` gets.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;

use oxc_ast::ast::ImportExpression;
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, HookTransformArgs, HookTransformOutput, HookTransformOutputMap,
    HookTransformReturn, HookUsage, Plugin, PluginContext, PluginContextResolveOptions,
    SharedLoadPluginContext, SharedTransformPluginContext,
};
use rolldown_common::{ImportKind, ModuleType};
use rolldown_utils::url::clean_url;

use super::bundle::{SourceEdit, apply_source_inserts, is_commonjs_file, static_specifier};
use super::parsed::Parsed;
use super::star_exports::passed_on;

/// After a module's path, the id of the one that has all it exports as its default. A
/// `--metafile` report names it that way too.
const ALL: &str = "?all-exports";

#[derive(Debug, Default)]
pub struct ImportCalls {
    /// Per module an `import()` leads to, whether it passes on the names of a CommonJS file.
    passes_on: Mutex<HashMap<String, bool>>,
}

impl ImportCalls {
    async fn passes_on_commonjs(&self, ctx: &PluginContext, module: &str) -> anyhow::Result<bool> {
        let known = self.passes_on.lock().ok();
        if let Some(known) = known.and_then(|all| all.get(module).copied()) {
            return Ok(known);
        }
        let (mut seen, mut queue) = (BTreeSet::new(), vec![module.to_string()]);
        let mut found = false;
        while let Some(module) = queue.pop() {
            if !seen.insert(module.clone()) {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(clean_url(&module)) else {
                continue;
            };
            for (_, specifier) in passed_on(clean_url(&module), &source) {
                let Some(next) = lead(ctx, &specifier, &module, ImportKind::Import).await? else {
                    continue;
                };
                found |= is_commonjs_file(&next);
                queue.push(next);
            }
            if found {
                break;
            }
        }
        if let Ok(mut all) = self.passes_on.lock() {
            all.insert(module.to_string(), found);
        }
        Ok(found)
    }
}

/// The file of the bundle that `specifier` names.
async fn lead(
    ctx: &PluginContext,
    specifier: &str,
    importer: &str,
    import_kind: ImportKind,
) -> anyhow::Result<Option<String>> {
    let options = PluginContextResolveOptions {
        import_kind,
        ..Default::default()
    };
    let found = ctx.resolve(specifier, Some(importer), Some(options));
    let found = found.await?.ok().filter(|found| {
        !found.external.is_external() && Path::new(clean_url(&found.id)).is_absolute()
    });
    Ok(found.map(|found| found.id.to_string()))
}

impl Plugin for ImportCalls {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:import-calls")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::Transform
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        let ours = args.specifier.ends_with(ALL) && Path::new(args.specifier).is_absolute();
        Ok(ours.then(|| HookResolveIdOutput::from_id(args.specifier)))
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let file = args.id.strip_suffix(ALL).map(Path::new);
        let Some(file) = file.and_then(Path::file_name) else {
            return Ok(None);
        };
        // A source map has this text, and shouldn't have a path of the machine.
        let file = serde_json::to_string(&format!("./{}", file.to_string_lossy()))?;
        Ok(Some(HookLoadOutput {
            code: format!("import * as all from {file};\nexport {{ all as default }};\n").into(),
            module_type: Some(ModuleType::Js),
            ..Default::default()
        }))
    }

    async fn transform(
        &self,
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let javascript = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        );
        if !javascript || !Path::new(args.id).is_absolute() {
            return Ok(None);
        }
        let mut edits = Vec::new();
        for call in calls(clean_url(args.id), args.code) {
            let kind = ImportKind::DynamicImport;
            let Some(module) = lead(&ctx, &call.specifier, args.id, kind).await? else {
                continue;
            };
            if self.passes_on_commonjs(&ctx, &module).await? {
                edits.push(SourceEdit {
                    at: call.named.start as usize,
                    replacing: call.named.size() as usize,
                    text: serde_json::to_string(&format!("{module}{ALL}"))?,
                });
                let all = ".then((all) => all.default)".to_string();
                edits.push(SourceEdit::insert(call.end as usize, all));
            }
        }
        if edits.is_empty() {
            return Ok(None);
        }
        Ok(Some(HookTransformOutput {
            code: Some(apply_source_inserts(args.code, edits)),
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}

/// An `import()` of a fixed name.
struct Call {
    specifier: String,
    named: Span,
    end: u32,
}

fn calls(path: &str, source: &str) -> Vec<Call> {
    #[derive(Default)]
    struct Calls(Vec<Call>);
    impl<'a> Visit<'a> for Calls {
        fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
            if it.options.is_none()
                && it.phase.is_none()
                && let Some(specifier) = static_specifier(&it.source)
            {
                self.0.push(Call {
                    specifier,
                    named: it.source.span(),
                    end: it.span.end,
                });
            }
            walk::walk_import_expression(self, it);
        }
    }
    let written = (source.match_indices("import"))
        .any(|(at, import)| source[at + import.len()..].trim_start().starts_with('('));
    if !written {
        return Vec::new();
    }
    let Some(parsed) = Parsed::read(path, source) else {
        return Vec::new();
    };
    let mut calls = Calls::default();
    calls.visit_program(parsed.program());
    calls.0
}
