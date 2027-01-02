//! Workers and child processes that a program starts by a path of its own.
//!
//! ```text
//! new Worker(join(import.meta.dirname, "resize.ts"));
//! fork(path.resolve(__dirname, "jobs", "mail.js"));
//! spawn(process.execPath, ["--no-warnings", path.join(__dirname, "report.js")]);
//! cluster.setupPrimary({ exec: path.join(__dirname, "server.js") });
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
//! None of them does when Node can't load it as it is: see [`super::as_written`].
//!
//! [`super::own_folder`] ships those with what they need.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nub_core::node::argv::VALUE_OPTIONS;
use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_ast::ast::{Argument, ArrayExpression, CallExpression, Expression, NewExpression};
use oxc_ast_visit::{Visit, walk};
use oxc_span::GetSpan;

use super::absent::package_of;
use super::as_written;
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
    /// Where the module has the path of any other script that it starts.
    pub files: Vec<usize>,
    /// Where a declaration can go.
    pub splice: usize,
    /// It is an `import`, and a `require` otherwise.
    pub imports: bool,
    /// It starts its own file again.
    itself: bool,
    /// One of the files it starts has to be bundled, and in a bundle it finds it.
    needs: bool,
}

/// The files that `module` starts and that have to be bundled.
pub fn programs(module: &Path, source: &str, tsconfig: Option<&Path>, flags: &Flags) -> Programs {
    programs_below(module, source, tsconfig, flags, &[])
}

/// `above` are the scripts that `module` was started by, one by the other.
fn programs_below(
    module: &Path,
    source: &str,
    tsconfig: Option<&Path>,
    flags: &Flags,
    above: &[&Path],
) -> Programs {
    let (workers, forks) = (
        source.contains("worker_threads"),
        source.contains("child_process"),
    );
    let others = ["execPath", "setupPrimary", "setupMaster"];
    if !(workers && source.contains("Worker")
        || forks && source.contains("fork")
        || others.iter().any(|it| source.contains(it)))
    {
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
        source,
        flags,
        above: [above, &[module]].concat(),
        workers,
        forks,
        found: Programs {
            splice: splice_point(parsed.program(), source),
            imports: ModuleSyntax::of(parsed.program()).is_esm(),
            ..Programs::default()
        },
    };
    scan.visit_program(parsed.program());
    scan.found
}

struct Scan<'m, 's> {
    names: Names<'m, 's>,
    module: &'m Path,
    source: &'m str,
    flags: &'m Flags,
    above: Vec<&'m Path>,
    /// The module names the package that a `Worker` or a `fork` is from.
    workers: bool,
    forks: bool,
    found: Programs,
}

impl Scan<'_, '_> {
    fn start(&mut self, script: Option<&Expression<'_>>, fork: bool) {
        let Some(argument) = script else { return };
        let at = argument.span();
        let known = self.names.of(argument);
        self.found.itself |= at.source_text(self.source) == "process.argv[1]"
            || known
                .iter()
                .any(|it| it.path().as_deref() == Some(self.module));
        // One of several can't be told apart when the bundle is made.
        let file = match &known[..] {
            [known] => with_ending(known).path(),
            _ => None,
        };
        let file = file.filter(|file| needs_a_bundle(file, self.flags, &self.above));
        self.found.needs |= file.is_some();
        // `new Worker(new URL("./x", import.meta.url))` is bundled where URLs are.
        if !fork && matches!(argument, Expression::NewExpression(_)) {
            return;
        }
        let at = (at.start as usize, at.end as usize);
        match file {
            Some(file) => self.found.started.push(Started { at, file, fork }),
            None => self.found.files.push(at.0),
        }
    }
}

