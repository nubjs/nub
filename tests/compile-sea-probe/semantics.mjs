// Behaviour a compiled artifact owes the same file run through nub, checked by
// comparing the two rather than by asserting a number this script decided.
//
// Every case here was a real divergence at some point in this shape's history, and
// each is silent: the artifact runs, prints what you expect, and exits with the
// wrong status — or quietly loses a global.
//
// usage: node semantics.mjs --nub <path> [--out-dir <dir>] [--modern-node-only 1]
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const args = new Map();
for (let i = 2; i < process.argv.length; i += 2) args.set(process.argv[i].replace(/^--/, ""), process.argv[i + 1]);
const nub = resolve(args.get("nub"));
const outDir = args.get("out-dir") ? resolve(args.get("out-dir")) : mkdtempSync(join(tmpdir(), "nub-sea-semantics-"));
mkdirSync(outDir, { recursive: true });

let failed = 0;
const fail = (msg) => { console.error(`FAIL: ${msg}`); failed += 1; };

const CASES = [
  {
    name: "unsettled top-level await",
    // Node exits 13 for an entry whose evaluation never settles. A loader that
    // starts the entry and does not observe the promise exits 0 instead.
    source: 'console.log("before"); await new Promise(() => {}); console.log("never");',
    node: "26.7.0",
    // Asserted on BOTH sides, because the exit code alone passed while the
    // artifact said nothing at all: the diagnostic was emitted from an `exit`
    // listener, where `process.emitWarning` composes the warning and then never
    // gets a turn to write it. A substring rather than the whole line — Node
    // prints the stalled module's own position and a source excerpt, and a
    // compiled artifact can only name the chunk.
    stderrIncludes: "Detected unsettled top-level await",
  },
  {
    name: "throwing entry",
    source: 'throw new Error("boom");',
    node: "26.7.0",
    stderrIncludes: "Error: boom",
  },
  {
    name: "throwing entry under --unhandled-rejections=warn",
    // A failed ESM ENTRY is an uncaught exception in Node, not an unhandled
    // rejection, so this mode must not turn a failure into a clean exit.
    source: 'throw new Error("boom");',
    node: "26.7.0",
    env: { NODE_OPTIONS: "--unhandled-rejections=warn" },
    stderrIncludes: "Error: boom",
  },
  {
    name: "unsettled top-level await under --no-warnings",
    // The diagnostic goes through `process.emitWarning` rather than a write to
    // stderr, so the flags that govern a warning still govern this one. Node's
    // own copy is a raw write gated on the same option, which is what makes the
    // two agree here.
    source: 'console.log("before"); await new Promise(() => {}); console.log("never");',
    node: "26.7.0",
    env: { NODE_OPTIONS: "--no-warnings" },
    stderrExcludes: "Detected unsettled top-level await",
  },
  {
    name: "unsettled top-level await under both warning controls",
    // The two spellings are not the same switch. `--no-warnings` is the parsed
    // option Node gates this diagnostic on; `NODE_NO_WARNINGS=1` only removes
    // Node's `warning` listener and leaves the diagnostic printing. Setting both
    // is what separates reading the option from reading anything downstream of
    // it — a listener-count proxy calls this one enabled, and Node does not.
    source: 'console.log("before"); await new Promise(() => {}); console.log("never");',
    node: "26.7.0",
    env: { NODE_OPTIONS: "--no-warnings", NODE_NO_WARNINGS: "1" },
    stderrExcludes: "Detected unsettled top-level await",
  },
  {
    name: "an entry settled by the application's own beforeExit listener",
    // The counterpart to the two cases above, and the one that keeps the
    // diagnostic honest: an entry whose await is resolved from `beforeExit` is
    // not unsettled at all. The loader's own listener necessarily runs first, so
    // it has to let the application's turn happen before concluding anything.
    source: [
      "let resolve;",
      "const pending = new Promise((r) => { resolve = r; });",
      'process.once("beforeExit", resolve);',
      "await pending;",
      'console.log("settled");',
    ].join("\n"),
    node: "26.7.0",
    stderrExcludes: "Detected unsettled top-level await",
  },
  {
    name: "an entry settled on a later beforeExit cycle",
    // `beforeExit` runs again every time a listener schedules work, so a loader
    // that counts rounds is wrong at the next one. This case exists to fail any
    // bounded guard: the settling happens on cycle two.
    source: [
      "let resolve;",
      "const pending = new Promise((r) => { resolve = r; });",
      "let cycles = 0;",
      'process.on("beforeExit", () => {',
      "  cycles += 1;",
      "  if (cycles === 1) setImmediate(() => {});",
      "  else resolve();",
      "});",
      "await pending;",
      'console.log("settled-second");',
    ].join("\n"),
    node: "26.7.0",
    stderrExcludes: "Detected unsettled top-level await",
  },
  {
    name: "explicit process.exitCode",
    source: "process.exitCode = 7;",
    node: "26.7.0",
  },
  {
    name: "fork and cluster",
    // Node discards the module a fork names when the executable is itself a
    // single-executable, so a child told nothing else runs the application again.
    source: `
import cluster from "node:cluster";
import { fork } from "node:child_process";
import { pathToFileURL } from "node:url";
const answer = (child) => new Promise((resolve) => {
  child.once("message", resolve);
  child.once("exit", (code) => resolve({ exitedFirst: code }));
});
if (cluster.isPrimary) {
  console.log(await answer(fork("child.cjs", ["a", "b c"])));
  const url = new URL("child.cjs", pathToFileURL(process.cwd() + "/"));
  console.log(await answer(fork(url, { execArgv: ["--conditions=x y"], env: { ONLY: "1", PATH: process.env.PATH } })));
  console.log(await answer(fork("missing.cjs", { silent: true })));
  console.log(await answer(cluster.fork({ WORKER: "1" })));
} else {
  process.send({ id: cluster.worker.id, worker: process.env.WORKER }, () => process.disconnect());
}`,
    files: {
      "child.cjs": `
const { basename } = require("node:path");
process.send({
  file: basename(process.argv[1]),
  argv: process.argv.slice(2),
  main: require.main === module,
  conditions: process.execArgv.filter((flag) => flag.startsWith("--conditions")),
  inOptions: (process.env.NODE_OPTIONS ?? "").includes("--conditions"),
  only: process.env.ONLY,
}, () => process.disconnect());`,
    },
    node: "26.7.0",
  },
  {
    name: "localStorage with a run-time storage file",
    // The artifact's Web Storage decision is made when the blob is written, where
    // the user's NODE_OPTIONS does not exist yet. On a Node whose localStorage
    // throws without a storage file, supplying one at run time has to win.
    source: 'let s; try { s = typeof localStorage; } catch (e) { s = "throws"; } console.log("localStorage:", s);',
    node: "22.20.0",
    env: { NODE_OPTIONS: `--localstorage-file=${join(outDir, "store.db")}` },
    // Node 22 ships none of Temporal, URLPattern or Float16Array, so compiling
    // for it pulls the polyfill packages out of `runtime/node_modules` — which a
    // fresh checkout does not have. Skipped where the runtime is not staged.
    needsPolyfills: true,
  },
];

