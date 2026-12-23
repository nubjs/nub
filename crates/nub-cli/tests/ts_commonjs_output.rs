//! A tsconfig with `"module": "commonjs"` compiles `import`/`export` in `.ts` files to
//! CommonJS the way `tsc` emits it, under `nub` and under the standalone loader
//! (`node --import <runtime>/loader-register.mjs`, what `@nubjs/runner` ships), on the
//! Nodes where Nub's hooks are `registerHooks` hooks. Below 22.15 such a file runs as
//! an ES module, which tests/ts-commonjs/regressions.json covers.

mod scratch;

use std::path::{Path, PathBuf};
use std::process::Output;

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

/// `nub` with `node_dir` first on `PATH` (Nub runs the first Node it finds there), or
/// the standalone loader on that Node when `standalone` is set.
fn run(root: &Path, node_dir: Option<&Path>, standalone: bool, entry: &str) -> Output {
    let mut command = if standalone {
        let node = node_dir.map_or(PathBuf::from("node"), |dir| dir.join("node"));
        let mut command = scratch::command(node);
        let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
        command.arg(format!(
            "--import={}/loader-register.mjs",
            runtime.display()
        ));
        command
    } else {
        scratch::nub()
    };
    if let Some(dir) = node_dir {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![dir.to_path_buf()];
        dirs.extend(std::env::split_paths(&path));
        command.env("PATH", std::env::join_paths(dirs).unwrap());
    }
    command
        .arg(entry)
        .current_dir(root)
        .env_remove("NODE_COMPAT")
        .env_remove("NODE_OPTIONS")
        .env_remove("__NUB_RUNTIME_CONFIG")
        .env_remove("__NUB_TSCONFIG_REPORTED");
    command.output().unwrap()
}

