//! Workers and child processes that a program starts by a path of its own.
//!
//! ```text
//! new Worker(join(import.meta.dirname, "resize.ts"));
//! fork(path.resolve(__dirname, "jobs", "mail.js"));
//! ```
//!
//! A script that is started is bundled with what it imports, as it is when
//! `new Worker(new URL("./resize.ts", import.meta.url))` names it. These run as written:
//!
//! - one that imports nothing;
//! - one that asks whether it is the program, or where a file beside it is, which only its own
//!   file answers right;
//! - one that `--include` ships together with everything it imports.
//!
//! [`super::own_folder`] ships those with what they need.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_ast::ast::{Argument, CallExpression, Expression, NewExpression};
use oxc_ast_visit::{Visit, walk};
use oxc_span::GetSpan;

use super::absent::package_of;
use super::assets::Flags;
use super::bundle::{has_computed_import, is_module_extension, loads_as_commonjs, splice_point};
use super::own_path::{Around, Names};
use super::own_shipment::{imports, installed, is_compiled};
use super::own_uses::with_ending;
use super::parsed::Parsed;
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
pub fn programs(module: &Path, source: &str, tsconfig: Option<&Path>, flags: &Flags) -> Programs {
    let (workers, forks) = (
        source.contains("worker_threads"),
        source.contains("child_process"),
    );
    if !(workers && source.contains("Worker") || forks && source.contains("fork")) {
        return Programs::default();
    }
    let Some(parsed) = Parsed::read(module, source) else {
        return Programs::default();
    };
    let commonjs = loads_as_commonjs(module, parsed.program(), tsconfig);
    let mut scan = Scan {
        names: Names::read(
            parsed.program(),
            module,
            parsed.names(),
            Around {
                commonjs,
                ..Around::default()
            },
        ),
        module,
        flags,
        workers,
        forks,
        started: Vec::new(),
    };
    scan.visit_program(parsed.program());
    Programs {
        started: scan.started,
        splice: splice_point(parsed.program(), source),
        imports: ModuleSyntax::of(parsed.program()).is_esm(),
    }
}

struct Scan<'m, 's> {
    names: Names<'m, 's>,
    module: &'m Path,
    flags: &'m Flags,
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
            && needs_a_bundle(&file, self.flags)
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
fn needs_a_bundle(file: &Path, flags: &Flags) -> bool {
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
    let needs = is_compiled(file)
        || imports.iter().any(|it| !it.guarded)
        || imports.iter().any(|it| it.is_there) && !has_computed_import(file, &source);
    needs && !runs_as_a_file(file, &source, flags)
}

/// Whether `file` starts from where it is, with all it imports beside it.
///
/// One that `--include` ships with that does. Of those that only the program names, one does
/// that would fail in a bundle.
fn runs_as_a_file(file: &Path, source: &str, flags: &Flags) -> bool {
    let is_included = flags.include(file);
    let fails = fails_in_a_bundle(file, source) || is_included && has_computed_import(file, source);
    is_included && is_whole(file, fails, &|file| flags.include(file), flags)
        || fails && is_whole(file, false, &|file| !flags.excludes.cover(file), flags)
}

/// Whether the files that a `require` can load all ship by `--include`, and one of them would
/// fail in a bundle.
pub fn run_as_files<'f>(files: impl Iterator<Item = &'f PathBuf>, flags: &Flags) -> bool {
    let files: Vec<&PathBuf> = files.collect();
    let fails = |file: &Path| {
        let source = std::fs::read_to_string(file);
        is_module_extension(file) && source.is_ok_and(|source| fails_in_a_bundle(file, &source))
    };
    files.iter().all(|file| flags.include(file))
        && files.iter().any(|file| fails(file))
        && files
            .iter()
            .all(|file| is_whole(file, true, &|file| flags.include(file), flags))
}

/// Whether `script` and everything it imports is there as a file, going by what `ships`.
///
/// In a bundle it would find a package that it can do without, and TypeScript that Node alone
/// doesn't run. `fails` is whether it fails there anyway.
fn is_whole(script: &Path, fails: bool, ships: &dyn Fn(&Path) -> bool, flags: &Flags) -> bool {
    let mut seen = BTreeSet::new();
    let mut queue = vec![script.to_path_buf()];
    while let Some(file) = queue.pop() {
        if !seen.insert(file.clone()) || !is_module_extension(&file) {
            continue;
        }
        let Some(folder) = file.parent().filter(|_| fails || !is_compiled(&file)) else {
            return false;
        };
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        let finds = |name: &str| package_of(name).is_some_and(|it| flags.ship_package(folder, it));
        for import in imports(&file, &source) {
            match import.file {
                Some(file) if ships(&file) => queue.push(file),
                None if finds(&import.name) => {}
                _ if import.guarded && (fails || !import.is_there) => {}
                _ => return false,
            }
        }
        let mut asked = resolved(&source).filter_map(package_of);
        if asked.any(|it| installed(folder, it).is_some() && !flags.ship_package(folder, it)) {
            return false;
        }
    }
    true
}