impl<'a> Visit<'a> for Scan<'_, '_> {
    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        let first = it.arguments.first();
        if self.workers && self.names.called(&it.callee) == Some("Worker") {
            self.start(first.and_then(Argument::as_expression), false);
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if self.forks
            && !matches!(&it.callee, Expression::ImportExpression(_))
            && self.names.called(&it.callee) == Some("fork")
        {
            self.start(it.arguments.first().and_then(Argument::as_expression), true);
        }
        match it.arguments.as_slice() {
            // `spawn(process.execPath, [script])`, by whatever name: `execa`, or a promise's.
            [node, Argument::ArrayExpression(line), ..]
                if matches!(node.as_expression(), Some(Expression::StaticMemberExpression(it))
                    if it.property.name == "execPath" && it.object.is_specific_id("process")) =>
            {
                self.start(script_of(line), true);
            }
            [Argument::ObjectExpression(settings), ..]
                if matches!(
                    self.names.called(&it.callee),
                    Some("setupPrimary" | "setupMaster")
                ) =>
            {
                let mut given = settings.properties.iter().filter_map(|it| it.as_property());
                // `{ exec }` has no place for another value.
                let exec = given.find(|it| it.key.is_specific_static_name("exec") && !it.shorthand);
                self.start(exec.map(|it| &it.value), true);
            }
            _ => {}
        }
        walk::walk_call_expression(self, it);
    }
}

/// The options after which Node starts no script. The first take code, and what comes after that
/// is for the code to read, also a path. The others look at a file as it is.
const OTHER_MODES: &[&str] = &[
    "-e", "--eval", "-p", "-pe", "--print", "-c", "--check", "--test",
];

/// The script in the arguments of a Node, after its options. None when one that isn't written
/// out can be an option too.
fn script_of<'e, 'a>(line: &'e ArrayExpression<'a>) -> Option<&'e Expression<'a>> {
    let mut words = line.elements.iter();
    loop {
        let word = words.next()?.as_expression()?;
        let Expression::StringLiteral(option) = word else {
            return Some(word);
        };
        let name = option.value.split('=').next().unwrap_or_default();
        if !name.starts_with('-') || name == "--" || OTHER_MODES.contains(&name) {
            return None;
        }
        if VALUE_OPTIONS.contains(&option.value.as_str()) {
            words.next()?;
        }
    }
}

/// Whether `file` is a script that needs what isn't a file beside it, or that Node can't load
/// as it is.
///
/// Any other keeps what a bundle takes away: its own file to read or to start again, sloppy
/// mode, an `import()` of a name it is handed.
///
/// `above` are the scripts that start it, one by the other, and need no other look.
fn needs_a_bundle(file: &Path, flags: &Flags, above: &[&Path]) -> bool {
    if above.contains(&file) {
        return false;
    }
    let Some(source) = is_module_extension(file)
        .then(|| std::fs::read_to_string(file).ok())
        .flatten()
    else {
        return false;
    };
    if !as_written::runs(file) {
        return true;
    }
    let asks = ["require.main", "import.meta.main"];
    if names_the_program(&source) || asks.iter().any(|asks| source.contains(asks)) {
        return false;
    }
    let imports = imports(file, &source);
    let starts = programs_below(file, &source, None, flags, above);
    let needs = is_compiled(file)
        || starts.needs
        || imports.iter().any(|it| !it.guarded)
        || imports.iter().any(|it| it.is_there) && !has_computed_import(file, &source);
    needs && !runs_as_a_file(file, &source, flags, &starts)
}

