//! Run a CommonJS file that a module passes on with `export * from`.
//!
//! The bundler makes the call that runs the file part of copying its names, and leaves the
//! copy out where nothing asks for the names. An `import` of the file beside it is a call of
//! its own, in the same place.

use std::borrow::Cow;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::Statement;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, PluginContextResolveOptions, SharedTransformPluginContext,
};
use rolldown_common::{ImportKind, ModuleType};
use rolldown_utils::url::clean_url;

use super::bundle::{SourceEdit, apply_source_inserts, is_commonjs_file};

#[derive(Debug)]
pub struct StarExports;

impl Plugin for StarExports {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:star-exports")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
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
        for (end, specifier) in passed_on(clean_url(args.id), args.code) {
            let options = PluginContextResolveOptions {
                import_kind: ImportKind::Import,
                ..Default::default()
            };
            let found = ctx
                .resolve(&specifier, Some(args.id), Some(options))
                .await?;
            let commonjs = found
                .is_ok_and(|found| !found.external.is_external() && is_commonjs_file(&found.id));
            if commonjs {
                let specifier = serde_json::to_string(&specifier)?;
                edits.push(SourceEdit::insert(end, format!(";import {specifier};")));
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

/// Where each `export * from` ends, and what it names.
fn passed_on(path: &str, source: &str) -> Vec<(usize, String)> {
    let written = (source.match_indices("export"))
        .any(|(at, export)| source[at + export.len()..].trim_start().starts_with('*'));
    if !written {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    let statements = parsed.program.body.iter();
    statements
        .filter_map(|statement| match statement {
            Statement::ExportAllDeclaration(all)
                if all.exported.is_none()
                    && all.with_clause.is_none()
                    && !all.export_kind.is_type() =>
            {
                Some((all.span.end as usize, all.source.value.to_string()))
            }
            _ => None,
        })
        .collect()
}
