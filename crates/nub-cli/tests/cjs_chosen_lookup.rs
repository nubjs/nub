//! A CommonJS caller that chooses where Node looks, with a `require.resolve` `paths`
//! option or an edited `module.paths`, gets Node's answer wherever Node has one. Nub
//! adds its own only after Node finds nothing. Unix-only: the fixtures use symlinks.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

type Answers = BTreeMap<String, String>;

fn write(root: &Path, file: &str, body: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn module(root: &Path, file: &str) {
    write(root, file, &format!("exports.id = {file:?};"));
}

fn link(root: &Path, target: &str, at: &str) {
    let at = root.join(at);
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(target, at).unwrap();
}

fn fixture(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nub-chosen-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write(&dir, "package.json", "{}");
    std::fs::canonicalize(dir).unwrap()
}

/// What every app starts with. Each `show` prints one `key<TAB>answer` line, the
/// answer being a path inside the fixture or an error code.
const PRELUDE: &str = r#"const Module = require("node:module");
const path = require("node:path");
const at = (...p) => path.join(process.env.FIXTURE, ...p);
const { resolve } = Module.createRequire(__filename);
const show = (key, f) => {
  let answer;
  try { answer = f(); } catch (e) { answer = e.code; }
  console.log(key + "\t" + (path.isAbsolute(answer) ? path.relative(at(), answer) : answer));
};
"#;

struct Runtime<'a> {
    name: &'a str,
    program: &'a str,
    preload: Option<&'a str>,
}

const NODE: Runtime = Runtime {
    name: "node",
    program: "node",
    preload: None,
};
const NUB: Runtime = Runtime {
    name: "nub",
    program: env!("CARGO_BIN_EXE_nub"),
    preload: None,
};
const LOADERS: [Runtime; 2] = [
    Runtime {
        name: "node --import",
        program: "node",
        preload: Some("--import=loader-register.mjs"),
    },
    Runtime {
        name: "node --require",
        program: "node",
        preload: Some("--require=loader-register.cjs"),
    },
];

fn answers(runtime: &Runtime, root: &Path, entry: &str, node_options: &str) -> Answers {
    let mut command = Command::new(runtime.program);
    if let Some((flag, file)) = runtime.preload.and_then(|p| p.split_once('=')) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
        command.arg(format!("{flag}={}", dir.join(file).display()));
    }
    let entry = root.join(entry);
    let out = command
        .arg(entry.file_name().unwrap())
        .current_dir(entry.parent().unwrap())
        .env("FIXTURE", root)
        .env("XDG_CACHE_HOME", root.join(".cache"))
        .env("NODE_OPTIONS", node_options)
        .env("NODE_PATH", format!("{0}/g1:{0}/g2", root.display()))
        .env_remove("NODE_COMPAT")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let found: Answers = stdout
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    assert!(
        out.status.success() && !found.is_empty(),
        "{} {}: {stdout}{}",
        runtime.name,
        entry.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    found
}

fn is_path(answer: &str) -> bool {
    answer.contains('/')
}

/// `actual` matches `node` on every key Node answered with a file.
fn assert_matches_node(node: &Answers, actual: &Answers, context: &str) {
    for (key, answer) in node.iter().filter(|(_, a)| is_path(a)) {
        assert_eq!(actual.get(key), Some(answer), "{context}: {key}");
    }
}

/// `roots/link` points at `workspace/real`, which holds a file named like the caller.
/// The request leaves the root as spelled, whatever the link's target contains.
#[test]
fn preserve_symlinks_resolves_out_of_a_symlinked_root_beside_a_file_named_like_the_caller() {
    let root = fixture("reported");
    link(&root, "../workspace/real", "roots/link");
    module(&root, "workspace/real/app.cts");
    module(&root, "roots/x.js");
    module(&root, "workspace/x.js");
    write(
        &root,
        "app.cts",
        &format!(
            r#"{PRELUDE}const paths = [at("roots/link")];
show("require.resolve", () => require.resolve("../x.js", {{ paths }}));
show("createRequire", () => resolve("../x.js", {{ paths }}));"#
        ),
    );
    let expected = Answers::from([
        ("require.resolve".into(), "roots/x.js".into()),
        ("createRequire".into(), "roots/x.js".into()),
    ]);
    for runtime in [NODE, NUB] {
        assert_eq!(
            answers(&runtime, &root, "app.cts", "--preserve-symlinks"),
            expected,
            "{}",
            runtime.name
        );
    }
}

const KINDS: [&str; 4] = ["link-same", "link-none", "plain-same", "plain-none"];

