//! The entry chunk as a classic script, so its V8 code cache can hold what a start runs.
//!
//! Node stores a module's code cache right after compiling it, before a line has run, so
//! the cache holds only what V8 compiled while parsing, and every function a start calls
//! is compiled again on every start. A `vm.Script` can be asked for its cache at any
//! time. So the entry ships in two files: the script, which is the chunk's own text
//! inside a function, and the module that keeps the chunk's name, its `import.meta` and
//! its imports, and calls that function (`entry_script.mjs`).
//!
//! The module writes the cache after the program has started once, on the machine it
//! runs on. The build never runs the program, and a cross-compiled artifact gains the
//! same as a native one.
//!
//! [`split`] answers `None` for any chunk it cannot express exactly, which then ships as
//! the module it already was.

use std::collections::BTreeSet;

use nub_core::compile::AppFile;
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{
    ExpressionStatement, ImportDeclarationSpecifier, ModuleExportName, Program, Statement,
    VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{NodeId, Semantic};
use oxc_span::{GetSpan, SourceType, Span};

use super::parsed::Parsed;
use super::scope;

/// The module half, with placeholders for the pieces that differ per chunk.
const MODULE: &str = include_str!("entry_script.mjs");

/// Every name this pass introduces into the chunk's scope starts with this.
const PREFIX: &str = "__nubIn";

/// How the module half reads its script: out of the blob, or from the file beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Container {
    SingleExecutable,
    Extracted,
}

struct Split {
    module: String,
    script: String,
}

/// The smallest entry this is worth doing for. About 115 KB of every entry is Nub's own
/// start-up code, which Node's compile cache already holds. Reading and checking the
/// second file costs 2 ms, and a small program's functions take less than that to
/// compile.
pub(super) const MIN_SOURCE_BYTES: usize = 256 * 1024;

/// The oldest target whose Node has everything the module half calls: a compile cache
/// (22.1), `zlib.crc32` (22.2) and `process.getBuiltinModule` (22.3).
pub(super) fn supported(target_node: Option<(u64, u64, u64)>) -> bool {
    target_node.is_some_and(|target| target >= (22, 3, 0))
}

/// Split the chunk `entry` of the payload in place, or leave the payload as it is.
pub(super) fn apply(
    files: &mut Vec<AppFile<Vec<u8>>>,
    entry: &str,
    container: Container,
    min_source_bytes: usize,
) -> bool {
    let script_name = format!("{entry}.script");
    let Some(at) = files.iter().position(|file| file.name == entry) else {
        return false;
    };
    if files[at].bytes.len() < min_source_bytes
        || files
            .iter()
            .any(|file| file.name.eq_ignore_ascii_case(&script_name))
        || statically_cyclic(files, entry)
    {
        return false;
    }
    let Some(split) = std::str::from_utf8(&files[at].bytes)
        .ok()
        .and_then(|code| split(code, &script_name, container))
    else {
        return false;
    };
    files[at] = AppFile::plain(entry, split.module.into_bytes());
    files.push(AppFile::plain(script_name, split.script.into_bytes()));
    true
}

/// Whether evaluating the chunk `entry` first evaluates a chunk that imports it back.
///
/// Such a chunk sees the entry's bindings before the entry has run, which only a real
/// module body can give it: function declarations are hoisted, and a `let` read too
/// early throws. A chunk loaded later, by `import()`, finds every export assigned.
fn statically_cyclic(files: &[AppFile<Vec<u8>>], entry: &str) -> bool {
    let directory = &entry[..entry.rfind('/').map_or(0, |slash| slash + 1)];
    let mut seen = BTreeSet::from([entry.to_string()]);
    let mut pending = vec![entry.to_string()];
    while let Some(name) = pending.pop() {
        let Some(code) = files
            .iter()
            .find(|file| file.name == name)
            .and_then(|file| std::str::from_utf8(&file.bytes).ok())
        else {
            continue;
        };
        let parsed = Parsed::of(code, SourceType::mjs());
        for specifier in parsed.syntax().module_record.requested_modules.keys() {
            // Rolldown names every chunk beside the entry.
            let Some(sibling) = specifier.strip_prefix("./") else {
                continue;
            };
            let sibling = format!("{directory}{sibling}");
            if sibling == entry {
                return true;
            }
            if seen.insert(sibling.clone()) {
                pending.push(sibling);
            }
        }
    }
    false
}

