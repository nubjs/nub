//! Whether a file's own syntax makes it an ES module, by the rule Node applies to a
//! `.js` or `.ts` file whose package does not say (`ShouldRetryAsESM` in Node's
//! `node_contextify.cc`): it runs as CommonJS unless it holds something CommonJS
//! rejects and an ES module accepts.
//!
//! `nub <file>` asks through the native addon and `nub compile` asks while bundling,
//! so the rule lives here rather than in either.

use oxc_ast::ast::{
    AwaitExpression, BindingIdentifier, Declaration, ExportDefaultDeclarationKind, ForOfStatement,
    FunctionBody, ImportDeclarationSpecifier, MetaProperty, Program, Statement,
    TSModuleDeclaration, TSModuleDeclarationBody, VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};

/// The names Node's CommonJS wrapper declares, which a top-level `const`, `let` or
/// `class` of the same name collides with.
const WRAPPER_NAMES: [&str; 5] = ["exports", "require", "module", "__filename", "__dirname"];

/// What in a program makes it an ES module.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ModuleSyntax {
    /// An `import` that survives type erasure.
    pub import: bool,
    /// An `export` that survives type erasure.
    pub export: bool,
    /// `import.meta`, a top-level `await`, or a top-level binding that takes one of the
    /// CommonJS wrapper's names. Not looked for beside an `import` or `export`, which
    /// settle the question alone.
    pub without_statement: bool,
}

impl ModuleSyntax {
    pub fn of(program: &Program<'_>) -> Self {
        let mut syntax = Self::default();
        for statement in &program.body {
            syntax.import |= is_value_import(statement);
            syntax.export |= is_value_export(statement);
        }
        if !syntax.import && !syntax.export {
            syntax.without_statement =
                evaluates_as_esm(program) || redeclares_a_wrapper_name(program);
        }
        syntax
    }

    pub fn is_esm(self) -> bool {
        self.import || self.export || self.without_statement
    }
}

/// Whether a program holds a top-level `await` or `import.meta`, which no compilation to
/// CommonJS can express.
pub fn evaluates_as_esm(program: &Program<'_>) -> bool {
    let mut scan = EsmExpression::default();
    scan.visit_program(program);
    scan.found
}

/// Whether a statement is an `import` or `export` that type erasure removes.
pub fn is_type_only(statement: &Statement<'_>) -> bool {
    matches!(
        statement,
        Statement::ImportDeclaration(_)
            | Statement::ExportNamedDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::ExportDefaultDeclaration(_)
    ) && !is_value_import(statement)
        && !is_value_export(statement)
}

fn is_value_import(statement: &Statement<'_>) -> bool {
    let Statement::ImportDeclaration(import) = statement else {
        return false;
    };
    // A bare `import "x"` has no specifiers and runs the module.
    !import.import_kind.is_type()
        && import.specifiers.as_ref().is_none_or(|specifiers| {
            specifiers.iter().any(|specifier| match specifier {
                ImportDeclarationSpecifier::ImportSpecifier(it) => !it.import_kind.is_type(),
                _ => true,
            })
        })
}

fn is_value_export(statement: &Statement<'_>) -> bool {
    match statement {
        Statement::ExportDefaultDeclaration(export) => !matches!(
            export.declaration,
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
        ),
        Statement::ExportAllDeclaration(export) => !export.export_kind.is_type(),
        // `export {}` says nothing but "this is a module", which is what it is for.
        Statement::ExportNamedDeclaration(export) => {
            !export.export_kind.is_type()
                && match &export.declaration {
                    Some(Declaration::TSModuleDeclaration(it)) => !holds_only_types(it),
                    Some(_) => true,
                    None => {
                        export.specifiers.is_empty()
                            || export.specifiers.iter().any(|it| !it.export_kind.is_type())
                    }
                }
        }
        _ => false,
    }
}