/// Every root kind, with and without a file named like the caller, for `./`, `../` and
/// the TypeScript swap, from each caller extension, with symlinks preserved and not.
/// `inswap.js` and `upswap.js` exist only as `.ts`, so Node errors and a TypeScript
/// caller gets the source beside where Node finds `in.js` and `up.js`.
#[test]
fn relative_requests_stand_in_the_root_whatever_the_root_contains() {
    let root = fixture("matrix");
    for dir in ["roots", "workspace"] {
        module(&root, &format!("{dir}/up.js"));
        module(&root, &format!("{dir}/upswap.ts"));
    }
    for kind in KINDS {
        let dir = if kind.starts_with("link") {
            link(
                &root,
                &format!("../workspace/{kind}"),
                &format!("roots/{kind}"),
            );
            format!("workspace/{kind}")
        } else {
            format!("roots/{kind}")
        };
        module(&root, &format!("{dir}/in.js"));
        module(&root, &format!("{dir}/inswap.ts"));
        for ext in ["cjs", "cts", "ts"]
            .iter()
            .filter(|_| kind.ends_with("same"))
        {
            module(&root, &format!("{dir}/app.{ext}"));
        }
    }
    let app = format!(
        r#"{PRELUDE}for (const [form, r] of [["createRequire", resolve], ["require", require.resolve]])
  for (const kind of {KINDS:?})
    for (const q of ["./in.js", "../up.js", "./inswap.js", "../upswap.js"])
      show(form + " " + kind + " " + q, () => r(q, {{ paths: [at("roots", kind)] }}));"#
    );
    for ext in ["cjs", "cts", "ts"] {
        let entry = format!("app/app.{ext}");
        write(&root, &entry, &app);
        for options in ["", "--preserve-symlinks"] {
            let context = format!("app.{ext} {options}");
            let node = answers(&NODE, &root, &entry, options);
            assert_eq!(node.len(), 32, "{context}");
            assert_eq!(
                node.values().filter(|a| is_path(a)).count(),
                16,
                "{context}"
            );

            let nub = answers(&NUB, &root, &entry, options);
            assert_matches_node(&node, &nub, &format!("nub {context}"));
            for (key, _) in node.iter().filter(|(_, a)| !is_path(a)) {
                let expected = if ext == "cjs" {
                    "MODULE_NOT_FOUND".to_string()
                } else {
                    node[&key.replace("swap", "")]
                        .replace("in.js", "inswap.ts")
                        .replace("up.js", "upswap.ts")
                };
                assert_eq!(nub[key], expected, "nub {context}: {key}");
            }
            for loader in &LOADERS {
                let mut found = answers(loader, &root, &entry, options);
                // A TypeScript entry's own `require` can be Node's translator's, whose
                // `resolve` takes no options.
                let mut node = node.clone();
                if ext != "cjs" {
                    node.retain(|k, _| k.starts_with("createRequire"));
                }
                found.retain(|k, _| node.contains_key(k));
                assert_matches_node(&node, &found, &format!("{} {context}", loader.name));
            }
        }
    }
}

