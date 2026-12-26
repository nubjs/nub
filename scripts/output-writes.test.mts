// A process that shares nub's output can switch it to non-blocking, and Node does. A write
// that finds no room then fails: std's `println!` panics, and where the error is ignored the
// text is lost. crates/nub-output waits for the reader instead. This finds what goes past it:
// a direct use of std's or tokio's two streams, a `main` that returns its error for std to
// print, and a crate that prints with std's macros.
//
// Run: node --test scripts/output-writes.test.mts
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import test from "node:test";
import { functions, read, rustSources, shipped } from "./lib/rust-source.mts";

// `file: function` of the places that write by themselves, and why each is right.
const ALLOWED: Record<string, string> = {
  "crates/nub-given-files/src/windows.rs: start_with": "hands the two streams to a program, and writes nothing",
  "vendor/aube/crates/aube/src/commands/config/tui.rs: run": "a full-screen editor on a terminal, which Node opens anew instead of switching",
};

// Programs of their own that print a line or two, and what only the repository runs.
const NOT_NUB = /^crates\/nub-(?:alias|launcher|output|phantom)\/|\/build\.rs$|\/src\/bin\/|^vendor\/aube\/crates\/aube\/src\/main\.rs$/;

// Asking what a stream is writes nothing.
const STREAM = /\bfn main\(\)\s*->|(?<!is_terminal\(&(?:std::)?)\b(?:tokio::)?io::std(?:out|err)\(\)(?!\s*\.\s*(?:is_terminal|as_(?:raw_)?(?:fd|handle))\b)/g;
const PRINT = /(?<!::)\be?print(?:ln)?!/;
const REPLACED = /macro_use\)?\]\s*extern crate nub_output;/;

const code = (source: string) => shipped(source, () => false);

function writes(file: string, source: string): { key: string; at: string }[] {
  const text = code(source);
  const all = functions(text);
  return [...text.matchAll(STREAM)].map((m) => ({
    key: `${file}: ${all.findLast(({ open, end }) => open < m.index && m.index < end)?.name ?? ""}`,
    at: `${file}:${text.slice(0, m.index).split("\n").length}: ${m[0]}`,
  }));
}

const files = rustSources().filter((file) => !NOT_NUB.test(file));
const found = files.flatMap((file) => writes(file, read(file)));

void test("the scan sees a write that goes past nub-output (instrument check)", () => {
  for (const body of ["std::io::stdout().flush().ok();", "let mut e = io::stderr().lock();", "let o = tokio::io::stdout();", "show(&mut std::io::stdout());"]) {
    assert.equal(writes("x.rs", `fn f() { ${body} }`).length, 1, body);
  }
  assert.equal(writes("x.rs", "fn main() -> Result<()> { run() }").length, 1);
  for (const body of ["std::io::stderr().is_terminal()", "IsTerminal::is_terminal(&std::io::stdout())", "nub_output::stdout().flush().ok();", "// std::io::stdout()"]) {
    assert.equal(writes("x.rs", `fn f() { ${body}\n }`).length, 0, body);
  }
  assert.ok(PRINT.test('eprintln!("a")') && !PRINT.test('nub_output::eprintln!("a")'));
  assert.ok(files.length > 400, `expected the Rust tree, found ${files.length} files`);
});

void test("nothing writes to nub's output past nub-output", () => {
  assert.deepEqual(
    found.filter(({ key }) => !(key in ALLOWED)).map(({ at }) => at),
    [],
    "use nub_output::stdout() or nub_output::stderr(). If neither fits, add the function to ALLOWED with the reason",
  );
});

void test("each crate that prints does it with nub-output's macros", () => {
  const crates = new Set(files.filter((file) => PRINT.test(code(read(file)))).map((file) => file.slice(0, file.indexOf("/src/"))));
  assert.ok(crates.size >= 4, `expected the crates that print, found ${[...crates].join(", ")}`);
  const missing = [...crates].filter((name) => !["lib.rs", "main.rs"].some((root) => existsSync(`${name}/src/${root}`) && REPLACED.test(read(`${name}/src/${root}`))));
  assert.deepEqual(missing, [], "add `#[cfg_attr(not(test), macro_use)] extern crate nub_output;` to the crate's root");
});

void test("every allowlist entry is still needed", () => {
  const keys = new Set(found.map(({ key }) => key));
  for (const key of Object.keys(ALLOWED)) assert.ok(keys.has(key), `${key} no longer needs its ALLOWED entry; remove it`);
});