/// Whether a `namespace` has nothing in it that runs, so erasure removes it whole.
fn holds_only_types(namespace: &TSModuleDeclaration<'_>) -> bool {
    match &namespace.body {
        Some(TSModuleDeclarationBody::TSModuleDeclaration(inner)) => holds_only_types(inner),
        Some(TSModuleDeclarationBody::TSModuleBlock(block)) => {
            block.body.iter().all(|statement| match statement {
                Statement::ExportNamedDeclaration(_) => !is_value_export(statement),
                Statement::TSModuleDeclaration(inner) => holds_only_types(inner),
                Statement::TSInterfaceDeclaration(_) | Statement::TSTypeAliasDeclaration(_) => true,
                _ => false,
            })
        }
        None => false,
    }
}

/// `var` and `function` may repeat a parameter's name, so only the lexical forms count.
fn redeclares_a_wrapper_name(program: &Program<'_>) -> bool {
    struct Names(bool);
    impl<'a> Visit<'a> for Names {
        fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
            self.0 |= WRAPPER_NAMES.contains(&it.name.as_str());
        }
    }

    program
        .body
        .iter()
        .filter_map(|statement| statement.as_declaration())
        .any(|declaration| match declaration {
            Declaration::VariableDeclaration(it) if !it.declare && !it.kind.is_var() => {
                it.declarations.iter().any(|declarator| {
                    let mut names = Names(false);
                    names.visit_binding_pattern(&declarator.id);
                    names.0
                })
            }
            Declaration::ClassDeclaration(it) if !it.declare => it
                .id
                .as_ref()
                .is_some_and(|id| WRAPPER_NAMES.contains(&id.name.as_str())),
            _ => false,
        })
}

#[derive(Default)]
struct EsmExpression {
    found: bool,
    functions: u32,
}

impl EsmExpression {
    fn awaits(&mut self) {
        self.found |= self.functions == 0;
    }
}

impl<'a> Visit<'a> for EsmExpression {
    // Every function's body and every arrow's, an expression one included. Parameters
    // can't hold a top-level `await`.
    fn visit_function_body(&mut self, it: &FunctionBody<'a>) {
        self.functions += 1;
        walk::walk_function_body(self, it);
        self.functions -= 1;
    }

    fn visit_await_expression(&mut self, it: &AwaitExpression<'a>) {
        self.awaits();
        walk::walk_await_expression(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if it.r#await {
            self.awaits();
        }
        walk::walk_for_of_statement(self, it);
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        if it.kind == VariableDeclarationKind::AwaitUsing {
            self.awaits();
        }
        walk::walk_variable_declaration(self, it);
    }

    fn visit_meta_property(&mut self, it: &MetaProperty<'a>) {
        self.found |= it.meta.name == "import";
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn is_esm(path: &str, source: &str) -> bool {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, source, SourceType::from_path(path).unwrap()).parse();
        assert!(!parsed.panicked, "{source}");
        ModuleSyntax::of(&parsed.program).is_esm()
    }

    /// Each answer is Node's own for the file under a package with no `"type"`, except
    /// for `import { type T }`: Node strips the names and keeps the import, and Nub drops
    /// it as TypeScript does.
    #[test]
    fn a_file_is_an_es_module_for_what_commonjs_rejects() {
        for source in [
            "import 'x';",
            "export {};",
            "await 1;",
            "if (await f()) g();",
            "for await (const x of y) z(x);",
            "await using x = y;",
            "import type { T } from './t'; await f();",
            "function f() { return import.meta.url; }",
            "const require = f();",
            "let { a: module } = f();",
            "class exports {}",
            "export default 1;",
            "export namespace N { export const x = 1; }",
            "export namespace N { namespace M { f(); } }",
        ] {
            assert!(is_esm("a.ts", source), "{source}");
        }
        for source in [
            "",
            "require('x');",
            "import('x');",
            "async function f() { await 1; } const g = async () => await f();",
            "var require = f();",
            "{ const module = 1; }",
            "import type { T } from './t';",
            "import { type T } from './t';",
            "export type T = number;",
            "export interface I {}",
            "export default interface I {}",
            "export namespace N { export interface I {} }",
            "export namespace N { namespace M { type T = 1; } }",
            "import fs = require('fs');",
            "declare const module: any;",
        ] {
            assert!(!is_esm("a.ts", source), "{source}");
        }
    }
}