/// Split the ES module `code` into a module and the script it reads from the payload as
/// `script_name`.
fn split(code: &str, script_name: &str, container: Container) -> Option<Split> {
    if code.contains(PREFIX) {
        return None;
    }
    let parsed = Parsed::of(code, SourceType::mjs());
    if parsed.syntax().panicked {
        return None;
    }
    let program = parsed.program();
    let semantic = scope::names_and_nodes(program);

    let nodes = semantic.nodes();
    let scoping = semantic.scoping();

    let text = |span: Span| &code[span.start as usize..span.end as usize];
    // What a removed statement leaves, so that every later line keeps its number.
    let lines = |span: Span| "\n".repeat(text(span).matches('\n').count());
    let mut edits: Vec<(Span, String)> = Vec::new();
    let mut imports = String::new();
    let mut parameters = Vec::new();
    // The binding each import made, and the expression that reads it now.
    let mut bindings = Vec::new();
    let mut exported = Vec::new();
    for statement in &program.body {
        match statement {
            Statement::ImportDeclaration(import) => {
                if import.phase.is_some() {
                    return None;
                }
                // The specifier and any `with { … }` clause, as written.
                let from = text(Span::new(import.source.span.start, import.span.end));
                let from = from.trim_end_matches(';');
                let specifiers = import.specifiers.as_ref().map_or(&[][..], |it| &it[..]);
                if specifiers.is_empty() {
                    imports.push_str(&format!("import {from};\n"));
                } else {
                    let namespace = format!("{PREFIX}{}", parameters.len());
                    imports.push_str(&format!("import * as {namespace} from {from};\n"));
                    for specifier in specifiers {
                        let (local, read) = match specifier {
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                                (&s.local, format!("{namespace}.default"))
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                                (&s.local, namespace.clone())
                            }
                            ImportDeclarationSpecifier::ImportSpecifier(s) => (
                                &s.local,
                                match &s.imported {
                                    ModuleExportName::StringLiteral(name) => {
                                        format!("{namespace}[{}]", text(name.span))
                                    }
                                    name => format!("{namespace}.{}", text(name.span())),
                                },
                            ),
                        };
                        bindings.push((local.symbol_id.get()?, read));
                    }
                    parameters.push(namespace);
                }
                edits.push((import.span, lines(import.span)));
            }
            Statement::ExportNamedDeclaration(export) => {
                if export.source.is_some() || export.declaration.is_some() {
                    return None;
                }
                for specifier in &export.specifiers {
                    let ModuleExportName::IdentifierReference(local) = &specifier.local else {
                        return None;
                    };
                    // A binding assigned once is worth the same as a copy of it. One that
                    // changes later is not, and an import re-exported has no copy to take.
                    let symbol = scoping
                        .get_reference(local.reference_id.get()?)
                        .symbol_id()?;
                    if scoping.symbol_is_mutated(symbol) || scoping.symbol_flags(symbol).is_import()
                    {
                        return None;
                    }
                    exported.push((text(specifier.exported.span()), local.name.as_str()));
                }
                edits.push((export.span, lines(export.span)));
            }
            Statement::ExportAllDeclaration(_) | Statement::ExportDefaultDeclaration(_) => {
                return None;
            }
            _ => {}
        }
    }

    if let Some(hashbang) = &program.hashbang {
        edits.push((hashbang.span, String::new()));
    }

    for (symbol, read) in &bindings {
        for reference in scoping.get_resolved_references(*symbol) {
            if reference.is_write() {
                return None;
            }
            let span = nodes.kind(reference.node_id()).span();
            let (span, read) = match nodes.parent_kind(reference.node_id()) {
                AstKind::ObjectProperty(property) if property.shorthand => {
                    (span, format!("{}:{read}", text(span)))
                }
                // A function read off a namespace must not receive it as `this`.
                AstKind::ParenthesizedExpression(_) => (span, format!("(0,{read})")),
                AstKind::CallExpression(call) if call.callee.span() == span => {
                    (span, format!("(0,{read})"))
                }
                AstKind::TaggedTemplateExpression(tagged) if tagged.tag.span() == span => {
                    (span, format!("(0,{read})"))
                }
                _ => (span, read.clone()),
            };
            edits.push((span, read));
        }
    }

    let mut suspends = false;
    // `<!--` opens a comment in a script and is three operators in a module, so every one
    // must sit where neither reading applies.
    let operators = |span: Span| text(span).matches("<!--").count();
    let mut inert: usize = program
        .comments
        .iter()
        .map(|comment| operators(comment.span))
        .sum();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::MetaProperty(meta) if meta.meta.name == "import" => {
                edits.push((meta.span, format!("{PREFIX}Meta")));
            }
            AstKind::ImportExpression(import) => {
                if import.phase.is_some() {
                    return None;
                }
                let start = import.span.start;
                edits.push((Span::new(start, start + 6), format!("{PREFIX}Import")));
            }
            // The function around the chunk has an `arguments`, and a module has none.
            AstKind::IdentifierReference(name)
                if name.name == "arguments" && !in_a_function(&semantic, node.id()) =>
            {
                return None;
            }
            // Evaluated code can name an import, which no longer has that name.
            AstKind::CallExpression(call) if call.callee.is_specific_id("eval") => return None,
            AstKind::AwaitExpression(_) => suspends |= at_top_level(&semantic, node.id()),
            AstKind::ForOfStatement(each) if each.r#await => {
                suspends |= at_top_level(&semantic, node.id());
            }
            AstKind::VariableDeclaration(declaration)
                if declaration.kind == VariableDeclarationKind::AwaitUsing =>
            {
                suspends |= at_top_level(&semantic, node.id());
            }
            kind @ (AstKind::StringLiteral(_)
            | AstKind::TemplateElement(_)
            | AstKind::RegExpLiteral(_)) => inert += operators(kind.span()),
            _ => {}
        }
    }
    if operators(program.span) != inert {
        return None;
    }

    edits.sort_by_key(|(span, _)| span.start);
    let mut body = String::with_capacity(code.len());
    let mut at = 0;
    for (span, replacement) in &edits {
        if (span.start as usize) < at {
            return None;
        }
        body.push_str(&code[at..span.start as usize]);
        body.push_str(replacement);
        at = span.end as usize;
    }
    body.push_str(&code[at..]);

    let returned: Vec<&str> = exported.iter().map(|(_, local)| *local).collect();
    parameters.push(format!("{PREFIX}Meta"));
    parameters.push(format!("{PREFIX}Import"));
    // On the first line, so that every line of the chunk keeps its number.
    let script = format!(
        "({}function({}){{\"use strict\";{body}\n;return[{}]}})",
        if suspends { "async " } else { "" },
        parameters.join(","),
        returned.join(","),
    );

    // An edit that starts a line with `(` would extend a statement left without its
    // semicolon.
    let allocator = Allocator::default();
    let reparsed = Parser::new(&allocator, &script, SourceType::script()).parse();
    if reparsed.panicked
        || !reparsed.diagnostics.is_empty()
        || expression_statements(&reparsed.program) != expression_statements(program) + 1
    {
        return None;
    }

    let locals: Vec<String> = (0..exported.len())
        .map(|index| format!("{PREFIX}Export{index}"))
        .collect();
    let exports = if exported.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = locals
            .iter()
            .zip(&exported)
            .map(|(local, (name, _))| format!("{local} as {name}"))
            .collect();
        format!(
            "let {};\nexport {{ {} }};\n",
            locals.join(", "),
            names.join(", ")
        )
    };
    let mut arguments = parameters;
    arguments.truncate(arguments.len() - 2);
    arguments.push("import.meta".to_string());
    arguments.push("(specifier, options) => import(specifier, options)".to_string());
    let call = format!(
        "{}{}load()({});",
        if exported.is_empty() {
            String::new()
        } else {
            format!("[{}] = ", locals.join(", "))
        },
        if suspends { "await " } else { "" },
        arguments.join(", "),
    );
    let read = match container {
        Container::SingleExecutable => {
            "Buffer.from(process.getBuiltinModule(\"node:sea\").getRawAsset(NAME)).toString()"
        }
        Container::Extracted => {
            "fs.readFileSync(new URL(NAME.slice(NAME.lastIndexOf(\"/\") + 1), import.meta.url), \"utf8\")"
        }
    };
    let quote = |value: &str| serde_json::to_string(value).expect("a string serializes");
    let module = MODULE
        .replace("/* imports */", &format!("{imports}{exports}"))
        .replace("/* read */", read)
        .replace("\"/* name */\"", &quote(script_name))
        .replace(
            "/* key */",
            &crate::cli::sha256_hex(script.as_bytes())[..16],
        )
        .replace("/* call */", &call);
    Some(Split { module, script })
}

