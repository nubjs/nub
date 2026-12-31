//! The `module` and `exports` of a CommonJS file, where the bundler's differ from Node's.
//!
//! A file can declare them for the case that nothing gave it one:
//!
//! ```js
//! if (typeof module === "undefined") var module = { exports: {} };
//! module.exports = { red };
//! ```
//!
//! A script written for browsers too often starts like this. In Node the two names are
//! parameters of the function around the file, so the `var` declares nothing and the file
//! fills the `module` it was given. The bundler takes the name for a variable of the file's
//! own: what the file exports goes there, and whoever loads it gets an empty object.
//!
//! So the `var` is taken out before anything else reads the source, where the file has no
//! other way to export: it writes `module.exports` through a `module` of its own, or it has
//! an `exports` of its own and never writes the other. `var exports = module.exports = {}`
//! has one, and stays.
//!
//! The bundler's `module` also has no `require`, which some files use in the place of the
//! plain one to keep a bundler from following it: `dynamicRequire(module, "worker_threads")`.
//! A file that reads it, or gives its `module` to a function that can, gets one.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_ast::ast::{
    Argument, ArrowFunctionExpression, BindingPattern, CallExpression, Expression, Function,
    StaticBlock, StaticMemberExpression, VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ScopeFlags, Scoping, SymbolFlags};
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::bundle::{SourceEdit, apply_source_inserts, node_classifies_as_commonjs, splice_point};
use super::loads::{Loads, untyped};
use super::own_files::is_among_the_given;
use super::parsed::Parsed;
use super::scope;

const NAMES: [&str; 2] = ["module", "exports"];

#[derive(Debug, Default)]
pub struct WrapperNames {
    pub loads: Arc<Mutex<Loads>>,
}

impl Plugin for WrapperNames {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:wrapper-names")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let code = matches!(args.module_type, ModuleType::Js | ModuleType::Jsx)
            .then(|| {
                let untyped = untyped(&self.loads, args.id);
                as_node_gives_them(clean_url(args.id), args.code, untyped)
            })
            .flatten();
        Ok(code.map(|code| HookTransformOutput {
            code: Some(code),
            // No line moves: a `var` becomes as many spaces.
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}

fn as_node_gives_them(path: &str, source: &str, untyped: bool) -> Option<String> {
    let declares = NAMES.iter().any(|name| may_declare(source, name));
    let requires = source.contains("module.require") || is_among_the_given(source, "module");
    if !declares && !requires {
        return None;
    }
    let parsed = Parsed::read(path, source)?;
    if !node_classifies_as_commonjs(path, ModuleSyntax::of(parsed.program()), untyped) {
        return None;
    }
    let mut edits = Vec::new();
    if declares {
        edits.extend(vars_taken_out(&parsed, source).into_iter().flatten());
    }
    if requires {
        let mut uses = Requires {
            scoping: parsed.names(),
            found: false,
        };
        uses.visit_program(parsed.program());
        if uses.found {
            let at = splice_point(parsed.program(), source);
            let given = ";module.require = require;".to_string();
            edits.push(SourceEdit::insert(at, given));
        }
    }
    (!edits.is_empty()).then(|| apply_source_inserts(source, edits))
}

fn vars_taken_out(parsed: &Parsed, source: &str) -> Option<Vec<SourceEdit>> {
    let scoping = parsed.names();
    let exports_through = if source.contains("module.exports") {
        "module"
    } else {
        "exports"
    };
    if !is_only_a_var(scoping, exports_through) {
        return None;
    }
    let mut declared = Declared::default();
    declared.visit_program(parsed.program());
    if declared.destructured || declared.at.is_empty() {
        return None;
    }
    let mut edits: Vec<SourceEdit> = declared
        .at
        .iter()
        .map(|at| SourceEdit {
            at: *at as usize,
            replacing: "var".len(),
            text: "   ".to_string(),
        })
        .collect();
    if !declared.beside.is_empty() {
        let names: Vec<&str> = declared.beside.iter().map(String::as_str).collect();
        let still = format!("\n;var {};", names.join(", "));
        edits.push(SourceEdit::insert(source.len(), still));
    }
    Some(edits)
}

/// Whether a file reads `module.require`, or gives its `module` to a function.
struct Requires<'s> {
    scoping: &'s Scoping,
    found: bool,
}

impl Requires<'_> {
    fn is_module(&self, expr: &Expression<'_>) -> bool {
        matches!(expr.get_inner_expression(), Expression::Identifier(id)
            if id.name == "module" && scope::is_free(self.scoping, id))
    }
}

impl<'a> Visit<'a> for Requires<'_> {
    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        self.found |= it.property.name == "require" && self.is_module(&it.object);
        walk::walk_static_member_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let mut given = it.arguments.iter().filter_map(Argument::as_expression);
        self.found |= given.any(|it| self.is_module(it));
        walk::walk_call_expression(self, it);
    }
}

