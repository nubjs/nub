// Guards the host-safety rule for test harnesses. Anything under tests/ that
// fetches or runs third-party code (a package install, a dlx/exec runner, a clone,
// a download) must call the disposable-host gate from tests/lib/host-guard.sh or
// tests/lib/host-guard.mjs, so it refuses to run on a developer machine and runs
// only on GitHub Actions or the cloud builder. Once gated, it must also point the
// tools it starts at scratch user directories (sandbox_user_env / sandboxUserEnv),
// because a builder's HOME is still a real one; every gated file is held to that,
// whether or not a marker names the tool. A global install (`npm install -g`)
// is banned outright, because it writes the real global prefix on any host.
//
// The Rust integration tests (crates/*/tests) have a rule of their own: they start every
// program through crates/nub-cli/tests/scratch, which gives it a home, caches and a temp
// folder of the running test's own, and make their own folders in there too.
//
// The scan is textual and line-oriented on purpose: harnesses are shell scripts as
// often as Node files, and the incident behind this rule was one ungated line
// (`nub add -g`) in a script. Full-line comments are skipped, so prose about an
// install is not a marker; a trailing comment still counts, and the allowlist
// below absorbs the few files that match without fetching anything.
//
// Run: node --test scripts/host-guard-harnesses.test.mts
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { sandboxUserEnv } from "../tests/lib/host-guard.mjs";

const ROOT = fileURLToPath(new URL("..", import.meta.url));
const EXTENSIONS = /\.(sh|bash|mjs|mts|js|cjs|ps1)$/;
// Sourced by the vendored aube suites, outside tests/, and serve real packages.
const EXTRA = ["vendor/aube/test/registry/start.bash", "vendor/aube/benchmarks/hermetic.bash"];

