//! Whether Node runs a script as the file it is.
//!
//! ```text
//! import settings from "./settings.yaml";   // Node knows no such file
//! import { size } from "./config.json";     // and takes this one only `with { type: "json" }`
//! enum Kind { A }                           // it takes types off, and compiles nothing
//! ```
//!
//! The bundler makes modules of all three. So a script that has one of them, or imports a file
//! that does, is bundled, whatever speaks for its own file: that would stop before its first
//! line.
//!
//! WebAssembly is a module in Node too, of what it exports. In a bundle it's the path of a file.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nub_phantom_core::specifier::{SpecKind, classify};
use oxc_ast::ast::{
    CallExpression, CatchClause, Decorator, ExportAllDeclaration, ExportNamedDeclaration,
    Expression, FormalParameter, ImportDeclaration, ImportDeclarationSpecifier, ImportExpression,
    ImportPhase, JSXElement, JSXFragment, ObjectPropertyKind, TSEnumDeclaration,
    TSExportAssignment, TSImportEqualsDeclaration, TSModuleDeclaration, TryStatement, WithClause,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;

use super::assets::normalize;
use super::bundle::{is_module_extension, percent_decode, static_specifier};
use super::own_shipment::beside;
use super::parsed::Parsed;

/// Whether Node loads `script`, and every file that it imports by a relative name.
pub fn runs(script: &Path) -> bool {
    let mut seen = BTreeSet::new();
    let mut queue = vec![script.to_path_buf()];
    while let Some(file) = queue.pop() {
        if !seen.insert(file.clone()) || !is_module_extension(&file) {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Some(parsed) = Parsed::read(&file, &source) else {
            continue;
        };
        let mut scan = Scan {
            folder: file.parent().unwrap_or(&file),
            names: is_typed(&file).then(|| parsed.names()),
            compiled: false,
            imported: Vec::new(),
        };
        scan.visit_program(parsed.program());
        if scan.compiled {
            return false;
        }
        queue.extend(scan.imported);
    }
    true
}

fn is_typed(file: &Path) -> bool {
    let extension = file.extension().and_then(|it| it.to_str());
    matches!(extension, Some("ts" | "mts" | "cts" | "tsx"))
}

/// Endings of files that Nub makes a module of, and Node doesn't.
const DATA: &[&str] = &["json5", "jsonc", "md", "toml", "txt", "yaml", "yml"];

struct Scan<'m> {
    folder: &'m Path,
    /// The names of a TypeScript file.
    names: Option<&'m Scoping>,
    /// It has something that a build has to compile or load.
    compiled: bool,
    /// The files it imports.
    imported: Vec<PathBuf>,
}

impl Scan<'_> {
    /// `kind` is the `type` that the import gives the file.
    fn import(&mut self, name: &str, kind: Option<&str>) {
        if !matches!(classify(name), SpecKind::Relative) {
            let ending = data_ending(name);
            self.compiled |= ending.is_some() && (ending != kind || kind != Some("json"));
            return;
        }
        let Some(file) = percent_decode(name).map(|name| normalize(&self.folder.join(name))) else {
            return;
        };
        if !file.is_file() {
            // Node adds no ending here, and what isn't there at all is no question of this.
            self.compiled |= beside(self.folder, name).is_some();
            return;
        }
        let ending = file.extension().map(|it| it.to_string_lossy());
        self.compiled |= match (ending.as_deref(), kind) {
            (Some("json"), kind) => kind != Some("json"),
            (None | Some("wasm"), None) => false,
            (Some(_), None) => {
                file.extension()
                    .is_some_and(|it| it == "jsx" || it == "tsx")
                    || !is_module_extension(&file)
            }
            _ => true,
        };
        self.imported.push(file);
    }

    /// WebAssembly has no default export. Its path is one, in a bundle.
    fn default_of(&mut self, name: &str, is_asked: bool) {
        let is_file = matches!(classify(name), SpecKind::Relative);
        self.compiled |= is_asked && is_file && name.ends_with(".wasm");
    }

    fn require(&mut self, name: &str) {
        let Some(file) = matches!(classify(name), SpecKind::Relative)
            .then(|| beside(self.folder, name))
            .flatten()
        else {
            self.compiled |= data_ending(name).is_some_and(|it| it != "json");
            return;
        };
        let ending = file.extension().and_then(|it| it.to_str());
        self.compiled |= match ending {
            None | Some("json" | "node") => false,
            Some(ending) => {
                matches!(ending, "jsx" | "tsx")
                    || !is_module_extension(&file) && DATA.contains(&ending)
            }
        };
        self.imported.push(file);
    }
}

