// Tests for scripts/remote-build.ts — the two contracts that fail SILENTLY if broken,
// plus arg and project handling. No gcloud, ssh, or VM.
// Run: node --test scripts/remote-build.test.mts
//
// The silent-failure modes these exist to pin:
//   1. A builder without `node`, or without a staged addon placeholder, produces a
//      DEGRADED binary or a build-script panic rather than an obvious error.
//   2. A VM created without the self-destruct flags becomes a billing orphan; a VM
//      created WITH them during the image bake destroys the disk being imaged. Both
//      were real bugs during development.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync, type ChildProcess } from "node:child_process";
import { appendFileSync, chmodSync, copyFileSync, cpSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, readlinkSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { parseArgs, adhocBinary, jobScript as rawJobScript, instanceCreateArgs, filterSourceFiles, rsyncPushArgs, placementCandidates, isStray, remoteJobCommand, sshArgs, sshCommand, vmKeyPath, bootReason, finishedJobExitCode, readProject, planSync, parsePoll, pollCommand, claimVm, execHeld, WARMED, bakeIsDue, bakeScript, imagesToDelete, SYNC_SH, MANIFEST_MJS, TIMES_MJS, SOURCE_TIME } from "./remote-build.ts";

void test("builders require exactly one valid project ID in the clone's local config", (t) => {
  const cwd = mkdtempSync(join(tmpdir(), "nub-builder-"));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const env = { ...process.env, GIT_COMMON_DIR: undefined, GIT_CONFIG: undefined };
  const git = (...args: string[]) => execFileSync("git", ["--git-dir=.git", ...args], { cwd, env });
  git("init", "-q");
  assert.throws(() => readProject(cwd), /git config --local .*nub\.gcloudProject/);
  git("config", "--local", "nub.gcloudProject", " ");
  assert.throws(() => readProject(cwd), /nub\.gcloudProject/);
  git("config", "--local", "nub.gcloudProject", "example-builds");
  const previous = process.env.GIT_CONFIG;
  try {
    process.env.GIT_CONFIG = join(cwd, "other-config");
    assert.equal(readProject(cwd), "example-builds");
  } finally {
    if (previous === undefined) delete process.env.GIT_CONFIG;
    else process.env.GIT_CONFIG = previous;
  }
  const nested = mkdtempSync(join(cwd, "copy-"));
  assert.throws(() => readProject(nested), /nub\.gcloudProject/);
  git("config", "--local", "--add", "nub.gcloudProject", "other-builds");
  assert.throws(() => readProject(cwd), /nub\.gcloudProject/);
});

function jobScript(...args: Parameters<typeof rawJobScript>): string {
  const script = rawJobScript(...args);
  assert.ok(typeof script === "string");
  return script;
}

// GCE returns ZONE_RESOURCE_POOL_EXHAUSTED for a specific shape in a specific zone, and it
// took out the first image bake. A 10-way fanout requests ten instances at once, so a
// single (zone, machine) pair is not a viable placement strategy.
void test("placement tries the preferred machine first, then falls back across zones and shapes", () => {
  const c = placementCandidates("c3-standard-8");
  assert.equal(c[0].machine, "c3-standard-8", "preferred machine must be tried first");
  assert.ok(new Set(c.map((x) => x.zone)).size > 1, "must span multiple zones");
  assert.ok(new Set(c.map((x) => x.machine)).size > 1, "must span multiple machine types");
  const seen = c.map((x) => `${x.zone}/${x.machine}`);
  assert.equal(new Set(seen).size, seen.length, "candidates must not repeat");
  assert.ok(!c.some((x) => x.machine.endsWith("-4")), "a fallback must not have half the cores asked for");
});

void test("placement does not duplicate the preferred machine when it is also a fallback", () => {
  const c = placementCandidates("n2-standard-8");
  const n2 = c.filter((x) => x.machine === "n2-standard-8");
  assert.equal(n2.length, new Set(n2.map((x) => x.zone)).size, "one entry per zone, no dupes");
});

// macOS ships openrsync (2.6.9-compatible). An rsync-3.x-only flag fails the entire sync,
// and it cost a full image bake to find. This pins the flag set to what 2.6.9 accepts.
void test("rsync push uses no rsync-3.x-only flags (macOS ships openrsync 2.6.9)", () => {
  const args = rsyncPushArgs("/tmp/list.txt", "/src", "1.2.3.4", "src/", "ssh -i k");
  for (const banned of ["--delete-missing-args", "--info", "--outbuf", "--mkpath", "--atimes"]) {
    assert.ok(!args.includes(banned), `${banned} is rsync 3.x only and breaks on macOS`);
  }
  assert.ok(args.some((a) => a.startsWith("--files-from=")), "must use the allowlist, not an --exclude blocklist");
  assert.ok(!args.some((a) => a.startsWith("--exclude")), "a blocklist makes rsync walk ~99 GB of gitignored tree and time out");
  assert.ok(args.includes("--stats"), "upload() counts the bytes --stats reports");
  assert.ok(args.includes("--bwlimit=96"), "each upload slot is capped at 96 KiB/s");
});

void test("parseArgs defaults to a spot clippy run with fanout 1", () => {
  const a = parseArgs([]);
  assert.equal(a.job, "clippy");
  assert.equal(a.fanout, 1);
  assert.equal(a.onDemand, false);
  assert.equal(a.keep, false);
});

void test("parseArgs reads job and fanout", () => {
  const a = parseArgs(["--job", "test", "--fanout", "10"]);
  assert.equal(a.job, "test");
  assert.equal(a.fanout, 10);
});

void test("parseArgs reads the adhoc job and its script path", () => {
  const a = parseArgs(["--job", "adhoc", "--script", "/tmp/probe.sh"]);
  assert.equal(a.job, "adhoc");
  assert.equal(a.script, "/tmp/probe.sh");
});

// Every job runs on a fresh clone, so every job needs the prerequisites. A regression
// that drops the node guard from ONE job type would produce a silently degraded binary
// from that path only — which is exactly the kind of bug that survives a smoke test.
for (const job of ["clippy", "test", "adhoc"]) {
  void test(`jobScript(${job}) guards the prerequisites a fresh clone lacks`, () => {
    const s = jobScript(job, "fast");
    assert.match(s, /command -v node/, "must fail loudly without node (else the primer silently empties)");
    assert.match(s, /runtime\/addons\/nub-native\.node/, "must stage the addon placeholder (nub-core/build.rs panics without it)");
    assert.match(s, /npm install/, "must install node_modules");
  });
}

// Verified against .github/workflows/ci.yml: the Clippy job runs FOUR things. nub-native
// is its own workspace (panic=unwind cdylib) `exclude`d from the root, so a root-only
// clippy goes green on code that CI then rejects — the exact --all-targets-shaped gap
// AGENTS.md warns about.
//
// This test has twice pinned drift in place rather than catching it, so it is worth stating
// what it is FOR: every leg CI runs must appear here, or a remote gate reports green on code
// CI rejects. It previously asserted the invocation WITHOUT `--profile fast` while claiming
// to be verified against ci.yml, so the job built a second dependency graph under `dev` and
// could not reuse the golden image's artifacts. And it asserted THREE legs after
// `check-path-literals.sh` (ci.yml:237) had joined `check-env-reads.sh`, so that lint was
// missing from every remote clippy run. And a THIRD time: it asserted FOUR legs while
// ci.yml also runs `cd crates/nub-launcher && cargo clippy --locked --all-targets -- -D warnings
// && cargo build --locked && cargo test --locked` — its own workspace, invisible to the root gate, and the half
// that ships inside every compiled artifact. Count the legs in ci.yml, do not trust this name.
void test("jobScript(clippy) reproduces every leg of the CI clippy gate", () => {
  const s = jobScript("clippy", "fast");
  assert.match(s, /cargo clippy --all-targets --all-features --profile fast -- -D warnings/);
  assert.match(s, /crates\/nub-native && cargo clippy --all-features --profile fast -- -D warnings/, "root clippy does NOT cover nub-native");
  assert.match(
    s,
    /crates\/nub-launcher && cargo clippy --locked --all-targets -- -D warnings && cargo build --locked && cargo test --locked/,
    "ci.yml:258 gates nub-launcher, a separate workspace the root clippy never sees",
  );
  assert.match(s, /tests\/brand-lint\/check-env-reads\.sh/);
  assert.match(s, /tests\/brand-lint\/check-path-literals\.sh/, "ci.yml:237 runs a second brand lint");
});

// CI runs the WHOLE workspace (`cargo test`, not `-p nub-cli`) and builds the REAL addon
// first, because the data-format loader tests dlopen it — the 11-byte placeholder would
// make them fail on a malformed library rather than skip.
void test("jobScript(test) matches CI: whole workspace, real addon staged over the placeholder", () => {
  const s = jobScript("test", "fast");
  // Its own line, not the end of the script: the compile-feature line legitimately
  // follows it. The claim being pinned is still that the whole workspace runs here,
  // never `-p nub-cli` alone.
  assert.match(s, /\ncargo test --no-fail-fast\n/, "CI runs the whole workspace, not -p nub-cli");
  assert.match(s, /\nexport CI=true\n(?:(?!cargo test)[^])*\ncargo test --no-fail-fast\n/, "GitHub sets CI, and a bare `nub install` is a frozen one there");
  assert.match(s, /crates\/nub-native && cargo build/);
  assert.match(s, /cp "\$CARGO_TARGET_DIR\/debug\/libnub_native\.so" runtime\/addons\/nub-native\.node/);
  // Anchored to the COMMAND, not the raw text: PREPARE is shared by both jobs and its
  // comments legitimately mention the other gate ("a clippy or test run"), which a bare
  // /clippy/ match reads as the test job running clippy. NOT anchored to line-start — the
  // clippy job's second leg is a subshell, `(cd crates/nub-native && cargo clippy …)`, and
  // a `\ncargo clippy` pattern would let exactly that shape through.
  assert.doesNotMatch(s, /cargo clippy/);
});

// A line CI runs and this job doesn't is a green that says nothing about those tests: twice,
// whole suites went missing here while a comment asked for lockstep.
void test("jobScript(test) runs every `cargo test` of CI's test job", () => {
  const elsewhere = new Map([
    ["cargo test --locked", "macOS and Windows only; the clippy job runs it on Linux, as CI's does"],
    ["cargo test --locked -p libsui --lib", "macOS and Windows only"],
  ]);
  const cargoTests = (script: string) =>
    script
      .replace(/\\\n\s*/g, " ")
      .split("\n")
      .filter((l) => !l.trim().startsWith("#"))
      .flatMap((l) => l.match(/cargo test\b[^"')&|;]*/g) ?? [])
      .map((cmd) => cmd.trim());

  const ci = readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8");
  const [, testJob] = ci.match(/\n  test:\n([\s\S]*?)\n  [\w-]+:\n/) ?? [];
  assert.ok(testJob, "could not locate the test job in ci.yml");
  const inCi = new Set(cargoTests(testJob));
  assert.ok(inCi.has("cargo test --no-fail-fast"), `parse broke: found only ${[...inCi].join(", ") || "nothing"}`);

  const here = new Set(cargoTests(jobScript("test", "fast")));
  // A line that only names some tests of a target the job runs whole adds nothing to it.
  const wholeTargets = [...here].filter((cmd) => /^cargo test( --?\w[\w-]*( [\w,-]+)?)*$/.test(cmd));
  const namesTestsOf = (whole: string, cmd: string) =>
    cmd.startsWith(whole) && /^(\s+(--|--exact|[\w:]+))*$/.test(cmd.slice(whole.length));
  const runs = (cmd: string) => here.has(cmd) || wholeTargets.some((whole) => namesTestsOf(whole, cmd));
  const missing = [...inCi].filter((cmd) => !runs(cmd) && !elsewhere.has(cmd));
  assert.deepEqual(missing, [], "CI's test job runs these and --job test does not");
  const stale = [...elsewhere.keys()].filter((cmd) => !inCi.has(cmd));
  assert.deepEqual(stale, [], "CI's test job no longer runs these; drop them from the exceptions");

  const nodes = "tests/lib/side-nodes.sh";
  assert.ok(testJob.includes(nodes), `CI's test job no longer runs ${nodes}`);
  assert.ok(jobScript("test", "fast").includes(nodes), `--job test does not run ${nodes}`);
});

// Most tests skip a Node version that isn't there, and a skipped test reports a pass.
void test("side-nodes.sh installs every Node version that a test names", () => {
  const read = (path: string) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const installed = read("tests/lib/side-nodes.sh").match(/^ {2}\d+\.\d+\.\d+/gm)?.map((v) => v.trim());
  const suites = "crates/nub-cli/tests";
  const named = readdirSync(new URL(`../${suites}`, import.meta.url))
    .filter((file) => file.endsWith(".rs"))
    .flatMap((file) => [...read(`${suites}/${file}`).matchAll(/TEST_NODE_BIN_(\d+)_(\d+)_(\d+)/g)])
    .map((match) => match.slice(1).join("."));
  assert.ok(named.length > 0, "found no version that a test names");
  assert.deepEqual([...new Set(named)].filter((v) => !installed?.includes(v)), []);
});

// The adhoc job is the one whose payload RUNS the binary, so it inherits the test job's
// addon obligation (the placeholder would be dlopen'd for real) and adds two of its own:
// the payload must land on disk rather than arrive via stdin (the truncation trap
// remoteJobCommand documents), and NUB_ALLOW_INCOMPLETE_RUNTIME must be unset before it
// runs, or every nub the payload spawns sees a NUB_* var a user's never would.
void test("jobScript(adhoc) builds the real binary and runs the payload from a file with NUB_BIN", () => {
  const b64 = Buffer.from('"$NUB_BIN" --version').toString("base64");
  const s = jobScript("adhoc", "", b64);
  assert.match(s, /crates\/nub-native && cargo build/, "the placeholder addon would be dlopen'd for real");
  assert.match(s, /cp "\$CARGO_TARGET_DIR\/debug\/libnub_native\.so" runtime\/addons\/nub-native\.node/);
  assert.match(s, /\ncargo build -p nub-cli --profile dev\n/, "the payload needs a binary to run");
  assert.ok(s.includes(b64), "the payload must ship inside the job script");
  assert.match(s, /base64 -d > "\$HOME\/adhoc-job\.sh"/, "the payload must land on disk, never stdin");
  assert.match(
    s,
    /unset NUB_ALLOW_INCOMPLETE_RUNTIME\nNUB_BIN="\$CARGO_TARGET_DIR\/debug\/nub" bash "\$HOME\/adhoc-job\.sh"/,
    "the payload must see NUB_BIN and must not inherit the runtime opt-out",
  );
  assert.doesNotMatch(s, /cargo clippy/);
  assert.doesNotMatch(s, /\ncargo test/, "an adhoc job runs the payload, not the gates");
});

// A script that only compiles something must reach its first line on a tree where nub itself
// does not build, which is the state an engine bump is in until its last compile error is fixed.
void test("--no-build runs the adhoc payload without building nub or naming a binary", () => {
  const a = parseArgs(["--job", "adhoc", "--script", "/tmp/probe.sh", "--no-build"]);
  assert.equal(a.build, false);
  const b64 = Buffer.from("echo probe").toString("base64");
  const s = jobScript(a.job, a.profile, b64, a.build);
  assert.doesNotMatch(s, /cargo build|NUB_BIN/);
  assert.ok(s.includes(b64), "the payload must ship inside the job script");
  assert.match(s, /unset NUB_ALLOW_INCOMPLETE_RUNTIME\nbash "\$HOME\/adhoc-job\.sh"$/);
});

// A script handed a nub it did not expect tests the wrong binary, so every doubt builds one: only a
// script that names neither NUB_BIN nor the fast profile's directory starts without it.
void test("an adhoc script gets the nub its text asks for", () => {
  const cases: [string, boolean, string][] = [
    ['cp "$NUB_BIN" /tmp/nub-after', true, "dev"],
    ['cargo test -p nub-cli --test pm_verbs; "$NUB_BIN" --version', true, "dev"],
    ['cargo build -p nub-cli --profile fast; "$NUB_BIN" --version', true, "fast"],
    ['P=fast; cargo build --profile $P; $NUB_BIN x', true, "fast"],
    ["$CARGO_TARGET_DIR/fast/nub --version", true, "fast"],
    ["T=$CARGO_TARGET_DIR/fast; $T/nub --version", true, "fast"],
    ['cargo clippy --profile fast -- -D warnings; "$NUB_BIN" --version', true, "dev"],
    ["cd vendor/aube && cargo test -p aube-lockfile", false, "dev"],
    ["unset NUB_ALLOW_INCOMPLETE_RUNTIME NUB_BIN; cargo test", false, "dev"],
  ];
  for (const [script, named, profile] of cases) assert.deepEqual(adhocBinary(script), { named, profile }, script);
  const s = jobScript("adhoc", "", Buffer.from("tests/pnp/run-pnp-matrix.sh").toString("base64"));
  assert.doesNotMatch(s, /\ncargo build -p nub-cli/, "a script that never names nub must not wait for one");
  assert.match(s, /NUB_BIN="\$HOME\/nub-on-demand\/nub" bash/, "a harness it runs still finds one");
});

// The stand-in must be nub to its caller: the same name, arguments and exit code, and no output of
// the build's unless that fails. Here cargo is a stub that fails once, then installs a fake nub.
void test("NUB_BIN on demand builds nub at its first use, then is that nub", () => {
  const home = mkdtempSync(join(tmpdir(), "nub-on-demand-"));
  try {
    mkdirSync(join(home, "src"));
    mkdirSync(join(home, "bin"));
    writeFileSync(join(home, "bin", "cargo"), `#!/bin/bash
echo "cargo $* HOME=$HOME leaked=\${LEAK:-}" | tee -a "$HOME/builds"
[ "$(wc -l < "$HOME/builds")" -gt 1 ] || exit 101
mkdir -p "$CARGO_TARGET_DIR/debug"
printf '#!/bin/bash\\necho "nub got $*"\\nexit 7\\n' > "$CARGO_TARGET_DIR/debug/nub"
chmod +x "$CARGO_TARGET_DIR/debug/nub"
`, { mode: 0o755 });
    const job = jobScript("adhoc", "", Buffer.from("true").toString("base64"))!;
    const stub = job.slice(job.indexOf('mkdir -p "$HOME/nub-on-demand"'), job.indexOf("\nprintf %s"));
    const env = { HOME: home, PATH: `${join(home, "bin")}:/usr/bin:/bin`, CARGO_TARGET_DIR: join(home, "target") };
    execFileSync("bash", ["-c", stub], { env });
    const nub = () => {
      const r = spawnSync(join(home, "nub-on-demand", "nub"), ["run", "a b"], { env: { PATH: "/usr/bin:/bin", HOME: "/elsewhere", LEAK: "yes" }, encoding: "utf8" });
      return { status: r.status, stdout: r.stdout, stderr: r.stderr };
    };
    const build = `cargo build -p nub-cli --profile dev HOME=${home} leaked=\n`;
    assert.deepEqual(nub(), { status: 1, stdout: "", stderr: build }, "a build that fails says why");
    for (let i = 0; i < 2; i++) assert.deepEqual(nub(), { status: 7, stdout: "nub got run a b\n", stderr: "" });
    assert.equal(readFileSync(join(home, "builds"), "utf8"), build.repeat(2), "built once after the failure");
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

// The bake compiles the dependency graph then `rm -rf ~/src`. A target dir inside ~/src
// would be destroyed with it, so every builder would pay a full cold compile while the
// image claimed to carry warm artifacts. Both sides must agree on the path.
void test("every job uses a target dir that survives the bake's cleanup of ~/src", () => {
  for (const job of ["clippy", "test", "adhoc"]) {
    const s = jobScript(job, "fast");
    assert.match(s, /export CARGO_TARGET_DIR="\$HOME\/\.cargo-shared-target"/, `${job} must reuse the baked artifacts`);
    assert.ok(!/CARGO_TARGET_DIR="?\$HOME\/src/.test(s), `${job} must not target a dir the bake deletes`);
  }
});

// Debug builds of nub refuse package and runtime downloads off disposable hosts, so a job
// without the marker fails every install-backed test instead of running it.
void test("every job marks the builder as disposable for the host guard", () => {
  for (const job of ["clippy", "test", "adhoc"]) {
    assert.match(jobScript(job, "fast"), /^export __NUB_DISPOSABLE_HOST=1$/m, `${job} would be refused every download`);
  }
});

// sshd runs `bash -s` non-interactively; Ubuntu's .bashrc returns before any appended
// PATH line, so rustup's env is never applied and cargo dies with 127.
void test("every job sources cargo's env, since a non-interactive ssh shell never does", () => {
  for (const job of ["clippy", "test", "adhoc"]) {
    assert.match(jobScript(job, "fast"), /\. "\$HOME\/\.cargo\/env"/, `${job} would die with cargo: command not found`);
  }
});

// The worst bug found during development, because every observable signal said "fine":
// `bash -s` reads the script from stdin as it executes, so a stdin-reading command inside it
// (npm, cargo) swallows the rest of the un-executed script. bash then hits EOF and exits 0.
// A real bake stopped after `cargo fetch`, skipped the whole warm compile, and still
// published a golden image. The script must therefore never arrive via stdin.
void test("the remote job runs from a FILE, never from stdin", () => {
  const cmd = remoteJobCommand("echo hi", Buffer.from("echo hi").toString("base64"));
  assert.doesNotMatch(cmd, /bash\s+-s/, "bash -s reads the script from stdin and can be truncated by it");
  assert.match(cmd, /base64 -d > "\$f"/, "script must be landed on disk");
  assert.match(cmd, /bash "\$f"/, "and executed from that file");
  assert.match(cmd, /exit \$rc/, "the job's real exit status must propagate, not rm's");
  assert.match(cmd, /rm -f "\$f"/, "must not litter /tmp on the builder");
});

void test("filterSourceFiles drops entries missing from the worktree and de-dupes the union", () => {
  const listed = ["a.rs", "gone.rs", "a.rs", "tests/node-suite/x.js", "b.rs"];
  const out = filterSourceFiles(listed, (f) => f !== "gone.rs");
  assert.deepEqual(out, ["a.rs", "b.rs"], "a deleted-but-tracked file aborts the whole rsync");
});

// Layer 2 is the ONLY orphan-proofing a SIGKILL cannot defeat, so it must cover EVERY
// instance the tool creates — there is no exception to maintain. `--instance-termination-action`
// applies to `--max-run-duration`, not only spot preemption, which is what makes this possible.
for (const [label, terminate, spot] of [["builder", "DELETE", true], ["image bake", "STOP", false]] as const) {
  void test(`the ${label} VM terminates server-side, so a SIGKILLed launcher cannot orphan it`, () => {
    const args = instanceCreateArgs("v1", "ssh-ed25519 KEY", {
      project: "example-builds", machine: "c3-standard-8", zone: "us-central1-a", onDemand: !spot, imageFamily: spot ? "nub-builder" : "", terminate,
    });
    assert.ok(args.includes("--max-run-duration"), "missing the server-side TTL");
    const idx = args.indexOf("--instance-termination-action");
    assert.notEqual(idx, -1, "missing the termination action");
    assert.equal(args[idx + 1], terminate);
    assert.equal(args.includes("SPOT"), spot);
    assert.ok(args.includes("--labels") && args.includes("nub-builder=1"), "must stay reapable");
    // gcloud refuses --no-service-account without --no-scopes, so both are pinned together.
    assert.ok(args.includes("--no-service-account") && args.includes("--no-scopes"), "must carry no service account or token");
    assert.ok(!args.includes("--service-account") && !args.includes("--scopes"), "must not attach an account after all");
  });
}

// A builder must DELETE (a merely-stopped VM still bills its disk); the bake must STOP,
// because the very next thing it does is image that disk.
void test("a builder deletes itself but the bake only stops, so its disk survives imaging", () => {
  const target = { project: "example-builds", machine: "c3-standard-8", zone: "z" };
  const b = instanceCreateArgs("b", "K", { ...target, onDemand: false, imageFamily: "nub-builder", terminate: "DELETE" });
  const k = instanceCreateArgs("k", "K", { ...target, onDemand: true, imageFamily: "", terminate: "STOP" });
  assert.equal(b[b.indexOf("--image-project") + 1], target.project);
  assert.equal(k[k.indexOf("--image-project") + 1], "ubuntu-os-cloud");
  assert.equal(b[b.indexOf("--instance-termination-action") + 1], "DELETE");
  assert.equal(k[k.indexOf("--instance-termination-action") + 1], "STOP");
  assert.notEqual(
    b[b.indexOf("--max-run-duration") + 1],
    k[k.indexOf("--max-run-duration") + 1],
    "the bake needs a longer TTL than a build",
  );
  const disk = (args: string[]) => parseInt(args[args.indexOf("--boot-disk-size") + 1]);
  assert.equal(disk(k), 50, "an image from a larger disk would fail every launcher that creates 50 GB ones");
  assert.ok(disk(b) > disk(k));
});

// --reap is layer 3, the safety net. With ~20 agents sharing one GCP project, a reap with no
// age gate destroys a sibling's in-flight build — the net becoming the hazard.
void test("reap treats only VMs older than the bake TTL as stray", () => {
  const now = Date.parse("2026-07-28T12:00:00Z");
  assert.equal(isStray("2026-07-28T11:59:00Z", now, 90 * 60_000), false, "a 1-minute-old VM is someone's live build");
  assert.equal(isStray("2026-07-28T10:00:00Z", now, 90 * 60_000), true, "2h old is past every TTL");
  assert.equal(isStray("not-a-timestamp", now, 90 * 60_000), false, "unparseable age must never read as abandoned");
});

void test("filterSourceFiles drops the node-suite submodule and keeps everything else", () => {
  const out = filterSourceFiles(
    ["Cargo.toml", "crates/nub-cli/src/main.rs", "tests/node-suite", "tests/node-suite/test/x.js", "tests/pnp/run.sh", ""],
  );
  assert.deepEqual(out, ["Cargo.toml", "crates/nub-cli/src/main.rs", "tests/pnp/run.sh"]);
});


// A command the bake doesn't warm compiles cold on every builder, and nothing else would say so: the
// clippy job once shared not one artifact with the image. The bake warms a `cargo test` with `--no-run`.
void test("the bake compiles every cargo command that a job runs", () => {
  const cargoLines = (script: string) => script.split("\n").filter((l) => /^\(?(cd [^&]+&& )?cargo /.test(l));
  for (const job of ["clippy", "test", "adhoc"]) {
    const lines = cargoLines(jobScript(job, "fast"));
    assert.ok(lines.length >= 2, `parse broke: found only ${lines.join(", ") || "nothing"} in ${job}`);
    for (const cmd of lines) assert.ok(WARMED.some((w) => w.replace(" --no-run", "") === cmd), `the bake doesn't warm the ${job} job's \`${cmd}\``);
  }
  const bake = bakeScript("0".repeat(40));
  for (const cmd of WARMED) {
    assert.ok(bake.includes(`\n${cmd}\n`), `the bake script lacks \`${cmd}\``);
    for (const part of cmd.split(" && ").filter((p) => /\bcargo test\b/.test(p))) {
      assert.match(part.split(" -- ")[0], / --no-run( |\)|$)/, `the bake would run the tests of \`${cmd}\``);
    }
  }
});

// The settings are the bake's as much as the jobs': the vendored-runtime grant, the umask and the
// disposable-host marker all come with PREPARE, and a bake that set its own once lost one of them.
void test("the bake prepares the tree as a job does", () => {
  const prepare = jobScript("clippy", "fast").split("\ncargo clippy")[0];
  assert.ok(bakeScript("0".repeat(40)).startsWith(prepare));
});

void test("the same VM name in another project has independent state", () => {
  const name = "nub-builder-x-1-abcd";
  const key = vmKeyPath("example-builds", name);
  assert.notEqual(key, vmKeyPath("other-builds", name));
  assert.ok(key.endsWith(join("projects", "example-builds", name, "id_ed25519")));
  assert.throws(() => vmKeyPath("example-builds", "../other-builds/" + name), /Invalid VM name/);
});

// A builder has its own throwaway key, so no connection to one may
// consult that agent: `IdentitiesOnly` alone does not stop ssh asking it, `IdentityAgent=none`
// does. rsync's `-e` is a separate string and is checked separately.
void test("every connection to a VM offers only that VM's key and never asks the SSH agent", () => {
  const key = vmKeyPath("example-builds", "nub-builder-x-1-abcd");
  const args = sshArgs(key);
  assert.equal(args[args.indexOf("-i") + 1], key);
  assert.ok(args.includes("IdentityAgent=none"), "must not consult the login's SSH agent");
  assert.ok(args.includes("IdentitiesOnly=yes"), "must offer only the VM's key");
  assert.ok(args.includes("StrictHostKeyChecking=no"), "host-key handling is unchanged");
  const e = sshCommand(key);
  assert.match(e, /^ssh -i \S+ /);
  assert.match(e, /IdentityAgent=none/);
  assert.match(e, /IdentitiesOnly=yes/);
});

// The pure helpers above say nothing about the call sites. Every place the script spawns ssh
// (or hands rsync an ssh command) must build it from sshArgs/sshCommand, and gcloud must only
// ever run as an argument to keyward, never as a spawned command of its own.
void test("every ssh spawn uses sshArgs, and gcloud only ever runs through keyward", () => {
  const src = readFileSync(new URL("./remote-build.ts", import.meta.url), "utf8");
  const spawns = [...src.matchAll(/execFile(?:Async)?\(\s*"ssh",\s*\[([^\]]*)\]/g)];
  assert.ok(spawns.length >= 3, `found only ${spawns.length} ssh spawns — the parse broke`);
  for (const [, argList] of spawns) assert.match(argList, /\.\.\.sshArgs\(key\)/, `ssh spawned without sshArgs: [${argList}]`);
  // Every push to a VM takes its -e from sshCommand and goes through upload(): a slot, --bwlimit,
  // and the byte count the ceiling holds. The definition's parameter list holds type annotations.
  const pushes = [...src.matchAll(/rsyncPushArgs\(([^)]*)\)/g)].filter((m) => !m[1].includes(":"));
  assert.ok(pushes.length >= 3, `found only ${pushes.length} rsync pushes — the parse broke`);
  for (const [, argList] of pushes) assert.match(argList, /sshCommand\(key$/, `rsync's -e must come from sshCommand: (${argList})`);
  assert.equal([...src.matchAll(/upload\(rsyncPushArgs\(/g)].length, pushes.length, "an rsync push that skips upload() escapes the slots and the ceiling");
  assert.doesNotMatch(src, /\.\.\.SSH_OPTS,\s*`/, "a bare SSH_OPTS spread skips IdentityAgent=none");
  assert.doesNotMatch(src, /execFile(?:Async|Sync)?\(\s*"gcloud"/, "gcloud must run as `keyward -- gcloud`");
  assert.match(src, /execFileAsync\("keyward", full/);
});

void test("the boot reason names the provisioning model and the job", () => {
  assert.equal(bootReason({ job: "clippy", onDemand: false }), "boot a spot VM for the clippy job");
  assert.equal(bootReason({ job: "test", onDemand: true }), "boot an on-demand VM for the test job");
});

// `--attach` exits 75 to mean "still running, call again", and callers loop on it. A finished
// job that exited 75 itself must not read that way, or its failure is never reported.
void test("--attach reports a finished job with its own code, never the still-running 75", () => {
  assert.equal(finishedJobExitCode("0"), 0);
  assert.equal(finishedJobExitCode("101"), 101);
  assert.equal(finishedJobExitCode("75"), 1, "a job's own 75 must not read as still running");
});

// The delta sync, end to end with no VM: a base commit, a worktree edited every way a thread edits
// one, planned as a job plans it, then applied as a VM applies it, from a `file://` fetch in place of
// GitHub. The manifest is the proof a job relies on, so this pins both halves: the delta hashes as a
// full sync does, and a difference the delta missed would fail the job rather than build a wrong tree.
// `--self-test` runs the same on the real tree, with rsync and the upload slots, on the dev machine.
void test("a delta applied as a VM applies it hashes as a full sync does, and a planted difference does not", (t) => {
  const tmp = mkdtempSync(join(tmpdir(), "nub-sync-"));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  const repo = join(tmp, "repo");
  mkdirSync(repo);
  const git = (...args: string[]) =>
    execFileSync("git", ["-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", ...args], {
      cwd: repo,
      encoding: "utf8",
      env: { ...process.env, GIT_COMMON_DIR: undefined, GIT_DIR: undefined, GIT_WORK_TREE: undefined, GIT_INDEX_FILE: undefined },
    }).trim();
  const put = (path: string, body: string) => {
    mkdirSync(dirname(join(repo, path)), { recursive: true });
    writeFileSync(join(repo, path), body);
  };
  git("init", "-q");
  put(".gitignore", "/target/\n");
  for (const f of ["committed.txt", "staged.txt", "unstaged.txt", "removed.txt", "mode.sh", "becomes-link.txt", "untouched.txt"]) put(f, `${f}\n`);
  for (const f of ["gone/a.txt", "gone/b.txt", "gone/deeper/c.txt"]) put(f, `${f}\n`);
  git("add", "-A");
  // Where nub's submodule sits: a gitlink, which checks out on the VM as an empty directory.
  git("update-index", "--add", "--cacheinfo", `160000,${"1".repeat(40)},tests/node-suite`);
  git("commit", "-q", "--no-verify", "-m", "base");
  const base = git("rev-parse", "HEAD");
  git("remote", "add", "origin", "git@github.com:nubjs/nub.git");
  git("update-ref", "refs/remotes/origin/main", base);

  put("committed.txt", "committed.txt\na commit GitHub lacks\n");
  git("commit", "-q", "--no-verify", "-am", "head");
  put("staged.txt", "staged.txt\nstaged\n");
  git("add", "staged.txt");
  put("unstaged.txt", "unstaged.txt\nunstaged\n");
  rmSync(join(repo, "removed.txt"));
  rmSync(join(repo, "gone"), { recursive: true });
  chmodSync(join(repo, "mode.sh"), 0o755);
  rmSync(join(repo, "becomes-link.txt"));
  symlinkSync("untouched.txt", join(repo, "becomes-link.txt"));
  put("new/deeper/note.txt", "an untracked file\n");
  put("target/ignored.bin", "ignored\n");

  const plan = planSync(repo, join(tmp, "plan"), join(tmp, "up"), "delta");
  assert.equal(plan.base, base, "the base is where HEAD meets origin/main");
  assert.deepEqual([...plan.send].sort(), ["becomes-link.txt", "committed.txt", "mode.sh", "new/deeper/note.txt", "staged.txt", "unstaged.txt"]);
  assert.deepEqual([...plan.deleted].sort(), ["gone/a.txt", "gone/b.txt", "gone/deeper/c.txt", "removed.txt"], "a gitlink is no file to delete");
  assert.ok(!plan.files.includes("target/ignored.bin") && !plan.files.includes("tests/node-suite"));

  const home = join(tmp, "home");
  cpSync(join(tmp, "up"), home, { recursive: true });
  const vm = (...args: string[]) => execFileSync("bash", ["sync/sync.sh", ...args], { cwd: home, env: { ...process.env, HOME: home }, encoding: "utf8" }).trim();
  assert.equal(vm("base", base, `file://${join(repo, ".git")}`), "base");
  // What rsync -a does with the send list: content, mode and symlinks.
  for (const f of plan.send) {
    const from = join(repo, f);
    const to = join(home, "src", f);
    mkdirSync(dirname(to), { recursive: true });
    rmSync(to, { force: true });
    if (lstatSync(from).isSymbolicLink()) symlinkSync(readlinkSync(from), to);
    else {
      copyFileSync(from, to);
      chmodSync(to, lstatSync(from).mode & 0o777);
    }
  }
  assert.equal(vm("verify"), plan.hash, "the VM's tree must hash as a full sync of the worktree does");
  appendFileSync(join(home, "src", "untouched.txt"), "\n");
  assert.notEqual(vm("verify"), plan.hash, "a byte the delta did not carry must fail the job");
  assert.equal(vm("base", base, `file://${join(repo, ".git")}`), "base");
  mkdirSync(join(home, "src", "left-behind"));
  assert.notEqual(vm("verify"), plan.hash, "an empty directory a full sync would not make must fail the job");

  // A base the remote cannot serve leaves an empty tree for the whole-tree upload.
  assert.equal(vm("base", "0".repeat(40), `file://${join(repo, ".git")}`), "nobase");
  assert.deepEqual(execFileSync("ls", ["-A", join(home, "src")], { encoding: "utf8" }), "");
});

// Cargo trusts file times, so the times a sync leaves are what stands between a warm image and a job
// that tests the image's code instead of the caller's. An edit made before the bake and sent after it
// carries a time older than the bake, and must still be dated now.
void test("a synced file is dated old only when the image compiled the same content", (t) => {
  const home = mkdtempSync(join(tmpdir(), "nub-times-"));
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const put = (path: string, body: string) => {
    mkdirSync(dirname(join(home, path)), { recursive: true });
    writeFileSync(join(home, path), body);
    utimesSync(join(home, path), new Date("2026-01-01"), new Date("2026-01-01"));
  };
  const resolver = "vendor/aube/crates/aube-resolver";
  mkdirSync(join(home, "sync"));
  writeFileSync(join(home, "sync/sync.sh"), SYNC_SH);
  writeFileSync(join(home, "sync/manifest.mjs"), MANIFEST_MJS);
  writeFileSync(join(home, "sync/times.mjs"), TIMES_MJS);
  const verify = () => execFileSync("bash", ["sync/sync.sh", "verify"], { cwd: home, env: { ...process.env, HOME: home } });
  const dated = (path: string) => {
    const { mtimeMs } = lstatSync(join(home, "src", path));
    return mtimeMs === Date.parse(SOURCE_TIME) ? "source" : Date.now() - mtimeMs < 60_000 ? "now" : new Date(mtimeMs).toISOString();
  };

  for (const f of ["same.rs", "edited.toml", "dir/gone.rs", "dir/kept.rs", `${resolver}/build.rs`]) put(`src/${f}`, f);
  verify();
  assert.equal(dated("same.rs"), "now", "with no bake to match, every file is new");

  mkdirSync(join(home, "baked"));
  copyFileSync(join(home, "sync/vm-manifest.txt"), join(home, "bake.txt"));
  const freshVm = () => copyFileSync(join(home, "bake.txt"), join(home, "baked/manifest.txt"));
  freshVm();
  put(`baked/generated/${resolver}/data/primer.json`, "generated");
  put("src/edited.toml", "an edit older than the bake");
  put("src/added.rs", "an untracked file");
  rmSync(join(home, "src/dir/gone.rs"));
  verify();
  assert.deepEqual(
    Object.fromEntries(["same.rs", "edited.toml", "added.rs", "dir/kept.rs", "dir", `${resolver}/data/primer.json`].map((f) => [f, dated(f)])),
    { "same.rs": "source", "edited.toml": "now", "added.rs": "now", "dir/kept.rs": "source", dir: "now", [`${resolver}/data/primer.json`]: "source" },
  );
  put("src/edited.toml", "edited.toml");
  verify();
  assert.equal(dated("edited.toml"), "now", "a second sync that restores a file must compile it: the output is the edited one's");

  // Its build script stamps the data's own time into the crate, so whatever runs that script again
  // must find the real time; and a changed generator must generate.
  rmSync(join(home, "src", resolver, "data"), { recursive: true });
  put("src/Cargo.lock", "a dependency moved");
  freshVm();
  verify();
  assert.equal(dated(`${resolver}/data/primer.json`), "2026-01-01T00:00:00.000Z");
  rmSync(join(home, "src", resolver, "data"), { recursive: true });
  put(`src/${resolver}/build.rs`, "a new generator");
  freshVm();
  verify();
  assert.ok(!existsSync(join(home, "src", resolver, "data")), "data the changed generator didn't write");
});

void test("a sync with no base GitHub has sends the whole tree", (t) => {
  const repo = mkdtempSync(join(tmpdir(), "nub-sync-"));
  t.after(() => rmSync(repo, { recursive: true, force: true }));
  execFileSync("git", ["init", "-q"], { cwd: repo });
  writeFileSync(join(repo, "a.txt"), "a\n");
  const plan = planSync(repo, join(repo, ".plan"), join(repo, ".up"), "delta");
  assert.equal(plan.base, "");
  assert.match(plan.why, /origin is unset/);
  assert.deepEqual(plan.send, plan.files);
});

// One ssh per poll reads the rc and then the log. A poll that lands mid-write must hold back the
// partial last line until the next poll; a poll that sees the rc has the whole log and prints it all.
void test("an --attach poll holds back a partial line until the job has finished", () => {
  assert.match(pollCommand(41), /cat \$HOME\/remote-build-job\.rc.*; tail -n \+42 \$HOME\/remote-build-job\.log/);
  assert.deepEqual(parsePoll("rc=\none\ntwo\npart"), { rc: "", lines: ["one", "two"] });
  assert.deepEqual(parsePoll("rc=\none\n"), { rc: "", lines: ["one"] });
  assert.deepEqual(parsePoll("rc=\n"), { rc: "", lines: [] });
  assert.deepEqual(parsePoll("rc=0\none\nlast"), { rc: "0", lines: ["one", "last"] });
  assert.deepEqual(parsePoll("rc=101\none\n"), { rc: "101", lines: ["one"] });
});

// VM ownership is a BSD lockf flock, so these run where the launcher runs: macOS. CI's
// remote-build-launcher job runs this file on macOS; test:scripts' Ubuntu leg skips them.
const noLockf = process.platform === "darwin" ? false : "VM ownership uses BSD lockf, which only macOS ships";
const remoteBuild = new URL("./remote-build.ts", import.meta.url).href;

// A separate process that claims `dir`, prints `owned` or `held: <owner>`, then keeps what it
// got until the file `release` exists.
function claimant(dir: string, release: string) {
  const code = `
    import { existsSync } from "node:fs";
    import { claimVm } from ${JSON.stringify(remoteBuild)};
    const r = await claimVm(${JSON.stringify(dir)});
    console.log(r && "hold" in r ? "owned" : "held: " + (r ? r.heldBy : "no directory"));
    const wait = setInterval(() => {
      if (!existsSync(${JSON.stringify(release)})) return;
      clearInterval(wait);
      if (r && "hold" in r) r.release();
    }, 20);
  `;
  const child = spawn(process.execPath, ["--input-type=module", "-e", code], { stdio: ["ignore", "pipe", "inherit"] });
  const exited = new Promise((resolve) => child.once("exit", resolve));
  return { child, exited, line: firstLine(child) };
}

function firstLine(child: ChildProcess) {
  return new Promise<string>((resolve, reject) => {
    let out = "";
    child.stdout!.on("data", (d) => {
      out += d;
      if (out.includes("\n")) resolve(out.slice(0, out.indexOf("\n")));
    });
    child.once("exit", (code) => reject(new Error(`claimant exited ${code} before reporting: ${out}`)));
  });
}

// A released lock is free once lockf notices its pipe closed, which takes a moment.
async function claimWithin(dir: string, ms = 5_000) {
  const deadline = Date.now() + ms;
  for (;;) {
    const r = await claimVm(dir);
    if (r && "hold" in r) return r;
    if (Date.now() > deadline) assert.fail(`${dir} still not free after ${ms}ms: ${JSON.stringify(r)}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

void test("one process owns a VM at a time, however many claim it at once", { skip: noLockf }, async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "nub-owner-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const release = join(dir, "release");
  const claimants = Array.from({ length: 8 }, () => claimant(dir, release));
  t.after(() => claimants.forEach((c) => c.child.kill("SIGKILL")));
  const lines = await Promise.all(claimants.map((c) => c.line));
  assert.equal(lines.filter((l) => l === "owned").length, 1, lines.join("\n"));
  for (const l of lines.filter((l) => l !== "owned")) assert.match(l, /^held: (pid \d+, since \S+|another process)$/);
  writeFileSync(release, "");
  await Promise.all(claimants.map((c) => c.exited));
  (await claimWithin(dir)).release();
});

void test("a VM's owner dying frees it, with nothing left to clear", { skip: noLockf }, async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "nub-owner-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const owner = claimant(dir, join(dir, "never"));
  t.after(() => owner.child.kill("SIGKILL"));
  assert.equal(await owner.line, "owned");
  const refused = await claimVm(dir);
  assert.ok(refused && "heldBy" in refused && refused.heldBy.startsWith(`pid ${owner.child.pid},`), JSON.stringify(refused));
  owner.child.kill("SIGKILL");
  await owner.exited;
  (await claimWithin(dir)).release();
  assert.equal(await claimVm(join(dir, "deleted-with-its-vm")), undefined);
});

// The delete in --attach and --reap runs with the owner's pipe passed in, so a launcher killed
// mid-delete cannot hand the VM to a second collector, whose delete would be a second request.
void test("a delete started by a VM's owner keeps it owned until the delete returns", { skip: noLockf }, async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "nub-owner-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const owner = await claimVm(dir);
  assert.ok(owner && "hold" in owner);
  const done = join(dir, "done");
  // Stands in for the delete; it also ends when the test's directory is cleaned up.
  const deleting = execHeld("/bin/sh", ["-c", 'while [ ! -e "$0" ] && [ -d "$1" ]; do sleep 0.05; done', done, dir], owner.hold, 30_000);
  owner.release();
  const during = await claimVm(dir);
  assert.ok(during && "heldBy" in during, `the delete in flight still owns the VM: ${JSON.stringify(during)}`);
  writeFileSync(done, "");
  await deleting;
  (await claimWithin(dir)).release();
});

void test("a published bake leaves the newest images to step back to and no candidate, and touches no other family", () => {
  const list = ["c1 nub-builder-candidate", "i4 nub-builder", "n1 nub-builder-next", "i3 nub-builder", "i2 nub-builder", "c0 nub-builder-candidate", "i1 nub-builder", ""];
  assert.deepEqual(imagesToDelete(list.join("\n").replaceAll(" ", "\t")), ["i1", "c1", "c0"]);
  assert.deepEqual(imagesToDelete(""), []);
});

void test("a bake is due once main's build inputs changed and the last one is hours old", () => {
  const now = Date.parse("2026-12-22T12:00:00Z");
  const ago = (hours: number) => now - hours * 3_600_000;
  assert.equal(bakeIsDue({}, "b", now), true, "no bake on record");
  assert.equal(bakeIsDue({ created: ago(7), inputs: "a" }, "b", now), true);
  assert.equal(bakeIsDue({ created: ago(700), inputs: "b" }, "b", now), false, "nothing to compile has changed");
  assert.equal(bakeIsDue({ created: ago(1), inputs: "a" }, "b", now), false, "the last is recent");
  assert.equal(bakeIsDue({ created: ago(7), inputs: "a", started: ago(0.5) }, "b", now), false, "one that started and never finished holds the next back");
});
