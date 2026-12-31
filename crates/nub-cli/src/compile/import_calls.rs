//! What an `import()` gives, where the chunk made for the file can't say it.
//!
//! The names a chunk exports are fixed when it is written. The names of a CommonJS file are
//! known when it has run, so a module that passes them on with `export * from` has them for
//! a static import, and an `import()` of it finds none. There the call leads to a module
//! whose one export is the object that a static `import * as all` gets.
//!
//! An `import()` of JSON has only a default in Node, and says `{ with: { type: "json" } }`.
//! The bundler gives each key of the file as a name too, and leaves an `import()` that says
//! anything as it is written, to look for a file beside the program.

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
use super::closure::is_bare;
use super::known_imports::says_json;
use super::parsed::Parsed;
use super::star_exports::passed_on;

/// After a module's path, the id of the one that has all it exports as its default. A
/// `--metafile` report names it that way too.
const ALL: &str = "?all-exports";
/// After the path of a JSON file, the id of the module with the file's value as its default.
const JSON: &str = "?json-default";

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
        let ours = [ALL, JSON].iter().any(|it| args.specifier.ends_with(it));
        Ok((ours && Path::new(args.specifier).is_absolute())
            .then(|| HookResolveIdOutput::from_id(args.specifier)))
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let (file, taken) = match (args.id.strip_suffix(ALL), args.id.strip_suffix(JSON)) {
            (Some(file), _) => (file, "* as it"),
            (_, Some(file)) => (file, "it"),
            _ => return Ok(None),
        };
        let Some(file) = Path::new(file).file_name() else {
            return Ok(None);
        };
        // A source map has this text, and shouldn't have a path of the machine.
        let file = serde_json::to_string(&format!("./{}", file.to_string_lossy()))?;
        Ok(Some(HookLoadOutput {
            code: format!("import {taken} from {file};\nexport {{ it as default }};\n").into(),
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
            if call.json {
                if module.ends_with(".json") {
                    edits.push(SourceEdit {
                        at: call.named.start as usize,
                        replacing: call.named.size() as usize,
                        text: serde_json::to_string(&format!("{module}{JSON}"))?,
                    });
                }
            } else if self.passes_on_commonjs(&ctx, &module).await? {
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
    /// What stands between the parentheses.
    named: Span,
    end: u32,
    json: bool,
}

/// Whether this is an `import()` of a JSON file, as Node wants it to be written. The name of a
/// package or a `#name` can lead to one too. Where it doesn't, Node refuses the call, and the
/// program does.
pub(super) fn names_json(import: &ImportExpression<'_>) -> bool {
    import.phase.is_none()
        && import.options.as_ref().is_some_and(says_json)
        && static_specifier(&import.source)
            .is_some_and(|name| name.ends_with(".json") || name.starts_with('#') || is_bare(&name))
}

fn calls(path: &str, source: &str) -> Vec<Call> {
    #[derive(Default)]
    struct Calls(Vec<Call>);
    impl<'a> Visit<'a> for Calls {
        fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
            let json = names_json(it);
            if (json || it.options.is_none() && it.phase.is_none())
                && let Some(specifier) = static_specifier(&it.source)
            {
                let end = it
                    .options
                    .as_ref()
                    .map_or(it.source.span().end, |it| it.span().end);
                self.0.push(Call {
                    specifier,
                    named: Span::new(it.source.span().start, end),
                    end: it.span.end,
                    json,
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
