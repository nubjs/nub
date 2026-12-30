//! Keep a call that only asks whether a URI is well formed.
//!
//! `try { decodeURIComponent(text); return true } catch { return false }` uses no result.
//! The bundler and the minifier count the four functions that throw a `URIError` as free of
//! side effects, with no setting for it, so they drop the call and the answer is always yes.
//! A call through `globalThis` is an ordinary one to both.

use std::borrow::Cow;

use oxc_allocator::Allocator;
use oxc_ast::ast::{CallExpression, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::SourceType;
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::bundle::{SourceEdit, apply_source_inserts};

#[derive(Debug)]
pub struct UriChecks;

impl Plugin for UriChecks {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:uri-checks")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let javascript = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        );
        let code = javascript
            .then(|| call_as_member(clean_url(args.id), args.code))
            .flatten();
        Ok(code.map(|code| HookTransformOutput {
            code: Some(code),
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}

fn call_as_member(path: &str, source: &str) -> Option<String> {
    if !source.contains("codeURI") {
        return None;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return None;
    }
    let semantic = SemanticBuilder::new().build(&parsed.program).semantic;
    let scoping = semantic.scoping();
    if scoping.symbol_names().any(|name| name == "globalThis") {
        return None;
    }
    let mut calls = Calls {
        scoping,
        found: Vec::new(),
    };
    calls.visit_program(&parsed.program);
    let edits: Vec<_> = calls
        .found
        .into_iter()
        .map(|at| SourceEdit::insert(at, "globalThis.".into()))
        .collect();
    (!edits.is_empty()).then(|| apply_source_inserts(source, edits))
}

struct Calls<'s> {
    scoping: &'s Scoping,
    found: Vec<usize>,
}

impl<'a> Visit<'a> for Calls<'_> {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &it.callee
            && matches!(
                id.name.as_str(),
                "decodeURI" | "decodeURIComponent" | "encodeURI" | "encodeURIComponent"
            )
            && id
                .reference_id
                .get()
                .is_some_and(|id| self.scoping.get_reference(id).symbol_id().is_none())
        {
            self.found.push(id.span.start as usize);
        }
        walk::walk_call_expression(self, it);
    }
}