/// The ending of the file of a package that `name` is, when that is no code.
fn data_ending(name: &str) -> Option<&str> {
    let path = match name.strip_prefix('@') {
        Some(scoped) => scoped.split_once('/')?.1,
        None => name,
    };
    let (_, path) = path.split_once('/')?;
    let (_, ending) = path.rsplit_once('.')?;
    (ending == "json" || DATA.contains(&ending)).then_some(ending)
}

fn kind_of<'b>(attributes: Option<&'b WithClause<'_>>) -> Option<&'b str> {
    let mut entries = attributes?.with_entries.iter();
    entries
        .find(|it| it.key.as_arena_str().as_str() == "type")
        .map(|it| it.value.value.as_str())
}

/// `{ with: { type: "json" } }`
fn kind_in<'b>(options: &'b Expression<'_>) -> Option<&'b str> {
    let held = |object: &'b Expression<'_>, name: &str| {
        let Expression::ObjectExpression(object) = object else {
            return None;
        };
        object
            .properties
            .iter()
            .find_map(|property| match property {
                ObjectPropertyKind::ObjectProperty(it) if it.key.is_specific_static_name(name) => {
                    Some(&it.value)
                }
                _ => None,
            })
    };
    match held(held(options, "with")?, "type")? {
        Expression::StringLiteral(kind) => Some(kind.value.as_str()),
        _ => None,
    }
}

impl<'a> Visit<'a> for Scan<'_> {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        if it.import_kind.is_type() {
            return;
        }
        self.import(&it.source.value, kind_of(it.with_clause.as_deref()));
        if it.phase != Some(ImportPhase::Source) {
            self.default_of(
                &it.source.value,
                it.specifiers.iter().flatten().any(|one| match one {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => true,
                    ImportDeclarationSpecifier::ImportSpecifier(it) => {
                        it.imported.name() == "default"
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => false,
                }),
            );
        }
        // A type that is imported as a value is missing where the types are only taken off.
        let Some(names) = self.names else { return };
        self.compiled |= it.specifiers.iter().flatten().any(|one| {
            let is_type = matches!(one, ImportDeclarationSpecifier::ImportSpecifier(it)
                if it.import_kind.is_type());
            let symbol = one.local().symbol_id.get();
            !is_type
                && symbol.is_some_and(|symbol| {
                    let mut uses = names.get_resolved_references(symbol).peekable();
                    uses.peek().is_some() && !uses.any(|it| it.is_value())
                })
        });
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if let Some(from) = it.source.as_ref().filter(|_| !it.export_kind.is_type()) {
            self.import(&from.value, kind_of(it.with_clause.as_deref()));
            let mut names = it.specifiers.iter().map(|it| it.local.name());
            self.default_of(&from.value, names.any(|it| it == "default"));
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        if !it.export_kind.is_type() {
            self.import(&it.source.value, kind_of(it.with_clause.as_deref()));
        }
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Some(name) = static_specifier(&it.source) {
            self.import(&name, it.options.as_ref().and_then(kind_in));
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Some(name) = it.common_js_require() {
            self.require(&name.value);
        }
        walk::walk_call_expression(self, it);
    }

    // The program goes on without what fails in here.
    fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
        let (compiled, imported) = (self.compiled, self.imported.len());
        self.visit_block_statement(&it.block);
        if it.handler.is_some() {
            self.compiled = compiled;
            self.imported.truncate(imported);
        }
        let handler: Option<&CatchClause<'a>> = it.handler.as_deref();
        for block in handler.map(|it| &it.body).into_iter().chain(&it.finalizer) {
            self.visit_block_statement(block);
        }
    }

    fn visit_ts_enum_declaration(&mut self, it: &TSEnumDeclaration<'a>) {
        self.compiled |= !it.declare;
    }

    fn visit_ts_module_declaration(&mut self, it: &TSModuleDeclaration<'a>) {
        self.compiled |= !it.declare;
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        self.compiled |= !it.import_kind.is_type();
    }

    fn visit_ts_export_assignment(&mut self, _: &TSExportAssignment<'a>) {
        self.compiled = true;
    }

    fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
        self.compiled |= it.accessibility.is_some() || it.readonly || it.r#override;
        walk::walk_formal_parameter(self, it);
    }

    fn visit_decorator(&mut self, _: &Decorator<'a>) {
        self.compiled = true;
    }

    fn visit_jsx_element(&mut self, _: &JSXElement<'a>) {
        self.compiled = true;
    }

    fn visit_jsx_fragment(&mut self, _: &JSXFragment<'a>) {
        self.compiled = true;
    }
}

