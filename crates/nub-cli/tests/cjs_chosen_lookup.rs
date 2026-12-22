//! A CommonJS caller that chooses where Node looks, with a `require.resolve` `paths`
//! option or an edited `module.paths`, gets Node's answer wherever Node has one. Nub
//! adds its own only after Node finds nothing. Where Nub registers extensions in
//! `Module._extensions` (Nodes without `module.registerHooks`), that can't hold, and it
//! looks from the importer first, as it did before it looked in those directories at
//! all, and a TypeScript entry's own `require` can be Node's ES module translator's,
//! whose `resolve` takes no options, so only `createRequire` is checked there. Every
//! answer expected here is plain Node's or that older Nub's. Unix-only: the fixtures
//! use symlinks.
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

/// What the Node these tests run on prints for `expr`.
fn node_prints(expr: &str) -> String {
    let out = Command::new("node")
        .args(["-p", expr])
        .env_remove("NODE_OPTIONS")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Whether the Node these tests run on has `module.registerHooks`.
fn has_register_hooks() -> bool {
    node_prints("typeof require('node:module').registerHooks") == "function"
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
        let mut found = answers(&runtime, &root, "app.cts", "--preserve-symlinks");
        let mut expected = expected.clone();
        if runtime.name == "nub" && !has_register_hooks() {
            found.remove("require.resolve");
            expected.remove("require.resolve");
        }
        assert_eq!(found, expected, "{}", runtime.name);
    }
}

const KINDS: [&str; 4] = ["link-same", "link-none", "plain-same", "plain-none"];

