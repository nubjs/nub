//! Nub reads its process's Node options through one grammar on each side: the
//! launcher's `split_node_options` (Rust) and runtime/node-options.cjs (every preload,
//! the standalone loader and transform-core). Both are checked against
//! `node_options_vectors.json`; this test also checks the JavaScript one against those
//! vectors, and the vectors against Node's own NODE_OPTIONS parser, so neither copy
//! nor the cases can drift from Node.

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
for (const { input, tokens, error } of vectors) {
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
  [grammar.optionEnabled(["--preserve-symlinks", "--no-preserve-symlinks"], "preserve-symlinks", false), false],
  [grammar.optionEnabled(["--preserve_symlinks_main=1"], "preserve-symlinks-main", false), true],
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
