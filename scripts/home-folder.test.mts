// On Windows `HOME`, `USERPROFILE` and the account's own folder can be three places, and
// each program has its own order for them. crates/nub-home has a name for each question
// (as `home` from nub-core and aube-util), and this fails on a lookup anywhere else: one
// that picks an order by itself reads a file that the rest of Nub, or the tool the file
// belongs to, doesn't write.
//
// Run: node --test scripts/home-folder.test.mts
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("..", import.meta.url));

// `file: line` of what names the variable and looks nothing up.
const ALLOWED: Record<string, string> = {
  'crates/nub-launcher/src/cache.rs: label: "HOME",': "what an error calls the folder",
  'vendor/aube/crates/aube-scripts/src/jail_env.rs: "HOME",': "a variable that the jail sets itself",
  'vendor/aube/crates/aube-scripts/src/jail_env.rs: "HOMEDRIVE",': "a variable that a jailed script gets",
  'vendor/aube/crates/aube-scripts/src/jail_env.rs: "HOMEPATH",': "a variable that a jailed script gets",
  'vendor/aube/crates/aube-scripts/src/jail_env.rs: "USERPROFILE",': "a variable that a jailed script gets",
};

const LOOKUP = /"(?:HOME|USERPROFILE|HOMEDRIVE|HOMEPATH)"|\bhome_dir\b/;
// Sets the variable for a program that Nub starts.
const SETS = /\.env\("\w+", /;
// rustfmt closes a module at the indent it opened it at.
const TESTS = /^( *)#\[cfg\((?:all\()?test\b.*\n(?: *#\[.*\n)*\1(?:pub(?:\(\w+\))? )?mod \w+ \{\n[\s\S]*?^\1\}$/gm;

function scan(file: string, source: string): { key: string; at: string }[] {
  const code = source.replaceAll("\r\n", "\n").replace(TESTS, (tests) => tests.replace(/.+/g, ""));
  return code.split("\n").flatMap((line, index) => {
    const text = line.replace(/\/\/.*/, "").trim();
    return LOOKUP.test(text) && !SETS.test(text) ? [{ key: `${file}: ${text}`, at: `${file}:${index + 1}: ${text}` }] : [];
  });
}

function sources(root: string): string[] {
  return readdirSync(join(repo, root), { withFileTypes: true }).flatMap((entry) => {
    const path = `${root}/${entry.name}`;
    if (entry.isDirectory()) return /^(?:target|node_modules|tests?|benches|examples)$/.test(entry.name) ? [] : sources(path);
    return entry.name.endsWith(".rs") && !/(?:^|_)tests?\.rs$/.test(entry.name) ? [path] : [];
  });
}

const files = [...sources("crates"), ...sources("vendor/aube/crates")].filter((file) => !file.startsWith("crates/nub-home/"));
const found = files.flatMap((file) => scan(file, readFileSync(join(repo, file), "utf8")));

void test("the scan sees the ways to look a home folder up (instrument check)", () => {
  for (const line of [
    `let home = std::env::var_os("HOME");`,
    `let home = non_empty_var("USERPROFILE")?;`,
    `let home = dirs_next::home_dir();`,
    `use std::env::home_dir;`,
    `const HOME: &str = "HOME";`,
  ]) assert.equal(scan("x.rs", `fn f() {\n    ${line}\n}\n`).length, 1, line);
  for (const line of [
    `let home = home::user_home(); // not home_dir()`,
    `command.env("HOME", "/dev/null");`,
    `bail!("HOME is not set");`,
  ]) assert.equal(scan("x.rs", `fn f() {\n    ${line}\n}\n`).length, 0, line);

  const lookup = `    std::env::var("HOME");\n`;
  const module = `#[cfg(test)]\nmod tests {\n    fn f() {\n${lookup}    }\n}\n`;
  assert.deepEqual(scan("x.rs", `${module}fn g() {\n${lookup}}\n`).map(({ at }) => at), [`x.rs:8: std::env::var("HOME");`]);

  assert.ok(files.length > 400, `expected the Rust tree, found ${files.length} files`);
});

void test("every home folder is looked up through nub-home", () => {
  assert.deepEqual(
    found.filter(({ key }) => !(key in ALLOWED)).map(({ at }) => at),
    [],
    "ask the function in crates/nub-home that names your question (`home` in nub_core or aube_util). If the line looks " +
      "nothing up, add it to ALLOWED with the reason",
  );
});

void test("every allowlist entry is still needed", () => {
  const keys = new Set(found.map(({ key }) => key));
  for (const [key, reason] of Object.entries(ALLOWED)) {
    assert.ok(reason.length > 0, `${key}: give a reason`);
    assert.ok(keys.has(key), `${key} no longer needs its ALLOWED entry; remove it`);
  }
});
