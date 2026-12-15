//! A `module.register` call at run time, from a `--require` preload or from the program
//! itself, runs the program as plain Node does. Node runs a preload Nub put in
//! `NODE_OPTIONS` inside its hook thread too, and before 24.12 and 25.2 the default step
//! under Nub's sync hooks there has no synchronous resolve or load: a `data:` hook module
//! crashed that thread, so a `--require` preload exited 1 with no output. Nub's hooks stay
//! registered there, so a hook module written in TypeScript, or importing through a
//! tsconfig alias, loads as it did before. Where Node's sync validator refuses a missing
//! CommonJS source (through 22.22.2 and 24.11.0), an `import` of a CommonJS file then threw
//! instead of loading it, an extensionless one included. A loader's missing source for a
//! JSON file still fails as under Node.
//!
//! Each leg runs on the Node on `PATH` and on every pinned Node CI provides.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write(root: &Path, name: &str, body: &str) {
    std::fs::write(root.join(name), body).unwrap();
}

/// `program` with `node_dir` first on `PATH`, as a user's Node would be found.
fn run(
    program: &Path,
    node_dir: Option<&Path>,
    root: &Path,
    args: &[&str],
    node_options: Option<&str>,
) -> Output {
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
    if let Some(options) = node_options {
        command.env("NODE_OPTIONS", options);
    }
    command.output().unwrap()
}

/// The Node on `PATH`, then each pinned Node that is set.
fn nodes() -> Vec<(String, Option<PathBuf>)> {
    let mut nodes = vec![("PATH node".to_string(), None)];
    for key in [
        "TEST_NODE_BIN_22_13_0",
        "TEST_NODE_BIN_22_15_0",
        "TEST_NODE_BIN_22_16_0",
        "TEST_NODE_BIN_22_23_3",
        "TEST_NODE_BIN_24_4_0",
        "TEST_NODE_BIN_26_5_0",
    ] {
        match std::env::var_os(key) {
            Some(dir) => nodes.push((key.to_string(), Some(PathBuf::from(dir)))),
            None => eprintln!("skipping the {key} leg: it is not set"),
        }
    }
    nodes
}

/// `node` and `nub` ended the same way and printed the same thing, and `node` succeeded.
/// Node 26 warns about `module.register()` once per thread that calls it, and Nub's own
/// call must not use up the warning a user's call in that thread is owed.
fn assert_matches_node(node: &Output, nub: &Output, what: &str) {
    let detail = format!(
        "{what}\nnode stderr: {}\nnub stderr: {}",
        String::from_utf8_lossy(&node.stderr),
        String::from_utf8_lossy(&nub.stderr)
    );
    let warnings = |out: &Output| {
        String::from_utf8_lossy(&out.stderr)
            .matches("[DEP0205]")
            .count()
    };
    assert!(node.status.success(), "{detail}");
    assert_eq!(
        (
            nub.status.code(),
            String::from_utf8_lossy(&nub.stdout),
            warnings(nub)
        ),
        (
            node.status.code(),
            String::from_utf8_lossy(&node.stdout),
            warnings(node)
        ),
        "{detail}"
    );
}

