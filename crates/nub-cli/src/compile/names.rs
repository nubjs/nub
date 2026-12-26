//! Keep a module's own names out of the space Rolldown generates names in.
//!
//! Rolldown prints a CommonJS module inside a wrapper at the chunk's top level, and
//! makes a top-level name unique by adding `$1`, `$2`, … to it. The module's own
//! names stay as they are inside the wrapper, and Rolldown 1.2 does not compare the
//! two sets. A bundler's own output is full of names in that form, so a package that
//! was bundled before it was published meets them in three ways:
//!
//! - **A local hides what a load is printed as.** `require("./context.js")` becomes a
//!   call to `require_context$1`, so
//!   `const require_context$1 = require("./context.js")` becomes a call to itself.
//!   An ES module is loaded through `init_context`, `context_exports` and
//!   `__toCommonJS`, and an `import()` of a CommonJS one through `__toESM`. A
//!   parameter or a nested local does the same, in an ES module too.
//! - **A local is renamed to the name of its sibling.** Rolldown renames a local that
//!   loads a builtin when another module has the same name, so `fs` becomes `fs$1`
//!   beside the module's own `fs$1`. Two `const`s are a `SyntaxError`; two `var`s are
//!   one variable that holds the wrong value.
//! - **A nested `exports` or `module` is renamed to a top-level sibling.** It then
//!   hides the module's own `exports$1`.
//!
//! So the names at risk are renamed in the source, before Rolldown reads it, to a form
//! that Rolldown never generates. Every other name is left alone, because a function's
//! or a class's name is visible to the program.
//!
//! Rolldown fixed this after the pinned version (rolldown/rolldown#10970), so the
//! tests in [`super::bundle`] say whether an upgrade makes this module unnecessary.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::Expression;
use oxc_parser::Parser;
use oxc_semantic::{SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType};
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

/// Applies [`rename_reserved`] to every module of a bundle.
#[derive(Debug)]
pub struct ReservedNames;

impl Plugin for ReservedNames {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:reserved-names")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        let renamed = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        )
        .then(|| rename_reserved(clean_url(args.id), args.code))
        .flatten();
        async move {
            Ok(renamed.map(|code| HookTransformOutput {
                code: Some(code),
                // No line moves, only columns after a renamed identifier.
                map: HookTransformOutputMap::Null,
                ..Default::default()
            }))
        }
    }
}

/// The source with every name at risk renamed, or `None` when there is none.
fn rename_reserved(path: &str, source: &str) -> Option<String> {
    if !names_one(source) {
        return None;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return None;
    }
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program)
        .semantic;
    let (scoping, nodes) = (semantic.scoping(), semantic.nodes());
    let root = scoping.root_scope_id();
    // Rolldown compares an ES module's top-level names with the rest of the chunk.
    let syntax = ModuleSyntax::of(&parsed.program);
    let unbound = scoping.root_unresolved_references();
    let wrapped = !syntax.export
        && (!syntax.is_esm() || unbound.contains_key("module") || unbound.contains_key("exports"));

    // Where the module loads another one: the scopes a wrapper's name is printed in,
    // and the top-level statements whose declarations Rolldown may rename.
    let mut loading_scopes = BTreeSet::new();
    let mut loading_statements = BTreeSet::new();
    let statement_at = |at: u32| {
        let body = &parsed.program.body;
        body.partition_point(|statement| statement.span().end <= at)
    };
    // `{ name }` stands for a key and a variable, and only the variable is renamed.
    let mut shorthands = BTreeSet::new();
    for node in nodes.iter() {
        let load = match node.kind() {
            AstKind::CallExpression(call) => matches!(
                &call.callee,
                Expression::Identifier(callee) if callee.name == "require"
            )
            .then_some(call.span),
            AstKind::ImportExpression(import) => Some(import.span),
            AstKind::ObjectProperty(property) if property.shorthand => {
                shorthands.insert(property.span.start);
                None
            }
            AstKind::BindingProperty(property) if property.shorthand => {
                shorthands.insert(property.span.start);
                None
            }
            AstKind::AssignmentTargetPropertyIdentifier(property) => {
                shorthands.insert(property.binding.span.start);
                None
            }
            _ => None,
        };
        if let Some(span) = load {
            loading_statements.insert(statement_at(span.start));
            for scope in scoping.scope_ancestors(nodes.get_node(node.id()).scope_id()) {
                if !loading_scopes.insert(scope) {
                    break;
                }
            }
        }
    }

    let declared_by_a_load = |symbol: SymbolId| {
        std::iter::once(scoping.symbol_span(symbol))
            .chain(scoping.symbol_redeclarations(symbol).iter().map(|r| r.span))
            .any(|span| loading_statements.contains(&statement_at(span.start)))
    };
    let nested_binding = |name: &str| {
        scoping
            .iter_bindings()
            .any(|(scope, bindings)| scope != root && bindings.contains_key(name))
    };

    let mut fresh: BTreeMap<&str, String> = BTreeMap::new();
    let mut renamed: HashMap<SymbolId, &str> = HashMap::new();
    for (scope, bindings) in scoping.iter_bindings() {
        for (name, &symbol) in bindings {
            let name = name.as_str();
            let base = generated_base(name);
            let stem = base.unwrap_or(name);
            // At the top level Rolldown compares an unsuffixed wrapper's name and a
            // namespace's, so those are not at risk there.
            let printed = if scope == root {
                wrapped && (is_helper_name(stem) || base.is_some() && is_wrapper_name(stem))
            } else {
                is_helper_name(stem) || is_wrapper_name(stem) || stem.ends_with("_exports")
            };
            let hides_a_load = printed && loading_scopes.contains(&scope);
            let takes_a_sibling = || {
                let Some(base) = base.filter(|_| wrapped && scope == root) else {
                    return false;
                };
                (matches!(base, "exports" | "module") && nested_binding(base))
                    || scoping
                        .get_binding(root, base.into())
                        .is_some_and(|sibling| is_wrapper_name(base) || declared_by_a_load(sibling))
            };
            // A name that is also read where nothing binds it can be a sloppy-mode
            // function that its block exports. Renaming half of that would break it.
            if (hides_a_load || takes_a_sibling()) && !unbound.contains_key(name) {
                if !fresh.contains_key(name) {
                    let new = unused_name(name, source, &fresh);
                    fresh.insert(name, new);
                }
                renamed.insert(symbol, name);
            }
        }
    }
    if renamed.is_empty() {
        return None;
    }

    let mut edits: Vec<(usize, usize, &str)> = nodes
        .iter()
        .filter_map(|node| {
            let (span, symbol) = match node.kind() {
                AstKind::BindingIdentifier(id) => (id.span, id.symbol_id.get()?),
                AstKind::IdentifierReference(id) => {
                    let reference = scoping.get_reference(id.reference_id.get()?);
                    (id.span, reference.symbol_id()?)
                }
                _ => return None,
            };
            let name = renamed.get(&symbol)?;
            Some((span.start as usize, span.end as usize, *name))
        })
        .collect();
    edits.sort_unstable();

    let mut out = String::with_capacity(source.len() + edits.len() * 4);
    let mut copied = 0;
    for (start, end, name) in edits {
        out.push_str(&source[copied..start]);
        if shorthands.contains(&(start as u32)) {
            out.push_str(name);
            out.push_str(": ");
        }
        out.push_str(&fresh[name]);
        copied = end;
    }
    out.push_str(&source[copied..]);
    Some(out)
}