/// The names in `source` that it asks the path of.
fn resolved(source: &str) -> impl Iterator<Item = &str> {
    let calls = ["require.resolve(", "import.meta.resolve("].into_iter();
    let given = calls.flat_map(|call| source.split(call).skip(1));
    given.filter_map(|given| {
        let mut parts = given.trim_start().split(['"', '\'', '`']);
        parts.next()?.is_empty().then(|| parts.next())?
    })
}

/// Whether `source` does what no bundle can: ask where a file beside it is, or give a value to
/// a name that nothing declares, which sloppy mode allows.
fn fails_in_a_bundle(file: &Path, source: &str) -> bool {
    resolved(source).any(|name| name.starts_with('.'))
        || Parsed::read(file, source).is_some_and(|parsed| {
            let names = parsed.names();
            let mut unbound = names.root_unresolved_references().iter();
            loads_as_commonjs(file, parsed.program(), None)
                && unbound.any(|(name, uses)| {
                    !["module", "exports", "require"].contains(&name.as_str())
                        && uses.iter().any(|it| names.get_reference(*it).is_write())
                })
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
            let found = programs(&module, &source, None, &Flags::default()).started;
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
        assert!(
            programs(&module, alone, None, &Flags::default())
                .started
                .is_empty()
        );
    }

    #[test]
    fn a_script_runs_as_a_file_when_all_it_imports_ships() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_for_bundler(dir.path());
        let package = |needs: &str| format!(r#"{{"dependencies":{{{needs}}}}}"#);
        for (name, text) in [
            ("package.json", "{}".to_string()),
            ("b.js", "require('./c')".to_string()),
            ("c.js", String::new()),
            ("t.cts", String::new()),
            ("plain.js", "require('./b')".to_string()),
            ("typed.js", "require('./t.cts')".to_string()),
            (
                "typed-asks.cts",
                "require('./b'); require.resolve('./c')".to_string(),
            ),
            (
                "asks.js",
                "require('./b'); require.resolve( './c' )".to_string(),
            ),
            (
                "template.js",
                "require('./b'); require.resolve(`./${name}`)".to_string(),
            ),
            (
                "sloppy.js",
                "require('./b'); for (i = 0; i < 2; i++);".to_string(),
            ),
            (
                "exports.js",
                "require('./b'); exports = module.exports = {}".to_string(),
            ),
            (
                "url.mjs",
                "import './b.js'; import.meta.resolve('./c.js')".to_string(),
            ),
            ("dep.js", "require('dep')".to_string()),
            (
                "dep-asks.js",
                "require('dep'); require.resolve('./c')".to_string(),
            ),
            (
                "asks-dep.js",
                "require('./b'); require.resolve('dep')".to_string(),
            ),
            (
                "may.js",
                "require('./b'); try { require('dep') } catch {}".to_string(),
            ),
            (
                "may-asks.js",
                "require.resolve('./c'); try { require('dep') } catch {}".to_string(),
            ),
            (
                "given.js",
                "require('./b'); import(process.argv[2])".to_string(),
            ),
            ("node_modules/dep/package.json", package(r#""deep":"1""#)),
            ("node_modules/deep/package.json", package("")),
        ] {
            let path = name
                .split('/')
                .fold(root.clone(), |path, part| path.join(part));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let (dep, deep) = (
            "node_modules/dep/package.json",
            "node_modules/deep/package.json",
        );
        let both = ["b.js", "c.js", "t.cts"];
        let runs = |script: &str, included: &[&str], unbundled: &[&str]| {
            let flags = Flags {
                included: included
                    .iter()
                    .map(|name| {
                        name.split('/')
                            .fold(root.clone(), |path, part| path.join(part))
                    })
                    .collect(),
                unbundled: unbundled.iter().map(ToString::to_string).collect(),
                ..Flags::default()
            };
            !needs_a_bundle(&root.join(script), &flags)
        };
        // Without a flag, with one for the script alone, and with one for all it needs.
        for (script, expected) in [
            ("plain.js", [false, false, true]),
            ("typed.js", [false, false, false]),
            ("typed-asks.cts", [false, false, true]),
            ("asks.js", [true, true, true]),
            ("template.js", [true, true, true]),
            ("sloppy.js", [true, true, true]),
            ("exports.js", [false, false, true]),
            ("url.mjs", [true, true, true]),
            ("dep.js", [false, false, false]),
            ("dep-asks.js", [false, false, false]),
            ("asks-dep.js", [false, false, false]),
            // A bundle has the package.
            ("may.js", [false, false, false]),
            // It has to be a file, and does without the package.
            ("may-asks.js", [false, false, true]),
            ("given.js", [false, true, true]),
        ] {
            let all = [&[script], &both[..]].concat();
            let found = [&[][..], &[script], &all].map(|included| runs(script, included, &[]));
            assert_eq!(found, expected, "{script}");
        }
        for script in ["dep.js", "dep-asks.js", "asks-dep.js", "may.js"] {
            let with = |more: &[&'static str]| [&[script], &both[..], more].concat();
            assert!(runs(script, &with(&[dep, deep]), &[]), "{script}");
            assert!(
                !runs(script, &with(&[dep]), &[]),
                "{script} without what `dep` needs"
            );
            assert!(runs(script, &with(&[]), &["dep"]), "{script}");
        }
    }
}
