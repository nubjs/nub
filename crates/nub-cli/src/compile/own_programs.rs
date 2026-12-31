//! Workers and child processes that a program starts by a path of its own.
//!
//! ```text
//! new Worker(join(import.meta.dirname, "resize.ts"));
//! fork(path.resolve(__dirname, "jobs", "mail.js"));
//! ```
//!
//! A file that is only read ships as written: see [`super::own_folder`]. One that is
//! started runs, and what it imports isn't beside it. So it is bundled, as it is when
//! `new Worker(new URL("./resize.ts", import.meta.url))` names it. A script that needs
//! nothing ships as written too, and so does one that asks whether it is the program,
//! which only its own file answers right.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Argument, CallExpression, Expression, NewExpression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType};

use super::bundle::{loads_as_commonjs, splice_point};
use super::own_path::{Around, Names};
use super::own_shipment::imports_what_is_not_shipped;
use super::program_path::names_the_program;

/// One file that a module starts.
#[derive(Debug, PartialEq, Eq)]
pub struct Started {
    /// Where the module has the path, as byte offsets.
    pub at: (usize, usize),
    pub file: PathBuf,
    pub fork: bool,
}

/// What a module starts, and what naming the bundled files takes.
#[derive(Debug, Default)]
pub struct Programs {
    pub started: Vec<Started>,
    /// Where a declaration can go.
    pub splice: usize,
    /// It is an `import`, and a `require` otherwise.
    pub imports: bool,
}

/// The files that `module` starts and that have to be bundled.
pub fn programs(module: &Path, source: &str, tsconfig: Option<&Path>) -> Programs {
    let (workers, forks) = (
        source.contains("worker_threads"),
        source.contains("child_process"),
    );
    if !(workers && source.contains("Worker") || forks && source.contains("fork")) {
        return Programs::default();
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return Programs::default();
    }
    let semantic = SemanticBuilder::new().build(&parsed.program).semantic;
    let commonjs = loads_as_commonjs(module, &parsed.program, tsconfig);
    let mut scan = Scan {
        names: Names::read(
            &parsed.program,
            module,
            semantic.scoping(),
            Around {
                commonjs,
                ..Around::default()
            },
        ),
        module,
        workers,
        forks,
        started: Vec::new(),
    };
    scan.visit_program(&parsed.program);
    Programs {
        started: scan.started,
        splice: splice_point(&parsed.program, source),
        imports: ModuleSyntax::of(&parsed.program).is_esm(),
    }
}

struct Scan<'m, 's> {
    names: Names<'m, 's>,
    module: &'m Path,
    /// The module names the package that a `Worker` or a `fork` is from.
    workers: bool,
    forks: bool,
    started: Vec<Started>,
}

impl Scan<'_, '_> {
    fn start(&mut self, argument: Option<&Argument<'_>>, fork: bool) {
        let Some(argument) = argument.and_then(Argument::as_expression) else {
            return;
        };
        // One of several can't be told apart when the bundle is made.
        let [known] = &self.names.of(argument)[..] else {
            return;
        };
        if let Some(file) = known.path().filter(|file| file != self.module)
            && needs_a_bundle(&file)
        {
            let at = argument.span();
            let at = (at.start as usize, at.end as usize);
            self.started.push(Started { at, file, fork });
        }
    }
}

impl<'a> Visit<'a> for Scan<'_, '_> {
    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        let first = it.arguments.first();
        // `new Worker(new URL("./x", import.meta.url))` is bundled where URLs are.
        let is_url = matches!(first, Some(Argument::NewExpression(_)));
        if self.workers && !is_url && self.names.called(&it.callee) == Some("Worker") {
            self.start(first, false);
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if self.forks
            && !matches!(&it.callee, Expression::ImportExpression(_))
            && self.names.called(&it.callee) == Some("fork")
        {
            self.start(it.arguments.first(), true);
        }
        walk::walk_call_expression(self, it);
    }
}

/// Whether `file` is a script that wouldn't run as the only file that ships.
fn needs_a_bundle(file: &Path) -> bool {
    let extension = file.extension().and_then(|it| it.to_str());
    let compiled = matches!(extension, Some("ts" | "mts" | "cts" | "tsx" | "jsx"));
    let alone = BTreeSet::from([file.to_path_buf()]);
    if !compiled && !imports_what_is_not_shipped(file, &alone) {
        return false;
    }
    std::fs::read_to_string(file).is_ok_and(|source| {
        !names_the_program(&source)
            && !["require.main", "import.meta.main"]
                .iter()
                .any(|asks| source.contains(asks))
    })
}

#[cfg(test)]
mod tests {
    use super::super::bundle::canonicalize_for_bundler;
    use super::*;

    #[test]
    fn a_script_started_by_path_is_bundled_when_it_would_not_run_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_for_bundler(dir.path());
        for (name, text) in [
            ("package.json", "{}"),
            ("index.js", "require('./b')"),
            ("a.js", "require('./b')"),
            ("b.js", ""),
            ("t.ts", "let a: number = 1"),
            ("alone.js", "require('node:fs')"),
            (
                "guard.js",
                "require('./b'); if (require.main === module) go()",
            ),
            (
                "argv.js",
                "require('./b'); if (process.argv[1] === __filename) go()",
            ),
        ] {
            std::fs::write(root.join(name), text).unwrap();
        }
        let module = root.join("index.js");
        let from = "const { Worker } = require('worker_threads'), cp = require('child_process');\n";
        for (source, expected) in [
            ("new Worker(join(__dirname, 'a.js'))", Some(("a.js", false))),
            (
                "const at = __dirname + '/a.js'; cp.fork(at, [])",
                Some(("a.js", true)),
            ),
            (
                "const { fork: run } = cp; run(join(__dirname, 't.ts'))",
                Some(("t.ts", true)),
            ),
            // It runs as it is.
            ("new Worker(join(__dirname, 'alone.js'))", None),
            // Its own file is the program there.
            ("cp.fork(join(__dirname, 'guard.js'))", None),
            ("cp.fork(join(__dirname, 'argv.js'))", None),
            ("new Worker(__filename)", None),
            // Read, one of two, or not there.
            ("readFileSync(join(__dirname, 'a.js'))", None),
            ("new Worker(join(__dirname, dev ? 'a.js' : 't.ts'))", None),
            ("new Worker(join(__dirname, 'missing.js'))", None),
        ] {
            let source = format!("{from}{source}");
            let found = programs(&module, &source, None).started;
            let found: Vec<_> = found
                .iter()
                .map(|it| {
                    (
                        it.file.strip_prefix(&root).unwrap().to_str().unwrap(),
                        it.fork,
                    )
                })
                .collect();
            assert_eq!(found, Vec::from_iter(expected), "{source}");
        }
        let alone = "class Worker {}; new Worker(join(__dirname, 'a.js'))";
        assert!(programs(&module, alone, None).started.is_empty());
    }
}