/// Every root kind, with and without a file named like the caller, for `./`, `../` and
/// the TypeScript swap, from each caller extension, with symlinks preserved and not.
/// `inswap.js` and `upswap.js` exist only as `.ts`, so Node errors, and a TypeScript
/// caller gets the source beside where Node finds `in.js` and `up.js` if Nub looks there.
#[test]
fn relative_requests_stand_in_the_root_whatever_the_root_contains() {
    let in_roots = has_register_hooks();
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
            let mut asked = node.clone();
            if ext != "cjs" && !in_roots {
                asked.retain(|k, _| k.starts_with("createRequire"));
            }
            assert_matches_node(&asked, &nub, &format!("nub {context}"));
            for (key, _) in asked.iter().filter(|(_, a)| !is_path(a)) {
                let expected = if ext == "cjs" || !in_roots {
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
/// resolving ahead of Node would answer from `one`. `bad` has a missing `main`, which
/// ends Node's lookup in `one`.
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
    write(&root, "roots/one/bad/package.json", r#"{"main":"./entry"}"#);
    module(&root, "roots/one/bad/entry.ts");
    module(&root, "roots/two/bad/index.js");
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
    if !has_register_hooks() {
        return;
    }
    let root = competing("competing");
    let app = format!(
        r#"{PRELUDE}const one = at("roots/one"), two = at("roots/two");
for (const q of ["./y.js", "./y", "./d", "./bad", "lib/sub", "lib"]) show(q, () => resolve(q, {{ paths: [one, two] }}));
show(".", () => resolve(".", {{ paths: [path.join(one, "d"), path.join(two, "d")] }}));
show("./both", () => resolve("./both", {{ paths: [one] }}));
show("g/sub with paths", () => resolve("g/sub", {{ paths: [one] }}));
show("self", () => Module.createRequire(at("selfy/index.cts")).resolve("selfy/sub", {{ paths: [one] }}));
module.paths.unshift(at("roots/one/node_modules"), at("roots/two/node_modules"));
show("module.paths", () => require.resolve("lib/sub"));
show("module.paths, by name", () => require.resolve("lib"));
show("g/sub", () => Module.createRequire(__filename).resolve("g/sub"));
"#
    );
    for ext in ["cjs", "cts", "ts"] {
        let entry = format!("app/app.{ext}");
        write(&root, &entry, &app);
        let node = answers(&NODE, &root, &entry, "");
        assert_eq!(node["./bad"], "MODULE_NOT_FOUND");
        assert_eq!(node.values().filter(|a| is_path(a)).count(), 12, "{node:?}");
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
    if !has_register_hooks() {
        return;
    }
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

/// A lookup rooted in the package an alias names searches that package's own
/// `node_modules` first, where a second copy sits. Answering the alias first doesn't
/// change that.
#[test]
fn an_alias_to_a_package_does_not_answer_a_later_lookup_rooted_in_it() {
    let root = fixture("alias-nested");
    for pkg in [
        "app/node_modules/exp",
        "app/node_modules/exp/node_modules/exp",
    ] {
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
    let run = |runtime: &Runtime, first: &str| {
        write(
            &root,
            "app/app.cjs",
            &format!(
                r#"{PRELUDE}{first}
show("in exp", () => resolve("exp/f", {{ paths: [at("app/node_modules/exp")] }}));"#
            ),
        );
        answers(runtime, &root, "app/app.cjs", "")
    };
    let nested = "app/node_modules/exp/node_modules/exp/f.js";
    assert_eq!(run(&NODE, "")["in exp"], nested);
    let mut runtimes = vec![&NUB, &LOADERS[0]];
    // Without `require(esm)`, `node --require` arms only the ES module hooks.
    if node_prints("process.features.require_module") == "true" {
        runtimes.push(&LOADERS[1]);
    }
    for runtime in runtimes {
        assert_eq!(run(runtime, "")["in exp"], nested, "{}", runtime.name);
        let found = run(runtime, r#"show("alias", () => resolve("alias/f"));"#);
        let context = format!("{} after the alias", runtime.name);
        assert_eq!(found["alias"], "app/node_modules/exp/f.js", "{context}");
        assert_eq!(found["in exp"], nested, "{context}");
    }
}

/// What a chosen lookup finds, or throws, is not left behind for the ones after it. With
/// `module.registerHooks` every answer after it is plain Node's. Without, Nub's loader
/// answers as it did before it looked in `paths`: `.tsx` ahead of `.cts`, and its own
/// extensions ahead of a directory. (`nub` there loads a polyfill through the loader
/// first, when one is installed, which puts `.cts` first.)
#[test]
fn a_chosen_lookup_does_not_change_the_ones_after_it() {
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
    let run = |runtime: &Runtime, chosen: &str| {
        write(
            &root,
            "app/app.cjs",
            &format!(
                r#"{PRELUDE}const one = at("roots/one"), two = at("roots/two"), here = __dirname;
try {{ {chosen}; }} catch {{}}
for (const q of ["./after", "./both", "./ts", "./gone", "lib/sub", "g/sub"]) show(q, () => resolve(q));
show("./y in two", () => Module.createRequire(path.join(two, "x.cjs")).resolve("./y"));
show("lib/sub in two", () => Module.createRequire(path.join(two, "x.cjs")).resolve("lib/sub"));
"#
            ),
        );
        answers(runtime, &root, "app/app.cjs", "")
    };
    let mut runtimes = vec![&LOADERS[0]];
    let expected = if has_register_hooks() {
        runtimes.extend([&NUB, &LOADERS[1]]);
        run(&NODE, "")
    } else {
        Answers::from(
            [
                ("./after", "app/after.tsx"),
                ("./both", "app/both.ts"),
                ("./ts", "app/ts.ts"),
                ("./gone", "MODULE_NOT_FOUND"),
                ("lib/sub", "MODULE_NOT_FOUND"),
                ("g/sub", "packages/g-one/sub.ts"),
                ("./y in two", "roots/two/y.js"),
                ("lib/sub in two", "packages/lib-two/sub.js"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        )
    };
    for runtime in runtimes {
        for chosen in [
            "",
            r#"resolve("./ts.ts", { paths: [here] })"#,
            r#"resolve("./after", { paths: [here] })"#,
            r#"resolve("./both", { paths: [here] })"#,
            r#"resolve("./gone", { paths: [here] })"#,
            r#"resolve("./bad", { paths: [one, two] })"#,
            r#"resolve("./y", { paths: [one, two] })"#,
            r#"resolve("./y", { paths: [two] })"#,
            r#"resolve("lib/sub", { paths: [one, two] })"#,
            r#"resolve("lib/tsonly", { paths: [two, one] })"#,
            r#"resolve("g/sub", { paths: [one] })"#,
            r#"module.paths.unshift(path.join(one, "node_modules")); require.resolve("lib/sub")"#,
        ] {
            let found = run(runtime, chosen);
            assert_eq!(found, expected, "{} after {chosen:?}", runtime.name);
        }
    }
}

/// The runner's `/esm` entry hooks modules and leaves `Module._resolveFilename` alone, so
/// nothing but the hook can answer a `require()` there.
#[test]
fn the_hook_answers_a_require_where_no_resolver_patch_is_installed() {
    let root = fixture("esm-entry");
    module(&root, "a/x.js");
    write(
        &root,
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"alias/*":["./a/*"]}}}"#,
    );
    write(
        &root,
        "app.cjs",
        &format!(r#"{PRELUDE}show("alias", () => require("alias/x").id);"#),
    );
    let esm = Runtime {
        name: "node --import, the /esm entry",
        program: "node",
        preload: Some("--import=loader-esm.mjs"),
    };
    let expected = if has_register_hooks() {
        "a/x.js"
    } else {
        "MODULE_NOT_FOUND"
    };
    assert_eq!(answers(&esm, &root, "app.cjs", "")["alias"], expected);
}