/// The cheap reject: the name right behind a `var`, or behind the comma of a longer one.
fn may_declare(source: &str, name: &str) -> bool {
    source.match_indices(name).any(|(at, _)| {
        let before = source[..at].trim_end();
        before.len() < at && before.ends_with("var") || before.ends_with(',')
    })
}

fn is_only_a_var(scoping: &Scoping, name: &str) -> bool {
    scoping
        .get_root_binding(name.into())
        .map(|symbol| scoping.symbol_flags(symbol))
        .is_some_and(|flags| {
            flags.contains(SymbolFlags::FunctionScopedVariable)
                && !flags.contains(SymbolFlags::Function)
        })
}

/// The `var`s of a file's own scope that declare one of [`NAMES`].
#[derive(Default)]
struct Declared {
    at: Vec<u32>,
    /// What the same `var`s declare besides.
    beside: BTreeSet<String>,
    destructured: bool,
}

impl<'a> Visit<'a> for Declared {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    fn visit_static_block(&mut self, _: &StaticBlock<'a>) {}

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        walk::walk_variable_declaration(self, it);
        if it.kind != VariableDeclarationKind::Var {
            return;
        }
        let names: Vec<_> = it
            .declarations
            .iter()
            .flat_map(|one| one.id.get_binding_identifiers())
            .map(|id| id.name.as_str())
            .collect();
        if !names.iter().any(|name| NAMES.contains(name)) {
            return;
        }
        self.at.push(it.span.start);
        self.destructured |= !it
            .declarations
            .iter()
            .all(|one| matches!(one.id, BindingPattern::BindingIdentifier(_)));
        let beside = names.into_iter().filter(|name| !NAMES.contains(name));
        self.beside.extend(beside.map(str::to_string));
    }
}

#[cfg(test)]
mod tests {
    use super::as_node_gives_them;

    fn written(source: &str) -> Option<String> {
        as_node_gives_them("/app/node_modules/dep/index.js", source, false)
    }

    #[test]
    fn a_var_that_would_take_the_exports_is_taken_out() {
        for (source, expected) in [
            (
                "if (typeof module === 'undefined') var module = {};\nmodule.exports = 1;",
                "if (typeof module === 'undefined')     module = {};\nmodule.exports = 1;",
            ),
            (
                "var exports = exports || {};\nexports.a = 1;",
                "    exports = exports || {};\nexports.a = 1;",
            ),
            (
                "var a = 1, module = module || {}, b;\nmodule.exports = a;",
                "    a = 1, module = module || {}, b;\nmodule.exports = a;\n;var a, b;",
            ),
            (
                "module.exports = 1;\nif (false) { var module; }",
                "module.exports = 1;\nif (false) {     module; }",
            ),
        ] {
            assert_eq!(written(source).as_deref(), Some(expected), "{source}");
        }
    }

    #[test]
    fn a_file_that_exports_anyway_keeps_its_own_names() {
        for source in [
            "var exports = module.exports = {};\nexports.a = 1;",
            "var exports = {};\nif (typeof module !== 'undefined') module.exports = exports;",
            "var module = require('./module');\nexports.a = module.a;",
            "(function (root) { var module = {}; module.exports = root; })(this);",
            "function module() {}\nmodule.exports = 1;",
            "export var module = {};\nmodule.exports = 1;",
        ] {
            assert_eq!(written(source), None, "{source}");
        }
    }

    #[test]
    fn a_module_has_its_require_where_something_can_read_it() {
        let given = |source: &str| {
            let written = written(source)?;
            written.contains(";module.require = require;").then_some(())
        };
        for source in [
            "const fs = module.require('fs');",
            "exports.load = typeof module.require === 'function';",
            "const load = (mod, name) => mod.require(name);\nload(module, 'fs');",
            "define(module, require);",
        ] {
            assert!(given(source).is_some(), "{source}");
        }
        for source in [
            "module.exports = factory(module.exports);",
            "(function (module) { module.require('fs'); load(module); })({});",
            "var module = {};\nload(module);",
            "import fs from 'fs';\nload(module);",
        ] {
            assert!(given(source).is_none(), "{source}");
        }
        assert_eq!(
            written("'use strict';\nload(module);").as_deref(),
            Some("'use strict';;module.require = require;\nload(module);")
        );
    }
}
