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
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { appendFileSync, chmodSync, copyFileSync, cpSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, readlinkSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { parseArgs, jobScript as rawJobScript, instanceCreateArgs, filterSourceFiles, rsyncPushArgs, placementCandidates, isStray, remoteJobCommand, sshArgs, sshCommand, vmKeyPath, bootReason, finishedJobExitCode, readProject, planSync, parsePoll, pollCommand, claimVm, execHeld } from "./remote-build.ts";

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
  const b64 = Buffer.from("echo probe").toString("base64");
  const s = jobScript("adhoc", "fast", b64);
  assert.match(s, /crates\/nub-native && cargo build/, "the placeholder addon would be dlopen'd for real");
  assert.match(s, /cp "\$CARGO_TARGET_DIR\/debug\/libnub_native\.so" runtime\/addons\/nub-native\.node/);
  assert.match(s, /\ncargo build -p nub-cli --profile fast\n/, "the payload needs a binary to run");
  assert.ok(s.includes(b64), "the payload must ship inside the job script");
  assert.match(s, /base64 -d > "\$HOME\/adhoc-job\.sh"/, "the payload must land on disk, never stdin");
  assert.match(
    s,
    /unset NUB_ALLOW_INCOMPLETE_RUNTIME\nNUB_BIN="\$CARGO_TARGET_DIR\/fast\/nub" bash "\$HOME\/adhoc-job\.sh"/,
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
      project: "example-builds", machine: "c3-standard-8", zone: "us-central1-a", onDemand: !spot, fromImage: spot, terminate,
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
  const b = instanceCreateArgs("b", "K", { ...target, onDemand: false, fromImage: true, terminate: "DELETE" });
  const k = instanceCreateArgs("k", "K", { ...target, onDemand: true, fromImage: false, terminate: "STOP" });
  assert.equal(b[b.indexOf("--image-project") + 1], target.project);
  assert.equal(k[k.indexOf("--image-project") + 1], "ubuntu-os-cloud");
  assert.equal(b[b.indexOf("--instance-termination-action") + 1], "DELETE");
  assert.equal(k[k.indexOf("--instance-termination-action") + 1], "STOP");
  assert.notEqual(
    b[b.indexOf("--max-run-duration") + 1],
    k[k.indexOf("--max-run-duration") + 1],
    "the bake needs a longer TTL than a build",
  );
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


// THE DRIFT THIS TOOL ALREADY PAID FOR, now mechanically enforced. The bake warmed
// `cargo build -p nub-cli --profile fast` while the clippy job ran
// `cargo clippy --all-targets --all-features --profile fast`. Cargo fingerprints on the command
// shape, so those artifacts were unusable for four independent reasons at once — different
// driver, different profile directory, different package scope, different feature set — and the
// image advertised warm while every builder cold-compiled. Three separate comments asked the
// next person to keep these in lockstep; none of them could fail. This can.
//
// Reads the bake block out of the SOURCE rather than importing it: the warm script is a
// template literal local to `buildImage`, and extracting it into an exported function means
// re-emitting a body that contains escaped backticks — which silently truncated it when tried.
// Prefix matching, not equality: the bake may warm MORE than the job runs, and `cargo test` is
// deliberately warmed as `cargo test --workspace --no-run`, which stops at link.
void test("the bake warms every cargo invocation the jobs actually run", () => {
  const src = readFileSync(new URL("./remote-build.ts", import.meta.url), "utf8");
  const from = src.indexOf("const warm = `set -euxo pipefail");
  const to = src.indexOf('echo "warm target dir', from);
  assert.ok(from > 0 && to > from, "could not locate the bake's warm block in the source");
  const bake = src.slice(from, to);

  const cargoLines = (script: string) =>
    script
      .split("\n")
      .map((l) => l.trim())
      .filter((l) => !l.startsWith("#") && !l.startsWith("//") && /(^|\W)cargo\s/.test(l))
      .map((l) => l.split("||")[0].trim());

  const warmed = cargoLines(bake);
  assert.ok(warmed.length >= 4, `only found ${warmed.length} cargo lines in the bake — parse broke`);

  // Prefix alone is not enough: a bake-side flag that changes the artifact universe still
  // prefix-matches. `cargo test --release --workspace --no-run` satisfies `cargo test` while
  // targeting a different directory entirely — the exact class this test exists to catch — so
  // the profile is compared explicitly. Absent flags mean cargo's default, `dev`.
  // The tails matter: two of the four bake legs are subshells, so a flag can be followed by
  // `)` rather than whitespace or end-of-string. A `(\s|$)` probe reads
  // `(cd crates/nub-native && cargo build --release)` as profile "dev" and waves it through.
  const profileOf = (cmd: string) =>
    /(^|\s)--release([\s)]|$)/.test(cmd) ? "release" : (cmd.match(/--profile\s+([^\s)]+)/)?.[1] ?? "dev");

  for (const job of ["clippy", "test", "adhoc"]) {
    for (const line of cargoLines(jobScript(job, "fast"))) {
      // --no-fail-fast changes which tests run, never what cargo compiles.
      const cmd = line.replace(" --no-fail-fast", "");
      const match = warmed.find((w) => w.startsWith(cmd));
      assert.ok(
        match,
        `bake does not warm jobScript(${job})'s \`${cmd}\` — builders will cold-compile it. ` +
          `Bake warms:\n  ${warmed.join("\n  ")}`,
      );
      assert.equal(
        profileOf(match),
        profileOf(cmd),
        `bake warms \`${match}\` but jobScript(${job}) runs \`${cmd}\` — different profile, ` +
          `so different target directory, so the warmed artifacts are unusable`,
      );
    }
  }
});