/// Whether the text can hold a name at risk at all. It runs on every module.
fn names_one(source: &str) -> bool {
    ["require_", "init_", "_exports", "__toESM", "__toCommonJS"]
        .iter()
        .any(|name| source.contains(name))
        || source.as_bytes().windows(3).any(|at| {
            at[1] == b'$'
                && at[2].is_ascii_digit()
                && (at[0].is_ascii_alphanumeric() || at[0] >= 0x80 || matches!(at[0], b'_' | b'$'))
        })
}

/// What Rolldown calls the wrappers of CommonJS and ES modules.
fn is_wrapper_name(name: &str) -> bool {
    name.starts_with("require_") || name.starts_with("init_")
}

/// What Rolldown converts a loaded module between the two formats with.
fn is_helper_name(name: &str) -> bool {
    matches!(name, "__toESM" | "__toCommonJS")
}

/// `fs` for `fs$1`: the name Rolldown would have started from to generate this one.
pub fn generated_base(name: &str) -> Option<&str> {
    let (base, suffix) = name.rsplit_once('$')?;
    (!base.is_empty() && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        .then_some(base)
}

/// `_fs_1` for `fs$1`: neither a wrapper's name nor one with a generated suffix.
fn unused_name(name: &str, source: &str, fresh: &BTreeMap<&str, String>) -> String {
    let mut new = format!("_{}", name.replace('$', "_"));
    while source.contains(&new) || fresh.values().any(|taken| *taken == new) {
        new.push('_');
    }
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renamed(source: &str) -> Option<String> {
        rename_reserved("/app/lib.js", source)
    }

    /// Every use follows the declaration, and the names a program can see — a
    /// property's key, a string — keep the authored spelling.
    #[test]
    fn a_renamed_local_keeps_its_references_and_its_property_keys() {
        assert_eq!(
            renamed(
                "const fs = require('fs');\n\
                 let fs$1; ({ fs$1 = 3 } = {});\n\
                 const { b: { fs$2 = fs$1 } } = { b: {} };\n\
                 module.exports = { fs$1, fs$2: fs$2, s: 'fs$1', f: (x) => x.fs$1 };\n"
            )
            .as_deref(),
            Some(
                "const fs = require('fs');\n\
                 let _fs_1; ({ fs$1: _fs_1 = 3 } = {});\n\
                 const { b: { fs$2: _fs_2 = _fs_1 } } = { b: {} };\n\
                 module.exports = { fs$1: _fs_1, fs$2: _fs_2, s: 'fs$1', f: (x) => x.fs$1 };\n"
            )
        );
    }

    #[test]
    fn a_new_name_is_one_the_module_does_not_use() {
        assert_eq!(
            renamed("var fs = require('fs'), _fs_1 = 1, fs$1 = 2;").as_deref(),
            Some("var fs = require('fs'), _fs_1 = 1, _fs_1_ = 2;")
        );
    }

    /// Function and class names are visible at run time, so a name nothing can
    /// collide with is not touched.
    #[test]
    fn names_outside_the_bundlers_reach_are_left_alone() {
        for source in [
            // No sibling, or a sibling Rolldown never renames.
            "class Foo$1 {} module.exports = Foo$1;",
            "class Foo {} class Foo$1 extends Foo {} require('x');",
            // Rolldown compares this one with the names it prints.
            "var ts_exports = {}; module.exports = ts_exports; require('x');",
            // Wrapper-like names in a scope that loads nothing.
            "function init_app(init_db) { return init_db; } require('x');",
            "module.exports = function (require_foo) { return require_foo; };",
            // Rolldown compares an ES module's top-level names itself.
            "import fs from 'fs'; const fs$1 = 1; export { fs, fs$1 };",
            "export const __toESM = 1, require_foo$1 = 2; import('x');",
            "'$1'.replace(/a/, 'b$2');",
        ] {
            assert_eq!(renamed(source), None, "{source}");
        }
    }
}
