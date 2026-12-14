//! Nub reads Node options through one grammar on each side: the launcher's
//! `split_node_options`, `option_name`, `option_enabled` and `v8_flag` (Rust), and
//! runtime/node-options.cjs (every preload, the standalone loader and transform-core).
//! Both are checked against `node_options_vectors.json`; this test checks the
//! JavaScript one against those vectors, and the NODE_OPTIONS cases against Node's own
//! parser, so neither copy nor the cases can drift from Node.

use std::path::Path;
use std::process::Command;

/// Runs under the `node` on `PATH`. Node's parser is reachable with
/// `--expose-internals` from 26.11 on (CI's latest-26 leg); below that only the
/// JavaScript side is checked.
const SCRIPT: &str = r#"
const [grammarPath, vectorsPath] = process.argv.slice(1);
const grammar = require(grammarPath);
const vectors = require(vectorsPath);
let nodeParse = null;
try { nodeParse = require("internal/options").parseNodeOptionsEnvVar ?? null; } catch {}
const [major, minor] = process.versions.node.split(".").map(Number);
const failures = [];
if (!nodeParse && (major > 26 || (major === 26 && minor >= 11))) failures.push(`Node ${process.version} no longer exposes parseNodeOptionsEnvVar`);
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
for (const { arg, name } of vectors.names) {
  const ours = grammar.optionName(arg);
  if (ours !== name) failures.push(`optionName(${JSON.stringify(arg)}) = ${JSON.stringify(ours)}`);
}
for (const { args, name, on } of vectors.enabled) {
  const ours = grammar.optionEnabled(args, name, false);
  if (ours !== on) failures.push(`optionEnabled(${JSON.stringify(args)}, ${JSON.stringify(name)}) = ${ours}`);
}
for (const { arg, name, negated } of vectors.v8) {
  const ours = grammar.v8Flag(arg);
  if (!same(ours, name === null ? null : { name, negated })) failures.push(`v8Flag(${JSON.stringify(arg)}) = ${JSON.stringify(ours)}`);
}
for (const { input, tokens, error } of vectors.split) {
  const ours = grammar.splitNodeOptions(input);
  if (!same(ours, tokens)) failures.push(`splitNodeOptions(${JSON.stringify(input)}) = ${JSON.stringify(ours)}`);
  if (!nodeParse) continue;
  let theirs, thrown = null;
  try { theirs = nodeParse(input); } catch (e) { thrown = String(e.message); }
  if (error ? !(thrown && thrown.includes(error)) : !same(theirs, tokens)) {
    failures.push(`Node parses ${JSON.stringify(input)} as ${thrown ?? JSON.stringify(theirs)}`);
  }
}
const loaders = (args) => grammar.optionValues(args, grammar.LOADER_OPTIONS);
const checks = [
  [loaders(grammar.splitNodeOptions('--title "a --import b"')), []],
  [loaders(["--import=./a.mjs", "--experimental_loader", "./b.mjs", "--loader=c"]), ["./a.mjs", "./b.mjs", "c"]],
  [grammar.optionValues(["-r", "./a.cjs", "--require=b"], new Set(["--require", "-r"])), ["./a.cjs", "b"]],
];
for (const [actual, expected] of checks) {
  if (!same(actual, expected)) failures.push(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
}
process.stdout.write(failures.join("\n"));
"#;

#[test]
fn the_runtime_reads_node_options_as_node_does() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let grammar = root.join("runtime/node-options.cjs");
    let vectors = root.join("crates/nub-core/src/node/node_options_vectors.json");
    let out = Command::new("node")
        .args(["--expose-internals", "--no-warnings", "-e", SCRIPT])
        .arg(&grammar)
        .arg(&vectors)
        .env_remove("NODE_OPTIONS")
        .output()
        .expect("node runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let failures = String::from_utf8_lossy(&out.stdout);
    assert!(failures.is_empty(), "{failures}");
}