const cases = args.get("modern-node-only") ? CASES.filter((c) => !c.needsPolyfills) : CASES;

for (const [index, testCase] of cases.entries()) {
  const dir = join(outDir, `case-${index}`);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "package.json"), '{ "name": "case", "version": "1.0.0", "type": "module" }\n');
  writeFileSync(join(dir, ".node-version"), testCase.node);
  writeFileSync(join(dir, "app.mjs"), `${testCase.source}\n`);
  for (const [name, source] of Object.entries(testCase.files ?? {})) writeFileSync(join(dir, name), `${source}\n`);

  const env = { ...process.env, ...testCase.env };
  const control = spawnSync(nub, [join(dir, "app.mjs")], { encoding: "utf8", env, cwd: dir });
  const out = join(dir, "artifact");
  const built = spawnSync(nub, ["compile", join(dir, "app.mjs"), "--out", out], { encoding: "utf8", cwd: dir });
  if (built.status !== 0) {
    fail(`${testCase.name}: compile exited ${built.status}\n${built.stderr ?? ""}`);
    continue;
  }
  const ran = spawnSync(out, [], { encoding: "utf8", env, cwd: dir });

  const label = `${testCase.name}: exit ${ran.status} (nub gives ${control.status})`;
  if (ran.status !== control.status) fail(label);
  else console.log(`  ok — ${label}`);

  const wanted = (control.stdout ?? "").trim();
  const carried = (ran.stdout ?? "").trim();
  if (carried !== wanted) fail(`${testCase.name}: printed ${JSON.stringify(carried)}, nub printed ${JSON.stringify(wanted)}`);

  // Stderr is checked by marker rather than by equality: a diagnostic names the
  // position it was raised at, and a compiled artifact's positions are its
  // chunks'. Both sides are asserted, so a marker that stops appearing anywhere
  // fails the case instead of passing it.
  for (const [side, out] of [["nub", control.stderr], ["the artifact", ran.stderr]]) {
    const text = out ?? "";
    if (testCase.stderrIncludes && !text.includes(testCase.stderrIncludes)) {
      fail(`${testCase.name}: ${side} did not print ${JSON.stringify(testCase.stderrIncludes)} on stderr`);
    }
    if (testCase.stderrExcludes && text.includes(testCase.stderrExcludes)) {
      fail(`${testCase.name}: ${side} printed ${JSON.stringify(testCase.stderrExcludes)} on stderr, which should have been suppressed`);
    }
  }
}

if (failed > 0) process.exit(1);
console.log(`OK ${cases.length} semantics cases match nub`);