/// Whether a function that has its own `arguments` is around `node`.
fn in_a_function(semantic: &Semantic<'_>, node: NodeId) -> bool {
    semantic
        .nodes()
        .ancestor_kinds(node)
        .any(|kind| matches!(kind, AstKind::Function(_)))
}

fn at_top_level(semantic: &Semantic<'_>, node: NodeId) -> bool {
    !semantic.nodes().ancestor_kinds(node).any(|kind| {
        matches!(
            kind,
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
        )
    })
}

fn expression_statements(program: &Program<'_>) -> usize {
    struct Count(usize);
    impl<'a> Visit<'a> for Count {
        fn visit_expression_statement(&mut self, it: &ExpressionStatement<'a>) {
            self.0 += 1;
            walk::walk_expression_statement(self, it);
        }
    }
    let mut count = Count(0);
    count.visit_program(program);
    count.0
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::*;

    fn payload(files: &[(&str, &str)]) -> Vec<AppFile<Vec<u8>>> {
        files
            .iter()
            .map(|(name, code)| AppFile::plain(*name, code.as_bytes().to_vec()))
            .collect()
    }

    /// Run `main.mjs` of the payload and return what it printed.
    fn run(files: &[AppFile<Vec<u8>>], cache: &Path) -> String {
        let directory = tempfile::tempdir().unwrap();
        for file in files {
            std::fs::write(directory.path().join(&file.name), &file.bytes).unwrap();
        }
        let output = Command::new("node")
            .arg(directory.path().join("main.mjs"))
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_V8_COVERAGE")
            .env("NODE_COMPILE_CACHE", cache)
            .output()
            .expect("Node is required by the compile test suite");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn cached(directory: &Path) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(directory).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                found.extend(cached(&entry.path()));
            } else if entry.file_name().to_string_lossy().starts_with("nub-") {
                found.push(std::fs::read(entry.path()).unwrap());
            }
        }
        found
    }

    const DEP: &str = r#"
