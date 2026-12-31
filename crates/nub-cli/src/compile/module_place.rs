//! What a bundled CommonJS file reads from its `module`: `filename`, `path` and `require`.
//!
//! The bundler gives each file a `module` that holds only `exports`. In Node the three are the
//! file's `__filename`, `__dirname` and `require`, so they are written as those before anything
//! else reads the source. What is known about the one spelling then holds for the other.
//!
//! A file can also give its `module` to a function that asks it for `require`, as in
//! `dynamicRequire(module, "worker_threads")`. For that function the `module` gets one.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use nub_phantom_core::builtins::is_builtin;
use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_ast::ast::{
    Argument, AssignmentTarget, CallExpression, Expression, MemberExpression, NewExpression,
    Program, SimpleAssignmentTarget, Statement, StaticMemberExpression, UnaryExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::Span;
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, PluginContextResolveOptions, SharedTransformPluginContext,
};
use rolldown_common::{ImportKind, ModuleType};
use rolldown_utils::url::clean_url;

use super::bundle::{
    SourceEdit, apply_source_inserts, node_classifies_as_commonjs, splice_point, static_specifier,
};
use super::loads::{Loads, untyped};
use super::own_files::is_among_the_given;
use super::parsed::Parsed;
use super::scope;

const NAMES: [(&str, &str); 3] = [
    ("filename", "__filename"),
    ("path", "__dirname"),
    ("require", "require"),
];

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
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let javascript = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        );
        let found = javascript
            .then(|| {
                let untyped = untyped(&self.loads, args.id);
                Found::read(clean_url(args.id), args.code, untyped)
            })
            .flatten();
        let Some(found) = found else {
            return Ok(None);
        };
        let mut missing = BTreeSet::new();
        for name in found.reads.iter().filter_map(|read| read.asks.as_ref()) {
            let options = PluginContextResolveOptions {
                import_kind: ImportKind::Require,
                ..Default::default()
            };
            if !is_builtin(name)
                && !matches!(
                    ctx.resolve(name, Some(args.id), Some(options)).await,
                    Ok(Ok(_))
                )
            {
                missing.insert(name.clone());
            }
        }
        let code = found.write(args.code, &missing);
        Ok(code.map(|code| HookTransformOutput {
            code: Some(code),
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}

/// One read of the file's own `module`.
#[derive(Debug)]
struct Read {
    span: Span,
    /// What means the same in the file.
    free: &'static str,
    /// The `dep` of `module.require("dep")`.
    asks: Option<String>,
}

#[derive(Debug)]
struct Found {
    reads: Vec<Read>,
    /// The file gives its `module` to a function.
    given: bool,
    /// Where a statement can go in front of the others.
    start: usize,
}

impl Found {
    fn read(path: &str, source: &str, untyped: bool) -> Option<Self> {
        let written = |name: &str| {
            ["module.", "module?."]
                .iter()
                .any(|own| source.contains(&format!("{own}{name}")))
        };
        if !NAMES.iter().any(|(name, _)| written(name)) && !is_among_the_given(source, "module") {
            return None;
        }
        let parsed = Parsed::read(path, source)?;
        let program = parsed.program();
        if !node_classifies_as_commonjs(path, ModuleSyntax::of(program), untyped)
            || makes_a_module(program)
        {
            return None;
        }
        let mut reads = Reads {
            source,
            scoping: parsed.names(),
            found: Vec::new(),
            asks: BTreeMap::new(),
            changed: Vec::new(),
            given: false,
        };
        reads.visit_program(program);
        let Reads {
            scoping,
            mut found,
            changed,
            given,
            ..
        } = reads;
        found.retain(|read| !changed.contains(&read.free));
        // A `require` that the file declares, or puts in its `module`, is another one.
        let other = changed.contains(&"require") || scope::declares_one_of(scoping, &["require"]);
        let given = given && !other;
        (given || !found.is_empty()).then(|| Self {
            reads: found,
            given,
            start: splice_point(program, source),
        })
    }

    /// `source` with the free names in it.
    ///
    /// The build refuses a plain `require` of something that is `missing`, even where the
    /// program never gets to it. One through the `module` stays, and fails when it runs.
    fn write(&self, source: &str, missing: &BTreeSet<String>) -> Option<String> {
        let (left, free): (Vec<_>, Vec<_>) = self.reads.iter().partition(|read| {
            read.asks
                .as_ref()
                .is_some_and(|name| missing.contains(name))
        });
        let mut edits: Vec<SourceEdit> = free
            .into_iter()
            .map(|read| {
                let (start, end) = (read.span.start as usize, read.span.end as usize);
                SourceEdit {
                    at: start,
                    replacing: end - start,
                    // As long as what it replaces, so that nothing on the line moves.
                    text: format!("{:<width$}", read.free, width = end - start),
                }
            })
            .collect();
        if self.given || !left.is_empty() {
            let line = ";module.require = require;".to_string();
            edits.push(SourceEdit::insert(self.start, line));
        }
        (!edits.is_empty()).then(|| apply_source_inserts(source, edits))
    }
}

/// Whether the file goes on with a `module` of its own, as after
/// `var module = { exports: {} }`, which is an assignment by now.
fn makes_a_module(program: &Program<'_>) -> bool {
    program.body.iter().any(|it| {
        matches!(it, Statement::ExpressionStatement(it)
            if matches!(&it.expression, Expression::AssignmentExpression(it)
                if matches!(&it.left, AssignmentTarget::AssignmentTargetIdentifier(id) if id.name == "module")
                    && matches!(it.right, Expression::ObjectExpression(_))))
    })
}

struct Reads<'s> {
    source: &'s str,
    scoping: &'s Scoping,
    found: Vec<Read>,
    /// What each `….require("dep")` asks for, by where the `require` ends, and where the
    /// call goes on.
    asks: BTreeMap<u32, (String, u32)>,
    /// What the file gives another value, or takes away.
    changed: Vec<&'static str>,
    given: bool,
}

impl Reads<'_> {
    fn is_module(&self, it: &Expression<'_>) -> bool {
        matches!(it.get_inner_expression(), Expression::Identifier(id)
            if id.name == "module" && scope::is_free(self.scoping, id))
    }

    fn name(&self, it: &StaticMemberExpression<'_>) -> Option<&'static str> {
        let (_, name) = NAMES.iter().find(|(name, _)| it.property.name == *name)?;
        self.is_module(&it.object).then_some(name)
    }

    /// The same for what is written to, `module["require"]` included.
    fn written(&self, it: &MemberExpression<'_>) -> Option<&'static str> {
        let property = it.static_property_name()?;
        let (_, name) = NAMES.iter().find(|(name, _)| property == *name)?;
        self.is_module(it.object()).then_some(name)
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

    fn give(&mut self, arguments: &[Argument<'_>]) {
        let mut given = arguments.iter().filter_map(Argument::as_expression);
        self.given |= given.any(|it| self.is_module(it));
    }
}

impl<'a> Visit<'a> for Reads<'_> {
    fn visit_simple_assignment_target(&mut self, it: &SimpleAssignmentTarget<'a>) {
        if let Some(member) = it.as_member_expression() {
            self.changed.extend(self.written(member));
        }
        walk::walk_simple_assignment_target(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator.is_delete() {
            let deleted = match it.argument.get_inner_expression() {
                Expression::ChainExpression(chain) => chain.expression.as_member_expression(),
                other => other.as_member_expression(),
            };
            if let Some(MemberExpression::StaticMemberExpression(member)) = deleted {
                self.changed.extend(self.name(member));
            }
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.give(&it.arguments);
        let name = it.arguments.first().and_then(Argument::as_expression);
        if let Expression::StaticMemberExpression(callee) = it.callee.get_inner_expression()
            && callee.property.name == "require"
            && let Some(name) = name.and_then(static_specifier)
        {
            let end = callee.span.end;
            // With the `?.` of `module.require?.("dep")`, which isn't a plain `require`.
            let rest = &self.source[end as usize..];
            let call = rest.trim_start().strip_prefix("?.");
            let call = call.filter(|_| it.optional);
            let goes_on = call.map_or(end, |it| (self.source.len() - it.len()) as u32);
            self.asks.insert(end, (name, goes_on));
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        self.give(&it.arguments);
        walk::walk_new_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if let Some(name) = self.name(it)
            && !self.is_taken(it, name)
        {
            let (asks, end) = self.asks.remove(&it.span.end).unzip();
            self.found.push(Read {
                span: Span::new(it.span.start, end.unwrap_or(it.span.end)),
                free: name,
                asks,
            });
        }
        walk::walk_static_member_expression(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(source: &str) -> Option<String> {
        let missing = BTreeSet::from(["missing".to_string()]);
        Found::read("/app/a.cjs", source, false)?.write(source, &missing)
    }

    #[test]
    fn a_function_can_have_the_name_that_stands_for_the_files() {
        let source = "const at = (__dirname) => [__dirname, module.path];\nat(module.path);\n";
        let code = written(source).unwrap();
        assert!(code.contains("[__dirname, module.path]"), "{code}");
        assert!(code.contains("at(__dirname"), "{code}");
    }

    #[test]
    fn a_module_requires_as_its_file_does() {
        for (source, expected) in [
            (
                "typeof module.require && module?.require('dep');",
                "typeof require        && require        ('dep');",
            ),
            (
                "module.require?.('dep')?.a, module?.require ?.(name);",
                "require         ('dep')?.a, require         ?.(name);",
            ),
            // The build can't follow it, so it stays.
            (
                "'use strict';\nmodule.require('missing'), module.require('dep');",
                "'use strict';;module.require = require;\n\
                 module.require('missing'), require       ('dep');",
            ),
            (
                "module.require = other;\nmodule.filename.replace('missing', '');",
                "module.require = other;\n__filename     .replace('missing', '');",
            ),
        ] {
            assert_eq!(written(source).as_deref(), Some(expected), "{source}");
        }
        for source in [
            "module.require = other;\nmodule.require('dep');\nload(module);",
            "[module.require] = others;\nmodule.require('dep');",
            "module['require'] = other;\nmodule.require('dep');",
            "module.require++;\nmodule.require('dep');",
            "delete module.require;\nmodule.require('dep');",
            "delete module?.require;\nmodule.require('dep');",
            "function require() {}\nmodule.require('dep');\nload(module);",
            "module = { require: other, exports: {} };\nmodule.require('dep');",
        ] {
            assert_eq!(written(source), None, "{source}");
        }
    }

    #[test]
    fn a_module_that_is_given_to_a_function_has_its_require() {
        for source in [
            "const load = (mod, name) => mod.require(name);\nload(module, 'fs');",
            "define(module, require);",
            "new Loader(module);",
        ] {
            let expected = format!(";module.require = require;{source}");
            assert_eq!(written(source), Some(expected), "{source}");
        }
        for source in [
            "module.exports = factory(module.exports);",
            "(function (module) { load(module); })({});",
            "var module = {};\nload(module);",
        ] {
            assert_eq!(written(source), None, "{source}");
        }
    }
}
