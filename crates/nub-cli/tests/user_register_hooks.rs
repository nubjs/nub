//! A user's `module.register` hooks see the TypeScript Nub compiles, and what they return
//! is what runs. From Node 24.12 and 25.2 Nub's in-thread hooks can ask them
//! synchronously, and they did not: an import resolved and compiled before the user's
//! hooks were asked, so a hook that rewrote, mocked or redirected a project file had no
//! effect. Nub's own hooks now run beneath theirs, in the hook thread, as they do in the
//! loader worker on older releases. A `require()` from compiled CommonJS still reaches no
//! `module.register` hook, as with `tsc`'s output: plain Node sends a type-stripped
//! CommonJS file's `require()` calls through them, and import-in-the-middle 1.x then hands
//! a required package back as a namespace object.
//!
//! Each case runs under `nub` and the standalone runner's `--require` and `--import`
//! entries, on the Node on `PATH` and on the pinned Node 26.5. The `--import` entry runs
//! only in the main thread, so Nub registers its hook-thread hooks beneath the user's
//! first `register()` there.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write(root: &Path, name: &str, body: &str) {
    std::fs::write(root.join(name), body).unwrap();
}

/// `program` with `node_dir` first on `PATH`, as a user's Node would be found.
fn run(program: &Path, node_dir: Option<&Path>, root: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .env("XDG_CACHE_HOME", root.join(".cache"))
        .env_remove("NODE_COMPAT")
        .env_remove("NODE_OPTIONS")
        .env_remove("__NUB_RUNTIME_CONFIG");
    if let Some(dir) = node_dir {
        let mut path = vec![dir.to_path_buf()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path: OsString = std::env::join_paths(path).unwrap();
        command.env("PATH", path);
    }
    command.output().unwrap()
}

/// The Node on `PATH`, then the pinned Node 26.5 when CI provides it.
fn nodes() -> Vec<(String, Option<PathBuf>)> {
    let mut nodes = vec![("PATH node".to_string(), None)];
    match std::env::var_os("TEST_NODE_BIN_26_5_0") {
        Some(dir) => nodes.push(("TEST_NODE_BIN_26_5_0".to_string(), Some(PathBuf::from(dir)))),
        None => eprintln!("skipping the TEST_NODE_BIN_26_5_0 leg: it is not set"),
    }
    nodes
}

fn node_version(node: &Path) -> [u32; 2] {
    let out = Command::new(node)
        .args(["-p", "process.versions.node"])
        .env_remove("NODE_OPTIONS")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts = text.trim().split('.').map(|p| p.parse::<u32>().unwrap());
    [parts.next().unwrap(), parts.next().unwrap()]
}

/// `hook.mjs` sends `swap.ts` to a module of its own and rewrites every quoted `typed` in
/// the project's sources to `edited`. `main.ts` imports an ES module, the file the hook
/// swaps, a `.cts` file Nub compiles to CommonJS, an extensionless specifier only Nub
/// resolves, a `.ts` file under `"module": "commonjs"`, which must still compile to
/// CommonJS when the hook thread compiles it, and a `.tsx` file, which Node's own loader
/// can't read. `main.cts` requires a `.cts` file. `loader.mjs`, a `--loader`, answers
/// `l.tsx` itself and passes on `m.tsx`, a directory and a tsconfig `paths` alias of a
/// package, which only Nub resolves, and `example`, which tsconfig `paths` sends to
/// `alias.ts` over the installed package, and `example/local`, which `paths` sends to
/// `local.ts` and the package's `exports` leave out. It answers `mocked` itself, which
/// `paths` also maps. `loaded.ts` imports them all.
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "package.json", r#"{"type":"module"}"#);
    write(
        root,
        "hook.mjs",
        r#"import { register } from "node:module";
register("data:text/javascript," + encodeURIComponent(`
export async function resolve(specifier, context, next) {
  const result = await next(specifier, context);
  return result.url.endsWith("/swap.ts") ? { url: "data:text/javascript,export const swap = 'swapped'", shortCircuit: true } : result;
}
export async function load(url, context, next) {
  const result = await next(url, context);
  if (!url.startsWith("file:") || result.source == null) return result;
  const text = typeof result.source === "string" ? result.source : new TextDecoder().decode(result.source);
  return { ...result, source: text.replace(/(["'])typed\\1/g, "$1edited$1") };
}`));
"#,
    );
    write(
        root,
        "main.ts",
        "import { y } from './y.ts';\nimport { swap } from './swap.ts';\nimport { v } from './f.cts';\nimport { w } from './w';\nimport { c } from './cjs/c.ts';\nimport { t } from './t.tsx';\nconst own: string = 'typed';\nconsole.log(own, y, swap, v, w, c, t);\n",
    );
    write(root, "y.ts", "export const y: string = 'typed';\n");
    write(root, "swap.ts", "export const swap: string = 'real';\n");
    write(root, "f.cts", "export const v: string = 'typed';\n");
    write(root, "w.ts", "export const w: string = 'typed';\n");
    write(root, "t.tsx", "export const t: string = 'typed';\n");
    write(
        root,
        "loader.mjs",
        r#"export async function resolve(specifier, context, next) {
  if (specifier === "mocked") return { url: "data:text/javascript,export const mocked = 'loader'", shortCircuit: true };
  return next(specifier, context);
}
export async function load(url, context, next) {
  if (url.endsWith("/l.tsx")) return { format: "module", source: "export const l = 'loader';", shortCircuit: true };
  return next(url, context);
}
"#,
    );
    write(
        root,
        "loaded.ts",
        "import { l } from './l.tsx';\nimport { m } from './m.tsx';\nimport { lib } from './lib';\nimport { pkg } from '#pkg';\nimport { which } from 'example';\nimport { mocked } from 'mocked';\nimport { local } from 'example/local';\nconsole.log(l, m, lib, pkg, which, mocked, local);\n",
    );
    write(root, "l.tsx", "export const l: string = 'typed';\n");
    write(root, "m.tsx", "export const m: string = 'typed';\n");
    std::fs::create_dir(root.join("lib")).unwrap();
    write(root, "lib/index.ts", "export const lib: string = 'lib';\n");
    write(root, "alias.ts", "export const which: string = 'alias';\n");
    write(root, "local.ts", "export const local: string = 'local';\n");
    write(
        root,
        "mocked.ts",
        "export const mocked: string = 'alias';\n",
    );
    write(
        root,
        "tsconfig.json",
        r##"{"compilerOptions":{"paths":{"#pkg":["./node_modules/example"],"example":["./alias.ts"],"mocked":["./mocked.ts"],"example/local":["./local.ts"]}}}"##,
    );
    std::fs::create_dir_all(root.join("node_modules/example")).unwrap();
    write(
        root,
        "node_modules/example/package.json",
        r#"{"name":"example","type":"module","exports":"./main.js"}"#,
    );
    write(
        root,
        "node_modules/example/main.js",
        "export const pkg = 'pkg';\nexport const which = 'package';\n",
    );
    std::fs::create_dir(root.join("cjs")).unwrap();
    write(root, "cjs/package.json", "{}");
    write(
        root,
        "cjs/tsconfig.json",
        r#"{"compilerOptions":{"module":"commonjs"}}"#,
    );
    write(
        root,
        "cjs/c.ts",
        "export const c: string = typeof __dirname + ' ' + 'typed';\n",
    );
    write(
        root,
        "main.cts",
        "const own: string = 'typed';\nconsole.log(own, require('./dep.cts'));\n",
    );
    write(
        root,
        "dep.cts",
        "const dep: string = 'typed';\nmodule.exports = dep;\n",
    );
    dir
}

