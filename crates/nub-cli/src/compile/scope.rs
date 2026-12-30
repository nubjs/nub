//! What the names in a module reach when it runs.
//!
//! `declare const __dirname: string` tells TypeScript of a name that the file doesn't
//! define. Nothing of it is left at run time, so a use of `__dirname` in that file reaches
//! what Node gives the module. Every pass that asks whose a name is asks here, which
//! `clippy.toml` sees to.

use std::path::Path;

use oxc_ast::ast::{IdentifierReference, Program};
use oxc_semantic::{Reference, Scoping, Semantic, SemanticBuilder, SymbolId};
use oxc_span::SourceType;

/// The names of a module, without the ones that only TypeScript is told of.
pub(super) fn names<'a>(program: &'a Program<'a>) -> Semantic<'a> {
    build(program, false)
}

/// The same, with the nodes of the tree they are in.
pub(super) fn names_and_nodes<'a>(program: &'a Program<'a>) -> Semantic<'a> {
    build(program, true)
}

/// The names of a file as Rolldown finds them. It reads every file as JavaScript once its
/// types are gone: `.cjs` and `.cts` as a sloppy script, where a function declared in a block
/// is a variable of the whole file, and any other as strict code.
pub(super) fn in_the_bundle(path: &str, program: &mut Program<'_>) -> Scoping {
    program.source_type = match Path::new(path).extension().and_then(|ext| ext.to_str()) {
        Some("cjs" | "cts") => SourceType::cjs(),
        _ => SourceType::mjs(),
    };
    names(program).into_scoping()
}

/// Whether a statement at the top of a module would find one of `names` to be the
/// module's own. A function's is out of its reach, a UMD factory's parameter for one, and
/// a type is gone when the module runs.
pub(super) fn declares_one_of(scoping: &Scoping, names: &[&str]) -> bool {
    names.iter().any(|name| {
        scoping
            .get_root_binding((*name).into())
            .is_some_and(|symbol| scoping.symbol_flags(symbol).is_value())
    })
}

/// Whether a name is none of the module's own, so that it stands for what Node has.
pub(super) fn is_free(scoping: &Scoping, name: &IdentifierReference<'_>) -> bool {
    let reference = name.reference_id.get();
    reference.is_some_and(|id| !scoping.has_binding(id))
}

#[expect(
    clippy::disallowed_methods,
    reason = "the one place that builds them, and takes out what `declare` adds"
)]
fn build<'a>(program: &'a Program<'a>, nodes: bool) -> Semantic<'a> {
    let mut semantic = SemanticBuilder::new()
        .with_build_nodes(nodes)
        .build(program)
        .semantic;
    forget_the_told(semantic.scoping_mut());
    semantic
}

/// Leave each use of a name that is only declared for TypeScript without a binding, as it
/// is at run time.
fn forget_the_told(scoping: &mut Scoping) {
    let root = scoping.root_scope_id();
    let all = scoping.get_bindings(root).values().copied();
    let told: Vec<_> = all.filter(|it| is_only_told(scoping, *it)).collect();
    for symbol in told {
        let name = scoping.symbol_name(symbol).to_string();
        for id in scoping.get_resolved_reference_ids(symbol).to_vec() {
            let used = scoping.get_reference(id);
            if !used.is_value() {
                continue;
            }
            let free = Reference::new(used.node_id(), used.scope_id(), used.flags());
            *scoping.get_reference_mut(id) = free;
            scoping.delete_resolved_reference(symbol, id);
            scoping.add_root_unresolved_reference(name.as_str().into(), id);
        }
        scoping.remove_binding(root, name.as_str().into());
    }
}

/// A `declare namespace f` can also add types to a function that is there.
fn is_only_told(scoping: &Scoping, symbol: SymbolId) -> bool {
    let flags = scoping.symbol_flags(symbol);
    let all = scoping.symbol_redeclarations(symbol);
    let own = all
        .iter()
        .any(|it| it.flags.is_value() && !it.flags.is_ambient());
    flags.is_value() && flags.is_ambient() && !own
}

#[cfg(test)]
mod tests {
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;

    use super::*;

    #[test]
    fn a_name_that_only_typescript_is_told_of_is_not_the_modules_own() {
        for (source, own) in [
            ("declare const it: string;", false),
            ("declare function it(name: string): any;", false),
            ("interface it {}\ndeclare var it: it;", false),
            ("interface it {}\nconst it = 1;", true),
            (
                "function it() {}\ndeclare namespace it { let name: string; }",
                true,
            ),
            ("import it = require('it');", true),
        ] {
            let source = format!("{source}\nit;\n");
            let allocator = Allocator::default();
            let program = Parser::new(&allocator, &source, SourceType::ts()).parse();
            let semantic = names(&program.program);
            let scoping = semantic.scoping();
            assert_eq!(declares_one_of(scoping, &["it"]), own, "{source}");
            let free = scoping.root_unresolved_references().contains_key("it");
            assert_eq!(free, !own, "{source}");
        }
    }
}
