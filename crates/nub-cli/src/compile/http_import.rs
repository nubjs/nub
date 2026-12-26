//! Whether a compiled program can import `node:http` without Node's `fetch` client.
//!
//! An import of a builtin makes Node read every property of it, once, to fill the import's
//! names. Three names of `node:http` are getters that load the whole client: 28 ms on a
//! machine where `require("node:http")` takes 3 (nodejs/node#59686). `compile-bootstrap.cjs`
//! can leave those three out of that one reading, and everything else about the import stays
//! Node's own. What is left to settle here is whether anything would miss them.

use std::collections::{BTreeMap, BTreeSet};

use oxc_ast::AstKind;
use oxc_ast::ast::{Expression, ImportDeclarationSpecifier};
use oxc_span::SourceType;

/// The names whose getters load `fetch`.
const FETCH_NAMES: [&str; 3] = ["WebSocket", "CloseEvent", "MessageEvent"];

/// One emitted chunk: its code, and the chunks it imports statically.
pub struct Chunk<'a> {
    pub code: &'a str,
    pub imports: Vec<&'a str>,
}

/// Whether the program imports `node:http` before its first line runs, and nothing in
/// `chunks` or `verbatim`, the scripts shipped as they are, can see one of
/// [`FETCH_NAMES`] through such an import.
///
/// The first half is not only about the gain. The bootstrap acts on the next reading of
/// those names, whoever makes it, and only a graph that is about to load is sure to be next.
pub fn can_skip_fetch<'a>(
    entry: &str,
    chunks: &BTreeMap<&str, Chunk<'_>>,
    mut verbatim: impl Iterator<Item = &'a [u8]>,
) -> bool {
    let mut at_start = BTreeSet::new();
    let mut pending = vec![entry];
    while let Some(name) = pending.pop() {
        if let Some(chunk) = chunks.get(name)
            && at_start.insert(name)
        {
            pending.extend(&chunk.imports);
        }
    }
    let mut imported = false;
    for (name, chunk) in chunks {
        match http_use(chunk.code) {
            Use::None => {}
            Use::Import => imported |= at_start.contains(name),
            Use::MayReadFetchNames => return false,
        }
    }
    imported && !verbatim.any(|bytes| may_read_fetch_names(&String::from_utf8_lossy(bytes)))
}

#[derive(Debug, PartialEq)]
enum Use {
    None,
    Import,
    MayReadFetchNames,
}

fn is_http(specifier: &str) -> bool {
    matches!(specifier, "node:http" | "http")
}

fn mentions_http(code: &str) -> bool {
    ['"', '\'', '`'].iter().any(|quote| {
        code.contains(&format!("{quote}node:http{quote}"))
            || code.contains(&format!("{quote}http{quote}"))
    })
}

fn http_use(code: &str) -> Use {
    if !mentions_http(code) {
        return Use::None;
    }
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, code, SourceType::mjs()).parse();
    if parsed.panicked {
        return Use::MayReadFetchNames;
    }
    let semantic = oxc_semantic::SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program)
        .semantic;
    let nodes = semantic.nodes();
    let is_fetch = |name: &str| FETCH_NAMES.contains(&name);
    let mut found = Use::None;
    for node in nodes.iter() {
        let reads_fetch = match node.kind() {
            AstKind::ImportDeclaration(it) if is_http(&it.source.value) => it
                .specifiers
                .iter()
                .flatten()
                .any(|specifier| match specifier {
                    ImportDeclarationSpecifier::ImportSpecifier(it) => {
                        is_fetch(it.imported.name().as_str())
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => false,
                    // Anything but a plain read of another name could reach all of them.
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(it) => semantic
                        .scoping()
                        .get_resolved_references(it.local.symbol_id())
                        .any(|reference| match nodes.parent_kind(reference.node_id()) {
                            AstKind::StaticMemberExpression(read) => is_fetch(&read.property.name),
                            _ => true,
                        }),
                }),
            AstKind::ExportNamedDeclaration(it)
                if it.source.as_ref().is_some_and(|it| is_http(&it.value)) =>
            {
                it.specifiers
                    .iter()
                    .any(|it| is_fetch(it.local.name().as_str()))
            }
            AstKind::ExportAllDeclaration(it) if is_http(&it.source.value) => true,
            // Its value is the whole namespace.
            AstKind::ImportExpression(it) => match &it.source {
                Expression::StringLiteral(it) if is_http(&it.value) => true,
                Expression::TemplateLiteral(it)
                    if it.quasis.iter().any(|part| is_http(&part.value.raw)) =>
                {
                    true
                }
                _ => continue,
            },
            _ => continue,
        };
        if reads_fetch {
            return Use::MayReadFetchNames;
        }
        found = Use::Import;
    }
    found
}

/// The same question about a script nothing here parses, answered from its text. A wrong
/// yes costs the program a few milliseconds.
fn may_read_fetch_names(code: &str) -> bool {
    mentions_http(code)
        && FETCH_NAMES
            .iter()
            .chain(&["*as", "* as", "export*", "export *", "import("])
            .any(|needle| code.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_code_that_could_miss_a_name_keeps_the_fetch_client() {
        for code in [
            "import 'node:http';",
            "import { get, createServer as make } from 'http'; make(get);",
            "import http from 'node:http'; http.WebSocket; http[name];",
            "import * as http from 'node:http'; http.get(http.STATUS_CODES?.[404]);",
            "export { get, default as http } from 'node:http';",
        ] {
            assert_eq!(http_use(code), Use::Import, "{code}");
        }
        for code in [
            "import { WebSocket as Socket } from 'node:http';",
            "import * as http from 'node:http'; http.CloseEvent;",
            "import * as http from 'node:http'; http[name];",
            "import * as http from 'node:http'; use(http);",
            "import * as http from 'node:http'; export { http };",
            "export { MessageEvent } from 'node:http';",
            "export * from 'node:http';",
            "const http = await import('http');",
            "const http = await import(`node:http`);",
        ] {
            assert_eq!(http_use(code), Use::MayReadFetchNames, "{code}");
        }
        for code in [
            "import { get } from 'node:https'; get('http');",
            "const http = require('node:http'); http.WebSocket;",
        ] {
            assert_eq!(http_use(code), Use::None, "{code}");
        }
    }

    #[test]
    fn the_import_has_to_come_before_the_first_line_of_the_program() {
        let http = "import { get } from 'node:http'; export const it = get;";
        let decide = |entry: &str, shared: &str, later: &str, verbatim: &str| {
            let chunk = |code, imports| Chunk { code, imports };
            let chunks = BTreeMap::from([
                ("entry.mjs", chunk(entry, vec!["shared.mjs", "node:fs"])),
                ("shared.mjs", chunk(shared, vec!["entry.mjs"])),
                ("later.mjs", chunk(later, vec!["shared.mjs"])),
            ]);
            can_skip_fetch("entry.mjs", &chunks, [verbatim.as_bytes()].into_iter())
        };
        assert!(decide(http, "", "", ""));
        assert!(decide("", http, "", ""), "through a shared chunk");
        assert!(decide(http, "", http, "require('http')"));
        assert!(!decide("", "", http, ""), "only a later chunk imports it");
        assert!(!decide("", "", "", ""));
        assert!(!decide(http, "", "export * from 'http';", ""));
        assert!(!decide(http, "", "", "import*as h from\"http\""));
    }
}