export let value = 1;
export const bump = () => { value += 1; };
export function self() { return this === undefined; }
export default class Base { name() { return "base"; } }
const odd = "odd";
export { odd as "an odd name" };
"#;

    #[test]
    fn a_split_chunk_prints_what_the_module_printed_and_leaves_one_cache() {
        let version = Command::new("node")
            .args(["-p", "process.versions.node"])
            .env_remove("NODE_OPTIONS")
            .output()
            .expect("Node is required by the compile test suite");
        let version = String::from_utf8(version.stdout).unwrap();
        let mut version = version.trim().split('.').map(|part| part.parse().unwrap());
        if !supported(Some((
            version.next().unwrap(),
            version.next().unwrap(),
            version.next().unwrap(),
        ))) {
            return;
        }

        let waits = r##"#!/usr/bin/env node
import Base, { value, bump, self, "an odd name" as odd } from "./dep.mjs";
import * as path from "node:path";
import "./side.mjs";
import data from "./data.json" with { type: "json" };
const print = (...values) => console.log(...values);
class Child extends Base { #kept = value; kept() { return this.#kept; } }
const before = { value, odd };
bump();
print(value, before.value, before.odd, new Child().name(), new Child().kept());
print(self(), (self)(), self?.(), [self][0]?.name, typeof missing);
print(import.meta.url.endsWith("/main.mjs"), import.meta.filename === process.argv[1]);
print(typeof import.meta.resolve, this === undefined, path.posix.join("a", "b"), data.ok);
print("<!-- kept -->", hoisted(), (() => { try { undeclared = 1; } catch (e) { return e.name; } })());
function hoisted() { return "hoisted"; }
{
  const { sep } = await import("node:path").then((it) => it.posix);
  print(sep, (await new Function("name", "return import(name)")("node:os")).EOL.length > 0);
}
for await (const each of [Promise.resolve("each")]) print(each);
print(new Error("where").stack.split("\n")[1].match(/main\.mjs:\d+/)[0], globalThis.side);
"##;
        // The chunk a later `import()` loads reads the entry's own exports.
        let shared = r#"
import { value } from "./dep.mjs";
const label = "shared";
function greet(name) { return `${label} ${name} ${value}`; }
import("./lazy.mjs").then((lazy) => console.log(lazy.text));
export { greet, greet as default, label as "a label" };
"#;
        let lazy = r#"
import greet, { greet as same, "a label" as label } from "./main.mjs";
export const text = [greet("a"), same === greet, label].join();
"#;
        for main in [waits, shared] {
            let whole = payload(&[
                ("main.mjs", main),
                ("dep.mjs", DEP),
                ("side.mjs", "globalThis.side = 'side';"),
                ("data.json", r#"{"ok":true}"#),
                ("lazy.mjs", lazy),
            ]);
            let cache = tempfile::tempdir().unwrap();
            let expected = run(&whole, cache.path());
            assert_eq!(cached(cache.path()).len(), 0);

            let mut split = whole;
            assert!(apply(&mut split, "main.mjs", Container::Extracted, 0));
            assert_eq!(run(&split, cache.path()), expected);
            let first = cached(cache.path());
            assert_eq!(first.len(), 1, "the first run stores one cache");
            assert_eq!(run(&split, cache.path()), expected);
            assert_eq!(cached(cache.path()), first, "a later run only reads it");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let folder = std::fs::read_dir(cache.path()).unwrap().next();
                let folder = folder.unwrap().unwrap().path();
                let set = |mode| std::fs::set_permissions(&folder, PermissionsExt::from_mode(mode));
                set(0).unwrap();
                let printed = run(&split, cache.path());
                set(0o700).unwrap();
                assert_eq!(printed, expected, "with a folder that can't be opened");
            }
        }
    }

    #[test]
    fn a_chunk_a_script_cannot_express_ships_as_the_module_it_was() {
        for (code, why) in [
            ("export * from './dep.mjs';", "re-exports a module"),
            ("export { value } from './dep.mjs';", "re-exports a binding"),
            (
                "import { value } from './dep.mjs'; export { value };",
                "re-exports an import",
            ),
            ("export default 1;", "declares its default export"),
            ("let a = 1; export { a }; a = 2;", "reassigns an export"),
            (
                "import { value } from './dep.mjs'; value = 1;",
                "writes to an import",
            ),
            (
                "import { value } from './dep.mjs'; eval('value');",
                "evaluates code",
            ),
            ("(() => typeof arguments)();", "asks for `arguments`"),
            ("const a = 1 <!--b\n; var b;", "decrements after `<!`"),
            (
                "import { self } from './dep.mjs'; var a = 1\nself()",
                "leaves out a semicolon",
            ),
            ("const __nubIn0 = 1;", "uses the pass's own names"),
        ] {
            let mut files = payload(&[("main.mjs", code), ("dep.mjs", DEP)]);
            assert!(
                !apply(&mut files, "main.mjs", Container::Extracted, 0),
                "{why}"
            );
            assert_eq!(files.len(), 2);
            assert_eq!(files[0].bytes, code.as_bytes());
        }
    }

    #[test]
    fn an_entry_that_a_static_import_leads_back_to_stays_a_module() {
        let main = (
            "app/main.mjs",
            "import { b } from './b.mjs'; const a = b; export { a };",
        );
        let back = "import { a } from './main.mjs'; export const c = () => a;";
        let mut cyclic = payload(&[
            main,
            ("app/b.mjs", "export * from './c.mjs'; export const b = 1;"),
            ("app/c.mjs", back),
        ]);
        assert!(!apply(&mut cyclic, "app/main.mjs", Container::Extracted, 0));
        let mut later = payload(&[
            main,
            ("app/b.mjs", "export const b = () => import('./c.mjs');"),
            ("app/c.mjs", back),
        ]);
        assert!(apply(&mut later, "app/main.mjs", Container::Extracted, 0));
    }
}
