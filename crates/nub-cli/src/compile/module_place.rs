//! `module.filename` and `module.path` in a bundled CommonJS file.
//!
//! The bundler gives each file a `module` that holds only `exports`. In Node the two are the
//! file's `__filename` and `__dirname`, so they are written as those before anything else
//! reads the source. What is known about the one spelling then holds for the other.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::ast::{AssignmentTarget, Expression, StaticMemberExpression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, SourceType, Span};
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::bundle::{SourceEdit, apply_source_inserts, node_classifies_as_commonjs};
use super::loads::{Loads, untyped};
use super::scope;

const NAMES: [(&str, &str); 2] = [("filename", "__filename"), ("path", "__dirname")];

#[derive(Debug, Default)]
pub struct ModulePlace {
    pub loads: Arc<Mutex<Loads>>,
}

impl Plugin for ModulePlace {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:module-place")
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
            .then(|| {
                let untyped = untyped(&self.loads, args.id);
                by_free_name(clean_url(args.id), args.code, untyped)
            })
            .flatten();
        Ok(code.map(|code| HookTransformOutput {
            code: Some(code),
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}

fn by_free_name(path: &str, source: &str, untyped: bool) -> Option<String> {
    let written = |name: &str| {
        ["module.", "module?."]
            .iter()
            .any(|own| source.contains(&format!("{own}{name}")))
    };
    if !NAMES.iter().any(|(name, _)| written(name)) {
        return None;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    let syntax = ModuleSyntax::of(&parsed.program);
    if parsed.panicked || !node_classifies_as_commonjs(path, syntax, untyped) {
        return None;
    }
    let semantic = scope::names(&parsed.program);
    let scoping = semantic.scoping();
    let mut reads = Reads {
        scoping,
        found: Vec::new(),
        assigned: false,
    };
    reads.visit_program(&parsed.program);
    if reads.assigned || reads.found.is_empty() {
        return None;
    }
    let edits = reads.found.into_iter().map(|(span, free)| {
        let (start, end) = (span.start as usize, span.end as usize);
        SourceEdit {
            at: start,
            replacing: end - start,
            // As long as what it replaces, so that nothing on the line moves.
            text: format!("{free:<width$}", width = end - start),
        }
    });
    Some(apply_source_inserts(source, edits.collect()))
}

struct Reads<'s> {
    scoping: &'s Scoping,
    found: Vec<(Span, &'static str)>,
    assigned: bool,
}

impl Reads<'_> {
    fn name(&self, it: &StaticMemberExpression<'_>) -> Option<&'static str> {
        let Expression::Identifier(id) = it.object.get_inner_expression() else {
            return None;
        };
        let (_, name) = NAMES.iter().find(|(name, _)| it.property.name == *name)?;
        (id.name == "module" && scope::is_free(self.scoping, id)).then_some(name)
    }

    /// Whether `name` is something else where `it` stands.
    fn is_taken(&self, it: &StaticMemberExpression<'_>, name: &'static str) -> bool {
        let Expression::Identifier(id) = it.object.get_inner_expression() else {
            return false;
        };
        let reference = id
            .reference_id
            .get()
            .map(|id| self.scoping.get_reference(id));
        reference.is_some_and(|at| {
            self.scoping
                .find_binding(at.scope_id(), name.into())
                .is_some()
        })
    }
}

impl<'a> Visit<'a> for Reads<'_> {
    fn visit_assignment_target(&mut self, it: &AssignmentTarget<'a>) {
        if let AssignmentTarget::StaticMemberExpression(member) = it {
            self.assigned |= self.name(member).is_some();
        }
        walk::walk_assignment_target(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if let Some(name) = self.name(it)
            && !self.is_taken(it, name)
        {
            self.found.push((it.span(), name));
        }
        walk::walk_static_member_expression(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_can_have_the_name_that_stands_for_the_files() {
        let source = "const at = (__dirname) => [__dirname, module.path];\nat(module.path);\n";
        let code = by_free_name("/app/a.cjs", source, false).unwrap();
        assert!(code.contains("[__dirname, module.path]"), "{code}");
        assert!(code.contains("at(__dirname"), "{code}");
    }
}