fn stdout(output: &Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "{what}: exited {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The pinned Node CI installs that compiles to CommonJS and remaps stack traces (Nub
/// withholds source maps on 26.0 through 26.7).
fn pinned_nodes() -> Vec<(&'static str, PathBuf)> {
    ["TEST_NODE_BIN_22_23_3"]
        .into_iter()
        .filter_map(|key| match std::env::var_os(key) {
            Some(dir) => Some((key, PathBuf::from(dir))),
            None => {
                eprintln!("skipping the {key} leg: it is not set");
                None
            }
        })
        .collect()
}

/// Whether the Node on `PATH` gets the CommonJS emit: Nub's hooks are `registerHooks`
/// hooks there (22.15 and later), and its `require()` loads ES modules.
fn path_node_compiles() -> bool {
    let out = scratch::command("node")
        .args([
            "-p",
            "typeof require('node:module').registerHooks === 'function' && process.features.require_module === true",
        ])
        .output()
        .unwrap();
    let compiles = String::from_utf8_lossy(&out.stdout).trim() == "true";
    if !compiles {
        eprintln!("skipping the PATH node leg: Nub runs these files as ES modules there");
    }
    compiles
}

const MAIN: &str = r#"import path from "node:path";
import fn from "cjs-fn";
import greet, { named, fail, bump, count } from "./lib";

console.log(path.basename(__dirname), typeof require, require.main === module, fn(), greet(), named, bump(), count);
try {
  fail();
} catch (error) {
  console.log((error as Error).stack!.split("\n")[1].trim().replace(__dirname + path.sep, ""));
}
"#;

const LIB: &str = r#"export const named: string = "named";
export default function greet() { return "default"; }
export function fail(): never {
  throw new Error("from lib");
}
let count = 0;
export { count };
export function bump() { return count++; }
"#;

#[test]
fn module_commonjs_compiles_imports_to_require() {
    let dir = tempfile::tempdir_in(scratch::dir()).unwrap();
    let root = dir.path().join("app");
    write(&root, "package.json", r#"{"name":"app"}"#);
    write(
        &root,
        "tsconfig.json",
        r#"{"compilerOptions":{"module":"commonjs","esModuleInterop":true}}"#,
    );
    write(
        &root,
        "node_modules/cjs-fn/package.json",
        r#"{"main":"index.js"}"#,
    );
    write(
        &root,
        "node_modules/cjs-fn/index.js",
        "module.exports = () => 'fn';\n",
    );
    write(&root, "main.ts", MAIN);
    write(&root, "lib.ts", LIB);
    write(
        &root,
        "side.ts",
        "const before: number = 1;\n\n\n\nimport \"./boom\";\n",
    );
    write(
        &root,
        "boom.ts",
        "Error.stackTraceLimit = 50;\nthrow new Error(\"boom\");\n",
    );
    write(
        &root,
        "using.ts",
        "import { sep } from \"node:path\";\nusing r = { [Symbol.dispose]() { console.log(\"disposed\"); } };\nconsole.log(typeof sep);\n",
    );

    // `bump()` returns the old count, and the import reads the new one live.
    let first = "app function true fn default named 0 1";
    let mut legs = Vec::new();
    if path_node_compiles() {
        legs.push((false, None));
        if cfg!(unix) {
            legs.push((true, None));
        }
    }
    for (standalone, node) in legs {
        let out = stdout(&run(&root, node, standalone, "main.ts"), "PATH node");
        assert_eq!(out.lines().next(), Some(first), "standalone: {standalone}");
    }
    // The stack frames prove the source map points at the original lines, a
    // side-effect import's `require()` included.
    for (key, node_dir) in pinned_nodes() {
        let out = stdout(&run(&root, Some(&node_dir), false, "main.ts"), key);
        assert_eq!(out, format!("{first}\nat fail (lib.ts:4:9)"), "{key}");
        let out = run(&root, Some(&node_dir), false, "side.ts");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("side.ts:5:1)"), "{key}: {stderr}");
        // The `require()` of Nub's `using` helper resolves from Nub's runtime, which
        // the standalone loader keeps out of the project's reach.
        if cfg!(unix) {
            let out = stdout(&run(&root, Some(&node_dir), true, "using.ts"), key);
            assert_eq!(out, "string\ndisposed", "{key}");
        }
    }
}

/// `nub` and (on Unix) the standalone loader, on each pinned Node and, when
/// `path_node` is set, the Node on `PATH`.
fn legs(path_node: bool) -> Vec<(String, Option<PathBuf>, bool)> {
    let mut nodes = Vec::new();
    if path_node && path_node_compiles() {
        nodes.push(("PATH node".to_string(), None));
    }
    nodes.extend(
        pinned_nodes()
            .into_iter()
            .map(|(key, dir)| (key.to_string(), Some(dir))),
    );
    let mut legs = Vec::new();
    for (name, dir) in nodes {
        legs.push((name.clone(), dir.clone(), false));
        if cfg!(unix) {
            legs.push((format!("{name}, standalone"), dir, true));
        }
    }
    legs
}

/// A dynamic `import()` is what `tsc` emits for it: `__importStar(require(…))` a turn
/// later, so a dual package loads once, a CommonJS module's namespace reads its
/// current `exports`, and an ES module with a `"module.exports"` export gives that.
/// A package with only an `import` target loads it, and an ES module that imports
/// JSON without an attribute fails as it does under Node. An `import()` with
/// attributes stays a real `import()`. The file has an `export`, so it runs in Node's
/// CommonJS loader on every leg, not from source in its ES module loader (preload-common
/// `importTarget`). On the pinned Nodes only, since Node 18 reads no `with` attributes.
#[test]
fn dynamic_import_follows_tsc() {
    let dir = tempfile::tempdir_in(scratch::dir()).unwrap();
    let root = dir.path();
    write(
        root,
        "package.json",
        r##"{"imports":{"#data":"./data.json"}}"##,
    );
    write(
        root,
        "tsconfig.json",
        r#"{"compilerOptions":{"module":"commonjs","esModuleInterop":true}}"#,
    );
    write(root, "data.json", r#"{"a":1}"#);
    let package = |name: &str, exports: &str, files: &[(&str, &str)]| {
        write(
            root,
            &format!("node_modules/{name}/package.json"),
            &format!(r#"{{"name":"{name}","exports":{exports}}}"#),
        );
        for (file, body) in files {
            write(root, &format!("node_modules/{name}/{file}"), body);
        }
    };
    package(
        "split",
        r#"{"import":"./index.mjs","require":"./data.json"}"#,
        &[
            ("index.mjs", "export const from = 'index.mjs';\n"),
            ("data.json", r#"{"from":"data.json"}"#),
        ],
    );
    package(
        "dual",
        r#"{"import":"./index.mjs","require":"./index.cjs"}"#,
        &[
            ("index.cjs", "exports.cjs = 'cjs';\n"),
            (
                "index.mjs",
                "import wrapped from './index.cjs';\nexport default wrapped;\nexport const named = 'esm';\n",
            ),
        ],
    );
    package(
        "dataset",
        r#""./data.json""#,
        &[("data.json", r#"{"from":"dataset"}"#)],
    );
    package(
        "importonly",
        r#"{"import":"./index.mjs"}"#,
        &[("index.mjs", "export const from = 'importonly';\n")],
    );
    package(
        "jsondep",
        r#"{"import":"./index.mjs"}"#,
        &[
            (
                "index.mjs",
                "import data from './data.json';\nexport default data;\n",
            ),
            ("data.json", r#"{"from":"jsondep"}"#),
        ],
    );
    write(root, "cjs/package.json", r#"{"type":"commonjs"}"#);
    // No package.json of its own, and Node's package scope stops at `node_modules`, so
    // the `cjs` package's type does not reach it and its syntax makes it an ES module.
    write(
        root,
        "cjs/node_modules/loose/entry",
        "const x = { named: 'override' };\nexport const named = 'namespace';\nexport { x as 'module.exports' };\n",
    );
    let counter = "exports.value = 1;\nexports.bump = function () { exports.value = 2; };\n";
    write(root, "cjs/counter", counter);
    write(root, "counter.cjs", counter);
    write(
        root,
        "override.mjs",
        "const x = { named: 'require override' };\nexport default x;\nexport const named = 'namespace';\nexport { x as 'module.exports' };\n",
    );
    write(
        root,
        "main.ts",
        r##"export {};
async function main() {
  const text: any = await import("./data.json", { with: { type: "text" } });
  const split: any = await import("split");
  const dual: any = await import("dual");
  const dualRequired = require("dual");
  const dataset: any = await import("dataset");
  const alias: any = await import("#data");
  const importOnly: any = await import("importonly");
  const counter: any = await import("./counter.cjs");
  counter.bump();
  const again: any = await import("./counter.cjs");
  const typeless: any = await import("./cjs/counter");
  typeless.bump();
  const typelessAgain: any = await import("./cjs/counter");
  require("./override.mjs");
  const override: any = await import("./override.mjs");
  require("./cjs/node_modules/loose/entry");
  const loose: any = await import("./cjs/node_modules/loose/entry");
  const jsondep = await import("jsondep").then(() => "loaded", (e: any) => e.code);
  console.log(typeof text.default, split.from, dual.default === dualRequired, dataset.from, alias.a, importOnly.from, again.value, typelessAgain.value, override.named, loose.named, jsondep);
}
main();
"##,
    );
    for (what, node_dir, standalone) in legs(false) {
        let out = run(root, node_dir.as_deref(), standalone, "main.ts");
        assert_eq!(
            stdout(&out, &what),
            "string data.json true dataset 1 importonly 2 2 require override override ERR_IMPORT_ATTRIBUTE_MISSING",
            "{what}"
        );
    }
}

/// The emit requires its helpers from Nub's runtime while a project's own `require()` of
/// the same package keeps the installed copy, as on plain Node.
#[test]
fn a_project_require_of_the_helper_package_gets_its_own_copy() {
    let dir = tempfile::tempdir_in(scratch::dir()).unwrap();
    let root = dir.path();
    write(root, "package.json", "{}");
    write(
        root,
        "tsconfig.json",
        r#"{"compilerOptions":{"module":"commonjs"}}"#,
    );
    write(
        root,
        "node_modules/@oxc-project/runtime/package.json",
        r#"{"name":"@oxc-project/runtime","version":"0.0.0"}"#,
    );
    write(
        root,
        "node_modules/@oxc-project/runtime/helpers/usingCtx.js",
        "module.exports = 'project copy';
",
    );
    write(
        root,
        "user.cjs",
        "console.log(require('@oxc-project/runtime/helpers/usingCtx'));
",
    );
    write(
        root,
        "main.ts",
        "import \"./user.cjs\";
using r = { [Symbol.dispose]() { console.log(\"disposed\"); } };
console.log(\"body\");
",
    );
    for (what, node_dir, standalone) in legs(true) {
        let out = run(root, node_dir.as_deref(), standalone, "main.ts");
        assert_eq!(
            stdout(&out, &what),
            "project copy\nbody\ndisposed",
            "{what}"
        );
    }
}

/// With `esModuleInterop` unset, `import * as` follows the installed TypeScript's
/// default: off in TypeScript 5, so the namespace is the callable `module.exports`; on
/// from 6, so it is an object.
#[test]
fn es_module_interop_defaults_to_the_installed_typescript() {
    if !path_node_compiles() {
        return;
    }
    for (version, expected) in [("5.9.3", "function"), ("6.0.3", "object")] {
        let dir = tempfile::tempdir_in(scratch::dir()).unwrap();
        let root = dir.path();
        write(root, "package.json", "{}");
        write(
            root,
            "tsconfig.json",
            r#"{"compilerOptions":{"module":"commonjs"}}"#,
        );
        write(
            root,
            "node_modules/typescript/package.json",
            &format!(r#"{{"name":"typescript","version":"{version}"}}"#),
        );
        write(
            root,
            "node_modules/cjs-fn/package.json",
            r#"{"main":"index.js"}"#,
        );
        write(
            root,
            "node_modules/cjs-fn/index.js",
            "module.exports = () => 'fn';\n",
        );
        write(
            root,
            "main.ts",
            "import * as fn from \"cjs-fn\";\nconsole.log(typeof fn);\n",
        );
        let out = stdout(&run(root, None, false, "main.ts"), version);
        assert_eq!(out, expected, "TypeScript {version}");
    }
}