#[test]
fn a_users_register_hooks_see_the_typescript_nub_compiles() {
    let dir = fixture();
    let root = dir.path();
    let nub = PathBuf::from(env!("CARGO_BIN_EXE_nub"));
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join("runtime");
    let runner = format!(
        "--require={}",
        runtime.join("loader-register.cjs").display()
    );
    let runner_import = format!(
        "--import={}",
        url::Url::from_file_path(runtime.join("loader-register.mjs")).unwrap()
    );
    for (name, node_dir) in nodes() {
        let node = node_dir
            .as_ref()
            .map_or(PathBuf::from("node"), |dir| dir.join("node"));
        let [major, minor] = node_version(&node);
        if major < 24 || (major == 24 && minor < 12) || (major == 25 && minor < 2) {
            eprintln!(
                "skipping the {name} leg: Node {major}.{minor} puts Nub's hooks in a loader worker beside a user's --import"
            );
            continue;
        }
        for (hooks, entry, expected) in [
            (
                ["--import", "./hook.mjs"],
                "main.ts",
                "edited edited swapped edited edited string edited edited\n",
            ),
            (["--import", "./hook.mjs"], "main.cts", "edited typed\n"),
            (
                ["--loader", "./loader.mjs"],
                "loaded.ts",
                "loader typed lib pkg alias loader local\n",
            ),
        ] {
            let [flag, hook] = hooks;
            let legs = [
                (
                    "nub",
                    run(&nub, node_dir.as_deref(), root, &[flag, hook, entry]),
                ),
                (
                    "the standalone runner's --require entry",
                    run(&node, None, root, &[&runner, flag, hook, entry]),
                ),
                (
                    "the standalone runner's --import entry",
                    run(&node, None, root, &[&runner_import, flag, hook, entry]),
                ),
            ];
            for (how, out) in legs {
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    expected,
                    "{name}, {how}, {entry}: stderr: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }
}