/// `register.cjs` registers a hook that serves `virtual:x`, so a run that prints its
/// value went through the hook. `c.cjs` reports whether its `require` has a real cache.
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "package.json", "{}");
    write(
        root,
        "register.cjs",
        r#"const hook = `
export async function resolve(specifier, context, next) {
  return specifier === "virtual:x" ? { url: "virtual:x", shortCircuit: true } : next(specifier, context);
}
export async function load(url, context, next) {
  return url === "virtual:x" ? { format: "module", source: "export default 'virtual'", shortCircuit: true } : next(url, context);
}`;
require("node:module").register("data:text/javascript," + encodeURIComponent(hook));
"#,
    );
    write(
        root,
        "c.cjs",
        "module.exports = Boolean(require.cache[__filename]);\n",
    );
    write(
        root,
        "main.mjs",
        "import v from 'virtual:x';\nimport c from './c.cjs';\nconsole.log(v, c);\n",
    );
    write(
        root,
        "main.cjs",
        "console.log(require.main === module, require('./c.cjs'));\nimport('./main.mjs');\n",
    );
    write(
        root,
        "self.cjs",
        "require('./register.cjs');\nimport('./main.mjs');\n",
    );
    // A hook that holds Node's own import of `late.cjs` back. Where Nub's hooks run in a
    // loader worker, Node runs that entry through its ES module loader, and Nub's check
    // for a fetch handler imported it first, so `require.main` was not the entry.
    write(
        root,
        "delay.cjs",
        r#"const hook = `
export async function resolve(specifier, context, next) {
  if (context.parentURL === undefined && specifier.endsWith("/late.cjs")) await new Promise((r) => setTimeout(r, 200));
  return next(specifier, context);
}`;
require("node:module").register("data:text/javascript," + encodeURIComponent(hook));
"#,
    );
    write(root, "late.cjs", "console.log(require.main === module);\n");
    // A loader that answers a JSON file, a CommonJS file and an ES module with no
    // source, the second after its resolve hinted `module`. Node loads only the second.
    // The ES module sits in `node_modules` with no package.json of its own, where
    // Node's package scope stops, so the `cjs` package's type does not reach it.
    write(
        root,
        "nullish.cjs",
        r#"const hook = `
export async function resolve(specifier, context, next) {
  const result = await next(specifier, context);
  return specifier.endsWith("hinted.cjs") ? { ...result, format: "module" } : result;
}
export async function load(url, context, next) {
  if (url.endsWith("/data.json")) return { format: "json", source: null, shortCircuit: true };
  if (url.endsWith("/hinted.cjs")) return { format: "commonjs", source: null, shortCircuit: true };
  if (url.endsWith("/loose/entry")) return { format: "module", source: null, shortCircuit: true };
  return next(url, context);
}`;
require("node:module").register("data:text/javascript," + encodeURIComponent(hook));
"#,
    );
    write(root, "data.json", "{}\n");
    // Extensionless files Node loads as CommonJS, for their package's `type` and, with
    // none, for their syntax.
    for (dir, package, value) in [
        ("cjs", r#"{"type":"commonjs"}"#, "typed"),
        ("untyped", "{}", "untyped"),
    ] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        write(root, &format!("{dir}/package.json"), package);
        write(
            root,
            &format!("{dir}/plain"),
            &format!("module.exports = '{value}';\n"),
        );
    }
    std::fs::create_dir_all(root.join("cjs/node_modules/loose")).unwrap();
    write(
        root,
        "cjs/node_modules/loose/entry",
        "export default 'loose';\n",
    );
    write(
        root,
        "extensionless.mjs",
        "import typed from './cjs/plain';\nimport untyped from './untyped/plain';\nconsole.log(typed, untyped);\n",
    );
    write(root, "hinted.cjs", "module.exports = 'hinted';\n");
    write(
        root,
        "nullish.mjs",
        "const json = await import('./data.json', { with: { type: 'json' } }).then(() => 'loaded', (e) => e.code);\nconst hinted = await import('./hinted.cjs').then((m) => m.default, (e) => e.code);\nconst loose = await import('./cjs/node_modules/loose/entry').then(() => 'loaded', (e) => e.code);\nconsole.log(json, hinted, loose);\n",
    );
    dir
}

#[test]
fn a_runtime_register_runs_the_program_as_under_node() {
    let dir = fixture();
    let root = dir.path();
    let nub = PathBuf::from(env!("CARGO_BIN_EXE_nub"));
    let cases: [(&str, Option<&str>); 6] = [
        ("main.cjs", Some("--require=./register.cjs")),
        ("late.cjs", Some("--require=./delay.cjs")),
        ("main.mjs", Some("--require=./register.cjs")),
        ("self.cjs", None),
        ("nullish.mjs", Some("--require=./nullish.cjs")),
        ("extensionless.mjs", Some("--require=./register.cjs")),
    ];
    for (name, node_dir) in nodes() {
        let node = node_dir
            .as_ref()
            .map_or(PathBuf::from("node"), |dir| dir.join("node"));
        for (entry, options) in cases {
            let what = format!("{name}: {entry} with NODE_OPTIONS {options:?}");
            let expected = run(&node, None, root, &[entry], options);
            let actual = run(&nub, node_dir.as_deref(), root, &[entry], options);
            assert_matches_node(&expected, &actual, &what);
        }

        // The standalone runner, with the preload ahead of it on the command line.
        // Unix-only: the flag needs a URL for an absolute Windows path, and the
        // behaviour is not platform-specific.
        #[cfg(unix)]
        {
            let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
            let runner = format!("--import={}/loader-register.mjs", runtime.display());
            for (entry, preload) in [
                ("main.cjs", "--require=./register.cjs"),
                ("main.mjs", "--require=./register.cjs"),
                ("nullish.mjs", "--require=./nullish.cjs"),
                ("extensionless.mjs", "--require=./register.cjs"),
            ] {
                let what = format!("{name}: the standalone runner on {entry}");
                let expected = run(&node, None, root, &[preload, entry], None);
                let actual = run(&node, None, root, &[preload, &runner, entry], None);
                assert_matches_node(&expected, &actual, &what);
            }
        }
    }
}

/// The `node` a leg runs, and its version as `[major, minor]`.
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

/// A hook module registered from a `--require` preload is itself loaded in Node's hook
/// thread, which runs no sync hooks for an import, through the async hooks Nub puts first
/// in that thread's chain on every release with `registerHooks`. The async tier below
/// 22.15 registers none there. It is TypeScript with an enum, takes a value
/// through a tsconfig alias, and imports what Node's default load serves: a CommonJS and
/// an ES module file and package, JSON, a builtin, a `data:` URL and WebAssembly. Its
/// imports resolve as imports (a dual package's `import` build, an import-only package,
/// a query kept on the URL), and what Node refuses keeps Node's error. CommonJS TypeScript
/// it imports or `createRequire`s can `require()` more of it, and it can `require()` an ES
/// module in TypeScript. A later `--require` preload can import TypeScript there too, still
/// as a preload. Registered at run time after another hook, that hook
/// resolves its imports, as Node's chaining promises.
#[test]
fn a_hook_module_registered_from_a_preload_gets_nubs_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "package.json",
        r#"{"dependencies":{"esm-pkg":"*","cjs-pkg":"*","dual-pkg":"*","import-pkg":"*"}}"#,
    );
    write(
        root,
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"@/*":["./src/*"]}}}"#,
    );
    std::fs::create_dir_all(root.join("src")).unwrap();
    write(
        root,
        "src/key.ts",
        "export const key: string = 'virtual:x';\n",
    );
    for (name, package, body) in [
        (
            "esm-pkg",
            r#"{"type":"module","exports":"./i.js"}"#,
            "export default 'esm-pkg';\n",
        ),
        (
            "cjs-pkg",
            r#"{"main":"i.js"}"#,
            "module.exports = 'cjs-pkg';\n",
        ),
        (
            "dual-pkg",
            r#"{"exports":{"import":"./i.mjs","require":"./i.js"}}"#,
            "module.exports = 'dual-require';\n",
        ),
        (
            "import-pkg",
            r#"{"exports":{"import":"./i.js"},"type":"module"}"#,
            "export default 'import-pkg';\n",
        ),
    ] {
        let pkg = root.join("node_modules").join(name);
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.json"), package).unwrap();
        std::fs::write(pkg.join("i.js"), body).unwrap();
    }
    write(
        root,
        "node_modules/dual-pkg/i.mjs",
        "export default 'dual-import';\n",
    );
    write(root, "rel.mjs", "export default 'rel';\n");
    write(root, "unknown.foo", "rel\n");
    write(
        root,
        "alias.mjs",
        "export async function resolve(s, c, next) { return next(s.startsWith('@hooks/') ? './' + s.slice(7) + '.mjs' : s, c); }\n",
    );
    write(
        root,
        "query.mjs",
        "export default new URL(import.meta.url).search;\n",
    );
    std::fs::write(root.join("empty.wasm"), b"\0asm\x01\0\0\0").unwrap();
    write(root, "rel.cjs", "module.exports = 'rel-cjs';\n");
    write(
        root,
        "dep.cts",
        "enum E { X = 7 }\nmodule.exports = { E };\n",
    );
    write(
        root,
        "helper.cts",
        "module.exports = require('./dep.cts').E.X as number;\n",
    );
    write(root, "config.mts", "export enum C { Y = 2 }\n");
    write(root, "esm.ts", "export const v: number = 8;\n");
    write(
        root,
        "late.cjs",
        "if (!module.isPreloading) throw new Error('preloading');\nimport('./config.mts').then((m) => { if (m.C.Y !== 2) throw new Error('config'); });\n",
    );
    write(root, "data.json", "{\"n\":1}\n");
    write(
        root,
        "hooks.mts",
        r#"import { key } from "@/key";
import rel from "./rel.mjs";
import relCjs from "./rel.cjs";
import esmPkg from "esm-pkg";
import cjsPkg from "cjs-pkg";
import data from "./data.json" with { type: "json" };
import { sep } from "node:path";
import fromData from "data:text/javascript,export default 'data-url'";
import dual from "dual-pkg";
import importOnly from "import-pkg";
import query from "./query.mjs?v=1";
import helper from "./helper.cts";
import { createRequire } from "node:module";
const req = createRequire(import.meta.url);
const required = [req("./dep.cts").E.X, req("./config.mts").C.Y, req("./esm.ts").v].join(" ");
const wasm = await import("./empty.wasm");
const aliased = await import("@hooks/rel").then((m) => m.default, (err) => err.code);
const missing = await import("missing-pkg").catch((err) => err.code);
const missingFile = await import(new URL("./missing.mjs", import.meta.url).href).catch((err) => err.code);
const unknown = await import("./unknown.foo").catch((err) => err.code);
enum Kind { Virtual = "virtual" }
const line: string = [Kind.Virtual, rel, relCjs, esmPkg, cjsPkg, data.n, typeof sep, fromData,
  dual, importOnly, query, typeof wasm, aliased, missing, missingFile, unknown, helper, required].join(" ");
export async function resolve(specifier: string, context: object, next: Function) {
  return specifier === key
    ? { url: "data:text/javascript,console.log(" + JSON.stringify(line) + ")", shortCircuit: true }
    : next(specifier, context);
}
"#,
    );
    write(
        root,
        "preload.cjs",
        "require('node:module').register('./hooks.mts', require('node:url').pathToFileURL(__filename));\n",
    );
    write(root, "main.mjs", "import 'virtual:x';\n");
    write(
        root,
        "chain.mjs",
        "import { register } from 'node:module';\nregister('./alias.mjs', import.meta.url);\nregister('./hooks.mts', import.meta.url);\nawait import('virtual:x');\n",
    );
    let nub = PathBuf::from(env!("CARGO_BIN_EXE_nub"));
    for (name, node_dir) in nodes() {
        let node = node_dir
            .as_ref()
            .map_or(PathBuf::from("node"), |dir| dir.join("node"));
        let [major, minor] = node_version(&node);
        let through_nub = match major {
            22 => minor >= 15,
            23 => minor >= 5,
            _ => major > 23,
        };
        if !through_nub {
            eprintln!("skipping the {name} leg: Node {major}.{minor} has no registerHooks");
            continue;
        }
        for (args, aliased) in [
            (
                &[
                    "--require",
                    "./preload.cjs",
                    "--require",
                    "./late.cjs",
                    "main.mjs",
                ][..],
                "ERR_MODULE_NOT_FOUND",
            ),
            (&["chain.mjs"][..], "rel"),
        ] {
            let actual = run(&nub, node_dir.as_deref(), root, args, None);
            assert_eq!(
                (
                    actual.status.code(),
                    String::from_utf8_lossy(&actual.stdout).into_owned()
                ),
                (
                    Some(0),
                    format!(
                        "virtual rel rel-cjs esm-pkg cjs-pkg 1 string data-url dual-import import-pkg ?v=1 object {aliased} ERR_MODULE_NOT_FOUND ERR_MODULE_NOT_FOUND ERR_UNKNOWN_FILE_EXTENSION 7 7 2 8\n"
                    )
                ),
                "{name} {args:?}: stderr: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
        }
    }
}