// The lockstep test above reads the SOURCE, so it validates warm lines whether or not they
// ship. An UNESCAPED backtick inside the warm template literal closes it early; the rest of
// the block rides an ||-short-circuited tagged template that never evaluates, so `warm`
// silently ships only the prefix — cargo fetch ran, no warm-up compiled, and the bake would
// have imaged a cold builder as warm. Found live 2026-09-01: a comment's || true in raw
// backticks truncated the block at the exact line that says "must not be SILENT".
void test("the bake's warm block contains no raw backtick to truncate the shipped script", () => {
  const src = readFileSync(new URL("./remote-build.ts", import.meta.url), "utf8");
  const opener = "const warm = `set -euxo pipefail";
  const from = src.indexOf(opener);
  const to = src.indexOf('echo "warm target dir', from);
  assert.ok(from > 0 && to > from, "could not locate the bake's warm block in the source");
  const body = src.slice(from + opener.length, to);
  const raw = body.match(/(?<!\\)`/g) || [];
  assert.equal(raw.length, 0, "a raw backtick inside the warm template literal truncates the shipped script at that point");
});

// The command lockstep above says nothing about the ENVIRONMENT those commands run in, and
// the bake carries its own prep rather than reusing PREPARE. `--all-features` turns on
// `embed-runtime`, whose build.rs rejects a runtime staged without the vendored node_modules,
// so a grant present in one prep and absent from the other fails the bake's warm-up legs —
// which are deliberately best-effort, so the bake would publish a silently COLD image.
void test("the bake and the job prep both grant the vendored-runtime opt-out", () => {
  const src = readFileSync(new URL("./remote-build.ts", import.meta.url), "utf8");
  const from = src.indexOf("const warm = `set -euxo pipefail");
  const to = src.indexOf('echo "warm target dir', from);
  assert.ok(from > 0 && to > from, "could not locate the bake's warm block in the source");

  const GRANT = "export NUB_ALLOW_INCOMPLETE_RUNTIME=1";
  assert.match(
    src.slice(from, to),
    new RegExp(GRANT.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")),
    "the bake's warm block does not grant NUB_ALLOW_INCOMPLETE_RUNTIME — its --all-features " +
      "warm-up legs will fail the vendored-runtime check and bake a cold image, silently",
  );
  assert.ok(
    jobScript("clippy", "fast").includes(GRANT),
    "jobScript(clippy) does not carry NUB_ALLOW_INCOMPLETE_RUNTIME — the remote gate will " +
      "panic in build.rs instead of linting",
  );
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
