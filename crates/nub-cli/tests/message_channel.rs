//! A program behind nub has the files nub was given besides its stdio, such as the message
//! channel of Node's `fork`.
//!
//! On Unix a program has them by itself. On Windows nub starts it in a way of its own then
//! (`nub-given-files`), so what else the program sees is compared as well, with files and
//! without.

mod scratch;

use std::env::consts::EXE_SUFFIX;

/// Starts every way twice. `node` is the way that shows what is right.
const PARENT: &str = r#"
const { spawn } = require("node:child_process");
const { deepStrictEqual } = require("node:assert");
const ARGS = ["a b", "", 'q"x', "back\\", "back slash\\", "\u00e9", "--flag=1", "%PATH%", "$HOME", "*"];
const GREETING = 'a=b "\u00e9"';

const run = ([program, ...args], cwd, given, stays) => new Promise((resolve) => {
  const child = spawn(program, [...args, ...ARGS], {
    cwd,
    stdio: ["pipe", "pipe", "inherit", ...(given ? ["ipc", "pipe"] : [])],
    env: { ...process.env, GREETING, STAYS: stays ? "1" : "" },
  });
  const seen = {};
  let out = "";
  child.stdout.on("data", (data) => (out += data));
  if (given) {
    child.on("message", (message) => (seen.message = message));
    child.stdio[4].on("data", (data) => (seen.pipe = `${data}`));
    child.send({ hello: "\u00e9" }, () => {});
  }
  if (stays) child.on("disconnect", () => child.stdin.end());
  else child.stdin.end();
  child.on("close", (code) => {
    const saw = out.split("\n").find((line) => line.startsWith("SAW "));
    resolve({ code, saw: saw && JSON.parse(saw.slice(4)), ...seen });
  });
});

(async () => {
  const ways = Object.entries(JSON.parse(process.argv[2]));
  const saw = { args: ARGS, dir: process.cwd(), greeting: GREETING };
  const files = { message: { got: { hello: "\u00e9" } }, pipe: "written" };
  await Promise.all(ways.map(async ([name, way]) => {
    // A script runs in the folder of its package, wherever nub is.
    const cwd = name.startsWith("nub run") ? "below" : ".";
    deepStrictEqual(await run(way, cwd, false), { code: 7, saw }, `${name}, nothing given`);
    deepStrictEqual(await run(way, cwd, true), { code: 7, saw, ...files }, `${name}, files given`);
    // Nub makes room for what a shim starts, so the parent learns at once that the program
    // closed the channel. `stays` lets it end only then.
    if (name.startsWith("node")) {
      deepStrictEqual(await run(way, cwd, true, true), { code: 7, saw, ...files }, `${name}, stays`);
    }
  }));
})();
"#;

const CHILD: &str = r#"#!/usr/bin/env node
const { GREETING, STAYS } = process.env;
const saw = { args: process.argv.slice(2), dir: process.cwd(), greeting: GREETING };
console.log(`SAW ${JSON.stringify(saw)}`);
process.exitCode = 7;
if (process.channel) {
  if (STAYS) process.stdin.resume();
  setTimeout(() => process.exit(1), 30000).unref();
  process.once("message", (got) => {
    require("node:fs").writeSync(4, "written");
    process.send({ got }, () => process.disconnect());
  });
}
"#;

#[test]
fn a_program_has_the_message_channel_and_the_pipe_that_nub_was_given() {
    let dir = scratch::dir().join("app");
    let write = |file: &str, text: &str| {
        let file = dir.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    write("parent.js", PARENT);
    write("child.js", CHILD);
    write("below/empty", "");
    write("tool/cli.js", CHILD);
    write(
        "tool/package.json",
        r#"{"name":"tool","version":"1.0.0","bin":{"tool":"cli.js"}}"#,
    );
    write(
        "package.json",
        r#"{"name":"app","dependencies":{"tool":"file:./tool"},
            "scripts":{"child":"node child.js","tool":"tool"}}"#,
    );
    for args in [&["install"][..], &["node", "shim", "--no-modify-path"]] {
        let out = scratch::nub()
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    let nub = scratch::nub_binary();
    let shim = scratch::home().join(format!(".local/share/nub/node-shim/node{EXE_SUFFIX}"));
    let mut ways = serde_json::json!({
        "node": ["node", "child.js"],
        "node shim": [shim, "child.js"],
        "nub <file>": [&nub, "child.js"],
        "nub run": [&nub, "run", "child"],
        "nub run, a tool": [&nub, "run", "tool"],
        "nub exec": [&nub, "exec", "tool"],
        "nub dlx": [&nub, "dlx", "tool"],
        "nubx": [&nub, "x", "tool"],
    });
    if cfg!(windows) {
        // As in the release zip, the alias finds `nub.exe` beside it.
        let release = scratch::dir().join("release");
        std::fs::create_dir_all(&release).unwrap();
        nub_core::test_support::copy_executable(&nub, &release.join("nub.exe"));
        let nubx = release.join("nubx.exe");
        let alias = concat!(env!("CARGO_MANIFEST_DIR"), "/../nub-alias/src/main.rs");
        let built = scratch::command("rustc")
            .args(["--edition", "2024", "-o"])
            .arg(&nubx)
            .arg(alias)
            .status()
            .expect("run rustc");
        assert!(built.success(), "the alias did not compile");
        ways["nubx.exe"] = serde_json::json!([nubx, "tool"]);
    }

    let parent = scratch::command("node")
        .args(["parent.js", &ways.to_string()])
        .current_dir(&dir)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&parent.stderr);
    assert!(parent.status.success(), "{said}");
}
