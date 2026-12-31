//! Workers and child processes that a program starts by a path of its own.
//!
//! ```text
//! new Worker(join(import.meta.dirname, "resize.ts"));
//! fork(path.resolve(__dirname, "jobs", "mail.js"));
//! ```
//!
//! A script that is started is bundled with what it imports, as it is when
//! `new Worker(new URL("./resize.ts", import.meta.url))` names it. One that imports nothing
//! runs as written, and so does one that asks whether it is the program, which only its own
//! file answers right. [`super::own_folder`] ships those with what they need.

use std::path::{Path, PathBuf};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Argument, CallExpression, Expression, NewExpression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

use super::bundle::{has_computed_import, is_module_extension, loads_as_commonjs, splice_point};
use super::own_path::{Around, Names};
use super::own_shipment::{imports, is_compiled};
use super::own_uses::with_ending;
use super::program_path::names_the_program;
use super::scope;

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
    let semantic = scope::names(&parsed.program);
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
        if let Some(file) = with_ending(known).path().filter(|file| file != self.module)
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

/// Whether `file` is a script that needs what isn't a file beside it.
///
/// Any other keeps what a bundle takes away: its own file to read or to start again, sloppy
/// mode, an `import()` of a name it is handed.
fn needs_a_bundle(file: &Path) -> bool {
    let Some(source) = is_module_extension(file)
        .then(|| std::fs::read_to_string(file).ok())
        .flatten()
    else {
        return false;
    };
    let asks = ["require.main", "import.meta.main"];
    if names_the_program(&source) || asks.iter().any(|asks| source.contains(asks)) {
        return false;
    }
    let imports = imports(file, &source);
    is_compiled(file)
        || imports.iter().any(|it| !it.guarded)
        || imports.iter().any(|it| it.is_there) && !has_computed_import(file, &source)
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
            ("b.json", "{}"),
            ("may.js", "if (x) require('./b')"),
            ("dep.js", "try { require('dep') } catch {}"),
            (
                "no-dep.js",
                "try { require('./no'); require('no') } catch {}",
            ),
            ("given.js", "if (x) require('./b'); import(process.argv[2])"),
            ("node_modules/dep/index.js", ""),
            (
                "guard.js",
                "require('./b'); if (require.main === module) go()",
            ),
            (
                "argv.js",
                "require('./b'); if (process.argv[1] === __filename) go()",
            ),
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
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
            ("cp.fork(join(__dirname, 'a'))", Some(("a.js", true))),
            // Under a condition, and here.
            ("cp.fork(join(__dirname, 'may.js'))", Some(("may.js", true))),
            ("cp.fork(join(__dirname, 'dep.js'))", Some(("dep.js", true))),
            // It runs as it is.
            ("new Worker(join(__dirname, 'alone.js'))", None),
            ("new Worker(join(__dirname, 'no-dep.js'))", None),
            // The build would be refused for what it is given.
            ("cp.fork(join(__dirname, 'given.js'))", None),
            ("cp.fork(join(__dirname, 'b.json'))", None),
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