const THIRD_PARTY: RegExp[] = [
  // Package managers installing or running packages.
  /\bnpm\s+(install|i|ci|add|exec|x)\b/,
  /\bnpm\s+(create|init)\s+[^-\s]/,
  /\bnpx\b/,
  /\bpnpm\s+(install|i|add|dlx|update|up)\b/,
  /\byarn\s+(install|add|dlx|up)\b/,
  /\bbun\s+(install|i|add|x)\b/,
  /\bbunx\b/,
  /["'](npm|pnpm|yarn|bun|npx|bunx|corepack)(\.cmd)?["']\s*,\s*\[\s*["'](install|i|ci|add|exec|dlx|x|create)["']/,
  // nub doing the same, spelled directly, through a $NUB variable, or as a spawn.
  /\bnubx\s/,
  /\bnub\s+(x|dlx|install|i|add|ci|update|upgrade)\b/,
  /\bnub\s+node\s+install\b/,
  /\$\{?NUB\w*\}?"?\s+(x|dlx|install|i|add|ci|update|upgrade|node\s+install)\b/,
  /\b(nub|NUB)\w*["']?\s*,\s*\[\s*["'](install|i|add|ci|x|dlx|update)["']/,
  /\[\s*(nub|NUB)\w*\s*,\s*["'](install|i|add|ci|x|dlx|update)["']/,
  // `<wrapper> install -g`: the incident's shape, whatever runs it.
  /\b(install|add|i)\s+(-g|--global)\b/,
  // Clones and downloads.
  /\bgit\s+(-C\s+\S+\s+)?(clone|fetch|pull)\b/,
  /["']git["']\s*,\s*\[[^\]]*["'](clone|fetch|pull)["']/,
  /\bcurl\s/,
  /\bwget\s/,
  /Invoke-WebRequest/,
  /Invoke-RestMethod/,
  /\birm\s/,
];

const GLOBAL_INSTALL: RegExp[] = [
  /\bnpm\s+(i|install|add)\b.*\s(-g|--global)\b/,
  /\b(pnpm|bun)\s+(add|install|i)\b.*\s(-g|--global)\b/,
  /\byarn\s+global\s+add\b/,
  /["'](install|i|add)["']\s*,\s*["'](-g|--global)["']/,
];

const COMMENT = /^\s*(#|\/\/|\*|\/\*|<#)/;
const GATE_CALL = /\b(require_disposable_host|disposable_host_or_explain|requireDisposableHost)\b/;
const GATE_LIB = /lib\/host-guard\.(sh|mjs)/;
// PowerShell has no shared library here; its inline check carries this marker.
const PS1_GATE = "host-guard:require-disposable-host";
const SANDBOX_CALL = /\b(sandbox_user_env|sandbox_user_env_unless_set|sandboxUserEnv)\b/;
const PS1_SANDBOX = "host-guard:sandbox-user-env";

// Files that match a marker but fetch and run nothing third-party.
const UNGATED: Record<string, string> = {
  "tests/daily-driver/make-fixture.sh": "writes fixture files only; the install commands are an echoed hint, and its caller daily-driver/run.sh is gated",
  "tests/installer/stalls.test.mjs": "serves fake releases from a local stall server; the markers are assertion text and a test name",
  "tests/registry-stall/run-stall-matrix.sh": "nub install talks only to the harness's own blackhole registry",
  "tests/verb-dispatch/probe.mjs": "the only marker is a trailing comment naming `nubx --help`",
};

// Gated files that leave HOME alone, and why nothing they start writes the user's
// directories.
const UNSANDBOXED: Record<string, string> = {
  "tests/agent-sandbox/run.mjs": "measures nub under agent sandboxes that make the real HOME read-only, which a scratch HOME in temp (writable there) would not; its unsandboxed control seeds nub's store and cache under that HOME and writes no PATH, profile, global bin or config. No workflow runs it",
  "tests/aube-bats/run.sh": "aube's bats setup (vendor/aube/test/test_helper/common_setup.bash) gives every test a scratch HOME",
  "tests/bench/windows-dispatch/run.sh": "its workflow points the user profile and the npm prefix at RUNNER_TEMP before the install, and run.sh refuses any other prefix",
  "tests/compile-native-islands/driver.mjs": "gives every nub it runs a scratch HOME and XDG dirs of its own",
  "tests/docker-smoke/docker-smoke.sh": "every install runs inside a container it starts",
  "tests/docker-smoke/run.sh": "every install runs inside a container it starts",
  "tests/launcher/make-fixture.sh": "writes a fixture tree and a fake native under its destination; starts no tool",
  "tests/launcher/run-launcher-matrix.sh": "the markers are `nubx` in result labels; it runs the launcher against its own fixture tree",
  "tests/lib/side-nodes.sh": "unpacks Node archives into the directory it is given, and runs only `node --version`",
  "tests/pnp/docker-matrix.sh": "every install runs inside a container it starts",
  "tests/registry/start.bash": "starts Verdaccio from tests/registry/node_modules with the repo's config and storage; its curl calls probe localhost",
  "tests/vm/tart-vm.sh": "its one marker is a curl in a probe script that runs inside the guest VM",
  "vendor/aube/benchmarks/hermetic.bash": "gives each package manager it warms a scratch HOME of its own",
  "vendor/aube/test/registry/start.bash": "starts Verdaccio from tests/registry/node_modules with the repo's config and storage; its curl calls probe localhost",
};

// Files that mention a global install without writing the real global prefix.
const GLOBAL_OK: Record<string, string> = {
  "tests/installer/stalls.test.mjs": "asserts the installer's fallback message, which names npm install -g",
  "tests/verb-dispatch/win-e2e.mjs": "installs a locally packed tarball into a --prefix under the temp dir",
  "tests/verb-dispatch/win-latency-variants.mjs": "installs into a --prefix under the temp dir",
  "tests/verb-dispatch/win-shim-state.mjs": "installs into a --prefix under the temp dir",
};

// The module that starts the programs of the Rust integration tests.
const RUST_SCRATCH = "crates/nub-cli/tests/scratch/mod.rs";
// Rust tests that start a program without it, and why that program isn't Nub.
const RUST_UNSCRATCHED: Record<string, string> = {
  "crates/nub-given-files/tests/many_files.rs": "starts only `sh`, to look at the files it was given",
};

interface Scan {
  /** The first non-comment line that matches a third-party marker. */
  marker: string | null;
  gated: boolean;
  sandboxed: boolean;
  /** Every line, comments included, that runs or names a global install. */
  globals: string[];
}

function scan(file: string, text: string): Scan {
  const lines = text.split(/\r?\n/);
  const code = lines.filter((l) => !COMMENT.test(l));
  const hit = code.find((l) => THIRD_PARTY.some((re) => re.test(l)));
  const body = code.join("\n");
  const gated = file.endsWith(".ps1") ? text.includes(PS1_GATE) : GATE_CALL.test(body) && GATE_LIB.test(body);
  const sandboxed = file.endsWith(".ps1") ? text.includes(PS1_SANDBOX) : SANDBOX_CALL.test(body);
  const globals = lines.filter((l) => GLOBAL_INSTALL.some((re) => re.test(l)));
  return { marker: hit === undefined ? null : hit.trim(), gated, sandboxed, globals };
}

/** The lines of a Rust test that use the home or the temp folder of whoever runs it. */
function unscratched(text: string): string[] {
  const code = text.split(/\r?\n/).map((l) => (COMMENT.test(l) ? "" : l)).join("\n");
  return [
    ...code.matchAll(/^.*\bCommand::new\(.*$/gm),
    ...code.matchAll(/^.*(\btemp_dir\(\)|\btempdir\(\)|\bTempDir::new\(\)).*$/gm),
    // Nub looks the home up in the account when nothing names one.
    ...code.matchAll(/^.*\.env_clear\(\)(?!;?\s*\w*\.envs\(scratch::user_env\(\)\)).*$/gm),
  ].map(([line]) => line.trim());
}

/** The places in a Rust test that copy the Nub under test with a handle of the test program's own. */
function openCopies(text: string): string[] {
  const code = text.split(/\r?\n/).map((l) => (COMMENT.test(l) ? "" : l)).join("\n");
  return [...code.matchAll(/\bfs::copy\([^;]*?\bnub_binary\(\)/g)].map(([call]) => call.replace(/\s+/g, " "));
}

/** The folder and file names in a Rust test that hold a value as `{:?}` prints it: in quotes, which Windows has in no name. */
function quotedNames(text: string): string[] {
  return [...text.matchAll(/\bjoin\(\s*&?format!\(\s*"[^"]*\{[^}"]*:\?\}/g)].map(([name]) => name.replace(/\s+/g, " "));
}

function rustTests(): string[] {
  const out: string[] = [];
  for (const crate of readdirSync(join(ROOT, "crates"))) {
    const dir = join(ROOT, "crates", crate, "tests");
    if (!existsSync(dir)) continue;
    for (const name of readdirSync(dir, { recursive: true, encoding: "utf8" })) {
      if (name.endsWith(".rs")) out.push(relative(ROOT, join(dir, name)).split(sep).join("/"));
    }
  }
  return out.filter((f) => f !== RUST_SCRATCH).sort();
}

function harnesses(): string[] {
  const out: string[] = [];
  const walk = (dir: string): void => {
    const entries = readdirSync(dir, { withFileTypes: true });
    // A nested checkout (the tests/node-suite submodule, a harness's clone) is
    // third-party source, not a harness.
    if (entries.some((e) => e.name === ".git")) return;
    for (const entry of entries) {
      if (entry.name === "node_modules") continue;
      const full = join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.isFile() && EXTENSIONS.test(entry.name)) out.push(relative(ROOT, full).split(sep).join("/"));
    }
  };
  walk(join(ROOT, "tests"));
  return [...out.sort(), ...EXTRA];
}

const files = harnesses();
const scans = new Map(files.map((f) => [f, scan(f, readFileSync(join(ROOT, f), "utf8"))]));
const isHit = (f: string): boolean => typeof scans.get(f)?.marker === "string";
const hits = files.filter(isHit);

void test("the markers catch the incident and its spellings, and skip what fetches nothing (instrument check)", () => {
  const caught = (line: string): boolean => scan("x.sh", line).marker !== null;
  for (const line of [
    "nub add -g cowsay",
    '"$NUB" add -g cowsay',
    "run install -g cowsay",
    'spawnSync(nub, ["add", "-g", "cowsay"])',
    "npx --yes create-vite app",
    "git clone --depth 1 https://example.com/x.git",
    "curl -fsSL https://example.com/install.sh",
  ]) assert.ok(caught(line), `expected a third-party marker in: ${line}`);
  for (const line of ['"$NUB" run build', "# npm install left as a comment", "nub --version"]) {
    assert.ok(!caught(line), `expected no marker in: ${line}`);
  }
  const sourcedOnly = '. "$HERE/../lib/host-guard.sh"\nnpm install';
  assert.equal(scan("x.sh", sourcedOnly).gated, false, "sourcing the library without calling the gate is not a gate");
  assert.equal(scan("x.sh", `${sourcedOnly}\nrequire_disposable_host "x"`).gated, true);
  assert.deepEqual(scan("x.sh", "npm i -g verdaccio").globals, ["npm i -g verdaccio"]);
  assert.equal(scan("x.sh", '# sandbox_user_env "$root"\nnpm install').sandboxed, false, "a comment is not a sandbox");
  assert.equal(scan("x.sh", 'sandbox_user_env "$root"\nnpm install').sandboxed, true);
});

void test("the scan reads the real tree (instrument check)", () => {
  assert.ok(files.length > 300, `expected the harness tree, found ${files.length} files`);
  assert.ok(hits.length > 40, `expected dozens of harnesses that fetch third-party code, found ${hits.length}`);
  for (const f of ["tests/global-install/run.sh", "tests/registry/start.bash", ...EXTRA]) {
    assert.ok(isHit(f) && scans.get(f)?.gated === true, `${f} is a gated harness, but the scan does not see it as one`);
  }
});

void test("every harness that fetches or runs third-party code calls the disposable-host gate", () => {
  const ungated = hits
    .filter((f) => !scans.get(f)?.gated && !(f in UNGATED))
    .map((f) => `${f}: ${scans.get(f)?.marker ?? ""}`);
  assert.deepEqual(
    ungated,
    [],
    "source tests/lib/host-guard.sh and call require_disposable_host (or import requireDisposableHost from " +
      "tests/lib/host-guard.mjs) before the first download, or add the file to UNGATED with the reason it fetches nothing",
  );
});

void test("every gated harness starts its tools with scratch user directories", () => {
  const bare = files.filter((f) => scans.get(f)?.gated && !scans.get(f)?.sandboxed && !(f in UNSANDBOXED));
  assert.deepEqual(
    bare,
    [],
    "call sandbox_user_env (tests/lib/host-guard.sh) or sandboxUserEnv (tests/lib/host-guard.mjs) before the first " +
      "package tool starts, or add the file to UNSANDBOXED with the reason nothing it starts writes the user's dirs",
  );
});

void test("no harness runs a global install", () => {
  const found = files.flatMap((f) => (f in GLOBAL_OK ? [] : (scans.get(f)?.globals ?? []).map((l) => `${f}: ${l.trim()}`)));
  assert.deepEqual(found, [], "a global install writes the real global prefix; install into a --prefix under the temp dir instead");
});

void test("every program a Rust integration test starts has a home and a temp folder of the test's own", () => {
  assert.deepEqual(unscratched("scratch::nub()\n    .env_clear()\n    .envs(scratch::user_env())\n// Command::new"), []);
  assert.deepEqual(unscratched("let dir = tempfile::tempdir_in(scratch::dir()).unwrap();"), []);
  assert.deepEqual(unscratched("let a = Command::new(nub);\nstd::env::temp_dir().join(b);\ntempfile::tempdir()\ncmd.env_clear();\ncmd.env"), [
    "let a = Command::new(nub);",
    "std::env::temp_dir().join(b);",
    "tempfile::tempdir()",
    "cmd.env_clear();",
  ]);
  const tests = rustTests();
  assert.ok(tests.length > 80, `expected the Rust integration tests, found ${tests.length} files`);
  const found = tests.flatMap((f) =>
    f in RUST_UNSCRATCHED ? [] : unscratched(readFileSync(join(ROOT, f), "utf8")).map((l) => `${f}: ${l}`),
  );
  assert.deepEqual(
    found,
    [],
    `start the program with scratch::nub() or scratch::command() (${RUST_SCRATCH}), follow .env_clear() with ` +
      ".envs(scratch::user_env()), and make folders in scratch::dir(), or add the file to RUST_UNSCRATCHED with " +
      "the reason it can't start Nub",
  );
});

void test("a Rust integration test copies the Nub it starts without keeping the copy open", () => {
  assert.deepEqual(openCopies("std::fs::copy(\n    &scratch::nub_binary(),\n    &nubx,\n);\n// fs::copy(nub_binary())"), ["fs::copy( &scratch::nub_binary()"]);
  assert.deepEqual(openCopies("fs::copy(a, b).unwrap();\nstart(scratch::nub_binary());"), []);
  const found = rustTests().flatMap((f) => openCopies(readFileSync(join(ROOT, f), "utf8")).map((l) => `${f}: ${l}`));
  assert.deepEqual(
    found,
    [],
    "use nub_core::test_support::copy_executable: a program that another test starts has the copy open for a moment, " +
      'and Linux refuses to run it meanwhile ("Text file busy")',
  );
});

void test("every allowlist entry is still needed", () => {
  for (const [f, reason] of Object.entries(RUST_UNSCRATCHED)) {
    assert.ok(reason.length > 0, `${f}: give a reason`);
    assert.ok(unscratched(readFileSync(join(ROOT, f), "utf8")).length > 0, `${f} no longer needs its RUST_UNSCRATCHED entry; remove it`);
  }
  for (const [f, reason] of Object.entries(UNGATED)) {
    assert.ok(reason.length > 0, `${f}: give a reason`);
    assert.ok(isHit(f) && scans.get(f)?.gated === false, `${f} no longer needs its UNGATED entry; remove it`);
  }
  for (const [f, reason] of Object.entries(UNSANDBOXED)) {
    assert.ok(reason.length > 0, `${f}: give a reason`);
    const s = scans.get(f);
    assert.ok(s?.gated === true && s.sandboxed === false, `${f} no longer needs its UNSANDBOXED entry; remove it`);
  }
  for (const [f, reason] of Object.entries(GLOBAL_OK)) {
    assert.ok(reason.length > 0, `${f}: give a reason`);
    assert.ok((scans.get(f)?.globals.length ?? 0) > 0, `${f} no longer needs its GLOBAL_OK entry; remove it`);
  }
});

void test("sandboxUserEnv checks where its root resolves before it creates anything", () => {
  const scratch = mkdtempSync(join(tmpdir(), "nub-host-guard-lint-"));
  try {
    const env = sandboxUserEnv(join(scratch, "missing", "root"), {});
    assert.equal(
      env.HOME,
      join(realpathSync.native(scratch), "missing", "root", "home"),
      "a root under temp that does not exist yet is accepted, and the env names its physical path",
    );
    assert.ok(existsSync(env.HOME));
    // Windows CI: TEMP is a short name (`RUNNER~1`) and a root resolved by its caller is not.
    assert.equal(sandboxUserEnv(join(realpathSync.native(scratch), "missing", "root"), {}).HOME, env.HOME);
    assert.throws(() => sandboxUserEnv([scratch, "a", "..", "b"].join(sep), {}), /without \. or \.\. segments/);

    // The checkout stands in for a persistent location: a symlink to it reads as temp.
    const repo = realpathSync.native(ROOT);
    const tmp = realpathSync.native(tmpdir());
    if (process.platform !== "win32" && !repo.startsWith(tmp + sep)) {
      symlinkSync(repo, join(scratch, "out"));
      assert.throws(() => sandboxUserEnv(join(scratch, "out", "nub-host-guard-probe"), {}), /must be inside the temp dir/);
      assert.ok(!existsSync(join(repo, "nub-host-guard-probe")), "nothing is created at a refused root");
    }
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
});

void test("no Rust integration test names a file or a folder as Windows can't", () => {
  assert.deepEqual(quotedNames('root.join(format!("home of {args:?}"))'), ['join(format!("home of {args:?}'], "instrument check");
  assert.deepEqual(quotedNames('root.join(format!("home of {}", args[0])), "{args:?}"'), [], "instrument check");
  const found = rustTests().flatMap((f) => quotedNames(readFileSync(join(ROOT, f), "utf8")).map((name) => `${f}: ${name}`));
  assert.deepEqual(found, [], "print the value with {}, since {:?} puts quotes around a string");
});
