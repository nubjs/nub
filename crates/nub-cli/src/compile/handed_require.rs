//! A module that gives its `require` away, and loads others through what comes back.
//!
//! ```js
//! const lazy = require("import-lazy")(require);
//! const chalk = lazy("chalk");
//! ```
//!
//! Or it puts that in the place of `require`, as every package made with `lazy-cache` does:
//!
//! ```js
//! const utils = require("lazy-cache")(require);
//! require = utils;
//! require("concat-stream", "concat");
//! ```
//!
//! The function that got `require` calls it with the name later on, and the program has no
//! `node_modules` to look in. The bundler takes the last line for a plain `require`. So a
//! `require` that is given away knows the modules it can be asked for by name, and one that
//! is assigned to is a variable of the module, as it is under Node.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Result, anyhow};
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, Expression,
    IdentifierReference, ObjectProperty, StaticMemberExpression, UnaryExpression,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{Scoping, SymbolId};
use string_wizard::MagicString;

use nub_phantom_core::builtins::is_builtin;
use nub_phantom_core::module_syntax::ModuleSyntax;

use super::bundle::{node_classifies_as_commonjs, splice_point, static_specifier};
use super::native::require_rebindings;
use super::parsed::Parsed;
use super::scope;

const OWN_NAME: &str = "__nubHandedRequire";
/// The same in `{ require }`.
const OWN_PROPERTY: &str = "require: __nubHandedRequire";

#[derive(Debug)]
pub struct Handed {
    /// Each `require` to write [`OWN_NAME`] for, and what goes there.
    uses: Vec<(u32, u32, &'static str)>,
    /// The names it can be asked for. Not every one is a module: the module gives them to
    /// something that got its `require`, or to one that it assigned to.
    pub asked: BTreeSet<String>,
    /// Whether the module assigns to its `require`.
    pub replaced: bool,
    /// Where the declaration goes.
    start: u32,
}

/// Whether `source` asks for modules by what it made of its `require`, or put in its place.
pub fn hands_it_on(module: &Path, source: &str) -> bool {
    Handed::find(&module.to_string_lossy(), source).is_some()
}

/// The cheap reject.
fn may_apply(code: &str) -> bool {
    code.match_indices("require").any(|(at, name)| {
        let after = code[at + name.len()..].trim_start();
        let assigned = after
            .strip_prefix('=')
            .is_some_and(|rest| !rest.starts_with(['=', '>']));
        assigned || (after.starts_with(')') && code[..at].trim_end().ends_with('('))
    })
}

impl Handed {
    pub fn find(id: &str, source: &str) -> Option<Self> {
        if !may_apply(source) || source.contains(OWN_NAME) {
            return None;
        }
        let parsed = Parsed::read(id, source)?;
        if !node_classifies_as_commonjs(id, ModuleSyntax::of(parsed.program()), false) {
            return None;
        }
        let scoping = parsed.names();
        let free = scoping.root_unresolved_references().get("require")?;
        let assigned = free
            .iter()
            .filter(|&&reference| scoping.get_reference(reference).is_write())
            .count();
        // An assignment of the same `require`, made anew, is taken out.
        let replaced = assigned > 0 && assigned > require_rebindings(id, source).len();
        let mut uses = Uses {
            scoping,
            replaced,
            holders: BTreeSet::new(),
            called: Vec::new(),
            plain: BTreeSet::new(),
            uses: Vec::new(),
        };
        uses.visit_program(parsed.program());
        let mut asked: BTreeSet<String> = uses
            .called
            .into_iter()
            .filter(|(holder, _)| holder.is_none_or(|holder| uses.holders.contains(&holder)))
            .map(|(_, name)| name)
            .collect();
        if replaced {
            // A plain `require` is the bundler's to follow until something takes its place.
            asked.extend(uses.plain);
        }
        (replaced || !asked.is_empty()).then(|| Self {
            uses: uses.uses,
            asked,
            replaced,
            start: splice_point(parsed.program(), source) as u32,
        })
    }

