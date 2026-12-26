// Windows' `cmd` reads its command line with rules of its own: a `&` starts a second
// command, `%NAME%` is replaced inside quotes too, and `\"` is no escape. Rust and Node
// quote an argument for other programs, so a URL or a version that reaches `cmd` as one is
// cut, or run. `cmd` also takes a program from the current folder before the ones on `PATH`.
//
// Rust's `Command` starts a `.cmd` file by its path with the quoting `cmd` expects, and
// `aube_scripts::append_cmd_body` hands `cmd` a line as it is written. This finds every
// other start of `cmd` in what ships: by its name, by `/c` or `/k`, or by a raw command line.
//
// Run: node --test scripts/cmd-starts.test.mts
import assert from "node:assert/strict";
import test from "node:test";
import { functions, read, rustSources, shipped, sources } from "./lib/rust-source.mts";

// `file: function` of the places that start `cmd` themselves, and why each is right.
const ALLOWED: Record<string, string> = {
  "crates/nub-core/src/node/discovery.rs: run_node_executable_command": "runs the user's own `$(…)`, with nothing added to it, and with their AutoRun",
  "crates/nub-core/src/node/spawn.rs: cmd_shim_for": "for a `.cmd` file that a program in front of it starts, which does the quoting",
  "runtime/nubr.mjs: shellSpawn": "the standalone runner's own `append_cmd_body`; nubr-escape.mjs escapes what is added to a script",
  "vendor/aube/crates/aube-scripts/src/lib.rs: append_cmd_body": "the shared one",
  "vendor/aube/crates/aube-scripts/src/lib.rs: shell_args": "the shared one",
};

const NAME = '"cmd(?:\\.exe)?"';
const SWITCH = '"(?:[^"]*\\s)?/[ck](?=[\\s"])';

interface Found {
  key: string;
  at: string;
}

const line = (source: string, index: number) => source.slice(0, index).split("\n").length;

function scan(file: string, source: string): Found[] {
  const code = shipped(source, (text) => new RegExp(`${NAME}|${SWITCH}`, "i").test(text));
  const all = functions(code);
  // `"cmd"` by itself is often a file extension.
  return [...code.matchAll(new RegExp(`\\braw_arg\\(|\\bnew\\(\\s*${NAME}|${SWITCH}`, "gi"))].map((m) => ({
    key: `${file}: ${all.findLast(({ open, end }) => open < m.index && m.index < end)?.name ?? ""}`,
    at: `${file}:${line(code, m.index)}: ${m[0]}`,
  }));
}

/** The same for the JavaScript that ships, where a `shell` option and `exec` are a line for `cmd` too. */
function scanScript(file: string, source: string): Found[] {
  const code = source.replace(/^[ \t]*\/\/.*$/gm, "");
  // `.exec(` is a regular expression's too, so it counts on what the file calls the module.
  const names = [...code.matchAll(/(?:import\s+(?:\*\s*as\s+)?|\b(?:const|let|var)\s+)(\w+)\s*(?:from|=)[^;\n]*["'](?:node:)?child_process["']/g)].map((m) => `\\b${m[1]}`);
  const exec = new RegExp(`(?:${[...names, `child_process["']\\)`].join("|")})\\.exec\\(`, "g");
  // A line that is one string has nothing in it from outside.
  return [...code.matchAll(exec), ...code.matchAll(/\bwindowsVerbatimArguments\b|\bshell:(?!\s*false)|(?<![.\w])exec\(|\bexecSync\((?!\s*(?:"[^"]*"|'[^']*')\s*[,)])|["'`](?:[^"'`\n]*\s)?\/[ck](?=[\s"'`])/gi)].map((m) => {
    const owner = [...code.slice(0, m.index).matchAll(/^(?:export )?(?:async )?function (\w+)|^(?:export )?const (\w+) = (?:async )?\(/gm)].at(-1);
    return { key: `${file}: ${owner?.[1] ?? owner?.[2] ?? ""}`, at: `${file}:${line(code, m.index)}: ${m[0]}` };
  });
}

const rust = rustSources();
const scripts = [...sources("runtime", /\.[mc]?js$/), ...sources("npm", /\.[mc]?js$/)];
const found = [...rust.flatMap((file) => scan(file, read(file))), ...scripts.flatMap((file) => scanScript(file, read(file)))];

void test("the scan sees the ways to start cmd (instrument check)", () => {
  const caught = (body: string) => scan("x.rs", `fn f() { ${body} }`).length > 0;
  for (const body of [
    `Command::new("cmd").args(["/c", "start", "", url]);`,
    `let mut c = std::process::Command::new("cmd.exe");`,
    `let front = ["cmd", "/C"];`,
    `Command::new(std::env::var_os("ComSpec")?).arg(format!("/d /s /c {line}"));`,
    `command.raw_arg(line);`,
  ]) assert.ok(caught(body), body);
  for (const body of [
    `Command::new(npm).args(["install", "-g"]);`,
    `matches!(extension, "cmd" | "bat")`,
    `// Command::new("cmd")\n let dir = root.join("/c/dep");`,
  ]) assert.ok(!caught(body), body);
  assert.equal(scan("x.rs", `#[cfg(test)]\nmod tests { fn f() { Command::new("cmd"); } }`).length, 0);
  assert.equal(scan("x.rs", `fn outer() { fn inner() { Command::new("cmd"); } }`)[0]!.key, "x.rs: inner");

  for (const body of [`spawn(shell, ["/d", "/s", "/c", line]);`, `spawn(line, { shell: true });`, "execSync(`npm view ${name}`);", `exec(line);`,
    `import * as cp from "node:child_process";\ncp.exec(line);`, `const childProcess = require("child_process");\nchildProcess.exec(line);`, `require("node:child_process").exec(line);`]) {
    assert.equal(scanScript("x.mjs", body).length, 1, body);
  }
  for (const body of [`execSync("ldd --version 2>&1", {});`, `const m = PATTERN.exec(text);`, `import { spawn } from "node:child_process";\nPATTERN.exec(text);`, `spawn(node, args, { shell: false });`]) {
    assert.equal(scanScript("x.mjs", body).length, 0, body);
  }

  assert.ok(rust.length > 400, `expected the Rust tree, found ${rust.length} files`);
  assert.ok(scripts.length > 20, `expected the runtime and the npm packages, found ${scripts.length} files`);
});

void test("nothing else starts cmd by itself", () => {
  assert.deepEqual(
    found.filter(({ key }) => !(key in ALLOWED)).map(({ at }) => at),
    [],
    "start a program by its path with Command::new, a `.cmd` too (nub_core::find_on_path looks one up), and run a line for " +
      "`cmd` with aube_scripts::shell_args and append_cmd_body. If neither fits, add the function to ALLOWED with the reason",
  );
});

void test("every allowlist entry is still needed", () => {
  const keys = new Set(found.map(({ key }) => key));
  for (const [key, reason] of Object.entries(ALLOWED)) {
    assert.ok(reason.length > 0, `${key}: give a reason`);
    assert.ok(keys.has(key), `${key} no longer needs its ALLOWED entry; remove it`);
  }
});