/// Whether `file` starts from where it is, with all it imports beside it.
///
/// One that `--include` ships with that does. Of those that only the program names, one does
/// that would fail in a bundle.
fn runs_as_a_file(file: &Path, source: &str, flags: &Flags, starts: &Programs) -> bool {
    let is_included = flags.include(file);
    let fails = starts.itself
        || fails_in_a_bundle(file, source)
        || is_included && has_computed_import(file, source);
    if starts.needs && !fails {
        return false;
    }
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
        && files.iter().all(|file| as_written::runs(file))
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

/// Whether `source` does what no bundle can: ask where a file beside it is, or give a value to a
/// name that nothing declares, which sloppy mode allows.
pub fn fails_in_a_bundle(file: &Path, source: &str) -> bool {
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
            (
                "cp.spawn(process.execPath, [join(__dirname, 'a.js'), 'x'], {})",
                Some(("a.js", true)),
            ),
            (
                "const run = promisify(cp.execFile); run(process.execPath, [join(__dirname, 'a')])",
                Some(("a.js", true)),
            ),
            (
                "cp.spawn(process.execPath, ['--no-warnings', '--import', join(__dirname, 'b.js'), join(__dirname, 't.ts')])",
                Some(("t.ts", true)),
            ),
            (
                "require('cluster').setupPrimary({ silent: true, exec: join(__dirname, 'a.js') })",
                Some(("a.js", true)),
            ),
            // An option, the program's own argument, or no place for another value.
            (
                "cp.spawn(process.execPath, [flag, join(__dirname, 'a.js')])",
                None,
            ),
            (
                "cp.spawn(process.execPath, ['run', join(__dirname, 'a.js')])",
                None,
            ),
            (
                "cp.spawn(process.execPath, ['--require', join(__dirname, 'a.js')])",
                None,
            ),
            (
                "cp.spawn(process.execPath, ['-e', code, join(__dirname, 'a.js')])",
                None,
            ),
            (
                "cp.spawn(process.execPath, ['--print=1', join(__dirname, 'a.js')])",
                None,
            ),
            (
                "cp.spawn(process.execPath, ['--check', join(__dirname, 'a.js')])",
                None,
            ),
            ("cp.spawn('git', [join(__dirname, 'a.js')])", None),
            (
                "const exec = join(__dirname, 'a.js'); cluster.setupPrimary({ exec })",
                None,
            ),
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
        let worker = |script: &str| {
            format!("import {{ Worker }} from 'node:worker_threads'; new Worker({script})")
        };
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
                "itself.js",
                "require('./b'); cp.spawn(process.execPath, [__filename])".to_string(),
            ),
            (
                "itself.mjs",
                format!(
                    "import './b.js'; {}",
                    worker("fileURLToPath(import.meta.url)")
                ),
            ),
            (
                "itself-url.mjs",
                format!("import './b.js'; {}", worker("new URL(import.meta.url)")),
            ),
            // It starts another one, which needs a bundle, or which it is started by.
            (
                "starts.mjs",
                format!(
                    "import './b.js'; {}",
                    worker("new URL('./w.ts', import.meta.url)")
                ),
            ),
            (
                "starts-only.mjs",
                worker("new URL('./w.ts', import.meta.url)"),
            ),
            (
                "starts-file.mjs",
                worker("new URL('./c.js', import.meta.url)"),
            ),
            (
                "starts-back.mjs",
                worker("join(import.meta.dirname, 'back.mjs')"),
            ),
            (
                "back.mjs",
                worker("join(import.meta.dirname, 'starts-back.mjs')"),
            ),
            ("w.ts", "import 'dep'".to_string()),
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
            ("node_modules/dep/index.js", String::new()),
            ("node_modules/deep/package.json", package("")),
            ("node_modules/deep/index.js", String::new()),
        ] {
            let path = name
                .split('/')
                .fold(root.clone(), |path, part| path.join(part));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let (dep, deep) = (
            ["node_modules/dep/package.json", "node_modules/dep/index.js"],
            [
                "node_modules/deep/package.json",
                "node_modules/deep/index.js",
            ],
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
            !needs_a_bundle(&root.join(script), &flags, &[])
        };
        // Without a flag, with one for the script alone, and with one for all it needs.
        for (script, expected) in [
            ("plain.js", [false, false, true]),
            ("typed.js", [false, false, false]),
            ("typed-asks.cts", [false, false, true]),
            ("asks.js", [true, true, true]),
            ("template.js", [true, true, true]),
            ("sloppy.js", [true, true, true]),
            ("itself.js", [true, true, true]),
            ("itself.mjs", [true, true, true]),
            ("itself-url.mjs", [true, true, true]),
            ("starts.mjs", [false, false, false]),
            ("starts-only.mjs", [false, false, false]),
            ("starts-file.mjs", [true, true, true]),
            ("starts-back.mjs", [true, true, true]),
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
            let packages = [dep, deep].concat();
            assert!(runs(script, &with(&packages), &[]), "{script}");
            for (without, some) in [
                ("what `dep` needs", &packages[..2]),
                ("the files of `deep`", &packages[..3]),
            ] {
                let runs = runs(script, &with(some), &[]);
                assert!(!runs, "{script} without {without}");
            }
            assert!(runs(script, &with(&[]), &["dep"]), "{script}");
        }
    }
}