#[cfg(test)]
mod tests {
    use super::super::bundle::canonicalize_for_bundler;
    use super::*;

    #[test]
    fn a_script_runs_as_a_file_unless_a_build_has_to_load_or_compile_a_part_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_for_bundler(dir.path());
        for (name, text) in [
            ("a.json", "{}"),
            ("a.yaml", "a: 1"),
            ("a.css", ""),
            ("a.md", ""),
            ("a.wasm", ""),
            ("plain.js", ""),
            ("addon.node", ""),
            ("folder/index.js", ""),
            ("types.ts", "export type T = 1; export const v = 1;"),
            ("reads-yaml.mjs", "import './a.yaml'"),
            ("enum.ts", "export enum K { A }"),
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        for (name, source, expected) in [
            (
                "1.mjs",
                "import './plain.js'; import 'dep'; import 'node:fs'",
                true,
            ),
            (
                "2.mjs",
                "import a from './a.json' with { type: 'json' }",
                true,
            ),
            ("3.mjs", "import a from './a.json'", false),
            ("4.mjs", "import a from './a.yaml'", false),
            (
                "5.mjs",
                "import a from './a.css' with { type: 'text' }",
                false,
            ),
            ("6.mjs", "export { default } from './a.md'", false),
            ("7.mjs", "export * from './plain'", false),
            ("8.mjs", "import './folder'", false),
            // By an import further on, and a file that isn't there.
            ("9.mjs", "import './reads-yaml.mjs'", false),
            ("10.mjs", "import './missing.yaml'", true),
            ("11.mjs", "if (x) await import('./a.json')", false),
            (
                "12.mjs",
                "await import('./a.json', { with: { type: 'json' } })",
                true,
            ),
            ("13.mjs", "try { await import('./a.json') } catch {}", true),
            (
                "14.mjs",
                "try { await import('./a.json') } finally {}",
                false,
            ),
            ("15.mjs", "import 'dep/a.json'", false),
            (
                "16.mjs",
                "import 'big.js'; import '@a/big.md'; import 'dep/a.js'",
                true,
            ),
            (
                "17.mjs",
                "import { add } from './a.wasm'; import * as a from './a.wasm'; await import('./a.wasm')",
                true,
            ),
            ("18.mjs", "import source a from './a.wasm'", true),
            ("19.mjs", "import path from './a.wasm'", false),
            (
                "20.mjs",
                "export { default as path } from './a.wasm'",
                false,
            ),
            // `require` finds more, and only a text or JSON.
            (
                "1.cjs",
                "require('./plain'); require('./folder'); require('./a.json'); require('./addon.node')",
                true,
            ),
            ("2.cjs", "require('./a.yaml')", false),
            (
                "3.cjs",
                "require('dep/a.json'); require.resolve('./a.yaml')",
                true,
            ),
            ("4.cjs", "const { K } = require('./enum.ts')", false),
            // Types come off. Anything else in TypeScript is compiled.
            (
                "1.ts",
                "import { type T, v } from './types.ts'; const a: T = v",
                true,
            ),
            (
                "2.ts",
                "import { T, v } from './types.ts'; const a: T = v",
                false,
            ),
            (
                "3.ts",
                "import type { T } from './enum.ts'; declare enum K { A }",
                true,
            ),
            ("4.ts", "namespace A { export const b = 1 }", false),
            (
                "5.ts",
                "class A { constructor(private b: number) {} }",
                false,
            ),
            ("6.ts", "@a class A {}", false),
            ("7.cts", "import a = require('./plain.js')", false),
            ("8.tsx", "const a = <b />", false),
        ] {
            let path = root.join(name);
            std::fs::write(&path, source).unwrap();
            assert_eq!(runs(&path), expected, "{name}: {source}");
        }
    }
}