/// `one` has only TypeScript and `two` has the built file, in relative roots, in
/// `node_modules` and in the global directories, plus a package that names itself. Nub
/// resolving ahead of Node would answer from `one`.
fn competing(name: &str) -> PathBuf {
    let root = fixture(name);
    for (dir, ext) in [("one", "ts"), ("two", "js")] {
        for file in ["y", "d/index"] {
            module(&root, &format!("roots/{dir}/{file}.{ext}"));
        }
        // Linked workspace packages, whose TypeScript Nub does load.
        for (pkg, linked) in [
            ("lib", format!("roots/{dir}/node_modules/lib")),
            ("g", format!("g{}/g", if dir == "one" { 1 } else { 2 })),
            ("selfy", format!("roots/{dir}/node_modules/selfy")),
        ] {
            let home = format!("packages/{pkg}-{dir}");
            write(
                &root,
                &format!("{home}/package.json"),
                &format!(r#"{{"name":"{pkg}"}}"#),
            );
            module(&root, &format!("{home}/sub.{ext}"));
            module(&root, &format!("{home}/index.{ext}"));
            let up = "../".repeat(linked.matches('/').count());
            link(&root, &format!("{up}{home}"), &linked);
        }
    }
    module(&root, "packages/lib-one/tsonly.ts");
    module(&root, "roots/one/both.ts");
    module(&root, "roots/one/both.js");
    write(
        &root,
        "selfy/package.json",
        r#"{"name":"selfy","exports":{"./sub":"./own.js"}}"#,
    );
    module(&root, "selfy/own.js");
    root
}

#[test]
fn node_answers_first_when_the_caller_chose_the_lookup() {
    let root = competing("competing");
    let app = format!(
        r#"{PRELUDE}const one = at("roots/one"), two = at("roots/two");
for (const q of ["./y.js", "./y", "./d", "lib/sub", "lib"]) show(q, () => resolve(q, {{ paths: [one, two] }}));
// Node 18 has no answer for a dot under `paths`.
if (!process.version.startsWith("v18.")) show(".", () => resolve(".", {{ paths: [path.join(one, "d"), path.join(two, "d")] }}));
show("./both", () => resolve("./both", {{ paths: [one] }}));
show("g/sub with paths", () => resolve("g/sub", {{ paths: [one] }}));
show("self", () => Module.createRequire(at("selfy/index.cts")).resolve("selfy/sub", {{ paths: [one] }}));
module.paths.unshift(at("roots/one/node_modules"), at("roots/two/node_modules"));
show("module.paths", () => require.resolve("lib/sub"));
show("module.paths, by name", () => require.resolve("lib"));
if (Module.registerHooks) show("g/sub", () => Module.createRequire(__filename).resolve("g/sub"));
"#
    );
    for ext in ["cjs", "cts", "ts"] {
        let entry = format!("app/app.{ext}");
        write(&root, &entry, &app);
        let node = answers(&NODE, &root, &entry, "");
        assert!(
            node.len() >= 8 && node.values().all(|a| is_path(a)),
            "{node:?}"
        );
        for runtime in [NUB].iter().chain(&LOADERS) {
            let found = answers(runtime, &root, &entry, "");
            assert_eq!(found, node, "{} app.{ext}", runtime.name);
        }
    }
}

/// Where Node finds nothing, Nub searches the same directories in the same order.
#[test]
fn nub_adds_to_a_chosen_lookup_in_order() {
    let root = competing("adds");
    write(
        &root,
        "app/app.cjs",
        &format!(
            r#"{PRELUDE}show("later root", () => resolve("lib/tsonly", {{ paths: [at("roots/two"), at("roots/one")] }}));
show("no roots", () => resolve("lib/tsonly", {{ paths: [] }}));"#
        ),
    );
    let expected = Answers::from([
        ("later root".into(), "packages/lib-one/tsonly.ts".into()),
        ("no roots".into(), "MODULE_NOT_FOUND".into()),
    ]);
    assert_eq!(answers(&NUB, &root, "app/app.cjs", ""), expected);
}

/// Nothing is chosen here, so Nub keeps looking from where the importer really lives,
/// which Node under `--preserve-symlinks` does not.
#[test]
fn an_unchosen_lookup_still_starts_from_the_real_importer() {
    let root = competing("unchosen");
    link(&root, "../../packages/lib-two", "far/node_modules/lib");
    link(&root, "../../far", "host/node_modules/ws");
    write(&root, "far/package.json", r#"{"main":"index.cjs"}"#);
    write(
        &root,
        "far/index.cjs",
        &format!(
            r#"{PRELUDE}show("require", () => require("lib/sub").id);
show("resolve", () => resolve("lib/sub"));"#
        ),
    );
    write(&root, "host/app.cjs", r#"require("ws");"#);
    let found = answers(&NUB, &root, "host/app.cjs", "--preserve-symlinks");
    assert_eq!(found["require"], "packages/lib-two/sub.js");
    assert_eq!(found["resolve"], "far/node_modules/lib/sub.js");
}

/// An alias to an installed package is resolved as that package's reference to itself.
/// Node caches the answer under the directories it was given, so the caller's `paths`
/// must not be among them.
#[test]
fn an_alias_under_paths_does_not_answer_a_later_require_from_that_root() {
    let root = fixture("alias");
    for dir in ["app", "root"] {
        let pkg = format!("{dir}/node_modules/exp");
        write(
            &root,
            &format!("{pkg}/package.json"),
            r#"{"name":"exp","exports":{"./f":"./f.js"}}"#,
        );
        module(&root, &format!("{pkg}/f.js"));
    }
    write(
        &root,
        "app/tsconfig.json",
        r#"{"compilerOptions":{"paths":{"alias/*":["./node_modules/exp/*"]}}}"#,
    );
    write(
        &root,
        "app/app.cjs",
        &format!(
            r#"{PRELUDE}const paths = [at("root")];
show("alias", () => resolve("alias/f", {{ paths }}));
show("resolve", () => resolve("exp/f", {{ paths }}));
show("require", () => Module.createRequire(at("root/x.cjs"))("exp/f").id);"#
        ),
    );
    let found = answers(&NUB, &root, "app/app.cjs", "");
    assert_eq!(found["alias"], "app/node_modules/exp/f.js");
    assert_eq!(found["resolve"], "root/node_modules/exp/f.js");
    assert_eq!(found["require"], "root/node_modules/exp/f.js");
}

/// Node's search takes no extension list, so on the classic tier Nub hides its own
/// extensions while Node answers. However that ends, the next lookup answers as it does
/// in a fresh process, and the extension table is the one the program had, with another
/// loader's handlers, the key order and every flag in place.
#[test]
fn a_lookup_leaves_the_loader_as_it_found_it() {
    let root = competing("sequence");
    for file in [
        "after.cts",
        "after.tsx",
        "both.ts",
        "both/index.js",
        "ts.ts",
    ] {
        module(&root, &format!("app/{file}"));
    }
    let dep = "app/node_modules/dep";
    write(
        &root,
        &format!("{dep}/package.json"),
        r#"{"name":"dep","main":"main.cjs"}"#,
    );
    for file in ["main.cjs", "sub.ts", "sub/index.js"] {
        module(&root, &format!("{dep}/{file}"));
    }
    write(
        &root,
        "app/tsconfig.json",
        r#"{"compilerOptions":{"paths":{"alias/*":["./node_modules/dep/*"]}}}"#,
    );
    // Another loader, registered before Nub, whose resolver runs inside Nub's.
    write(
        &root,
        "loader.cjs",
        r#"const Module = require("node:module"), inner = Module._resolveFilename;
Module._extensions[".vue"] = function vue() {};
Module._resolveFilename = function (request, parent, isMain, options) {
  const run = globalThis.inside;
  if (run && options && options.paths) { globalThis.inside = null; run(); }
  return inner.apply(this, arguments);
};"#,
    );
    let here = "{ paths: [__dirname] }";
    let lookups = [
        ("nothing", String::new()),
        (
            "a TypeScript file",
            format!(r#"resolve("./ts.ts", {here})"#),
        ),
        ("a miss", format!(r#"resolve("./gone", {here})"#)),
        ("a shared memo key", format!(r#"resolve("./both", {here})"#)),
        ("a shared package", format!(r#"resolve("dep/sub", {here})"#)),
        ("a dependency", r#"require("dep")"#.to_string()),
        ("its subpath", r#"resolve("dep/sub")"#.to_string()),
        ("an alias", r#"resolve("alias/sub")"#.to_string()),
        (
            "a throw inside",
            format!(
                r#"globalThis.inside = () => {{ throw new Error("inside"); }}; resolve("lib/sub", {here})"#
            ),
        ),
        (
            "a lookup inside",
            format!(
                r#"globalThis.inside = () => show("inside", after); resolve("lib/sub", {here})"#
            ),
        ),
        (
            "a throwing lookup inside",
            format!(
                r#"globalThis.inside = () => resolve("./gone", {here}); resolve("lib/sub", {here})"#
            ),
        ),
    ];
    let run = |runtime: &Runtime, lookup: &str| {
        let body = format!(
            r#"const after = () => resolve("./after");
Module._extensions[".late"] = function late() {{}};
const extensions = Module._extensions, memo = Module._pathCache, seen = new Map();
const table = () => Reflect.ownKeys(extensions).map((key) => {{
  const d = Object.getOwnPropertyDescriptor(extensions, key);
  if (!seen.has(d.value)) seen.set(d.value, seen.size);
  return [key, seen.get(d.value), d.enumerable, d.configurable, d.writable].join(" ");
}}).join("; ");
const before = table();
try {{ {lookup}; }} catch {{}}
show("table", () => table() === before ? "as it was" : before + " -> " + table());
show("objects", () => Module._extensions === extensions && Module._pathCache === memo ? "as they were" : "replaced");
show("after", after);
for (const q of ["./both", "./ts", "dep/sub", "dep", "lib/sub", "./gone"]) show(q, () => resolve(q));
"#
        );
        write(&root, "app/app.cjs", &format!("{PRELUDE}{body}"));
        let preload = format!("--require={}", root.join("loader.cjs").display());
        answers(runtime, &root, "app/app.cjs", &preload)
    };
    for runtime in [NUB].iter().chain(&LOADERS) {
        let fresh = run(runtime, "");
        assert_eq!(fresh["table"], "as it was");
        assert_eq!(fresh["objects"], "as they were");
        for (name, lookup) in &lookups {
            let mut found = run(runtime, lookup);
            if let Some(inside) = found.remove("inside") {
                assert_eq!(inside, fresh["after"], "{} inside", runtime.name);
            }
            assert_eq!(found, fresh, "{} after {name}", runtime.name);
        }
    }
}
