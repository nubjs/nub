//! A workspace package whose `main`, `exports` or `imports` names its tsconfig
//! `outDir` runs from source before anything is built: the missing output maps to
//! the same path under `rootDir`, as `tsc` maps it. Only once Node has failed, only
//! through the owning package's own tsconfig, and never inside `node_modules`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

fn work_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nub-outdir-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

/// A monorepo root with `packages/lib` linked into `node_modules/<name>`, the way
/// every workspace-aware package manager installs it.
#[cfg(unix)]
fn workspace(name: &str, lib_manifest: &str, lib_tsconfig: &str) -> PathBuf {
    let dir = work_dir(name);
    write(&dir.join("package.json"), r#"{"private":true}"#);
    write(&dir.join("packages/lib/package.json"), lib_manifest);
    write(&dir.join("packages/lib/tsconfig.json"), lib_tsconfig);
    let pkg: serde_json::Value = serde_json::from_str(lib_manifest).unwrap();
    let link = dir.join("node_modules").join(pkg["name"].as_str().unwrap());
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(dir.join("packages/lib"), link).unwrap();
    dir
}

const OWN_DIRS: &str = r#"{"compilerOptions":{"rootDir":"src","outDir":"dist"}}"#;

/// `(stdout, stderr)` of `nub <entry>` run from `dir`.
fn run(dir: &Path, entry: &str) -> (String, String) {
    run_with(dir, entry, &[])
}

fn run_with(dir: &Path, entry: &str, envs: &[(&str, &str)]) -> (String, String) {
    nub(dir, &[entry], envs)
}

/// `(stdout, stderr)` of `nub <args…>` run from `dir`.
fn nub(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> (String, String) {
    let out = Command::new(nub_binary())
        .args(args)
        .current_dir(dir)
        .env_remove("NODE_COMPAT")
        .env_remove("NODE_OPTIONS")
        .envs(envs.iter().copied())
        .env(
            "XDG_CACHE_HOME",
            std::env::temp_dir().join(format!("nub-outdir-cache-{}", std::process::id())),
        )
        .output()
        .expect("failed to spawn nub");
    (
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// Both module systems reach the same source: `import` through Node's ESM legacy
/// `main` (whose error names no path) and `require()` through CommonJS.
#[cfg(unix)]
#[test]
fn unbuilt_main_runs_the_source_under_import_and_require() {
    let dir = workspace("main", r#"{"name":"lib","main":"dist/index.js"}"#, OWN_DIRS);
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"exports.from = "src/index.ts" as string;"#,
    );
    write(
        &dir.join("app.ts"),
        r#"import lib from "lib"; console.log("import:" + lib.from);"#,
    );
    write(
        &dir.join("app.cts"),
        r#"const lib = require("lib"); console.log("require:" + lib.from);"#,
    );
    let (stdout, stderr) = run(&dir, "app.ts");
    assert_eq!(stdout, "import:src/index.ts", "stderr: {stderr}");
    let (stdout, stderr) = run(&dir, "app.cts");
    assert_eq!(stdout, "require:src/index.ts", "stderr: {stderr}");
    // Kept on its path through the link, the source is still the workspace's, not a
    // dependency's.
    let (stdout, stderr) = run_with(&dir, "app.cts", &[("NODE_PRESERVE_SYMLINKS", "1")]);
    assert_eq!(stdout, "require:src/index.ts", "stderr: {stderr}");
}

/// Node still evaluates `exports` and its conditions: each condition's target maps
/// to its own source, `.mjs` to `.mts` and `.cjs` to `.cts`.
#[cfg(unix)]
#[test]
fn each_exports_condition_maps_its_own_target() {
    let dir = workspace(
        "conditions",
        r#"{"name":"lib","exports":{".":{"import":"./dist/index.mjs","require":"./dist/index.cjs"}}}"#,
        OWN_DIRS,
    );
    write(
        &dir.join("packages/lib/src/index.mts"),
        r#"export const which: string = "index.mts";"#,
    );
    write(
        &dir.join("packages/lib/src/index.cts"),
        r#"exports.which = "index.cts" as string;"#,
    );
    write(
        &dir.join("app.mts"),
        r#"import { which } from "lib";
import { createRequire } from "node:module";
console.log(which + "|" + createRequire(import.meta.url)("lib").which);
"#,
    );
    let (stdout, stderr) = run(&dir, "app.mts");
    assert_eq!(stdout, "index.mts|index.cts", "stderr: {stderr}");
    // Node takes `--preserve-symlinks=<anything>` as the bare flag, and the sources
    // reached through the link must still compile.
    let (stdout, stderr) = run_with(
        &dir,
        "app.mts",
        &[("NODE_OPTIONS", "--preserve-symlinks=true")],
    );
    assert_eq!(stdout, "index.mts|index.cts", "stderr: {stderr}");
}

/// A symlinked `outDir` belongs to the package it points into: its source answers,
/// as its build would, not a same-named file beside the link.
#[cfg(unix)]
#[test]
fn symlinked_out_dir_maps_in_the_package_it_points_into() {
    let dir = work_dir("linked-dist");
    for (pkg, imports) in [
        ("a", r##","imports":{"#x":"./dist/index.mjs"}"##),
        ("b", ""),
    ] {
        write(
            &dir.join(pkg).join("package.json"),
            &format!(r#"{{"name":"{pkg}","type":"module"{imports}}}"#),
        );
        write(&dir.join(pkg).join("tsconfig.json"), OWN_DIRS);
        write(
            &dir.join(pkg).join("src/index.mts"),
            &format!(r#"export default "{pkg}/src/index.mts" as string;"#),
        );
    }
    std::fs::create_dir_all(dir.join("b/dist")).unwrap();
    std::os::unix::fs::symlink("../b/dist", dir.join("a/dist")).unwrap();
    write(
        &dir.join("a/main.mts"),
        r##"import x from "#x"; console.log(x);"##,
    );
    let (stdout, stderr) = run(&dir.join("a"), "main.mts");
    assert_eq!(stdout, "b/src/index.mts", "stderr: {stderr}");
}

/// The package's own `imports` map pointing into `outDir` (`"#~/*": "./dist/*"`).
#[test]
fn imports_target_in_out_dir_maps_to_root_dir() {
    let dir = work_dir("imports");
    write(
        &dir.join("package.json"),
        r##"{"type":"module","imports":{"#~/*":"./dist/*"}}"##,
    );
    write(&dir.join("tsconfig.json"), OWN_DIRS);
    write(
        &dir.join("src/main.ts"),
        r##"import example from "#~/example/example.js"; console.log(example);"##,
    );
    write(
        &dir.join("src/example/example.ts"),
        r#"export default "src/example/example.ts" as string;"#,
    );
    let (stdout, stderr) = run(&dir, "src/main.ts");
    assert_eq!(stdout, "src/example/example.ts", "stderr: {stderr}");
}

/// `nub dist/index.js`, the `start` script a package runs from its build.
#[test]
fn entry_in_out_dir_runs_its_source() {
    let dir = work_dir("entry");
    write(&dir.join("package.json"), r#"{"type":"module"}"#);
    write(&dir.join("tsconfig.json"), OWN_DIRS);
    write(
        &dir.join("src/index.ts"),
        r#"const from: string = "src/index.ts"; console.log(from);"#,
    );
    let (stdout, stderr) = run(&dir, "dist/index.js");
    assert_eq!(stdout, "src/index.ts", "stderr: {stderr}");
}

/// A built file is never second-guessed, the `imports` it uses included.
#[cfg(unix)]
#[test]
fn built_output_wins_over_source() {
    let dir = workspace(
        "built",
        r##"{"name":"lib","type":"module","main":"dist/index.js","imports":{"#b":"./dist/b.js"}}"##,
        OWN_DIRS,
    );
    for (file, body) in [
        ("src/index.ts", r##"export { b as v } from "#b";"##),
        ("src/b.ts", r#"export const b = "source";"#),
        ("dist/index.js", r##"export { b as v } from "#b";"##),
        ("dist/b.js", r#"export const b = "built";"#),
    ] {
        write(&dir.join("packages/lib").join(file), body);
    }
    write(
        &dir.join("app.ts"),
        r#"import { v } from "lib"; console.log(v);"#,
    );
    let (stdout, stderr) = run(&dir, "app.ts");
    assert_eq!(stdout, "built", "stderr: {stderr}");
}

/// An `outDir` inherited through `extends` resolves against the config that
/// declares it, as in `tsc`: here the monorepo root's `build/`, which the package's
/// `main: "build"` is not inside, so Node's error stands. Setting `outDir` in the
/// package's own config is what maps it.
#[cfg(unix)]
#[test]
fn inherited_out_dir_belongs_to_the_declaring_config() {
    let dir = workspace(
        "inherited",
        r#"{"name":"lib","main":"build"}"#,
        r#"{"extends":"../../tsconfig.json","compilerOptions":{"rootDir":"src"}}"#,
    );
    write(
        &dir.join("tsconfig.json"),
        r#"{"compilerOptions":{"outDir":"build"}}"#,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"exports.from = "src/index.ts";"#,
    );
    write(
        &dir.join("app.cts"),
        r#"console.log("from:" + require("lib").from);"#,
    );
    let (stdout, stderr) = run(&dir, "app.cts");
    assert!(
        stdout.is_empty() && stderr.contains("Cannot find module"),
        "the root's outDir must not map the package's build/: stdout {stdout:?}, stderr {stderr}"
    );

    write(
        &dir.join("packages/lib/tsconfig.json"),
        r#"{"extends":"../../tsconfig.json","compilerOptions":{"rootDir":"src","outDir":"build"}}"#,
    );
    let (stdout, stderr) = run(&dir, "app.cts");
    assert_eq!(stdout, "from:src/index.ts", "stderr: {stderr}");
}

/// A package installed into `node_modules` is a dependency, and dependencies are
/// never transpiled: its missing build stays Node's error.
#[test]
fn dependency_in_node_modules_never_maps() {
    let dir = work_dir("dependency");
    write(&dir.join("package.json"), r#"{"private":true}"#);
    write(
        &dir.join("node_modules/dep/package.json"),
        r#"{"name":"dep","main":"dist/index.js"}"#,
    );
    write(&dir.join("node_modules/dep/tsconfig.json"), OWN_DIRS);
    write(
        &dir.join("node_modules/dep/src/index.ts"),
        r#"exports.from = "src";"#,
    );
    write(&dir.join("app.cts"), r#"console.log(require("dep").from);"#);
    let (stdout, stderr) = run(&dir, "app.cts");
    assert!(
        stdout.is_empty() && stderr.contains("Cannot find module"),
        "a dependency's source must not load: stdout {stdout:?}, stderr {stderr}"
    );
}

/// `require.resolve` with `paths` looks where Node looked, root by root: another
/// project's own link wins over the caller's, a `lib` without the source passes to
/// the next root, and a project with no link keeps Node's error. A later root's
/// built file is Node's answer, so it wins over an earlier root's source. A missing
/// `exports` target ends Node's lookup in its root, so the source behind it answers.
#[cfg(unix)]
#[test]
fn require_resolve_paths_searches_only_the_given_roots() {
    let root = work_dir("paths");
    for (pkg, from, source) in [
        ("lib-a", "caller", true),
        ("lib-b", "other", true),
        ("lib-c", "first", false),
        ("lib-d", "built", false),
        ("lib-e", "exported", false),
    ] {
        let dir = root.join("packages").join(pkg);
        let manifest = if pkg == "lib-e" {
            r#"{"name":"lib","exports":{"./feature":"./dist/feature.js"}}"#
        } else {
            r#"{"name":"lib"}"#
        };
        write(&dir.join("package.json"), manifest);
        write(&dir.join("tsconfig.json"), OWN_DIRS);
        if source {
            write(&dir.join("src/missing.ts"), "exports.x = 1;");
        }
        let link = root.join(from).join("node_modules/lib");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dir, link).unwrap();
    }
    write(
        &root.join("packages/lib-d/dist/missing.js"),
        "exports.x = 1;",
    );
    write(
        &root.join("packages/lib-e/src/feature.ts"),
        "exports.x = 1;",
    );
    write(&root.join("packages/lib-b/feature.js"), "exports.x = 1;");
    write(&root.join("empty/package.json"), "{}");
    write(
        &root.join("caller/app.cts"),
        r#"// A `require` from `createRequire`: on the compat tier the entry's own `require` is
// the ESM translator's, whose `resolve` takes no options.
const { resolve } = require("node:module").createRequire(__filename);
const find = (request: string, ...roots: string[]) => {
  const paths = roots.map((r) => __dirname + "/../" + r);
  try { return resolve(request, { paths }).split("packages/")[1]; }
  catch (e: any) { return e.code; }
};
const at = (...roots: string[]) => find("lib/dist/missing", ...roots);
console.log([at("other"), at("empty"), at("first", "other"), at("caller", "built"),
  find("lib/feature", "exported", "other")].join("|"));
"#,
    );
    let (stdout, stderr) = run(&root.join("caller"), "app.cts");
    assert_eq!(
        stdout,
        "lib-b/src/missing.ts|MODULE_NOT_FOUND|lib-b/src/missing.ts|lib-d/dist/missing.js|lib-e/src/feature.ts",
        "stderr: {stderr}"
    );
}

/// A query or fragment on the target Node selected stays on the source URL, so the
/// two spellings stay two module instances, as they are once built. The `enum` needs
/// Nub's transpiler, which Node's own type stripping refuses, so each URL must still
/// read as `.mts`.
#[test]
fn target_query_and_fragment_survive_the_mapping() {
    let dir = work_dir("suffix");
    write(
        &dir.join("package.json"),
        r##"{"type":"module","imports":{"#one":"./dist/item.mjs?one","#two":"./dist/item.mjs#two"}}"##,
    );
    write(&dir.join("tsconfig.json"), OWN_DIRS);
    write(
        &dir.join("src/item.mts"),
        "enum Kind { A } export const url: string = import.meta.url + Kind.A;",
    );
    write(
        &dir.join("main.mts"),
        r##"import * as one from "#one";
import * as two from "#two";
console.log([one.url, two.url].map((u) => u.split("/").pop()).join("|") + "|" + (one !== two));
"##,
    );
    let (stdout, stderr) = run(&dir, "main.mts");
    assert_eq!(
        stdout, "item.mts?one0|item.mts#two0|true",
        "stderr: {stderr}"
    );
}

/// An empty `?` or `#` keys the module as Node keys the built file: one module by
/// default, where Node's realpath step rebuilds the URL, and three under
/// `--preserve-symlinks`, where it keeps the URL as written.
#[test]
fn empty_query_and_fragment_key_the_module_as_node_does() {
    let dir = work_dir("empty-suffix");
    write(
        &dir.join("package.json"),
        r##"{"type":"module","imports":{"#a":"./dist/item.mjs","#b":"./dist/item.mjs?","#c":"./dist/item.mjs#"}}"##,
    );
    write(&dir.join("tsconfig.json"), OWN_DIRS);
    write(
        &dir.join("src/item.mts"),
        "export const url: string = import.meta.url;",
    );
    write(
        &dir.join("main.mts"),
        r##"import * as a from "#a";
import * as b from "#b";
import * as c from "#c";
console.log([a, b, c].map((m) => m.url.split("/").pop()).join(" "), a === b && b === c);
"##,
    );
    let (stdout, stderr) = run(&dir, "main.mts");
    assert_eq!(
        stdout, "item.mts item.mts item.mts true",
        "stderr: {stderr}"
    );
    let (stdout, stderr) = run_with(&dir, "main.mts", &[("NODE_OPTIONS", "--preserve-symlinks")]);
    assert_eq!(
        stdout, "item.mts item.mts? item.mts# false",
        "stderr: {stderr}"
    );
}

/// A symlinked source is keyed by its real path, as Node keys every module, so the
/// fallback and a direct import share one instance. Node's own symlink settings keep
/// the path through the link: `--preserve-symlinks` in any spelling Node accepts,
/// and for the entry `--preserve-symlinks-main` unless a later flag turns it off.
#[cfg(unix)]
#[test]
fn symlinked_source_is_one_module() {
    let dir = work_dir("symlink");
    write(
        &dir.join("package.json"),
        r##"{"type":"module","imports":{"#item":"./dist/item.js","#citem":"./dist/citem.cjs"}}"##,
    );
    write(&dir.join("tsconfig.json"), OWN_DIRS);
    write(
        &dir.join("real/item.ts"),
        "export const url: string = import.meta.url;",
    );
    write(&dir.join("real/citem.cts"), "exports.id = {};");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    for file in ["item.ts", "citem.cts"] {
        std::os::unix::fs::symlink(format!("../real/{file}"), dir.join("src").join(file)).unwrap();
    }
    write(
        &dir.join("main.ts"),
        r##"import * as viaMap from "#item";
import * as direct from "./real/item.ts";
console.log(viaMap === direct, viaMap.url.split("/").slice(-2).join("/"));
"##,
    );
    write(
        &dir.join("main.cts"),
        r##"console.log(require("#citem") === require("./real/citem.cts"));"##,
    );
    let (stdout, stderr) = run(&dir, "main.ts");
    assert_eq!(stdout, "true real/item.ts", "stderr: {stderr}");
    let (stdout, stderr) = run(&dir, "main.cts");
    assert_eq!(stdout, "true", "stderr: {stderr}");
    for preserve in [
        ("NODE_OPTIONS", "--preserve-symlinks"),
        ("NODE_OPTIONS", r#""--preserve-symlinks""#),
        ("NODE_PRESERVE_SYMLINKS", "1"),
    ] {
        let (stdout, stderr) = run_with(&dir, "main.ts", &[preserve]);
        assert_eq!(stdout, "false src/item.ts", "{preserve:?} stderr: {stderr}");
    }

    write(
        &dir.join("real/index.ts"),
        r#"console.log(import.meta.url.split("/").slice(-2).join("/"));"#,
    );
    std::os::unix::fs::symlink("../real/index.ts", dir.join("src/index.ts")).unwrap();
    for (options, entry) in [
        ("", "real/index.ts"),
        ("--preserve-symlinks-main", "src/index.ts"),
        (
            "--preserve-symlinks-main --no-preserve-symlinks-main",
            "real/index.ts",
        ),
    ] {
        let (stdout, stderr) = run_with(&dir, "dist/index.js", &[("NODE_OPTIONS", options)]);
        assert_eq!(stdout, entry, "NODE_OPTIONS={options:?} stderr: {stderr}");
    }
}

/// A second unbuilt package, `other`, beside `workspace`'s `lib`: the one a user's
/// fallback below does not handle.
#[cfg(unix)]
fn add_package(dir: &Path, name: &str, source: &str) {
    let pkg = dir.join("packages").join(name);
    write(
        &pkg.join("package.json"),
        &format!(r#"{{"name":"{name}","main":"dist/index.js"}}"#),
    );
    write(&pkg.join("tsconfig.json"), OWN_DIRS);
    write(&pkg.join("src/index.ts"), source);
    std::os::unix::fs::symlink(&pkg, dir.join("node_modules").join(name)).unwrap();
}

/// Which hook surface the fixture ran on, as it reports it.
const TIER: &str =
    r#"(typeof require("node:module").registerHooks === "function" ? "sync" : "async")"#;

/// The source is the last answer, after a user's own wrapper around
/// `Module._resolveFilename` has had its say. Below the wrapper, only the resolve
/// hooks a `require()` runs through can still offer the source for what it passes on;
/// where none run, Node's error stands, as before the fallback existed.
#[cfg(unix)]
#[test]
fn a_resolve_filename_wrapper_answers_before_the_source() {
    let dir = workspace(
        "wrapper",
        r#"{"name":"lib","main":"dist/index.js"}"#,
        OWN_DIRS,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"exports.who = "lib source";"#,
    );
    add_package(&dir, "other", r#"exports.who = "other source";"#);
    write(&dir.join("fallback.cjs"), r#"exports.who = "fallback";"#);
    write(
        &dir.join("main.cjs"),
        &format!(
            r#"const M = require("node:module");
const inner = M._resolveFilename;
M._resolveFilename = function (request, ...rest) {{
  try {{ return inner.call(this, request, ...rest); }}
  catch (e) {{ if (request === "lib") return require.resolve("./fallback.cjs"); throw e; }}
}};
let other;
try {{ other = require("other").who; }} catch (e) {{ other = e.code; }}
console.log([require("lib").who, require.resolve("lib").split("/").pop(), other, {TIER}].join("|"));
"#
        ),
    );
    let (stdout, stderr) = run(&dir, "main.cjs");
    let other = if stdout.ends_with("|sync") {
        "other source|sync"
    } else {
        "MODULE_NOT_FOUND|async"
    };
    assert_eq!(
        stdout,
        format!("fallback|fallback.cjs|{other}"),
        "stderr: {stderr}"
    );
}

/// The same for a `module.register` hook, which sees Node's error first. Where Nub
/// resolves in Node's loader worker, a hook the program registers turns the fallback
/// off, so a package it passes on gets Node's error, as without Nub. Where Nub's
/// hooks run in the program's thread, that package still gets its source.
#[cfg(unix)]
#[test]
fn a_module_register_hook_answers_before_the_source() {
    let dir = workspace(
        "register",
        r#"{"name":"lib","main":"dist/index.js"}"#,
        OWN_DIRS,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"export const who: string = "lib source";"#,
    );
    add_package(
        &dir,
        "other",
        r#"export const who: string = "other source";"#,
    );
    write(
        &dir.join("fallback.mjs"),
        r#"export const who = "fallback";"#,
    );
    write(
        &dir.join("hook.mjs"),
        r#"export async function resolve(specifier, context, next) {
  try { return await next(specifier, context); }
  catch (e) {
    if (specifier !== "lib") throw e;
    return { url: new URL("./fallback.mjs", import.meta.url).href, shortCircuit: true };
  }
}
"#,
    );
    write(
        &dir.join("register.mjs"),
        r#"import { register } from "node:module"; register("./hook.mjs", import.meta.url);"#,
    );
    write(
        &dir.join("main.mjs"),
        r#"import { who } from "lib";
let other;
try { other = (await import("other")).who; } catch (e) { other = e.code; }
console.log([who, other, process.versions.node].join("|"));
"#,
    );
    let (stdout, stderr) = nub(&dir, &["--import", "./register.mjs", "main.mjs"], &[]);
    let version = stdout.rsplit('|').next().unwrap_or_default();
    let other = if nub_below_an_import_hook(version) {
        "ERR_MODULE_NOT_FOUND"
    } else {
        "other source"
    };
    assert_eq!(
        stdout,
        format!("fallback|{other}|{version}"),
        "stderr: {stderr}"
    );
}

/// Whether Nub's hooks sit below a hook the program registers from its own `--import`,
/// in Node's loader worker. That `--import` moves them there on every Node whose sync
/// hooks cannot compose with an async one: below 24.12, and 25.0 to 25.1. Node 18
/// runs a command-line `--import` before Nub's own, which leaves Nub's hook above.
#[cfg(unix)]
fn nub_below_an_import_hook(version: &str) -> bool {
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    major > 18 && (major < 24 || (major == 24 && minor < 12) || (major == 25 && minor < 2))
}

/// A `module.register` hook sees the modules the program loads, as under plain Node,
/// however it is registered: at run time, from an `--import`, or from a `--require`.
/// Nub's runtime files live outside the fixture and are left out of the log, since a
/// hook registered before Nub's preload sees those load. So is the hook's own
/// `./hook.mjs`: Node 18 runs a `--require` preload again inside the loader worker,
/// registering the hook twice, and whether one copy sees the other's registration
/// resolve depends on when the worker boots.
#[cfg(unix)]
#[test]
fn a_module_register_hook_sees_only_the_programs_modules() {
    let dir = work_dir("register-logger");
    write(&dir.join("package.json"), r#"{"private":true}"#);
    write(
        &dir.join("hook.mjs"),
        r#"import { appendFileSync } from "node:fs";
const here = new URL("./", import.meta.url).href;
const outside = (url) => typeof url === "string" && url.startsWith("file:") && !url.startsWith(here);
const log = (line) => appendFileSync(new URL("log.txt", here), line + "\n");
const name = (url) => (url.startsWith(here) ? url.slice(here.length) : url);
export async function resolve(specifier, context, next) {
  if (specifier !== "./hook.mjs" && !specifier.startsWith("node:") && !outside(specifier) && !outside(context.parentURL)) log(`resolve ${name(specifier)}`);
  return next(specifier, context);
}
export async function load(url, context, next) {
  if (!url.startsWith("node:") && !outside(url)) log(`load ${name(url)}`);
  return next(url, context);
}
"#,
    );
    write(&dir.join("a.mjs"), "export const a = 1;");
    let print = r#"console.log(readFileSync(new URL("log.txt", import.meta.url), "utf8").trim().split("\n").join(", "));"#;
    write(
        &dir.join("runtime.mjs"),
        &format!(
            r#"import {{ register }} from "node:module";
import {{ readFileSync }} from "node:fs";
register("./hook.mjs", import.meta.url);
await import("./a.mjs");
{print}
"#
        ),
    );
    write(
        &dir.join("main.mjs"),
        &format!("import \"./a.mjs\";\nimport {{ readFileSync }} from \"node:fs\";\n{print}\n"),
    );
    write(
        &dir.join("register.mjs"),
        r#"import { register } from "node:module"; register("./hook.mjs", import.meta.url);"#,
    );
    write(
        &dir.join("register.cjs"),
        r#"require("node:module").register("./hook.mjs", require("node:url").pathToFileURL(__filename));"#,
    );
    for args in [
        &["runtime.mjs"][..],
        &["--import", "./register.mjs", "main.mjs"],
        &["--require", "./register.cjs", "main.mjs"],
    ] {
        let _ = std::fs::remove_file(dir.join("log.txt"));
        let plain = Command::new("node")
            .args(args)
            .current_dir(&dir)
            .env_remove("NODE_OPTIONS")
            .output()
            .expect("failed to spawn node");
        let plain = String::from_utf8_lossy(&plain.stdout).trim().to_string();
        assert!(
            plain.contains("load a.mjs"),
            "{args:?}: plain node logged {plain:?}"
        );
        let _ = std::fs::remove_file(dir.join("log.txt"));
        let (stdout, stderr) = nub(&dir, args, &[]);
        assert_eq!(stdout, plain, "{args:?}: stderr {stderr}");
    }
}

/// On the loader-worker tier the fallback turns off once a `module.register` hook is
/// in place, not before: the hook's own imports still get the source, and a
/// registration that throws leaves the fallback on. Where Nub's hooks run in the
/// program's thread, Node's hooks thread maps nothing, as before the fallback existed,
/// so the first case runs only where Nub resolves in the worker.
#[cfg(unix)]
#[test]
fn the_fallback_turns_off_once_a_hook_is_in_place() {
    let dir = workspace(
        "register-order",
        r#"{"name":"lib","main":"dist/index.js"}"#,
        OWN_DIRS,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"export const who: string = "lib source";"#,
    );
    add_package(
        &dir,
        "other",
        r#"export const who: string = "other source";"#,
    );
    write(
        &dir.join("hook.mjs"),
        r#"import { who } from "lib";
export async function resolve(specifier, context, next) { return next(specifier, context); }
export const loaded = who;
"#,
    );
    write(
        &dir.join("hook-imports.mjs"),
        r#"import * as M from "node:module";
if (typeof M.registerHooks === "function") {
  console.log("in-thread");
} else {
  M.register("./hook.mjs", import.meta.url);
  console.log("registered|" + (await import("other").then((m) => m.who, () => "miss")));
}
"#,
    );
    write(
        &dir.join("hook-missing.mjs"),
        r#"import { register } from "node:module";
try { register("./missing.mjs", import.meta.url); } catch {}
console.log((await import("lib")).who);
"#,
    );
    let (stdout, stderr) = run(&dir, "hook-imports.mjs");
    if stdout != "in-thread" {
        assert_eq!(stdout, "registered|miss", "stderr: {stderr}");
    }
    let (stdout, stderr) = run(&dir, "hook-missing.mjs");
    assert_eq!(stdout, "lib source", "stderr: {stderr}");
}

/// A `--loader` in `NODE_OPTIONS` is read as Node tokenizes it: a quoted one turns the
/// loader-worker fallback off, and one inside a quoted `--title` is just a title.
#[cfg(unix)]
#[test]
fn node_options_loader_flags_are_read_as_node_reads_them() {
    let dir = workspace(
        "node-options-loader",
        r#"{"name":"lib","main":"dist/index.js"}"#,
        OWN_DIRS,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"export const who: string = "lib source";"#,
    );
    write(
        &dir.join("pass.mjs"),
        "export async function resolve(specifier, context, next) { return next(specifier, context); }",
    );
    write(
        &dir.join("main.cjs"),
        &format!(
            r#"import("lib").then((m) => m.who, () => "miss").then((who) => console.log(who + "|" + {TIER}));"#
        ),
    );
    // Nub passes the `NODE_OPTIONS` it is started with on unquoted, so a quoted token
    // reaches its runtime only through a process the program starts itself.
    write(
        &dir.join("spawn.cjs"),
        r#"const env = { ...process.env, NODE_OPTIONS: `${process.env.NODE_OPTIONS} ${process.argv[2]}` };
process.stdout.write(require("node:child_process").execFileSync(process.execPath, ["main.cjs"], { env, encoding: "utf8" }));
"#,
    );
    let (stdout, stderr) = nub(&dir, &["spawn.cjs", r#""--loader=./pass.mjs""#], &[]);
    if !stdout.ends_with("|sync") {
        assert_eq!(stdout, "miss|async", "stderr: {stderr}");
    }
    let (stdout, stderr) = nub(
        &dir,
        &["main.cjs"],
        &[("NODE_OPTIONS", r#"--title="test --loader logging""#)],
    );
    assert!(
        stdout.starts_with("lib source|"),
        "stdout {stdout:?}, stderr: {stderr}"
    );
}

/// And for a `registerHooks` hook, under `require()` and `import` alike. Where Node has
/// no `registerHooks`, the fixture registers nothing and the source answers.
#[cfg(unix)]
#[test]
fn a_register_hooks_hook_answers_before_the_source() {
    let dir = workspace(
        "register-hooks",
        r#"{"name":"lib","main":"dist/index.js"}"#,
        OWN_DIRS,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"exports.who = "lib source";"#,
    );
    add_package(&dir, "other", r#"exports.who = "other source";"#);
    write(&dir.join("fallback.cjs"), r#"exports.who = "fallback";"#);
    write(
        &dir.join("hook.cjs"),
        r#"const { registerHooks } = require("node:module");
const { pathToFileURL } = require("node:url");
registerHooks?.({
  resolve(specifier, context, next) {
    try { return next(specifier, context); }
    catch (e) {
      if (specifier !== "lib") throw e;
      return { url: pathToFileURL(__dirname + "/fallback.cjs").href, shortCircuit: true };
    }
  },
});
"#,
    );
    write(
        &dir.join("main.cjs"),
        &format!(r#"console.log([require("lib").who, require("other").who, {TIER}].join("|"));"#),
    );
    write(
        &dir.join("main.mjs"),
        &format!(
            r#"import {{ createRequire }} from "node:module";
import lib from "lib";
import other from "other";
const require = createRequire(import.meta.url);
console.log([lib.who, other.who, {TIER}].join("|"));
"#
        ),
    );
    for entry in ["main.cjs", "main.mjs"] {
        let (stdout, stderr) = nub(&dir, &["--require", "./hook.cjs", entry], &[]);
        let lib = if stdout.ends_with("|sync") {
            "fallback"
        } else {
            "lib source"
        };
        assert!(
            stdout.starts_with(&format!("{lib}|other source|")),
            "{entry}: {stdout:?}, stderr: {stderr}"
        );
    }
}

/// The classic tier cannot `require()` an ES module, so an unbuilt package written as
/// one keeps Node's MODULE_NOT_FOUND there, which code that treats the package as
/// optional checks for. Where `require()` can load it, it does.
#[cfg(unix)]
#[test]
fn an_es_module_source_require_cannot_load_keeps_node_error() {
    let dir = workspace(
        "esm-source",
        r#"{"name":"lib","main":"dist/index.js"}"#,
        OWN_DIRS,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"export const who: string = "lib source";"#,
    );
    write(
        &dir.join("main.cjs"),
        &format!(
            r#"let who;
try {{ who = require("lib").who; }} catch (e) {{ who = e.code; }}
console.log(who + "|" + {TIER});
"#
        ),
    );
    let (stdout, stderr) = run(&dir, "main.cjs");
    let expected = if stdout.ends_with("|sync") {
        "lib source|sync"
    } else {
        "MODULE_NOT_FOUND|async"
    };
    assert_eq!(stdout, expected, "stderr: {stderr}");
}

/// Without `rootDir`, the source root is the common directory of the program's input
/// files, as TypeScript 5 infers it: `include: ["src"]` means `src`. A file the
/// program does not include never answers, whatever `rootDir` says.
///
/// Below 22.15 a `require()` never gets that far: Node's own fallback for a missing
/// `main` probes `index` with every extension `require` knows, and the classic
/// transpile registers `.ts`, so the stray file answers there as it always has.
#[cfg(unix)]
#[test]
fn root_dir_is_the_common_directory_of_the_inputs() {
    let dir = workspace(
        "inferred-root",
        r#"{"name":"lib","main":"dist/index.js"}"#,
        r#"{"compilerOptions":{"outDir":"dist"},"include":["src"]}"#,
    );
    write(
        &dir.join("packages/lib/src/index.ts"),
        r#"exports.who = "src/index.ts";"#,
    );
    write(
        &dir.join("packages/lib/index.ts"),
        r#"exports.who = "stray index.ts";"#,
    );
    write(
        &dir.join("app.cts"),
        &format!(r#"console.log(require("lib").who + "|" + {TIER});"#),
    );
    write(
        &dir.join("app.mts"),
        r#"import lib from "lib"; console.log(lib.who);"#,
    );
    let ran = |entry: &str| {
        let (stdout, stderr) = run(&dir, entry);
        let skip = entry == "app.cts" && stdout.ends_with("|async");
        (stdout, stderr, skip)
    };
    for entry in ["app.cts", "app.mts"] {
        let (stdout, stderr, skip) = ran(entry);
        if !skip {
            assert_eq!(
                stdout.split('|').next(),
                Some("src/index.ts"),
                "{entry} stderr: {stderr}"
            );
        }
    }

    write(
        &dir.join("packages/lib/tsconfig.json"),
        r#"{"compilerOptions":{"outDir":"dist","rootDir":"."},"include":["src"]}"#,
    );
    for entry in ["app.cts", "app.mts"] {
        let (stdout, stderr, skip) = ran(entry);
        // Node 18.19's own report of a missing `main` is an internal assertion that
        // names the code rather than the file.
        if !skip {
            assert!(
                stdout.is_empty()
                    && (stderr.contains("Cannot find") || stderr.contains("ERR_MODULE_NOT_FOUND")),
                "{entry}: a file outside `include` must not load: stdout {stdout:?}, stderr {stderr}"
            );
        }
    }
}

/// A file the program imports from beside the tsconfig widens the root `tsc` infers to
/// the tsconfig's directory, so `src/src/index.ts` builds to `dist/src/src/index.js`,
/// and that output maps back, past an input at the path a directory between the two
/// would give. No such directory is a root, as `tsc` never roots at one.
#[cfg(unix)]
#[test]
fn an_import_from_beside_the_tsconfig_widens_the_root() {
    let dir = workspace(
        "widened-root",
        r#"{"name":"lib","type":"module","exports":"./dist/src/src/index.js"}"#,
        r#"{"compilerOptions":{"outDir":"dist"},"include":["src/src"]}"#,
    );
    write(
        &dir.join("packages/lib/src/src/index.ts"),
        r#"export * from "../../shared.js";"#,
    );
    write(
        &dir.join("packages/lib/src/src/src/index.ts"),
        r#"export const who: string = "src/src/src/index.ts";"#,
    );
    write(
        &dir.join("packages/lib/shared.ts"),
        r#"export const who: string = "shared.ts";"#,
    );
    write(
        &dir.join("app.mts"),
        r#"import { who } from "lib"; console.log(who);"#,
    );
    let (stdout, stderr) = run(&dir, "app.mts");
    assert_eq!(stdout, "shared.ts", "stderr: {stderr}");

    write(
        &dir.join("packages/lib/tsconfig.json"),
        r#"{"compilerOptions":{"outDir":"dist"},"include":["src/src/src"]}"#,
    );
    write(
        &dir.join("packages/lib/package.json"),
        r#"{"name":"lib","type":"module","exports":"./dist/src/index.js"}"#,
    );
    let (stdout, stderr) = run(&dir, "app.mts");
    assert!(
        stdout.is_empty()
            && (stderr.contains("Cannot find") || stderr.contains("ERR_MODULE_NOT_FOUND")),
        "only a root at `src/src` emits `dist/src/index.js`: stdout {stdout:?}, stderr {stderr}"
    );
}

/// An error a user's hook raises itself is its answer, even one shaped like Node's
/// not-found for a build output.
#[test]
fn a_hooks_own_not_found_stands() {
    let dir = work_dir("hook-error");
    write(&dir.join("package.json"), r#"{"type":"module"}"#);
    write(&dir.join("tsconfig.json"), OWN_DIRS);
    write(
        &dir.join("src/x.ts"),
        r#"export const who: string = "src/x.ts";"#,
    );
    write(
        &dir.join("hook.mjs"),
        r#"export async function resolve(specifier, context, next) {
  if (specifier !== "virtual:x") return next(specifier, context);
  const e = new Error("the hook refused virtual:x");
  e.code = "ERR_MODULE_NOT_FOUND";
  e.url = new URL("./dist/x.js", import.meta.url).href;
  throw e;
}
"#,
    );
    write(
        &dir.join("register.mjs"),
        r#"import { register } from "node:module"; register("./hook.mjs", import.meta.url);"#,
    );
    write(
        &dir.join("main.mjs"),
        r#"try { console.log((await import("virtual:x")).who); } catch (e) { console.log(e.message); }"#,
    );
    let (stdout, stderr) = nub(&dir, &["--import", "./register.mjs", "main.mjs"], &[]);
    assert_eq!(stdout, "the hook refused virtual:x", "stderr: {stderr}");
}