    /// Write it, given which of [`Self::asked`] lead to a module.
    pub fn write(&self, found: &BTreeSet<String>, magic: &mut MagicString<'_>) -> Result<()> {
        let table: String = found
            .iter()
            .map(|name| {
                let name = serde_json::to_string(name).expect("a string serializes");
                format!("{name}: () => require({name}), ")
            })
            .collect();
        for (start, end, text) in &self.uses {
            magic
                .update(*start, *end, *text)
                .map_err(|why| anyhow!("rewriting a `require`: {why}"))?;
        }
        magic.append_left(
            self.start,
            format!(
                ";var {OWN_NAME} = ((modules) => new Proxy(require, {{ apply: (load, _, args) => \
                 Object.hasOwn(modules, args[0]) ? modules[args[0]]() : load(...args) \
                 }}))({{ {table}}});"
            ),
        );
        Ok(())
    }
}

struct Uses<'s> {
    scoping: &'s Scoping,
    /// Whether the module assigns to its `require`.
    replaced: bool,
    /// The variables that hold `require` or what a function made of it.
    holders: BTreeSet<SymbolId>,
    /// Each call by a fixed name, of a variable or of what a function just made of `require`.
    called: Vec<(Option<SymbolId>, String)>,
    plain: BTreeSet<String>,
    uses: Vec<(u32, u32, &'static str)>,
}

impl Uses<'_> {
    fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        let reference = id.reference_id.get()?;
        self.scoping.get_reference(reference).symbol_id()
    }

    fn is_require(&self, expr: &Expression<'_>) -> bool {
        matches!(expr.get_inner_expression(), Expression::Identifier(id)
            if id.name == "require" && scope::is_free(self.scoping, id))
    }

    /// A call that has `require` among its arguments.
    fn is_given_require(&self, expr: &Expression<'_>) -> bool {
        matches!(expr.get_inner_expression(), Expression::CallExpression(call)
            if call.arguments.iter().filter_map(Argument::as_expression)
                .any(|argument| self.is_require(argument)))
    }

    fn hold(&mut self, symbol: Option<SymbolId>, value: &Expression<'_>) {
        if self.is_require(value) || self.is_given_require(value) {
            self.holders.extend(symbol);
        }
    }
}

impl<'a> Visit<'a> for Uses<'_> {
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if it.name == "require" && scope::is_free(self.scoping, it) {
            self.uses.push((it.span.start, it.span.end, OWN_NAME));
        }
    }

    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if it.shorthand && self.is_require(&it.value) {
            self.uses.push((it.span.start, it.span.end, OWN_PROPERTY));
            return;
        }
        walk::walk_object_property(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let name = it.arguments.first().and_then(Argument::as_expression);
        let name = name.and_then(static_specifier);
        let name = name.filter(|name| !is_builtin(name));
        let plain = self.is_require(&it.callee);
        if let Some(name) = name {
            if plain {
                self.plain.insert(name);
            } else if self.is_given_require(&it.callee) {
                self.called.push((None, name));
            } else if let Expression::Identifier(id) = it.callee.get_inner_expression()
                && let Some(symbol) = self.symbol(id)
            {
                self.called.push((Some(symbol), name));
            }
        }
        if plain && !self.replaced {
            // The bundler's to follow.
            return self.visit_arguments(&it.arguments);
        }
        walk::walk_call_expression(self, it);
    }

    /// `require.resolve` and the like are for other passes, which know them by this name.
    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        let known = ["resolve", "main", "cache", "extensions"];
        if !(known.contains(&it.property.name.as_str()) && self.is_require(&it.object)) {
            walk::walk_static_member_expression(self, it);
        }
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if !(it.operator.is_typeof() && self.is_require(&it.argument)) {
            walk::walk_unary_expression(self, it);
        }
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left {
            let symbol = self.symbol(id);
            self.hold(symbol, &it.right);
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&it.id, &it.init) {
            self.hold(id.symbol_id.get(), init);
        }
        walk::walk_variable_declarator(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_modules_own_require_counts() {
        let find = |source: &str| {
            let handed = Handed::find("/app/index.cjs", source);
            handed.map(|it| {
                (
                    it.replaced,
                    it.asked.into_iter().collect::<Vec<_>>().join(","),
                )
            })
        };
        let asks = |names: &str| Some((false, names.to_string()));
        let replaced = |names: &str| Some((true, names.to_string()));
        for (source, expected) in [
            (
                "const l = lazy(require); l('one'); l('two')",
                asks("one,two"),
            ),
            ("let l; l = lazy(require); l('one')", asks("one")),
            ("lazy(require)('one'); require('two')", asks("one")),
            (
                "function f() { require = lazy(require); require('one'); }",
                replaced("one"),
            ),
            (
                "var fn = require; require = other; fn('one'); require = fn",
                replaced("one"),
            ),
            // Nothing is asked for by a name that is there to read.
            ("module.exports = factory(require); other('one')", None),
            ("const l = lazy(require); l(name); l('fs')", None),
            // Another `require`.
            (
                "const f = (require) => { require = lazy(require); require('one'); }",
                None,
            ),
            (
                "let require = lazy(1); require = lazy(require); require('one')",
                None,
            ),
            // The same one.
            (
                "const { createRequire } = require('node:module');\n\
                 require = createRequire(__filename); require('./addon.node')",
                None,
            ),
            ("if (require == null) lazy(require)", None),
        ] {
            assert_eq!(find(source), expected, "{source}");
        }
        let source = "const l = lazy(require); l('one')";
        assert!(Handed::find("/app/index.mjs", source).is_none());
    }
}
