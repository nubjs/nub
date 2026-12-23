#!/usr/bin/env node
// remote-build — run a Nub Rust build or gate on an ephemeral GCE spot VM.
//
// Runs under BOTH plain Node (type-stripping) and nub:
//   node scripts/remote-build.ts --job build
//   nub  scripts/remote-build.ts --job clippy
//
// Erasable TypeScript only (no enums/namespaces/parameter-properties) so plain
// modern `node` runs it with no build step — same constraint as the other scripts/*.ts.
//
// Concurrent builds across worktrees contend for one disk, even when CPU is
// available. Each remote builder gets its own disk.
//
// WHAT GOES REMOTE: every build and test. Nothing is built or tested on the dev Mac
// (AGENTS.md). Measured on n2-standard-16:
//   warm incremental                      8.1s
//   cold `release`                        7m00s
//   clippy --all-targets --all-features   35.3s
//   cargo test -p nub-cli                 39.4s warm, 718 passed / 0 failed
// There is no job type for a bare compile check: clippy type-checks every target.
//
// LINUX-NATIVE ONLY, DELIBERATELY. An earlier version of this tool also cross-compiled
// `aarch64-apple-darwin` here via cargo-zigbuild plus hand-written Apple framework stub
// TBDs. That worked, but the stubs froze 371 symbols against a real export surface of
// ~8,700 (4.3%), and their upkeep was REACTIVE — the only way to learn a symbol was
// missing was a link failure after a full compile. A live example was already latent:
// the stubs carried `_SecTrustGetCertificateAtIndex` but not the replacement Apple's own
// headers point at, so a routine `security-framework` bump would have broken the build.
// macOS artifacts now come from `.github/workflows/mac-build.yml` + `scripts/mac-build.ts`,
// which build natively on a real macOS runner: no stubs, no pinned zig, complete SDK, and
// a correct deployment target (minos 11.0, where the cross-build forced 13.0).
//
// ORPHAN-PROOFING IS THE POINT, NOT A NICETY. Stray builders that outlive their launcher
// are the exact failure this repo keeps paying for. Three independent layers, because a
// local `finally` alone is defeated by SIGKILL:
//   1. `finally` + SIGINT/SIGTERM handlers delete the VM on the normal and interrupted paths.
//   2. Every VM carries `--max-run-duration` + `--instance-termination-action=DELETE`, so
//      GCE deletes it server-side even if this process dies outright. This is the layer
//      that actually holds.
//   3. Every VM is labelled `nub-builder=1`, so `--reap` can find and delete strays with
//      no local state at all.
// A build is never detached LOCALLY — a detached local build reparents to PID 1, outlives its
// launcher, and is not reaped by the harness. `--detach` is not that: it detaches on the
// disposable REMOTE VM, which is single-purpose and carries layer 2's hard TTL, so a forgotten
// job cannot outlive it or contend with anything here. See the DETACHED MODE block below.
//
// THE UPLOAD IS THE OTHER SHARED RESOURCE. Every byte a job sends leaves through this
// machine's one upload link, so a job takes its tree from GitHub and sends only what differs
// from it, under a machine-wide bandwidth cap. See WHAT A JOB UPLOADS below.

import { execFile, execFileSync, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { appendFileSync, chmodSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import type { Readable, Writable } from "node:stream";
import { promisify } from "node:util";
import { fileURLToPath } from "node:url";

const execFileAsync = promisify(execFile);

// Pin the target once per run, including signal cleanup. Neither the working
// directory nor a different checkout passed as --source selects a cloud project.
let project: string;

export function readProject(root: string): string {
  const config = spawnSync("git", ["--git-dir=.git", "config", "--local", "--get-all", "nub.gcloudProject"], {
    cwd: root, encoding: "utf8",
    // A common directory overrides --git-dir; a config file conflicts with --local.
    env: { ...process.env, GIT_COMMON_DIR: undefined, GIT_CONFIG: undefined },
  });
  if (config.error) throw config.error;
  const id = config.stdout.replace(/\r?\n$/, "");
  if (config.status !== 0 || !/^[a-z][a-z0-9-]{4,28}[a-z0-9]$/.test(id)) {
    throw new Error("Set one Google Cloud project ID in the builder clone: git config --local --replace-all nub.gcloudProject <project-id>");
  }
  return id;
}

// A single (zone, machine-type) pair is a single point of failure: GCE returns
// ZONE_RESOURCE_POOL_EXHAUSTED (STOCKOUT) for a specific shape in a specific zone, and
// spot capacity is exactly where that bites. A 10-way fanout asks for ten instances at
// once, so this is a routine occurrence, not an edge case — it took out the first bake.
// Candidates are tried in order until one is admitted: the cheapest per job, then larger and
// progressively more commodity shapes that are almost always available. Measured 2026-12-22 from
// boot to delete at spot prices: on c3d-standard-4 the test job took 9.9 min and 0.8 cents, and an
// ad hoc job of six builds 6.0 min and 0.5; on c3d-standard-8, 7.9 min and 1.2, and 5.2 min and
// 0.8. The builds left 12.9 of the smaller one's 16 GB of memory free.
const ZONES = ["us-central1-a", "us-central1-b", "us-central1-c", "us-central1-f"];
const MACHINE_FALLBACKS = ["c3d-standard-4", "c3d-standard-8", "c3-standard-8", "n2-standard-8", "n2d-standard-8", "e2-standard-8"];
// Quota shows up as prose ("Quota 'C3_CPUS' exceeded"), not a token — and a --fanout 10 of
// 8-vCPU shapes asks for 80 vCPUs at once, which is a realistic way to trip a per-FAMILY
// regional limit. Falling through to another machine family is exactly the right response.
const STOCKOUT = /ZONE_RESOURCE_POOL_EXHAUSTED|does not have enough resources|STOCKOUT|QUOTA_EXCEEDED|quota .*exceeded/i;
const IMAGE_FAMILY = "nub-builder";

// Not any real exit code — `--attach` returning this means "job still running, call again".
// Declared up here rather than beside the detached-mode code because HELP interpolates it,
// and HELP is evaluated at module load (a later `const` would be a TDZ ReferenceError).
const EX_STILL_RUNNING = 75;
// `--attach` refused because another process already owns the VM (sysexits' EX_UNAVAILABLE).
const EX_OWNED = 69;
const LABEL = "nub-builder";
// Ubuntu 24.04 is the base for the golden image.
const BASE_IMAGE_FAMILY = "ubuntu-2404-lts-amd64";
const BASE_IMAGE_PROJECT = "ubuntu-os-cloud";
const MACHINE_TYPE = MACHINE_FALLBACKS[0];
// A bake compiles for 20 minutes here and 40 on half the cores, at the same cost.
const BAKE_MACHINE = "c3d-standard-16";
// An image takes 22 GB, and the fixtures of some jobs filled the 26 GB that a 50 GB disk left. A job
// that fills its disk is lost, and 30 GB more costs under a twentieth of a cent on most jobs.
const DISK_GB = "80";
// The bake's stays at what launchers from before 2026-12-22 ask for: an image needs a disk at least
// as large as the one it was made from.
const BAKE_DISK_GB = "50";
const NODE_MAJOR = "26";
const SSH_USER = "nub";
// One throwaway key per VM, made when the VM is created and deleted with it. Nothing else can
// reach a builder, and no builder connection ever goes through the login's SSH agent.
// Older launchers sweep every directory under keys/ on --reap. Keep project
// state outside that tree, even when multiple checkouts share the same home.
const PROJECTS_ROOT = join(homedir(), ".cache", "nub", "remote-build", "projects");
// Server-side backstop (layer 2), for a job that hangs: one that has ended powers its VM off
// (IDLE_MINUTES). A job still running at the limit loses everything, and at 45m one VM in sixty got there, so
// it is as long as it can be under the 90 minutes after which --reap calls a VM a stray.
const MAX_RUN = "75m";
// The bake is longer (apt + rustup + cargo-install + a cold dependency compile) and must not
// be DELETEd — it stops the instance and images the disk. STOP is a valid termination action
// for --max-run-duration (gcloud documents it for "automatic instance termination", not only
// spot preemption), and stopping is exactly what the bake does next anyway. So layer 2 covers
// EVERY instance this tool creates; there is no exception to maintain.
const BAKE_MAX_RUN = "90m";
const UPKEEP_DIR = join(homedir(), ".cache", "nub", "remote-build", "upkeep");
const BAKE_STATE = join(UPKEEP_DIR, "bake.json");
const LAST_SWEEP = join(UPKEEP_DIR, "swept");
const SWEEP_EVERY_MINUTES = 30;
const BAKE_EVERY_HOURS = 6;
// A bake that failed, as one does while main's clippy is red, waits this long before the next.
const BAKE_RETRY_HOURS = 1;
const CANDIDATE_FAMILY = `${IMAGE_FAMILY}-candidate`;
const IMAGES_KEPT = 3;
// The most of a job's disk that an image and one run of its own commands may take: half of what an
// older launcher asks for, since a script that builds a second tree fills 20 GB.
const IMAGE_USED_GB = 24;

const HELP = `remote-build — run a nub CI gate on an ephemeral GCE spot VM

Usage:
  nub scripts/remote-build.ts [--job clippy|test] [options]
  nub scripts/remote-build.ts --job adhoc --script <file>   # build nub on the VM, run your script
  nub scripts/remote-build.ts --fanout <n>        # n concurrent builders + local-load sampling
  nub scripts/remote-build.ts --build-image       # bake the golden image
  nub scripts/remote-build.ts --reap              # delete stray builder VMs

Jobs:
  clippy   the full CI clippy gate (default)
  test     the whole-workspace test suite
  adhoc    build the real addon, then run YOUR --script at the synced repo root with
           NUB_BIN naming a nub built from the tree: a dev build, whose compile a cargo
           test in the script shares, or a fast one when the script says \`fast\`. A script
           that never names NUB_BIN doesn't wait for one. NUB_BIN carries DEFAULT features
           only, so a probe of a feature-gated command (\`nub compile\`) must build its
           own: \`cargo build -p nub-cli --features compile\` and then
           \$CARGO_TARGET_DIR/debug/nub -- never \$PWD/target, which this job never uses.
           For fixture probes and ad-hoc e2e sweeps (the ad-hoc-test loop) that need no
           macOS-specific behavior. The image carries Node ${NODE_MAJOR} + npm; a script
           installs any other reference tool itself.

For a macOS BINARY use scripts/mac-build.ts, which builds natively on a real macOS
runner. This tool is Linux-native gates only.

Options:
  --job <j>          Job to run (default: clippy).
  --script <file>    The local script an adhoc job runs on the VM (required for --job adhoc).
  --no-build         With --job adhoc: run the script with nothing built first, not even the addon.
                     It gets no NUB_BIN, and runtime/addons holds a placeholder. For a tree
                     where the addon does not compile yet. Cargo with --all-features also needs
                     NUB_ALLOW_INCOMPLETE_RUNTIME=1 in the script.
  --fanout <n>       Run n builders concurrently; samples local CPU/load throughout.
  --source <dir>     Worktree to build (default: the git root of the cwd).
  --machine <type>   GCE machine type (default: ${MACHINE_TYPE}, or ${BAKE_MACHINE} to bake).
  --image-family <f> The image family a job boots from or a bake adds to (default: ${IMAGE_FAMILY}).
                     Try a changed bake in a family of its own, such as ${IMAGE_FAMILY}-next.
  --on-demand        Use on-demand rather than spot provisioning.
  --keep             Do not delete the VM on exit (debugging; it still self-deletes at ${MAX_RUN}).
  --full-sync        Send the whole tree from this machine rather than fetching its base from GitHub.
  --self-test        Check the sync here, with no VM and nothing sent, then exit. Run it after
                     changing the sync.
  --build-image      Bake the golden image from --source, try a job on it, add it to its family, then exit.
  --upkeep           Bake origin/main if its build inputs have changed since the last bake and that
                     was over ${BAKE_EVERY_HOURS} hours ago; otherwise say so. Reaps too. Runs here until it is
                     done, about 30 minutes for a bake.
  --reap             Delete builder VMs older than 90m, or powered off for 30m, then exit.
  --reap-all         Delete EVERY builder VM, including live ones owned by other agents.
  --detach           Provision, sync, start the job on the VM, then EXIT (prints the name).
  --attach <name>    Stream + poll a --detach'd job; deletes the VM when it finishes.
                     Exits ${EX_STILL_RUNNING} if still running — just call it again.
                     Once finished, exits with the job's own code; a job's own ${EX_STILL_RUNNING} exits 1.
                     Exits ${EX_OWNED} without attaching while another --attach owns the VM.

Driving this from an agent harness? Use --detach/--attach. A foreground run is SIGKILLed at
the harness timeout (10 min max, 2 min default), which no signal handler can catch, so the
VM leaks and only the server-side TTL reclaims it.
  -h, --help         Show this help.

Project: set the target once per clone with \`git config --local nub.gcloudProject <project-id>\`.
Auth: every gcloud call runs as \`keyward --reason … -- gcloud …\`.
Each VM gets its own SSH key under ${PROJECTS_ROOT}/<project>, deleted with the VM.

Cost: spot ${MACHINE_TYPE} is about a cent per build. A stray cannot outlive ${MAX_RUN}.
`;

export function parseArgs(argv: string[]) {
  const a = {
    job: "clippy",
    profile: "",
    fanout: 1,
    source: "",
    script: "",
    build: true,
    machine: argv.includes("--build-image") ? BAKE_MACHINE : MACHINE_TYPE,
    imageFamily: IMAGE_FAMILY,
    onDemand: false,
    keep: false,
    fullSync: false,
    selfTest: false,
    buildImage: false,
    upkeep: false,
    reap: false,
    reapAll: false,
    detach: false,
    attach: "",
  };
  for (let i = 0; i < argv.length; i++) {
    const v = argv[i];
    if (v === "-h" || v === "--help") {
      process.stdout.write(HELP);
      process.exit(0);
    } else if (v === "--job") a.job = argv[++i];
    else if (v === "--profile") a.profile = argv[++i];
    else if (v === "--fanout") a.fanout = Number(argv[++i]);
    else if (v === "--source") a.source = argv[++i];
    else if (v === "--script") a.script = argv[++i];
    else if (v === "--no-build") a.build = false;
    else if (v === "--machine") a.machine = argv[++i];
    else if (v === "--image-family") a.imageFamily = argv[++i];
    else if (v === "--on-demand") a.onDemand = true;
    else if (v === "--keep") a.keep = true;
    else if (v === "--full-sync") a.fullSync = true;
    else if (v === "--self-test") a.selfTest = true;
    else if (v === "--build-image") a.buildImage = true;
    else if (v === "--upkeep") a.upkeep = true;
    else if (v === "--reap") a.reap = true;
    else if (v === "--reap-all") a.reapAll = true;
    else if (v === "--detach") a.detach = true;
    else if (v === "--attach") a.attach = argv[++i];
    else {
      process.stderr.write(`remote-build: unknown argument ${v}\n\n${HELP}`);
      process.exit(2);
    }
  }
  if (!["clippy", "test", "adhoc"].includes(a.job)) {
    process.stderr.write(`remote-build: --job must be clippy|test|adhoc\n`);
    process.exit(2);
  }
  // Required both ways: a bare `--job adhoc` has nothing to run, and `--script` on a gate
  // job would be silently ignored — the reader would believe their probe ran when only the
  // gate did. (`--script` as the FINAL argv element leaves it falsy, caught here too, same
  // trap as --attach below.) The file itself is read in main(), so a typo'd path fails
  // loudly before any VM is provisioned.
  if (a.job === "adhoc" && !a.script) {
    process.stderr.write(`remote-build: --job adhoc needs --script <file>\n`);
    process.exit(2);
  }
  if (a.script && a.job !== "adhoc") {
    process.stderr.write(`remote-build: --script only applies to --job adhoc\n`);
    process.exit(2);
  }
  if (!a.build && a.job !== "adhoc") {
    process.stderr.write(`remote-build: --no-build only applies to --job adhoc\n`);
    process.exit(2);
  }
  // Whitelisted for the same reason --job is: `profile` is interpolated into a script piped
  // to `bash -s` AND into an rsync REMOTE path (which the far side shell-expands). Not
  // attacker-reachable — you would already need argv control — but an unvalidated value
  // there turns a typo into a shell syntax error from inside a generated script.
  // Without this, `--machine` as the final argv element silently becomes the STRING
  // "undefined" and every create fails with `--machine-type undefined`.
  if (!a.machine || !/^[a-z0-9]+-[a-z0-9]+-\d+$/.test(a.machine)) {
    process.stderr.write(`remote-build: --machine must be a GCE machine type (e.g. ${MACHINE_TYPE})\n`);
    process.exit(2);
  }
  if (!a.imageFamily || !/^nub-builder(-[a-z0-9]+)*$/.test(a.imageFamily)) {
    process.stderr.write(`remote-build: --image-family must be ${IMAGE_FAMILY} or start with ${IMAGE_FAMILY}-\n`);
    process.exit(2);
  }
  // `--attach` as the FINAL argv element leaves `argv[++i]` undefined, so `a.attach` is falsy
  // and main() skips BOTH the attach and detach branches — a "collect my result" invocation
  // then falls through to the ordinary path and provisions a fresh VM for a full cold job.
  // Exactly the trap the --machine guard above exists for.
  if (argv.includes("--attach") && !a.attach) {
    process.stderr.write(`remote-build: --attach needs an instance name (e.g. --attach nub-builder-ms84mnyn-1-sfkm)\n`);
    process.exit(2);
  }
  if (!["", "dev", "fast", "release"].includes(a.profile)) {
    process.stderr.write(`remote-build: --profile must be dev|fast|release\n`);
    process.exit(2);
  }
  if (!Number.isInteger(a.fanout) || a.fanout < 1) {
    process.stderr.write(`remote-build: --fanout must be a positive integer\n`);
    process.exit(2);
  }
  return a;
}

// Keyward starts gcloud with an empty configuration. Each zonal command
// supplies its own zone; every command targets the same project.
async function gcloud(reason: string, args: string[], timeoutMs = 180_000, hold?: Writable) {
  // --quiet: with no terminal to answer it, a yes/no question from gcloud would wait out the timeout.
  const full = ["--reason", `nub remote-build: ${reason}`, "--", "gcloud", ...args, "--project", project, "--quiet"];
  try {
    // Almost no gcloud call here should ever take minutes; without the timeout a hung API call
    // hangs the whole run, and for the bake there is no server-side backstop to end it.
    // The one documented exception passes its own budget: `images create` (see the bake).
    const { stdout } = hold
      ? await execHeld("keyward", full, hold, timeoutMs)
      : await execFileAsync("keyward", full, { maxBuffer: 64 * 1024 * 1024, timeout: timeoutMs });
    return stdout.trim();
  } catch (e: any) {
    if (e?.code === "ENOENT") throw new Error("remote-build: keyward is not on PATH; every gcloud call runs through it.");
    throw e;
  }
}

// execFile, with `hold` duplicated into the child as fd 3, so the pipe stays open until the child
// exits even if this process dies first. keyward supervises gcloud to its end and closes no
// inherited descriptor, so a delete run this way holds its VM's ownership (claimVm) until gcloud
// returns.
export function execHeld(cmd: string, args: string[], hold: Writable, timeout: number): Promise<{ stdout: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { stdio: ["ignore", "pipe", "pipe", hold], timeout });
    let stdout = "";
    let stderr = "";
    child.stdout!.on("data", (d) => (stdout += d));
    child.stderr!.on("data", (d) => (stderr += d));
    child.on("error", reject);
    child.on("close", (code, signal) => {
      if (code === 0) resolve({ stdout });
      else reject(Object.assign(new Error(`${cmd} exited ${code ?? signal}: ${stderr.trim()}`), { code, stdout, stderr }));
    });
  });
}

function sh(cmd: string, args: string[], opts: Record<string, unknown> = {}) {
  return execFileSync(cmd, args, { encoding: "utf8", maxBuffer: 64 * 1024 * 1024, ...opts });
}

function repoRoot(from: string) {
  return sh("git", ["rev-parse", "--show-toplevel"], { cwd: from }).trim();
}

const SSH_OPTS = [
  "-o", "StrictHostKeyChecking=no",
  "-o", "UserKnownHostsFile=/dev/null",
  "-o", "LogLevel=ERROR",
  "-o", "ConnectTimeout=15",
  "-o", "ServerAliveInterval=30",
];

// Each VM gets only its own key. `IdentitiesOnly` alone still consults the SSH agent.
export function sshArgs(key: string) {
  return ["-i", key, "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none", ...SSH_OPTS];
}

// The same options as one string, for rsync's `-e`, which splits it on whitespace.
export function sshCommand(key: string) {
  return `ssh ${sshArgs(key).join(" ")}`;
}

function vmDir(target: string, name: string) {
  if (!/^[a-z][a-z0-9-]{0,62}$/.test(name)) throw new Error("Invalid VM name");
  return join(PROJECTS_ROOT, target, name);
}

export function vmKeyPath(target: string, name: string) {
  return join(vmDir(target, name), "id_ed25519");
}

// A fresh ed25519 key with no passphrase, private to this user. Instance names are unique, so
// a leftover key under the same name is a stale one and is replaced (ssh-keygen would
// otherwise stop to ask about overwriting it).
function makeVmKey(name: string) {
  const dir = vmDir(project, name);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  chmodSync(dir, 0o700);
  const key = vmKeyPath(project, name);
  sh("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-C", name, "-f", key], { stdio: ["ignore", "pipe", "pipe"] });
  chmodSync(key, 0o600);
  chmodSync(`${key}.pub`, 0o600);
  return key;
}

function dropVmKey(name: string) {
  rmSync(vmDir(project, name), { recursive: true, force: true });
}

// ONE OWNER PER VM. Collecting a job ends in deleting its VM, so two collectors on one VM send it
// two deletes: an --attach loop that outlived the call that started it did exactly that beside a
// second collector. Ownership is a flock on `owner.lock` in the VM's state directory, taken with
// lockf as the upload slots are. lockf runs a shell that waits on its stdin, a pipe from this
// process, and the kernel closes that pipe when this process ends however it ends (SIGKILL
// included), so the lock goes with its owner and no owner is ever stale. The directory is deleted
// with the VM, while held: a later claim then finds no directory, and none waits on the old file.
export type VmOwnership = { hold: Writable; release: () => void };

// The ownership, `{ heldBy }` naming the current owner, or undefined when the directory is gone.
export function claimVm(dir: string): Promise<VmOwnership | { heldBy: string } | undefined> {
  if (!existsSync(dir)) return Promise.resolve(undefined);
  const owner = join(dir, "owner");
  return new Promise((resolve, reject) => {
    const child = spawn("lockf", ["-k", "-t", "0", join(dir, "owner.lock"), "/bin/sh", "-c", "echo owned && exec cat >/dev/null"], {
      stdio: ["pipe", "pipe", "pipe"],
    });
    let out = "";
    let err = "";
    let owned = false;
    child.on("error", (e: Error) =>
      reject(
        (e as NodeJS.ErrnoException).code === "ENOENT"
          ? new Error("remote-build: lockf is not on PATH; VM ownership is taken with it (macOS ships /usr/bin/lockf).")
          : e,
      ),
    );
    child.stderr.on("data", (d) => (err += d));
    child.stdout.on("data", (d) => {
      out += d;
      if (owned || !out.includes("owned\n")) return;
      owned = true;
      writeFileSync(owner, `pid ${process.pid}, since ${new Date().toISOString()}\n`);
      // Held for this process's life, without keeping it alive.
      child.unref();
      for (const s of [child.stdin, child.stdout, child.stderr]) (s as (Writable | Readable) & { unref(): void }).unref();
      // destroy, not end: the pipe is a socketpair, and end() shuts it down for every
      // process holding it, a delete holding it through execHeld included. Closing only
      // this process's descriptor leaves the lock with whoever still holds one.
      resolve({ hold: child.stdin, release: () => child.stdin.destroy() });
    });
    // `close`, not `exit`: lockf's stderr may still be in flight when it exits.
    child.on("close", (code) => {
      if (owned) return;
      child.stdin.destroy();
      if (code === 75 && /already locked/.test(err)) {
        let heldBy = "another process";
        try {
          heldBy = readFileSync(owner, "utf8").trim() || heldBy;
        } catch {}
        resolve({ heldBy });
      } else if (!existsSync(dir)) resolve(undefined);
      else reject(new Error(`remote-build: could not take ownership of ${dir}: lockf exited ${code}: ${err.trim()}`));
    });
  });
}

const ADDRESS = "networkInterfaces[0].accessConfigs[0].natIP";

// A RUNNING status does not mean sshd is up — especially right after create. Poll the
// real thing (a successful command) rather than the status field, and surface the serial
// console on give-up, which diagnoses a wedged boot instantly where guessing does not.
async function waitForSsh(name: string, zone: string, ip: string, key: string, timeoutMs: number) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = "";
  while (Date.now() < deadline) {
    try {
      // ssh keeps the first value it is given: a VM still booting drops the connection, and waiting
      // the usual time out on it costs more than the boot has left.
      await execFileAsync("ssh", ["-o", "ConnectTimeout=3", ...sshArgs(key), `${SSH_USER}@${ip}`, "true"], { timeout: 20_000 });
      return;
    } catch (e: any) {
      lastErr = String(e?.stderr || e?.message || e);
      await new Promise((r) => setTimeout(r, 1000));
    }
  }
  let serial = "";
  try {
    serial = await gcloud(`read the serial console of ${name}, whose ssh never came up`, [
      "compute", "instances", "get-serial-port-output", name, "--zone", zone,
    ]);
    serial = serial.split("\n").slice(-25).join("\n");
  } catch {
    serial = "(serial console unavailable)";
  }
  throw new Error(`remote-build: ssh to ${name} (${ip}) never came up.\nlast: ${lastErr}\nserial tail:\n${serial}`);
}

export function instanceCreateArgs(
  name: string,
  pubKey: string,
  opts: { project: string; machine: string; zone: string; onDemand: boolean; imageFamily: string; terminate: "DELETE" | "STOP" },
) {
  const args = [
    "compute", "instances", "create", name,
    "--zone", opts.zone,
    "--machine-type", opts.machine,
    "--boot-disk-size", `${opts.terminate === "STOP" ? BAKE_DISK_GB : DISK_GB}GB`,
    "--boot-disk-type", "pd-balanced",
    "--labels", `${LABEL}=1`,
    // Only this key. A builder gets a public IP on the default network (which ships
    // default-allow-ssh from 0.0.0.0/0), so project-wide keys are needless extra reach.
    "--metadata", `ssh-keys=${SSH_USER}:${pubKey},block-project-ssh-keys=TRUE`,
    // No service account and no token on the box. Nothing a builder or the bake runs calls a
    // Google API, so a job (or a dependency's build script) gets no credential to find at the
    // metadata server. It also means creating one needs no `iam.serviceAccounts.actAs`: the
    // default compute account is what would otherwise be attached.
    "--no-service-account", "--no-scopes",
    "--format", `value(${ADDRESS})`,
  ];
  // Layer 2: GCE terminates the VM server-side no matter what happens to this process —
  // the only layer a SIGKILL cannot defeat. Builders DELETE (a merely-stopped VM still bills
  // its disk); the bake STOPs, because it images that disk immediately afterwards.
  args.push(
    "--max-run-duration", opts.terminate === "STOP" ? BAKE_MAX_RUN : MAX_RUN,
    "--instance-termination-action", opts.terminate,
  );
  if (opts.imageFamily) args.push("--image-family", opts.imageFamily, "--image-project", opts.project);
  else args.push("--image-family", BASE_IMAGE_FAMILY, "--image-project", BASE_IMAGE_PROJECT);
  if (!opts.onDemand) args.push("--provisioning-model", "SPOT");
  return args;
}

// Walks the (zone × machine-type) candidate grid until GCE admits one, and returns where
// it landed so every later call (describe/delete/serial) targets the right zone. Only
// stockout/quota errors advance the grid — any other failure is a real error and rethrows
// immediately rather than burning through every combination.
export function placementCandidates(preferredMachine: string) {
  // Not fewer cores than asked for, up to the 8 that every other family has here: a bake on 4 would
  // run into its time limit.
  const cores = (m: string) => Number(m.split("-").at(-1));
  const machines = [preferredMachine, ...MACHINE_FALLBACKS.filter((m) => m !== preferredMachine && cores(m) >= Math.min(8, cores(preferredMachine)))];
  const out: Array<{ zone: string; machine: string }> = [];
  for (const machine of machines) for (const zone of ZONES) out.push({ zone, machine });
  return out;
}

// What the Touch ID sheet says when a builder boots, e.g. "boot a spot VM for the clippy job".
export function bootReason(a: { job: string; onDemand: boolean }) {
  return `boot ${a.onDemand ? "an on-demand" : "a spot"} VM for the ${a.job} job`;
}

// Makes the VM's key first, since its public half goes into the create call, and drops it
// again if no VM comes of it. From here on the key lives exactly as long as the VM:
// deleteInstance takes it with the instance.
async function createInstance(
  name: string,
  opts: { why: string; machine: string; onDemand: boolean; imageFamily: string; terminate: "DELETE" | "STOP" },
  log: (s: string) => void = () => {},
) {
  const key = makeVmKey(name);
  const pubKey = readFileSync(`${key}.pub`, "utf8").trim();
  let lastErr: any;
  try {
    for (const { zone, machine } of placementCandidates(opts.machine)) {
      try {
        // A long budget: the first disk made from an image that has sat unused took over five
        // minutes, and giving up early leaves a VM booting with its key already deleted.
        const ip = await gcloud(`${opts.why} (${name}, ${machine} in ${zone})`, instanceCreateArgs(name, pubKey, { ...opts, project, machine, zone }), 480_000);
        writeFileSync(join(vmDir(project, name), "where"), JSON.stringify({ zone, ip }));
        return { zone, machine, key, ip };
      } catch (e: any) {
        const msg = String(e?.stderr || e?.message || e);
        if (!STOCKOUT.test(msg)) throw e;
        lastErr = e;
        log(`no ${machine} capacity in ${zone}, trying next`);
      }
    }
  } catch (e) {
    dropVmKey(name);
    throw e;
  }
  dropVmKey(name);
  throw new Error(`remote-build: no capacity for ${name} in any zone/machine combination.\n${lastErr?.message || lastErr}`);
}

// Every teardown path comes through here, so this is where a VM's key is deleted too. A
// failed delete keeps the key: the VM is still up until its TTL, and a re-run of --attach
// needs the key to try the delete again. `hold` is the caller's ownership of the VM (claimVm),
// which the delete then keeps until gcloud returns, even if this process is killed meanwhile.
async function deleteInstance(name: string, zone: string, hold?: Writable) {
  try {
    await gcloud(`delete the VM ${name}`, ["compute", "instances", "delete", name, "--zone", zone, "--quiet"], 180_000, hold);
    dropVmKey(name);
    return true;
  } catch (e: any) {
    const msg = String(e?.stderr || e?.message || e);
    // Spot preemption already deleted it server-side — expected, not a warning worth printing.
    if (/was not found|already being deleted/i.test(msg)) {
      dropVmKey(name);
      return true;
    }
    process.stderr.write(`remote-build: WARNING could not delete ${name} (${zone}): ${msg.split("\n")[0]}\n`);
    return false;
  }
}

// WHAT A JOB UPLOADS. Every byte a job sends leaves through this machine's one upload link,
// which pages, SSH sessions and every other agent's jobs share. Sending the whole tracked tree
// (3,741 files, 139 MB, about 50 MB once rsync compresses it) from dozens of jobs at once kept
// that link full for most of an hour. So a VM takes its tree from GitHub, over Google's network,
// and this machine sends only what differs:
//   - The base is where HEAD meets origin/main, a commit GitHub has, since main is never
//     rewritten. The VM fetches it shallowly into ~/base.git, outside the tree, so ~/src holds
//     no .git, as a full sync left none, and checks it out into ~/src.
//   - This machine sends the paths that differ from the base: commits since, staged and
//     unstaged edits, and untracked files that are not ignored. The VM deletes the base's paths
//     this tree lacks, then the directories that leaves empty.
//   - Before the job starts, both sides hash a manifest of the tree, every path with its kind
//     and content: this machine's over exactly what a full sync sends, the VM's over every path
//     ~/src holds. A mismatch fails the job and names the paths.
//   - A base GitHub cannot serve sends the whole tree, as every job did before; so does
//     --full-sync.
// Two checks keep it small. Each sync counts what rsync reports sending and fails past what its
// plan named, so a later change cannot quietly go back to sending the whole tree. And
// `--self-test` holds the common case to COMMON_CASE_BUDGET and proves the delta hashes as a
// full sync does, with no VM.
//
// The file list is an ALLOWLIST from `git ls-files`. An --exclude blocklist makes rsync walk
// the whole ~99 GB working tree (target/, node_modules/, .repos/) to decide what to skip, and it
// times out. `git ls-files` alone lists the INDEX, so an unstaged NEW file would never be synced
// and the remote would build a tree WITHOUT the change and report success: untracked files that
// are not ignored are unioned in. A tracked file deleted in the worktree is dropped, since rsync
// aborts the whole sync when it cannot open one (openrsync 2.6.9 has no --ignore-missing-args).
// tests/node-suite is a populated submodule (~795 MB) no job reads, and is dropped too.
export function filterSourceFiles(listed: string[], exists: (f: string) => boolean = () => true) {
  return [...new Set(listed)].filter((f) => f && !f.startsWith("tests/node-suite") && exists(f));
}

const REPO_URL = "https://github.com/nubjs/nub";
// What rsync sends past the files themselves: its protocol, and its file list.
const RSYNC_OVERHEAD = 64 * 1024;
const RSYNC_PER_FILE = 256;
// The most a job plans to send in the common case, a worktree a few edits from a commit GitHub
// has. `--self-test` holds both of its cases to it.
const COMMON_CASE_BUDGET = 256 * 1024;
// Every upload runs under --bwlimit in one of UPLOAD_SLOTS slots, so all of them together stay
// under 4 × 96 = 384 KiB/s and interactive traffic keeps the rest of the link. A delta holds a
// slot for a second or two. The slot directory is outside nub's own state on purpose: other
// projects' remote builds over the same link take the same slots, which makes the cap
// machine-wide, so keep the path, the count and the rate in step with theirs.
const UPLOAD_KIBPS = 96;
const UPLOAD_SLOTS = 4;
const UPLOAD_SLOT_DIR = join(homedir(), ".cache", "remote-build-upload-slots");
// What every sync sends first, from the plan's `up` directory into the VM's $HOME.
const SYNC_CONTROL = ["sync/sync.sh", "sync/manifest.mjs", "sync/times.mjs", "sync/deleted"];

// WHY A WARM IMAGE CANNOT HIDE AN EDIT. Cargo calls a crate of this repository, and a build script
// that watches a file, up to date when the file is no newer than the compiled output. An rsynced
// file keeps this machine's time, so one edited before a bake and sent after it would look older
// than the baked output, and the job would test the baked code and pass. So no time that reaches
// cargo is a real one:
//   - The bake dates everything it compiled BAKED_TIME, decades before any edit. A tree whose files
//     carry real times is then newer throughout, and every crate of this repository compiles again.
//     That is what a launcher from before this file set times gets, and it is safe.
//   - The bake keeps the manifest of the tree it compiled. After a sync proves the VM's tree,
//     TIMES_MJS dates each file by CONTENT: one the bake compiled is SOURCE_TIME, older than the
//     output, and any other is now. Only what differs from the baked tree compiles.
// An image with no manifest dates every file now. Both dates are past 1980, zip's first year, and
// before 1985, the date npm gives every file it packs.
export const SOURCE_TIME = "1980-01-02T00:00:00Z";
const BAKED_TIME = "1981-01-01T00:00:00Z";

// The VM's half of a sync, run from $HOME. src/ is the tree; sync/ holds what this machine sent.
export const SYNC_SH = String.raw`#!/usr/bin/env bash
# base <commit> <url>: check the commit out into src/ from a shallow fetch into base.git/, outside
# the tree, then delete what sync/deleted lists and the directories that leaves empty. Prints
# base, or nobase (and leaves src/ empty) when the fetch fails.
# verify: print the hash of src/'s manifest, write the manifest to sync/vm-manifest.txt, and date
# src/'s files by it.
set -euo pipefail
cd "$HOME"
case "$1" in
  base)
    rm -rf src base.git base.index
    mkdir src
    # The image holds the commit it was baked from, so the fetch brings only what differs from it.
    if [ -d baked/base.git ]; then cp -r baked/base.git base.git; else git init -q --bare base.git; fi
    limit=""
    if command -v timeout > /dev/null; then limit="timeout 300"; fi
    if ! $limit git --git-dir=base.git fetch -q --depth=1 --no-tags "$3" "$2" 2> sync/fetch.log; then
      echo nobase
      cat sync/fetch.log >&2
      rm -rf src base.git
      mkdir src
      exit 0
    fi
    GIT_DIR=base.git GIT_WORK_TREE=src GIT_INDEX_FILE="$HOME/base.index" git read-tree "$2"
    GIT_DIR=base.git GIT_WORK_TREE=src GIT_INDEX_FILE="$HOME/base.index" git checkout-index -a -f
    rm -f base.index
    while IFS= read -r -d '' path; do rm -f -- "src/$path"; done < sync/deleted
    # Also takes the submodule's gitlink, which checks out as an empty directory a full sync never makes.
    find src -mindepth 1 -type d -empty -delete
    echo base
    ;;
  verify)
    node sync/manifest.mjs src sync/vm-manifest.txt
    node sync/times.mjs
    ;;
esac
`;

// One manifest, run by node on both sides: here over the paths a full sync would send, on the VM
// over every path its tree holds, empty directories included, which a full sync never makes. Each
// line is a path's kind (f a file, x an executable one, l a symlink, d an empty directory), the
// SHA-256 of its content or link target, and the path, sorted. It writes the manifest to argv[3]
// and prints its hash.
export const MANIFEST_MJS = String.raw`import { createHash } from "node:crypto";
import { lstatSync, readdirSync, readFileSync, readlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
const [root, out, list] = process.argv.slice(2);
const sha = (data) => createHash("sha256").update(data).digest("hex");
const paths = [];
const walk = (rel) => {
  const entries = readdirSync(join(root, rel), { withFileTypes: true });
  if (rel && !entries.length) paths.push(rel);
  for (const e of entries) (e.isDirectory() ? walk : (p) => paths.push(p))(rel ? rel + "/" + e.name : e.name);
};
if (list) paths.push(...readFileSync(list, "utf8").split("\0").filter(Boolean));
else walk("");
const lines = [...new Set(paths)].sort().map((p) => {
  const full = join(root, p);
  const st = lstatSync(full);
  if (st.isSymbolicLink()) return "l " + sha(readlinkSync(full)) + " " + p;
  if (st.isDirectory()) return "d " + sha("") + " " + p;
  return (st.mode & 0o100 ? "x " : "f ") + sha(readFileSync(full)) + " " + p;
});
const text = lines.join("\n") + "\n";
writeFileSync(out, text);
process.stdout.write(sha(text) + "\n");
`;

// Run in $HOME by the VM after its manifest is written: dates src/ by content, as the comment on
// SOURCE_TIME says. A deleted path leaves nothing to date, so its nearest directory is dated now,
// which is what a build script watching that directory looks at.
//
// It also puts back what the bake generated inside src/, which git ignores and no sync carries:
// aube-resolver's package data, which its build script otherwise fetches from the npm registry on
// every job, and the placeholder addon. The script stamps the data's file time into the crate as
// the data's age, so the data is dated SOURCE_TIME only when nothing that could run the script
// again has changed, and keeps its own time otherwise. A changed generator generates afresh.
export const TIMES_MJS = String.raw`import { copyFileSync, existsSync, lstatSync, lutimesSync, mkdirSync, readdirSync, readFileSync, rmSync, utimesSync } from "node:fs";
import { dirname, join } from "node:path";
const SOURCE_TIME = new Date("${SOURCE_TIME}");
const now = new Date();
const parse = (file) => new Map(readFileSync(file, "utf8").split("\n").filter(Boolean).map((l) => [l.slice(l.indexOf(" ", 2) + 1), l.slice(0, l.indexOf(" ", 2))]));
const tree = parse("sync/vm-manifest.txt");
const baked = existsSync("baked/manifest.txt") ? parse("baked/manifest.txt") : undefined;
const times = new Map();
for (const [path, content] of tree) {
  times.set(path, baked?.get(path) === content ? SOURCE_TIME : now);
  for (let dir = dirname(path); dir !== "."; dir = dirname(dir)) if (!times.has(dir)) times.set(dir, baked ? SOURCE_TIME : now);
}
const changed = new Set([...tree.keys(), ...(baked?.keys() ?? [])].filter((p) => tree.get(p) !== baked?.get(p)));
for (const path of changed) {
  if (tree.has(path)) continue;
  let dir = dirname(path);
  while (dir !== "." && !existsSync(join("src", dir))) dir = dirname(dir);
  times.set(dir, now);
}
const RESOLVER = "vendor/aube/crates/aube-resolver/";
const generators = [RESOLVER + "build.rs", RESOLVER + "src/primer_schema.rs", "vendor/aube/scripts/generate-primer.mjs"];
const scriptRunsAgain = [...changed].some((p) => p.startsWith(RESOLVER) || /(^|\/)(Cargo\.(toml|lock)|config\.toml)$/.test(p));
const generated = baked && existsSync("baked/generated") ? readdirSync("baked/generated", { recursive: true, withFileTypes: true }) : [];
for (const entry of generated) {
  if (!entry.isFile()) continue;
  const from = join(entry.parentPath, entry.name);
  const path = from.slice("baked/generated/".length);
  const data = path.startsWith(RESOLVER);
  if (existsSync(join("src", path)) || (data && generators.some((p) => changed.has(p)))) continue;
  mkdirSync(join("src", dirname(path)), { recursive: true });
  copyFileSync(from, join("src", path));
  times.set(path, data && scriptRunsAgain ? lstatSync(from).mtime : SOURCE_TIME);
  for (let dir = dirname(path); dir !== "."; dir = dirname(dir)) if (!times.has(dir)) times.set(dir, SOURCE_TIME);
}
for (const [path, time] of times) {
  const full = join("src", path);
  (lstatSync(full).isSymbolicLink() ? lutimesSync : utimesSync)(full, time, time);
}
// From here on the compiled output is this tree's rather than the bake's, so a second sync into the
// VM must find no bake to match and date every file now.
rmSync("baked/manifest.txt", { force: true });
`;

export type SyncPlan = { base: string; why: string; files: string[]; send: string[]; deleted: string[]; filesBytes: number; sendBytes: number; hash: string };

const nulList = (out: string) => out.split("\0").filter(Boolean);

function bytesOf(root: string, paths: string[]) {
  let total = 0;
  for (const p of paths) total += lstatSync(join(root, p)).size;
  return total;
}

const kb = (bytes: number) => (bytes >= 1024 * 1024 ? `${(bytes / 1024 / 1024).toFixed(1)} MB` : `${Math.ceil(bytes / 1024)} KB`);

function git(source: string, args: string[]) {
  return sh("git", args, { cwd: source, stdio: ["ignore", "pipe", "pipe"] });
}

// None when origin is not nub's repository on GitHub or HEAD shares no commit with origin/main:
// the base must be a commit the VM can fetch from REPO_URL.
export function findBase(source: string): { base: string; why: string } {
  let origin = "";
  try {
    origin = git(source, ["remote", "get-url", "origin"]).trim();
  } catch {}
  if (!/github\.com[/:]nubjs\/nub(\.git)?\/?$/.test(origin)) return { base: "", why: `origin is ${origin || "unset"}, not ${REPO_URL}` };
  try {
    return { base: git(source, ["merge-base", "HEAD", "refs/remotes/origin/main"]).trim(), why: "" };
  } catch {
    return { base: "", why: "HEAD shares no commit with origin/main" };
  }
}

// What a sync of `source` sends. `dir` gets the lists rsync reads and this side's manifest; `up`,
// which goes to the VM's $HOME, gets SYNC_CONTROL.
export function planSync(source: string, dir: string, up: string, mode: "delta" | "full"): SyncPlan {
  for (const d of [dir, join(up, "sync")]) {
    rmSync(d, { recursive: true, force: true });
    mkdirSync(d, { recursive: true });
  }
  // Untracked files are listed once: the walk that finds them is the slow part in a checkout
  // beside a large ignored target/.
  const untracked = nulList(git(source, ["ls-files", "-z", "--others", "--exclude-standard"]));
  const files = filterSourceFiles(
    [...nulList(git(source, ["ls-files", "-z", "--cached"])), ...untracked],
    (f) => lstatSync(join(source, f), { throwIfNoEntry: false }) !== undefined,
  );
  const { base, why } = mode === "full" ? { base: "", why: "--full-sync" } : findBase(source);
  let send = files;
  let deleted: string[] = [];
  if (base) {
    const listed = new Set(files);
    // A path git counts as unchanged from the base is not sent; the manifest proves it. Submodules
    // are ignored: diffing tests/node-suite would walk its whole checkout, and none of it is sent.
    const changed = new Set([
      ...nulList(git(source, ["diff", "--no-ext-diff", "--no-renames", "--ignore-submodules=all", "--name-only", "-z", base, "--"])),
      ...untracked,
    ]);
    send = files.filter((f) => changed.has(f));
    // Blobs only. The submodule's gitlink is no file to delete, and the VM's sweep of empty
    // directories removes the empty directory it checks out as.
    deleted = nulList(git(source, ["ls-tree", "-r", "-z", base])).flatMap((entry) => {
      const tab = entry.indexOf("\t");
      const path = entry.slice(tab + 1);
      return entry.slice(0, tab).split(" ")[1] === "blob" && !listed.has(path) ? [path] : [];
    });
  }
  // openrsync reads newline-separated lists (rsync 2.6.9 flags only); no path here holds a newline.
  writeFileSync(join(dir, "files.txt"), `${files.join("\n")}\n`);
  writeFileSync(join(dir, "send.txt"), `${send.join("\n")}\n`);
  writeFileSync(join(dir, "files.z"), files.map((f) => `${f}\0`).join(""));
  writeFileSync(join(up, "sync", "deleted"), deleted.map((f) => `${f}\0`).join(""));
  writeFileSync(join(up, "sync", "sync.sh"), SYNC_SH);
  writeFileSync(join(up, "sync", "manifest.mjs"), MANIFEST_MJS);
  writeFileSync(join(up, "sync", "times.mjs"), TIMES_MJS);
  const hash = execFileSync(process.execPath, [join(up, "sync", "manifest.mjs"), source, join(dir, "manifest.txt"), join(dir, "files.z")], {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  }).trim();
  return { base, why, files, send, deleted, filesBytes: bytesOf(source, files), sendBytes: bytesOf(source, send), hash };
}

// macOS ships openrsync ("rsync version 2.6.9 compatible"), NOT rsync 3.x, so any 3.x-only flag
// fails the whole sync — `--delete-missing-args` cost a full image bake before this was caught.
// The VM deletes stale paths itself (SYNC_SH), so no deletion flag is needed. Keep this list
// 2.6.9-safe. `--stats` is what upload() counts; `--bwlimit` is the per-slot cap.
export function rsyncPushArgs(listFile: string, from: string, ip: string, dest: string, sshCmd: string) {
  return ["-az", "--stats", `--bwlimit=${UPLOAD_KIBPS}`, `--files-from=${listFile}`, "-e", sshCmd, `${from}/`, `${SSH_USER}@${ip}:${dest}`];
}

// Runs a command, an upload, in one of the machine's UPLOAD_SLOTS slots, under `lockf`: a flock on
// the slot's file, which the kernel releases when the holder exits however it ends, so no slot
// outlives its upload and nothing reads, ages or reclaims a lock by hand. -k keeps the files, and
// nothing deletes them: one removed while held would let a second upload into its slot. A first
// pass takes any free slot; after that it waits two seconds at a time on each in turn.
export async function admitted(cmd: string, args: string[], slots = UPLOAD_SLOT_DIR, log: (s: string) => void = () => {}) {
  mkdirSync(slots, { recursive: true });
  const first = Math.floor(Math.random() * UPLOAD_SLOTS);
  for (let attempt = 0; ; attempt++) {
    if (attempt === UPLOAD_SLOTS) log(`waiting for one of ${UPLOAD_SLOTS} upload slots, which other jobs hold`);
    const slot = join(slots, `slot-${(first + attempt) % UPLOAD_SLOTS}`);
    try {
      return await execFileAsync("lockf", ["-k", "-t", attempt < UPLOAD_SLOTS ? "0" : "2", slot, cmd, ...args], { maxBuffer: 64 * 1024 * 1024 });
    } catch (e: any) {
      if (e?.code === "ENOENT") throw new Error("remote-build: lockf is not on PATH; every upload runs under it (macOS ships /usr/bin/lockf).");
      // EX_TEMPFAIL, lockf's own "already locked": no rsync exit code is 75.
      if (!(e?.code === 75 && /already locked/.test(String(e?.stderr)))) throw e;
    }
  }
}

// What one sync has sent its VM, and what its plan named, which syncSource holds the one to the other.
type Sent = { bytes: number; planned: number; files: number };

// Every byte a sync sends goes through here: rsync in a slot, under --bwlimit, counted from
// --stats. A dropped connection is tried once more, since rsync sends only what the VM lacks.
async function upload(args: string[], sent: Sent, planned: number, files: number, log: (s: string) => void) {
  const run = () => admitted("rsync", args, UPLOAD_SLOT_DIR, log);
  const { stdout } = await run().catch(async (e: any) => {
    log(`an upload failed (${String(e?.stderr || e?.message || e).trim().split("\n").pop()}); trying it once more`);
    await new Promise((r) => setTimeout(r, 5000));
    return run();
  });
  const bytes = Number(String(stdout).match(/^sent (\d+) bytes/m)?.[1]);
  if (!Number.isFinite(bytes)) throw new Error(`rsync printed no byte count:\n${String(stdout).slice(-400)}`);
  sent.bytes += bytes;
  sent.planned += planned;
  sent.files += files;
}

function manifestDiff(ours: string, theirs: string) {
  const parse = (text: string) => new Map(text.split("\n").filter(Boolean).map((l) => [l.slice(l.indexOf(" ", 2) + 1), l.slice(0, l.indexOf(" ", 2))]));
  const a = parse(ours);
  const b = parse(theirs);
  const out: string[] = [];
  for (const [p, v] of a) if (b.get(p) !== v) out.push(`${b.has(p) ? "differs" : "missing on the VM"}: ${p}`);
  for (const p of b.keys()) if (!a.has(p)) out.push(`only on the VM: ${p}`);
  return out;
}

// Puts `source`'s tree in the VM's ~/src (a delta, or whole with "full") and proves it holds
// exactly what a full sync would have put there.
async function syncSource(name: string, source: string, ip: string, key: string, mode: "delta" | "full", log: (s: string) => void) {
  const started = Date.now();
  const dir = join(vmDir(project, name), "sync");
  const up = join(vmDir(project, name), "up");
  const plan = planSync(source, dir, up, mode);
  const sent: Sent = { bytes: 0, planned: 0, files: 0 };
  const controlList = join(dir, "up.txt");
  writeFileSync(controlList, `${SYNC_CONTROL.join("\n")}\n`);
  await upload(rsyncPushArgs(controlList, up, ip, "", sshCommand(key)), sent, bytesOf(up, SYNC_CONTROL), SYNC_CONTROL.length, log);
  let how = "";
  if (plan.base) {
    try {
      const out = (await ssh(ip, key, `bash sync/sync.sh base ${plan.base} ${REPO_URL}`, 600_000)).trim();
      if (out === "base") how = `a delta from ${plan.base.slice(0, 10)}, ${plan.send.length} file${plan.send.length === 1 ? "" : "s"} sent and ${plan.deleted.length} deleted`;
      else log(`GitHub served no ${plan.base.slice(0, 10)}, so the whole tree goes`);
    } catch (e: any) {
      log(`checking ${plan.base.slice(0, 10)} out on the VM failed (${String(e?.stderr || e?.message || e).trim().split("\n").pop()}), so the whole tree goes`);
      await ssh(ip, key, "rm -rf src base.git && mkdir src");
    }
  } else if (mode === "delta") log(`no base GitHub has (${plan.why}), so the whole tree goes`);
  if (how) {
    const sendList = join(dir, "send.txt");
    if (plan.send.length) await upload(rsyncPushArgs(sendList, source, ip, "src/", sshCommand(key)), sent, plan.sendBytes, plan.send.length, log);
  } else {
    how = `the whole tree, ${plan.files.length} files`;
    const fileList = join(dir, "files.txt");
    await upload(rsyncPushArgs(fileList, source, ip, "src/", sshCommand(key)), sent, plan.filesBytes, plan.files.length, log);
  }
  const theirs = (await ssh(ip, key, "bash sync/sync.sh verify", 300_000)).trim();
  if (theirs !== plan.hash) {
    const vmManifest = await ssh(ip, key, "cat sync/vm-manifest.txt", 120_000).catch(() => "");
    const diff = manifestDiff(readFileSync(join(dir, "manifest.txt"), "utf8"), vmManifest);
    throw new Error(
      `remote-build: the VM's tree is not what a full sync sends (${how}):\n  ${diff.slice(0, 20).join("\n  ")}` +
        `${diff.length > 20 ? `\n  and ${diff.length - 20} more` : ""}\nRun the job again with --full-sync, and look at the sync in remote-build.ts.`,
    );
  }
  // What rsync reported sending, held to the bytes of the files the plan named plus rsync's own
  // overhead: the check that keeps a later change from quietly sending more, a whole tree above all.
  const ceiling = sent.planned + RSYNC_OVERHEAD + RSYNC_PER_FILE * sent.files;
  log(`synced in ${((Date.now() - started) / 1000).toFixed(0)}s: ${how}, and the VM's tree hashed alike; ${kb(sent.bytes)} sent from this machine`);
  if (sent.bytes > ceiling) throw new Error(`remote-build: this sync sent ${sent.bytes} bytes, past the ${ceiling} its plan allows: something uploads more than syncSource planned`);
  return plan;
}

// Two prerequisites a fresh clone does not satisfy, both of which fail in confusing ways:
//   - Under --all-features, crates/nub-core/build.rs PANICS unless addons/nub-native.node is
//     staged. CI already stages a PLACEHOLDER for its addon-less ubuntu job; same trick here.
//     The placeholder only has to exist and hash — it is never loaded for a build/clippy/test.
//     The same build.rs also requires the vendored runtime node_modules, which these gates
//     opt out of below rather than vendor npm packages onto the builder.
//   - Without `node` on PATH, aube-resolver/build.rs emits "shipping empty primer" and
//     produces a SILENTLY DEGRADED binary. The golden image installs Node for this reason;
//     this check fails loudly if a caller points at a hand-rolled box that lacks it.
const PREPARE = `set -euo pipefail
# sshd runs \`bash -s\` NON-interactively, so it reads neither /etc/profile nor (thanks to
# Ubuntu's early \`case $- in *i*) ;; *) return\`) ~/.bashrc. rustup's PATH line therefore
# never applies and every cargo call would die with 127. Source it explicitly, exactly as
# the bake's own provision/warm scripts do.
. "$HOME/.cargo/env"
# Must match the bake's target dir. The bake compiles the dependency graph and then
# \`rm -rf ~/src\`, so a target dir INSIDE ~/src would be destroyed with it and every
# builder would pay a full cold compile despite the image claiming otherwise.
export CARGO_TARGET_DIR="$HOME/.cargo-shared-target"
# DELIBERATELY NOT SET: AUBE_REQUIRE_PRIMER. aube-resolver/build.rs silently ships an EMPTY
# primer when scripts/generate-primer.mjs is missing or fails, and release.yml sets that var
# so a SHIPPED binary fails loud instead. That is a RELEASE concern: a lint/test gate ships
# nothing, and ci.yml never sets it. Setting it here made every remote gate die in build.rs
# with "popular package names are required, but …popular-top100000-v1.json was missing" —
# unsatisfiably, because that JSON is gitignored (vendor/aube/.gitignore) so the
# \`git ls-files\`-driven sync can never carry it, and regenerating it needs the networked
# npm-registry crawl that only release.yml's dedicated \`primer\` job performs. This is why
# the tool had never completed a clippy or test run.
cd ~/src
# As on CI's runners. Ubuntu's 002 makes every directory group-writable, and nub's launcher
# keeps no cache in one, so tests that look for its files there fail.
umask 022
# A builder is disposable: a fresh spot VM with no developer credentials and no user files.
# Debug nub builds refuse to download packages or runtimes unless the host says so
# (crates/nub-host-guard), so the test suite and ad-hoc scripts need this marker here, and
# only here: the guard ignores it on macOS.
export __NUB_DISPOSABLE_HOST=1
# A lint/test gate ships nothing, so it opts out of the vendored-runtime requirement exactly as
# ci.yml's clippy job does. Same reasoning as the placeholder addon staged below.
export NUB_ALLOW_INCOMPLETE_RUNTIME=1
command -v node >/dev/null || { echo "remote-build: node missing on builder (would silently degrade the primer)" >&2; exit 3; }
mkdir -p runtime/addons
[ -s runtime/addons/nub-native.node ] || printf 'placeholder' > runtime/addons/nub-native.node
[ -d node_modules ] || npm install --no-audit --no-fund --loglevel=error
`;

// Every command a job compiles with, once: the jobs run these and the bake warms these. Cargo
// reuses an artifact only for the same driver, profile, features and package selection, so a warm-up
// that merely resembles a job's command leaves the job cold and says nothing.
//
// They mirror .github/workflows/ci.yml, which scripts/remote-build.test.mts holds them to. The root
// clippy does NOT cover nub-native or nub-launcher, workspaces of their own, and `--profile fast` is
// what CI's clippy runs.
const CLIPPY_WORKSPACES = [
  "cargo clippy --all-targets --all-features --profile fast -- -D warnings",
  "(cd crates/nub-native && cargo clippy --all-features --profile fast -- -D warnings)",
];
const launcherLeg = (test: string) =>
  `(cd crates/nub-launcher && cargo clippy --locked --all-targets -- -D warnings && cargo build --locked && ${test})`;
const LAUNCHER_TESTS = "cargo test --locked";
const CLIPPY = [...CLIPPY_WORKSPACES, launcherLeg(LAUNCHER_TESTS)];
const ADDON = "(cd crates/nub-native && cargo build)";
const LAUNCHER = "(cd crates/nub-launcher && cargo build --locked)";
const TESTS = "cargo test --no-fail-fast";
const COMPILE_TESTS = "cargo test -p nub-cli --features compile --bin nub -- compile:: cli_reference::";
const COMPILE_INTEGRATION = "cargo test -p nub-cli --features compile --test integration";
// A test command that only compiles. The flag is Cargo's, so it goes before what the tests are given.
const unrun = (cmd: string) => cmd.replace(/ -- |$/, (rest) => ` --no-run${rest}`);
const binary = (profile: string) => `cargo build -p nub-cli --profile ${profile}`;
const binaryPath = (profile: string) => `$CARGO_TARGET_DIR/${profile === "dev" ? "debug" : profile}/nub`;
// What ad hoc scripts run that no job does. A `-p nub-cli` selection unifies features apart from the
// whole workspace's. The engine is a workspace of its own, in the target dir AGENTS.md names for it.
const ENGINE_TARGET = "$HOME/aubet";
const engine = (cmd: string) => `(cd vendor/aube && CARGO_TARGET_DIR="${ENGINE_TARGET}" ${cmd})`;
const SCRIPTS_RUN = [
  "cargo test -p nub-cli --no-run",
  "cargo test -p nub-core --no-run",
  "cargo clippy --all-targets",
  `${binary("fast")} --features compile`,
  engine("cargo test --workspace --no-run"),
  ...["aube", "aube-resolver", "aube-lockfile"].map((p) => engine(`cargo test -p ${p} --no-run`)),
  engine("cargo clippy --workspace --lib --tests -- -D warnings"),
];
// In the order the bake compiles them.
export const WARMED = [...CLIPPY_WORKSPACES, launcherLeg(unrun(LAUNCHER_TESTS)), binary("fast"), binary("dev"), ADDON, unrun(TESTS), unrun(COMPILE_TESTS), LAUNCHER, unrun(COMPILE_INTEGRATION), ...SCRIPTS_RUN];

// Which nub an ad hoc script gets as NUB_BIN, read off its text, since on a branch that touches the
// engine each profile's build is the longest step of a job. A `cargo test` in the script shares the
// dev profile's. A script that says `fast` may build that profile again and expect NUB_BIN to be the
// result, so it keeps it. One that never names the binary gets NUB_ON_DEMAND instead of a build.
export function adhocBinary(script: string) {
  const code = script.replace(/\b(unset|cargo\s+clippy)\b[^\n;&|]*/g, "");
  const named = /\bNUB_BIN\b|\bfast\/|\/fast\b/.test(code);
  return { named, profile: named && /\bfast\b/.test(code) ? "fast" : "dev" };
}

// NUB_BIN when the script never names it: a file it runs still may, such as a harness under tests/.
// The first use builds nub, apart from whatever HOME and environment the caller has set up. Only a
// build that fails prints anything, since the caller may be reading what nub prints.
const NUB_ON_DEMAND = `mkdir -p "$HOME/nub-on-demand"
cat > "$HOME/nub-on-demand/nub" <<STUB
#!/usr/bin/env bash
if [ ! -f "$HOME/nub-on-demand/built" ]; then
  log=\\$(cd "$HOME/src" && env -i HOME="$HOME" PATH="$PATH" CARGO_TARGET_DIR="$CARGO_TARGET_DIR" ${binary("dev")} 2>&1) || { echo "\\$log" >&2; exit 1; }
  touch "$HOME/nub-on-demand/built"
fi
exec -a "\\$0" "${binaryPath("dev")}" "\\$@"
STUB
chmod +x "$HOME/nub-on-demand/nub"`;

export function jobScript(job: string, profile: string, adhocB64 = "", build = true) {
  // The brand lints are cheap greps, and CI's clippy job runs both.
  if (job === "clippy") {
    return `${PREPARE}${CLIPPY.join("\n")}
tests/brand-lint/check-env-reads.sh
tests/brand-lint/check-path-literals.sh`;
  }
  // CI runs the WHOLE workspace, and builds the REAL addon first because the data-format
  // loader tests dlopen it — an 11-byte placeholder makes them fail on a malformed library
  // rather than skip. Build it here for the same reason.
  if (job === "test") {
    // `unset NUB_ALLOW_INCOMPLETE_RUNTIME` before `cargo test`, not before the addon build:
    // PREPARE exports it for the CLIPPY gate, and ci.yml's TEST job deliberately does not —
    // this job builds the real addon, so it needs no opt-out. Leaving it set made
    // `brand_boundary_no_globals_no_env` fail: that test spawns nub and asserts the child
    // sees ZERO `NUB_*` vars, and cargo passes its own environment straight through. The one
    // failure aborted the run at `tests/integration.rs`, so every suite after it
    // alphabetically was silently never reached by ANY remote test job.
    // The `compile` lines are NOT optional padding: `compile` is not a default
    // feature, so the bare `cargo test` above runs ZERO compile tests and still
    // exits 0. This job reported green for a pull request whose every change was
    // under `compile/`, and the PR was merged on that green. The registry and
    // the side Nodes are the same story: without them, the cases that need them
    // passed by skipping themselves. scripts/remote-build.test.mts holds this job
    // to ci.yml's. GitHub sets `CI`, and a bare `nub install` is a frozen one there, so a test
    // that inherits it can pass here and fail there.
    return `${PREPARE}${ADDON}
cp "$CARGO_TARGET_DIR/debug/libnub_native.so" runtime/addons/nub-native.node
unset NUB_ALLOW_INCOMPLETE_RUNTIME
export CI=true
(cd tests/registry && npm ci --no-audit --no-fund --loglevel=error)
source tests/registry/start.bash
trap stop_registry EXIT
tests/lib/side-nodes.sh "$HOME/side-nodes" > "$HOME/side-nodes.env"
set -a; . "$HOME/side-nodes.env"; set +a
${TESTS}
${COMPILE_TESTS}
${LAUNCHER}
export __NUB_LAUNCHER_TEMPLATE="$CARGO_TARGET_DIR/debug/nub-launcher"
${COMPILE_INTEGRATION}`;
  }
  // The caller's script RUNS the binary, which the gates never do — two consequences. The
  // placeholder addon PREPARE staged must be overwritten with the real one (a non-embedded
  // nub dlopens runtime/addons/nub-native.node for real, per the same reasoning as the test
  // job), and NUB_ALLOW_INCOMPLETE_RUNTIME must not leak into the script's environment (a
  // spawned nub child must see the environment a user's would). The payload ships INSIDE
  // this script as base64 and lands on disk before running, for the stdin-truncation reason
  // remoteJobCommand documents. Contract: cwd is the synced repo root, NUB_BIN names a nub built
  // from it, and the payload's exit code is the job's rc (PREPARE's `set -e`).
  if (job === "adhoc") {
    const read = adhocBinary(Buffer.from(adhocB64, "base64").toString("utf8"));
    const now = profile || (read.named ? read.profile : "");
    const nubBuild = build
      ? `${ADDON}
cp "$CARGO_TARGET_DIR/debug/libnub_native.so" runtime/addons/nub-native.node
${now ? binary(now) : NUB_ON_DEMAND}
`
      : "";
    const nubBin = build ? `NUB_BIN="${now ? binaryPath(now) : "$HOME/nub-on-demand/nub"}" ` : "";
    return `${PREPARE}${nubBuild}printf %s '${adhocB64}' | base64 -d > "$HOME/adhoc-job.sh"
unset NUB_ALLOW_INCOMPLETE_RUNTIME
${nubBin}bash "$HOME/adhoc-job.sh"`;
  }
}

// `bash -s` reads the script FROM STDIN, incrementally, as it executes. Any command inside
// that also reads stdin (npm, cargo, anything that prompts) consumes the remainder of the
// un-executed script; bash then hits EOF and exits 0 — a SILENTLY TRUNCATED job that reports
// success. This is not hypothetical: a bake stopped dead right after `cargo fetch`, skipped
// the entire warm compile, and still published a golden image. Nothing in the exit code, the
// stderr, or the streamed output said so.
//
// So the script is shipped as a base64 ARGUMENT, landed on disk, and run from a FILE. stdin
// is then never the script's source, and `ssh -n` additionally points the session's stdin at
// /dev/null so a stdin-reading command gets EOF instead of eating the job.
export function remoteJobCommand(script: string, b64: string) {
  return (
    `f=$(mktemp /tmp/remote-build-XXXXXX.sh); ` +
    `printf %s '${b64}' | base64 -d > "$f" || exit 1; ` +
    `bash "$f"; rc=$?; rm -f "$f"; exit $rc`
  );
}

async function runJob(ip: string, key: string, script: string, onLine: (s: string) => void) {
  const b64 = Buffer.from(script, "utf8").toString("base64");
  return await new Promise<void>((resolve, reject) => {
    const child = execFile(
      "ssh",
      ["-n", ...sshArgs(key), `${SSH_USER}@${ip}`, remoteJobCommand(script, b64)],
      { maxBuffer: 64 * 1024 * 1024 },
      (err, _stdout, stderr) => {
        if (err) reject(new Error(`remote job failed: ${stderr || err.message}`));
        else resolve();
      },
    );
    child.stdout?.on("data", (d) => String(d).split("\n").forEach((l) => l && onLine(l)));
    child.stderr?.on("data", (d) => String(d).split("\n").forEach((l) => l && onLine(l)));
  });
}


// DETACHED MODE — why this exists.
//
// The agent harness this is usually driven from SIGKILLs a command at its timeout, and that
// timeout caps at 10 minutes (it defaults to TWO). SIGKILL cannot be caught, so it defeats
// layer 1 outright: the SIGINT/SIGTERM/SIGHUP handlers never run, the `finally` in oneBuild
// never runs, and the VM leaks until the server-side TTL reclaims it. Measured twice: a cold
// clippy killed at 2m13s (default timeout) and again at 10m (the max), each orphaning a
// builder. A cold `--all-targets --all-features` clippy plus spot-stockout failover simply
// does not fit that ceiling, so the LOCAL process must not have to outlive the job.
//
// So `--detach` starts the job under `setsid` on the VM and returns immediately; `--attach`
// streams the log and polls for the completion marker in a bounded window, and is safe to
// re-run as many times as the job needs. Detaching HERE is not the hazard that a detached
// LOCAL build is: the VM is single-purpose, disposable, and carries a hard
// `--max-run-duration`, so a forgotten job cannot outlive it or contend with anything.
const JOB_SH = "$HOME/remote-build-job.sh";
const JOB_LOG = "$HOME/remote-build-job.log";
const JOB_RC = "$HOME/remote-build-job.rc";
// Every poll touches this. A VM whose job has ended and that nobody has polled for IDLE_MINUTES
// powers off, since a caller that never comes back would otherwise pay for it until MAX_RUN; an
// --attach starts it again to read its log. Off, it bills only its disk, until a sweep deletes it.
const JOB_POLLED = "$HOME/remote-build-polled";
const IDLE_MINUTES = 5;
// Deliberately well UNDER the harness's 10-minute hard cap rather than near it: the deadline
// is only checked after both ssh calls, each of which can burn its own 60s timeout, so a
// window set close to the cap overruns it. Measured — an 8-minute window was SIGKILLed at 10
// minutes just as it was about to report, losing the progress it was holding.
const ATTACH_WINDOW_MS = 5 * 60_000;

async function ssh(ip: string, key: string, cmd: string, timeout = 60_000) {
  const { stdout } = await execFileAsync(
    "ssh",
    ["-n", ...sshArgs(key), `${SSH_USER}@${ip}`, cmd],
    { timeout, maxBuffer: 64 * 1024 * 1024 },
  );
  return stdout;
}

async function startDetachedJob(ip: string, key: string, script: string) {
  const b64 = Buffer.from(script, "utf8").toString("base64");
  // The script is landed on disk rather than fed to `bash -s`, for the same reason
  // `remoteJobCommand` does it: anything inside that reads stdin would otherwise swallow the
  // un-executed remainder and exit 0, silently truncating the job.
  //
  // The rc file is written LAST and is the ONLY completion signal `--attach` trusts — an
  // empty or missing log means nothing, since a job can be silent for minutes while a C
  // dependency builds.
  // The `( … &)` subshell is load-bearing, and the obvious spelling is a trap. Writing
  // `cmd && cmd && setsid … &` backgrounds the ENTIRE `&&` chain, and its earlier commands
  // inherit the ssh session's stdout — so the channel never reaches EOF and ssh BLOCKS even
  // though the job started. Measured: that form printed `detached` instantly and then hung
  // until killed at 25s (here, until the 60s exec timeout, surfacing as `Command failed`).
  // Backgrounding only the fully-redirected setsid inside a subshell returns in ~2s.
  await ssh(
    ip,
    key,
    `printf %s '${b64}' | base64 -d > ${JOB_SH} && rm -f ${JOB_LOG} ${JOB_RC} && ` +
      `(setsid nohup bash -c 'bash ${JOB_SH} > ${JOB_LOG} 2>&1; echo $? > ${JOB_RC}; touch ${JOB_POLLED}; ` +
      `while [ -n "$(find ${JOB_POLLED} -mmin -${IDLE_MINUTES})" ]; do sleep 15; done; sudo poweroff' ` +
      `</dev/null >/dev/null 2>&1 &) && sleep 1 && echo detached`,
  );
}

async function findVm(name: string) {
  const found = await gcloud(`find the VM ${name} to collect its job`, [
    "compute", "instances", "list", "--filter", `name=${name}`, "--format", `value(zone.basename(),status,${ADDRESS})`,
  ]);
  if (!found) {
    // Gone server-side (its TTL, a preemption, or a reap), so its key has nothing left to open.
    dropVmKey(name);
    throw new Error(`remote-build: no instance named ${name} — wrong name, or already deleted, as a VM is whose job still runs after ${MAX_RUN}.`);
  }
  const [zone, status, ip] = found.split("\n")[0].trim().split(/\s+/);
  return { zone, status, ip };
}

// What to do about a VM that failed a poll: nothing if it is up, and start it again if it powered
// itself off (JOB_POLLED). One that has gone altogether throws from findVm.
async function wake(name: string, key: string) {
  let vm = await findVm(name);
  // Google goes on calling a VM that is powering off RUNNING for some seconds.
  if (vm.status === "RUNNING") {
    await new Promise((r) => setTimeout(r, 10_000));
    vm = await findVm(name);
  }
  if (vm.status === "RUNNING") return undefined;
  for (let i = 0; vm.status !== "TERMINATED" && i < 24; i++) {
    await new Promise((r) => setTimeout(r, 5000));
    vm = await findVm(name);
  }
  process.stdout.write(`remote-build: ${name} powered off after its job ended uncollected; starting it to read the log\n`);
  await gcloud(`start ${name} again to collect its job`, ["compute", "instances", "start", name, "--zone", vm.zone]);
  vm = await findVm(name);
  await waitForSsh(name, vm.zone, vm.ip, key, 240_000);
  return vm;
}

// What `--attach` exits with once the job's rc file reads `rc`: the job's own code, except that
// a job exiting EX_STILL_RUNNING itself exits 1. A caller loops on 75, so passing a job's own 75
// through would re-attach to a finished job: a failure on its deleted VM, or under --keep, a
// loop that never ends.
export function finishedJobExitCode(rc: string) {
  const code = Number(rc) || 0;
  return code === EX_STILL_RUNNING ? 1 : code;
}

// One connection per poll, since each is a handshake on the same upload link the sync spares. The
// wait between polls is on the VM, which sees the job end at once: a finished VM bills until its
// delete.
// The rc file is read BEFORE the log, and the job writes it only after closing the log, so a
// poll that sees an rc has read the whole log.
export function pollCommand(seen: number) {
  return `touch ${JOB_POLLED}; for i in 1 2 3 4 5 6 7 8 9 10; do [ -s ${JOB_RC} ] && break; sleep 1; done; printf 'rc=%s\\n' "$(cat ${JOB_RC} 2>/dev/null)"; tail -n +${seen + 1} ${JOB_LOG} 2>/dev/null || true`;
}

// The log lines a poll may print, and the job's rc ("" while it runs). While the job runs, the
// last element is dropped unconditionally: a poll can land mid-write, and printing a PARTIAL
// line and counting it into `seen` would make the next poll resume past it, losing the rest of
// that line. Once the job has exited, what remains is complete and must be printed, or the last
// line of every job would vanish.
export function parsePoll(stdout: string) {
  const nl = stdout.indexOf("\n");
  const rc = (nl < 0 ? stdout : stdout.slice(0, nl)).replace(/^rc=/, "").trim();
  const lines = nl < 0 ? [] : stdout.slice(nl + 1).split("\n");
  if (lines.length && (rc === "" || lines[lines.length - 1] === "")) lines.pop();
  return { rc, lines };
}

async function attachToJob(a: ReturnType<typeof parseArgs>, name: string) {
  // Checked before any gcloud call, so a VM this machine cannot reach costs no Touch ID.
  const key = vmKeyPath(project, name);
  if (!existsSync(key)) {
    throw new Error(
      `remote-build: no SSH key for ${name} at ${key}. Each VM's key is made by the --detach ` +
        `that booted it, on that machine, and is deleted with the VM — so ${name} was booted ` +
        `in another project or on another machine, or has already been collected or reaped.`,
    );
  }
  const owner = await claimVm(vmDir(project, name));
  if (!owner) throw new Error(`remote-build: ${name} has already been collected or reaped.`);
  if ("heldBy" in owner) {
    process.stderr.write(
      `remote-build: not attaching: another --attach owns ${name} (${owner.heldBy}). ` +
        `Collecting a job ends in deleting its VM, so one collector at a time owns it; ` +
        `attach again once that one has exited.\n`,
    );
    return EX_OWNED;
  }
  try {
    return await collectJob(a, name, owner.hold);
  } finally {
    owner.release();
  }
}

async function collectJob(a: ReturnType<typeof parseArgs>, name: string, hold: Writable) {
  // An --attach whose launcher has gone (its call cancelled or killed) stops at the next poll,
  // releasing the VM to whoever attaches next rather than collecting for nobody.
  const parent = process.ppid;
  const key = vmKeyPath(project, name);
  // The launch wrote where the VM is, which spares a lookup while it bills. A VM that has gone since
  // fails its first poll, and the lookup then says so.
  const whereFile = join(vmDir(project, name), "where");
  let { zone, ip } = existsSync(whereFile) ? { zone: "", ip: "", ...JSON.parse(readFileSync(whereFile, "utf8")) } : await findVm(name);
  const t0 = Date.now();
  // The offset must survive the PROCESS, not just the loop. Re-running `--attach` is the
  // normal path, not the exception: the window below is deliberately shorter than the harness
  // timeout that would otherwise SIGKILL the call, so a long job takes several invocations. A
  // process-local counter would restart at 0 each time and `tail -n +1` would re-print the
  // entire transcript on every re-attach — for the agent harness this exists for, that means
  // re-reading thousands of lines into a context window, and it grows with each attempt.
  const seenFile = join(vmDir(project, name), "seen");
  let seen = (existsSync(seenFile) && Number(readFileSync(seenFile, "utf8").trim())) || 0;
  for (;;) {
    const poll = () => ssh(ip, key, pollCommand(seen));
    let polled = await poll().catch(() => undefined);
    if (polled === undefined) {
      const vm = await wake(name, key);
      if (!vm) {
        process.stdout.write(`remote-build: ${name} is up but this machine can't reach it; its job goes on. Attach again.\n`);
        return EX_STILL_RUNNING;
      }
      ({ zone, ip } = vm);
      writeFileSync(whereFile, JSON.stringify({ zone, ip }));
      polled = await poll();
    }
    const { rc, lines } = parsePoll(polled);
    for (const l of lines) process.stdout.write(`[r] ${l}\n`);
    seen += lines.length;
    writeFileSync(seenFile, String(seen));
    if (rc !== "") {
      const secs = ((Date.now() - t0) / 1000).toFixed(0);
      process.stdout.write(`remote-build: job finished rc=${rc} after +${secs}s attached\n`);
      const exit = finishedJobExitCode(rc);
      if (Number(rc) === EX_STILL_RUNNING) {
        process.stdout.write(
          `remote-build: exiting ${exit}, not the job's rc=${rc}: --attach exits ${EX_STILL_RUNNING} only while a job is still running\n`,
        );
      }
      // `--keep` is documented as "do not delete the VM on exit" for post-mortem debugging;
      // it has to reach THIS delete too, or `--attach <name> --keep` destroys the very box
      // the operator asked to preserve.
      if (!a.keep) await deleteInstance(name, zone, hold);
      else await ssh(ip, key, `touch -d "+1 day" ${JOB_POLLED}`);
      // A kept VM doesn't need its offset once the job has finished.
      rmSync(seenFile, { force: true });
      return exit;
    }
    if (process.ppid !== parent) {
      process.stdout.write(`remote-build: the process that started this --attach has exited; releasing ${name}, VM kept.\n`);
      return EX_STILL_RUNNING;
    }
    if (Date.now() - t0 > ATTACH_WINDOW_MS) {
      process.stdout.write(
        `remote-build: still running (${seen} log lines so far); VM kept.\n` +
          `remote-build: re-attach with: node scripts/remote-build.ts --attach ${name}\n`,
      );
      return EX_STILL_RUNNING;
    }
  }
}

async function startDetached(a: ReturnType<typeof parseArgs>, source: string, live: Set<string>, scriptB64 = "") {
  const name = `nub-builder-${Date.now().toString(36)}-1-${Math.random().toString(36).slice(2, 6)}`;
  const t0 = Date.now();
  const log = (s: string) => process.stdout.write(`[1] ${s}\n`);
  const since = () => `+${((Date.now() - t0) / 1000).toFixed(0)}s`;
  log(`creating ${name} (${a.machine}${a.onDemand ? "" : ", spot"})`);
  const placement = await createInstance(
    name,
    { why: bootReason(a), machine: a.machine, onDemand: a.onDemand, imageFamily: a.imageFamily, terminate: "DELETE" },
    log,
  );
  const { zone, key, ip } = placement;
  live.add(`${name}|${zone}`);
  // `live` is drained only by the SIGNAL handlers, so a plain throw between here and the job
  // starting reaches `main().catch` → `process.exit(1)` with the instance still running,
  // leaking it for the whole MAX_RUN TTL. `oneBuild` and `buildImage` both guard this same
  // window. Deliberately a catch, not a finally: on SUCCESS the VM must survive — that is
  // what --detach is for.
  try {
    await waitForSsh(name, zone, ip, key, 240_000);
    log(`ssh up at ${ip} on ${zone}/${placement.machine} (${since()})`);
    await syncSource(name, source, ip, key, a.fullSync ? "full" : "delta", log);
    await startDetachedJob(ip, key, jobScript(a.job, a.profile, scriptB64, a.build)!);
    log(`job started (${since()})`);
  } catch (e) {
    if (!a.keep) await deleteInstance(name, zone);
    live.delete(`${name}|${zone}`);
    throw e;
  }
  // Released from local ownership only once the job is actually running, because from that
  // point outliving this process is the entire point. `--max-run-duration` is the backstop.
  live.delete(`${name}|${zone}`);
  process.stdout.write(
    `remote-build: detached job=${a.job} on ${name} (${zone})\n` +
      `remote-build: collect with: node scripts/remote-build.ts --attach ${name}\n`,
  );
  return name;
}

async function oneBuild(
  idx: number,
  a: ReturnType<typeof parseArgs>,
  source: string,
  live: Set<string>,
  scriptB64 = "",
) {
  const name = `nub-builder-${Date.now().toString(36)}-${idx}-${Math.random().toString(36).slice(2, 6)}`;
  const t0 = Date.now();
  const log = (s: string) => process.stdout.write(`[${idx}] ${s}\n`);
  let created = false;
  let zone = ZONES[0];
  try {
    log(`creating ${name} (${a.machine}${a.onDemand ? "" : ", spot"})`);
    // Registered BEFORE create so a Ctrl-C during the create call still reaps it — the
    // instance can exist server-side before gcloud returns.
    const placement = await createInstance(
      name,
      { why: bootReason(a), machine: a.machine, onDemand: a.onDemand, imageFamily: a.imageFamily, terminate: "DELETE" },
      log,
    );
    zone = placement.zone;
    const { key, ip } = placement;
    // The create window itself is NOT covered by layer 1 — the instance can exist
    // server-side before gcloud returns, and the placement walk can span several zones.
    // Builders are covered there by layer 2 (the server-side TTL); --reap catches the rest.
    live.add(`${name}|${zone}`);
    created = true;
    await waitForSsh(name, zone, ip, key, 240_000);
    log(`ssh up at ${ip} on ${zone}/${placement.machine} (+${((Date.now() - t0) / 1000).toFixed(0)}s)`);

    await syncSource(name, source, ip, key, a.fullSync ? "full" : "delta", log);
    log(`source synced (+${((Date.now() - t0) / 1000).toFixed(0)}s)`);

    await runJob(ip, key, jobScript(a.job, a.profile, scriptB64, a.build)!, (l) => log(l));

    const secs = (Date.now() - t0) / 1000;
    log(`done in ${secs.toFixed(0)}s`);
    return { idx, ok: true, secs, error: "" };
  } catch (e: any) {
    const secs = (Date.now() - t0) / 1000;
    log(`FAILED after ${secs.toFixed(0)}s: ${e?.message || e}`);
    return { idx, ok: false, secs, error: String(e?.message || e) };
  } finally {
    if (created && !a.keep) await deleteInstance(name, zone);
    // A kept VM keeps its key, so the operator can still reach it until its TTL.
    if (created && a.keep) log(`kept ${name} (${zone}); reach it with: ${sshCommand(vmKeyPath(project, name))} ${SSH_USER}@<ip>`);
    live.delete(`${name}|${zone}`);
  }
}

// Samples the LOCAL host while remote builds run, to put a number on "heavy builds stop
// touching your Mac".
//
// CPU/load alone CANNOT support that claim on a shared dev box, and pretending otherwise
// produces a confidently wrong result: during the first 10-way fanout a SIBLING agent
// started its own local cargo build mid-run, so the idle figure collapsed for reasons that
// had nothing to do with this tool. So the load-INDEPENDENT signal is the one that actually
// answers the question — how many local rustc/cargo processes exist. Remote builds
// contribute exactly zero; ten local ones would contribute dozens.
//
// Must be ASYNC. A synchronous `top` blocks the event loop for ~1-2s every 15s, stalling
// every in-flight build's I/O, delaying signal delivery, and perturbing the very measurement
// it is taking.
async function localBuildProcs() {
  try {
    const { stdout } = await execFileAsync("bash", ["-c", "pgrep -x rustc | wc -l; pgrep -x cargo | wc -l"]);
    const [rustc, cargo] = stdout.trim().split("\n").map((n) => Number(n.trim()));
    return { rustc: rustc || 0, cargo: cargo || 0 };
  } catch {
    return { rustc: 0, cargo: 0 };
  }
}

async function sampleLocal() {
  const { stdout: out } = await execFileAsync("top", ["-l", "2", "-n", "0", "-s", "1"], { timeout: 15_000 });
  const cpuLines = out.split("\n").filter((l) => l.startsWith("CPU usage"));
  const loadLines = out.split("\n").filter((l) => l.startsWith("Load Avg"));
  const cpu = cpuLines[cpuLines.length - 1] || "";
  const load = loadLines[loadLines.length - 1] || "";
  const idle = Number((cpu.match(/([\d.]+)% idle/) || [])[1] ?? NaN);
  const one = Number((load.match(/Load Avg:\s*([\d.]+)/) || [])[1] ?? NaN);
  const procs = await localBuildProcs();
  return { idle, load: one, ...procs };
}

export function isStray(creationTimestamp: string, now: number, maxAgeMs: number) {
  const created = Date.parse(creationTimestamp);
  if (Number.isNaN(created)) return false; // unparseable age -> never assume abandoned
  return now - created > maxAgeMs;
}

async function reap(all: boolean, quiet = false) {
  const list = await gcloud(all ? "list every builder VM to delete them all" : "list builder VMs to find strays", [
    "compute", "instances", "list",
    "--filter", `labels.${LABEL}=1`,
    "--format=value(name,zone.basename(),creationTimestamp,status,lastStopTimestamp)",
  ]);
  const rows = list.split("\n").filter(Boolean).map((r) => r.split(/\s+/));
  // A VM younger than the bake TTL may be a SIBLING AGENT'S live build, or a running image
  // bake. Deleting it destroys someone else's work — and with ~20 agents sharing this project
  // that is a live footgun in the very layer that is supposed to be the safety net. Age is
  // the gate: layer 2 guarantees a healthy instance is terminated by BAKE_MAX_RUN, so
  // anything older than that is genuinely abandoned.
  const maxAgeMs = 90 * 60_000;
  const now = Date.now();
  // A builder that powered itself off (JOB_POLLED) goes sooner. A stopped bake may be being imaged.
  const off = (r: string[]) => r[0].startsWith("nub-builder-") && r[3] === "TERMINATED" && isStray(r[4], now, 30 * 60_000);
  const targets = all ? rows : rows.filter((r) => isStray(r[2], now, maxAgeMs) || off(r));
  // Keys whose VM no longer exists: a --keep run, or a launcher killed before its delete. The
  // same age gate applies, because a sibling's key exists a little before its VM is listed.
  // Only VM state under PROJECTS_ROOT. The upload slots' lock files live elsewhere and nothing
  // removes them: one removed while held would let a second upload into its slot.
  const listed = new Set(rows.map((r) => r[0]));
  const root = join(PROJECTS_ROOT, project);
  for (const dir of existsSync(root) ? readdirSync(root, { withFileTypes: true }) : []) {
    if (!dir.isDirectory() || listed.has(dir.name)) continue;
    const st = statSync(join(root, dir.name), { throwIfNoEntry: false });
    if (!st || now - st.mtimeMs <= maxAgeMs) continue;
    const owner = await claimVm(join(root, dir.name));
    if (owner && "heldBy" in owner) continue;
    dropVmKey(dir.name);
    owner?.release();
  }
  const skipped = rows.length - targets.length;
  if (skipped && !quiet) {
    process.stdout.write(
      `remote-build: skipping ${skipped} builder VM(s) younger than 90m — they may be live ` +
        `builds owned by another agent. Use --reap-all to force.\n`,
    );
  }
  if (!targets.length) {
    if (!quiet) process.stdout.write("remote-build: no stray builder VMs.\n");
    return { deleted: 0, failed: 0 };
  }
  let deleted = 0;
  let failed = 0;
  const remove = async ([name, zone]: string[]) => {
    // A VM an --attach here owns is that collector's to delete: a second delete is what
    // ownership exists to prevent. Only this machine's VMs have a state directory to own.
    const owner = await claimVm(vmDir(project, name));
    if (owner && "heldBy" in owner) {
      process.stdout.write(`remote-build: skipping ${name}: an --attach owns it (${owner.heldBy})\n`);
      return;
    }
    process.stdout.write(`remote-build: deleting stray ${name} (${zone})\n`);
    try {
      if (await deleteInstance(name, zone, owner?.hold)) deleted++;
      else failed++;
    } finally {
      owner?.release();
    }
  };
  // Eight at a time: each waits half a minute for Google.
  for (let i = 0; i < targets.length; i += 8) await Promise.all(targets.slice(i, i + 8).map(remove));
  return { deleted, failed };
}

// A builder that powered itself off bills its disk, about a cent an hour, until something deletes it.
// So a launch reaps once its own job has started, unless one has in the last SWEEP_EVERY_MINUTES.
async function sweep() {
  if (Date.now() - (statSync(LAST_SWEEP, { throwIfNoEntry: false })?.mtimeMs ?? 0) < SWEEP_EVERY_MINUTES * 60_000) return;
  mkdirSync(UPKEEP_DIR, { recursive: true });
  writeFileSync(LAST_SWEEP, "");
  await reap(false, true).catch((e) => process.stdout.write(`remote-build: could not look for finished builders: ${String(e?.message || e).split("\n")[0]}\n`));
}

// Compiles every command of WARMED in the synced tree, then dates it all as SOURCE_TIME's comment
// says and compiles again, until a pass finds nothing to do. That last pass is the proof that a job
// on the same tree compiles nothing, so a bake that never reaches it fails and publishes no image,
// as one with a failing command does. The first repeat is expected to compile a little: a build
// script that names no file it watches is keyed on its package's newest file time, which the
// dating moves.
export function bakeScript(commit: string) {
  const data = "vendor/aube/crates/aube-resolver/data";
  return `${PREPARE}cargo fetch
# Dropped as soon as they are written: they would be a third of the image, and they save nothing on a
# branch a few commits away from it.
export INCREMENTAL="$CARGO_TARGET_DIR/*/incremental ${ENGINE_TARGET}/*/incremental"
cat > "$HOME/warm.sh" <<'EOF'
set -euo pipefail
cd "$HOME/src"
${WARMED.join("\nrm -rf $INCREMENTAL\n")}
EOF
settle() {
  # -u, so that the copy keeps the time the data was generated: later passes find it dated SOURCE_TIME.
  mkdir -p "$HOME/baked/generated"
  cp --parents -rpu runtime/addons/nub-native.node ${data} "$HOME/baked/generated/"
  find "$HOME/src" "$HOME/.cargo/registry/src" -exec touch -h -d ${SOURCE_TIME} {} +
  find "$CARGO_TARGET_DIR" "${ENGINE_TARGET}" -exec touch -h -d ${BAKED_TIME} {} +
}
mkdir -p "$HOME/baked"
cp "$HOME/sync/vm-manifest.txt" "$HOME/baked/manifest.txt"
find "$HOME/src" -exec touch -h -d ${SOURCE_TIME} {} +
warm=""
for pass in 1 2 3 4; do
  bash "$HOME/warm.sh" 2>&1 | tee "$HOME/warm.log"
  compiled=$(grep -cE '^ +(Compiling|Checking) ' "$HOME/warm.log" || true)
  echo "remote-build: bake pass $pass compiled $compiled crates"
  settle
  if [ "$compiled" = 0 ]; then warm=1; break; fi
done
[ -n "$warm" ] || { echo "remote-build: the bake never settled: a job on the baked tree would compile again" >&2; exit 1; }
echo "${commit} $(rustc --version)" > "$HOME/baked/stamp"
# Room for what a job compiles and unpacks on the 50 GB disk of an older launcher. Debug info is nine
# tenths of a test executable, and a job that edits anything under one links it again. One link of
# each file, since cargo hard-links its binaries.
find "$CARGO_TARGET_DIR" "${ENGINE_TARGET}" -type f -perm /111 -size +64k ! -name '*.rlib' -printf '%i %p\\0' |
  sort -zu -k1,1 | cut -zd' ' -f2- | xargs -0 -P 8 -n 16 strip --strip-debug --preserve-dates || true
# The finished binaries, debug/nub and its like, are links to the build cache that cargo puts back
# when a job builds them. Until then a script that runs one must fail, not run the bake's.
find "$CARGO_TARGET_DIR"/* "${ENGINE_TARGET}"/* -maxdepth 1 -type f -perm /111 -delete
# The ref is what tells GitHub which commit a job's fetch already has.
if [ -d "$HOME/base.git" ]; then git --git-dir="$HOME/base.git" update-ref refs/heads/baked FETCH_HEAD; mv "$HOME/base.git" "$HOME/baked/"; fi
rm -rf "$HOME/src" "$HOME/sync" "$HOME/warm.sh" "$HOME/warm.log"
echo "warm target dirs: $(du -sh "$CARGO_TARGET_DIR" "${ENGINE_TARGET}" | tr '\\n' ' ')"
sudo sync`;
}

// What a new image runs before jobs boot from it: every command the bake warmed, on the tree it was
// baked from, which must find nothing to compile. An ad hoc job has built the real addon over the
// placeholder the bake linted against, and nub-core's build script reads it.
export const TRIAL = `set -euo pipefail
"$NUB_BIN" --version
export NUB_ALLOW_INCOMPLETE_RUNTIME=1
cp "$HOME/baked/generated/runtime/addons/nub-native.node" runtime/addons/
touch -d ${SOURCE_TIME} runtime/addons/nub-native.node
${WARMED.join("\n")}
[ "$(grep -cE '^ +(Compiling|Checking) ' "$HOME/remote-build-job.log" || true)" = 0 ] || { echo "the image compiles its own tree again"; exit 1; }
used=$(( $(df --output=used -k / | tail -1) / 1048576 ))
[ "$used" -le ${IMAGE_USED_GB} ] || { echo "the image takes \${used} GB of a job's disk, over the ${IMAGE_USED_GB} it may"; exit 1; }`;

// The golden image is what makes this a go-to tool rather than a ceremony: it turns the toolchain,
// the registry's crates and the compile of everything a tree has in common with main into boot time.
async function buildImage(a: ReturnType<typeof parseArgs>, source: string, live: Set<string>) {
  const name = `nub-image-bake-${Date.now().toString(36)}`;
  const say = (l: string) => process.stdout.write(`  ${l}\n`);
  process.stdout.write(`remote-build: baking image family ${a.imageFamily} on ${name}\n`);
  // Stopped at its time limit rather than deleted, since its disk is what the bake is for.
  const { zone, key, ip } = await createInstance(
    name,
    { why: `boot a VM to bake the ${a.imageFamily} image`, machine: a.machine, onDemand: a.onDemand, imageFamily: "", terminate: "STOP" },
    say,
  );
  live.add(`${name}|${zone}`);
  const image = `${IMAGE_FAMILY}-${Date.now().toString(36)}`;
  try {
    await waitForSsh(name, zone, ip, key, 300_000);
    const provision = `set -euxo pipefail
export DEBIAN_FRONTEND=noninteractive
sudo apt-get update -qq
# cmake is MANDATORY, not optional: libz-ng-sys fails the build ~35s in without it.
sudo apt-get install -y -qq build-essential pkg-config cmake curl git rsync xz-utils python3-pip
curl -fsSL https://deb.nodesource.com/setup_${NODE_MAJOR}.x | sudo -E bash -
sudo apt-get install -y -qq nodejs
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
. "$HOME/.cargo/env"
rustup component add clippy
echo '. "$HOME/.cargo/env"' >> ~/.bashrc
# No job uses them, and every job waits for them at boot.
sudo apt-get purge -y -qq snapd pollinate plymouth
sudo rm -rf /snap /var/snap /var/lib/snapd
sudo apt-get clean
`;
    await runJob(ip, key, provision, say);
    await syncSource(name, source, ip, key, a.fullSync ? "full" : "delta", say);
    await runJob(ip, key, bakeScript(git(source, ["rev-parse", "HEAD"]).trim()), say);

    process.stdout.write("remote-build: stopping instance for imaging\n");
    await gcloud(`stop ${name} so its disk can be imaged`, ["compute", "instances", "stop", name, "--zone", zone]);
    // Imaging a 50 GB disk routinely exceeds the helper's 180s default — measured
    // 2026-09-01: the default killed the client mid-create while the image finished
    // server-side, so the bake reported failure on a bake that had worked AND the
    // `finally` deleted the bake VM under a live create. gcloud blocks until the image
    // is READY, so a real budget here is the whole fix.
    await gcloud(`image the disk of ${name}`, [
      "compute", "images", "create", image,
      "--source-disk", name, "--source-disk-zone", zone,
      "--family", CANDIDATE_FAMILY, "--labels", `${LABEL}=1`,
    ], 20 * 60_000);
  } finally {
    await deleteInstance(name, zone);
    live.delete(`${name}|${zone}`);
  }
  // Every thread's next job boots from the family's newest image, so an image earns its place there.
  const trial = parseArgs(["--job", "adhoc", "--script", "-", "--image-family", CANDIDATE_FAMILY]);
  const vm = await startDetached(trial, source, live, Buffer.from(TRIAL).toString("base64"));
  let rc = EX_STILL_RUNNING;
  while (rc === EX_STILL_RUNNING) rc = await attachToJob(trial, vm);
  if (rc !== 0) throw new Error(`the new image ${image} failed its trial job (exit ${rc}); it stays out of ${a.imageFamily}`);
  await gcloud(`put the image ${image} into the ${a.imageFamily} family`, ["compute", "images", "update", image, "--family", a.imageFamily]);
  process.stdout.write(`remote-build: image ${image} is in family ${a.imageFamily}\n`);
  if (a.imageFamily !== IMAGE_FAMILY) return;
  writeBakeState({ created: Date.now(), inputs: buildInputs(source, "HEAD") });
  // Older ones are kept to step back to: deprecate or delete a bad image and jobs boot from the one
  // before. A candidate left over is one whose trial never passed.
  const images = await gcloud("list the builder images", [
    "compute", "images", "list", "--no-standard-images", "--filter", `labels.${LABEL}=1`,
    "--sort-by=~creationTimestamp", "--format=value(name,family)",
  ]);
  for (const old of imagesToDelete(images)) {
    await gcloud(`delete the old image ${old}`, ["compute", "images", "delete", old]);
    process.stdout.write(`remote-build: deleted the old image ${old}\n`);
  }
}

// From `name<TAB>family` lines, newest first.
export function imagesToDelete(list: string) {
  const of = (family: string) => list.split("\n").map((l) => l.split(/\s+/)).filter((r) => r[1] === family).map((r) => r[0]);
  return [...of(IMAGE_FAMILY).slice(IMAGES_KEPT), ...of(CANDIDATE_FAMILY)];
}

// UPKEEP: bakes a new image when one is due.
//
// A job compiles whatever differs from the tree the image was baked from, so an image ages with
// every merge to main, not with the calendar. One went three months unbaked, and every job compiled
// 233 crates before it started. A bake costs a few cents. So one is due when main's build inputs
// have changed since the last and that was over BAKE_EVERY_HOURS ago.
//
// It runs in the foreground of whoever calls it, and no launch starts it: a bake makes gcloud calls
// for half an hour, each of which may ask a person for a fingerprint, and a process that outlived
// its launch would be nobody's to stop. It holds a VM's ownership lock (claimVm) on UPKEEP_DIR, so
// one runs at a time and a dead one frees it.
export type BakeState = { created?: number; inputs?: string; started?: number };

export function bakeIsDue(s: BakeState, inputs: string, now: number) {
  const hours = (since = 0) => (now - since) / 3_600_000;
  return s.inputs !== inputs && hours(s.created) >= BAKE_EVERY_HOURS && hours(s.started) >= BAKE_RETRY_HOURS;
}

// What the compiled output of a commit depends on, as git's hashes of it.
function buildInputs(source: string, commit: string) {
  return git(source, ["rev-parse", ...["crates", "vendor", "runtime", "Cargo.toml", "Cargo.lock", ".cargo"].map((p) => `${commit}:${p}`)]).trim().replaceAll("\n", " ");
}

function readBakeState(): BakeState {
  try {
    return JSON.parse(readFileSync(BAKE_STATE, "utf8"));
  } catch {
    return {};
  }
}

function writeBakeState(s: BakeState) {
  mkdirSync(UPKEEP_DIR, { recursive: true });
  writeFileSync(BAKE_STATE, JSON.stringify({ ...readBakeState(), ...s }));
}

async function upkeep(live: Set<string>) {
  mkdirSync(UPKEEP_DIR, { recursive: true });
  const owner = await claimVm(UPKEEP_DIR);
  if (!owner || "heldBy" in owner) {
    process.stdout.write(`remote-build: another upkeep is running${owner ? ` (${owner.heldBy})` : ""}\n`);
    process.exitCode = EX_OWNED;
    return;
  }
  const root = resolve(git(fileURLToPath(new URL(".", import.meta.url)), ["rev-parse", "--path-format=absolute", "--git-common-dir"]).trim(), "..");
  const tree = join(homedir(), ".cache", "nub", "worktrees", "builder-bake");
  const drop = () => spawnSync("git", ["worktree", "remove", "--force", tree], { cwd: root, stdio: "ignore" });
  try {
    await reap(false);
    // By its public URL: origin may be an SSH remote, whose key asks a person before it signs.
    git(root, ["fetch", "--quiet", REPO_URL, "+refs/heads/main:refs/remotes/origin/main"]);
    const state = readBakeState();
    const inputs = buildInputs(root, "refs/remotes/origin/main");
    if (!bakeIsDue(state, inputs, Date.now())) {
      const why = state.inputs === inputs ? "main's build inputs are the image's" : `a bake waits ${BAKE_EVERY_HOURS}h after the last, or ${BAKE_RETRY_HOURS}h after one that failed`;
      process.stdout.write(`remote-build: no bake is due: ${why}\n`);
      return;
    }
    writeBakeState({ started: Date.now() });
    drop();
    git(root, ["worktree", "add", "--quiet", "--detach", tree, "refs/remotes/origin/main"]);
    await buildImage(parseArgs(["--build-image"]), tree, live);
  } finally {
    drop();
    owner.release();
  }
}

// --self-test: the sync's promises, checked here with no VM and nothing sent. Two worktrees of
// origin/main's head are each planned as a job plans them, then applied as a VM applies them,
// from a shallow fetch of this repository in place of GitHub. One is edited as a thread edits
// (a commit of its own, staged and unstaged changes, deletions down to an emptied directory, a
// new mode, a file turned symlink, new text and binary files, and ignored and locally excluded
// files that must stay here), the other is a merge batch. Each must plan at most
// COMMON_CASE_BUDGET, its tree must hash as a full sync's does, and a planted byte or a leftover
// empty directory must then not. Last, the upload slots: twelve uploads started at once, while
// every slot is held by a process that is then killed, must all finish, never more than
// UPLOAD_SLOTS at a time.
async function selfTest(source: string) {
  const say = (line: string) => process.stdout.write(`remote-build: ${line}\n`);
  const common = git(source, ["rev-parse", "--path-format=absolute", "--git-common-dir"]).trim();
  const root = resolve(common, "..");
  const tip = git(root, ["rev-parse", "refs/remotes/origin/main"]).trim();
  const state = join(homedir(), ".cache", "nub", "remote-build");
  mkdirSync(state, { recursive: true });
  const work = mkdtempSync(join(state, "self-test-"));
  const trees: string[] = [];
  let failed = 0;
  const check = (ok: boolean, what: string) => {
    say(`${ok ? "ok  " : "FAIL"}  ${what}`);
    if (!ok) failed += 1;
  };
  const run = (cwd: string, args: string[], env: Record<string, string> = {}) =>
    execFileSync("git", ["-c", "commit.gpgsign=false", ...args], { cwd, encoding: "utf8", env: { ...process.env, ...env }, maxBuffer: 64 * 1024 * 1024, stdio: ["ignore", "pipe", "pipe"] }).trim();
  // A commit of `parent` with `files` rewritten, made without a worktree, as a pull request's head.
  const commitOf = (parent: string, files: Record<string, string>, message: string) => {
    const index = join(work, `index-${Math.random().toString(36).slice(2)}`);
    run(root, ["read-tree", parent], { GIT_INDEX_FILE: index });
    for (const [path, body] of Object.entries(files)) {
      const blob = execFileSync("git", ["hash-object", "-w", "--stdin"], { cwd: root, input: body, encoding: "utf8" }).trim();
      run(root, ["update-index", "--add", "--cacheinfo", `100644,${blob},${path}`], { GIT_INDEX_FILE: index });
    }
    const tree = run(root, ["write-tree"], { GIT_INDEX_FILE: index });
    rmSync(index, { force: true });
    return run(root, ["commit-tree", tree, "-p", parent, "-m", message]);
  };
  const worktree = (label: string, commit: string) => {
    const tree = join(homedir(), ".cache", "nub", "worktrees", `remote-build-self-test-${process.pid}-${label}`);
    trees.push(tree);
    run(root, ["worktree", "add", "-q", "--detach", tree, commit]);
    return tree;
  };
  try {
    const entries = nulList(run(root, ["ls-tree", "-r", "-z", tip])).map((e) => {
      const tab = e.indexOf("\t");
      return { mode: e.slice(0, tab).split(" ")[0], path: e.slice(tab + 1) };
    });
    const regular = entries.filter((e) => e.mode === "100644").map((e) => e.path);
    const docs = regular.filter((f) => f.endsWith(".md") && !f.startsWith(".") && !f.startsWith("tests/")).slice(0, 4);
    const scripts = regular.filter((f) => /^scripts\/[^/]+\.ts$/.test(f)).slice(0, 2);
    const perDir = new Map<string, number>();
    for (const f of regular) {
      const dir = f.match(/^(tests\/[^/]+\/[^/]+)\//)?.[1];
      if (dir && !dir.startsWith("tests/node-suite")) perDir.set(dir, (perDir.get(dir) ?? 0) + 1);
    }
    const gone = [...perDir].find(([, n]) => n >= 3)?.[0];
    if (docs.length < 4 || scripts.length < 2 || !gone) throw new Error("the self-test found too few files of each kind on origin/main to edit");

    const edited = worktree("edits", tip);
    const append = (f: string, line: string) => writeFileSync(join(edited, f), `${readFileSync(join(edited, f), "utf8")}${line}\n`);
    append(docs[0], "A line committed on this branch.");
    run(edited, ["add", docs[0]]);
    run(edited, ["update-ref", "HEAD", run(edited, ["commit-tree", run(edited, ["write-tree"]), "-p", "HEAD", "-m", "test: a commit GitHub lacks"])]);
    append(docs[1], "A staged line.");
    run(edited, ["add", docs[1]]);
    append(docs[1], "And an unstaged one after it.");
    append(docs[2], "An unstaged line.");
    rmSync(join(edited, docs[3]));
    rmSync(join(edited, gone), { recursive: true });
    chmodSync(join(edited, scripts[0]), 0o755);
    rmSync(join(edited, scripts[1]));
    symlinkSync(`../${docs[2]}`, join(edited, scripts[1]));
    mkdirSync(join(edited, "self-test-new", "deeper"), { recursive: true });
    writeFileSync(join(edited, "self-test-new", "deeper", "note.txt"), "an untracked file\n");
    writeFileSync(join(edited, "self-test-new", "blob.bin"), randomBytes(4096));
    mkdirSync(join(edited, "target"), { recursive: true });
    writeFileSync(join(edited, "target", "ignored.bin"), randomBytes(1024));
    // Matched only by .git/info/exclude, which a worktree shares with its repository.
    writeFileSync(join(edited, ".claude", "first-run"), "excluded by .git/info/exclude\n");
    const expected = [docs[0], docs[1], docs[2], scripts[0], scripts[1], "self-test-new/deeper/note.txt", "self-test-new/blob.bin"].sort();

    const headA = commitOf(run(root, ["rev-parse", `${tip}~3`]), { "self-test-a.txt": "the first pull request\n" }, "test: a");
    // B rewrites a file main has not touched since B's parent, so that the batch merges clean.
    const since = new Set(run(root, ["diff", "--name-only", `${tip}~8`, tip]).split("\n"));
    const rewritten = regular.find((f) => f.endsWith(".md") && !since.has(f))!;
    const headB = commitOf(run(root, ["rev-parse", `${tip}~8`]), { "self-test-b.txt": "the second pull request\n", [rewritten]: "a pull request's rewrite\n" }, "test: b");
    let batchHead = tip;
    for (const head of [headA, headB]) {
      batchHead = run(root, ["commit-tree", run(root, ["merge-tree", "--write-tree", "--no-messages", batchHead, head]).split("\n")[0], "-p", batchHead, "-p", head, "-m", "test: a merge batch"]);
    }
    const batch = worktree("batch", batchHead);

    const cases = [
      ["a thread's edits", edited, expected],
      ["a merge batch", batch, ["self-test-a.txt", "self-test-b.txt", rewritten].sort()],
    ] as const;
    for (const [i, [label, tree, sends]] of cases.entries()) {
      const dir = join(work, `case-${i}`, "plan");
      const up = join(work, `case-${i}`, "up");
      const plan = planSync(tree, dir, up, "delta");
      check(plan.base === tip, `${label}: the base is origin/main's head, ${plan.base.slice(0, 10)}`);
      check(JSON.stringify([...plan.send].sort()) === JSON.stringify(sends), `${label}: sends exactly ${sends.length} files (${plan.send.length}: ${plan.send.join(", ")})`);
      const planned = plan.sendBytes + bytesOf(up, SYNC_CONTROL);
      check(planned <= COMMON_CASE_BUDGET, `${label}: plans ${kb(planned)}, within ${kb(COMMON_CASE_BUDGET)}, where the whole tree is ${kb(plan.filesBytes)} in ${plan.files.length} files`);
      // The VM's side, in a home of its own: the same script, fetching from this repository instead of GitHub.
      const home = join(work, `case-${i}`, "home");
      mkdirSync(home);
      execFileSync("rsync", ["-a", `${up}/`, `${home}/`]);
      const vm = (args: string[]) =>
        execFileSync("bash", ["sync/sync.sh", ...args], { cwd: home, env: { ...process.env, HOME: home }, encoding: "utf8", maxBuffer: 64 * 1024 * 1024 }).trim();
      check(vm(["base", plan.base, `file://${common}`]) === "base", `${label}: the base checks out from a shallow fetch, with ${plan.deleted.length} deleted`);
      if (plan.send.length) execFileSync("rsync", ["-a", `--files-from=${join(dir, "send.txt")}`, `${tree}/`, `${home}/src/`]);
      check(vm(["verify"]) === plan.hash, `${label}: the delta hashes as this side's manifest does`);
      const full = join(work, `case-${i}`, "full");
      execFileSync("rsync", ["-a", `--files-from=${join(dir, "files.txt")}`, `${tree}/`, `${full}/`]);
      const fullHash = execFileSync(process.execPath, [join(home, "sync", "manifest.mjs"), full, join(work, `case-${i}`, "full.txt")], { encoding: "utf8" }).trim();
      check(fullHash === plan.hash, `${label}: a full sync hashes alike`);
      appendFileSync(join(home, "src", plan.files.find((f) => !plan.send.includes(f) && lstatSync(join(tree, f)).isFile())!), "\n");
      check(vm(["verify"]) !== plan.hash, `${label}: a changed byte is caught`);
      mkdirSync(join(home, "src", "self-test-empty"));
      check(vm(["verify"]) !== plan.hash, `${label}: an empty directory left behind is caught`);
    }

    // The slots: every one held by a process killed a second in, while twelve uploads start at once.
    const slots = join(work, "slots");
    const held = join(work, "held");
    mkdirSync(held);
    mkdirSync(slots);
    const holders = Array.from({ length: UPLOAD_SLOTS }, (_, i) => spawn("lockf", ["-k", "-t", "0", join(slots, `slot-${i}`), "sleep", "60"], { detached: true, stdio: "ignore" }));
    await new Promise((r) => setTimeout(r, 500));
    const started = Date.now();
    const killer = setTimeout(() => holders.forEach((h) => process.kill(-h.pid!, "SIGKILL")), 1000);
    const task = String.raw`touch "$1/$2"; ls "$1" | wc -l >> "$3"; sleep 0.3; rm "$1/$2"`;
    const results = await Promise.allSettled(Array.from({ length: 12 }, (_, i) => admitted("sh", ["-c", task, "sh", held, `u${i}`, join(work, "counts")], slots)));
    clearTimeout(killer);
    const peak = Math.max(...readFileSync(join(work, "counts"), "utf8").split("\n").filter(Boolean).map(Number));
    const seconds = (Date.now() - started) / 1000;
    check(results.every((r) => r.status === "fulfilled") && seconds < 20, `slots: twelve uploads started at once all finish, in ${seconds.toFixed(1)}s, after their slots' holders are killed`);
    check(peak <= UPLOAD_SLOTS, `slots: at most ${UPLOAD_SLOTS} uploads at a time (${peak} at the peak)`);
  } finally {
    for (const tree of trees) spawnSync("git", ["worktree", "remove", "--force", tree], { cwd: root, stdio: "ignore" });
    rmSync(work, { recursive: true, force: true });
  }
  say(failed ? `self-test FAILED: ${failed} check${failed === 1 ? "" : "s"}` : "self-test passed");
  process.exitCode = failed ? 1 : 0;
}

async function main() {
  // Reading a worktree's state never writes its index, which in the shared checkout other agents hold.
  process.env.GIT_OPTIONAL_LOCKS = "0";
  const a = parseArgs(process.argv.slice(2));
  const source = a.source ? resolve(a.source) : repoRoot(process.cwd());
  // Needs no VM and so no project.
  if (a.selfTest) return selfTest(source);
  project = readProject(fileURLToPath(new URL("..", import.meta.url)));
  // Read before any VM exists: a typo'd --script path must fail here, not minutes later on
  // a provisioned, synced builder.
  let scriptB64 = "";
  if (a.job === "adhoc") {
    if (!existsSync(a.script)) {
      process.stderr.write(`remote-build: --script file not found: ${a.script}\n`);
      process.exit(2);
    }
    scriptB64 = readFileSync(a.script).toString("base64");
  }

  // Layer 1: best-effort local cleanup. Deliberately not the only layer — a SIGKILL
  // bypasses this entirely, which is why every VM also self-deletes server-side.
  const live = new Set<string>();
  let signalled = false;
  const onSignal = () => {
    // Re-entrant guard: without it a second Ctrl-C restarts the whole sweep.
    if (signalled) return;
    signalled = true;
    process.stderr.write(`\nremote-build: interrupted — deleting ${live.size} VM(s)…\n`);
    // Deletes run CONCURRENTLY and asynchronously. Serial synchronous deletes blocked the
    // event loop for minutes at --fanout 10, so a second Ctrl-C did nothing and the user's
    // next move was SIGKILL — the exact orphaning this handler exists to prevent.
    const done = Promise.all(
      [...live].map((entry) => {
        const [n, z] = entry.split("|");
        return deleteInstance(n, z);
      }),
    );
    // Hard backstop: never hang on cleanup. Layer 2 still terminates anything left behind.
    const bail = setTimeout(() => {
      process.stderr.write("remote-build: cleanup timed out; server-side TTL will reclaim the rest\n");
      process.exit(130);
    }, 45_000);
    bail.unref();
    done.then(() => process.exit(130)).catch(() => process.exit(130));
  };
  process.on("SIGINT", onSignal);
  process.on("SIGTERM", onSignal);
  // Closing the terminal would otherwise skip cleanup entirely.
  process.on("SIGHUP", onSignal);

  if (a.reap || a.reapAll) {
    const r = await reap(a.reapAll);
    // A reap that failed every delete must NOT read as "clean" to an operator or a wrapper.
    process.exitCode = r.failed ? 1 : 0;
    return;
  }
  if (a.buildImage) return buildImage(a, source, live);
  if (a.upkeep) return upkeep(live);
  // Collect-only: no provisioning, no local sampling — just stream and poll.
  if (a.attach) {
    process.exitCode = await attachToJob(a, a.attach);
    return;
  }
  const { created } = readBakeState();
  if (created && a.imageFamily === IMAGE_FAMILY) process.stdout.write(`remote-build: the builder image's last bake was ${((Date.now() - created) / 3_600_000).toFixed(0)}h ago\n`);
  if (a.detach) {
    await startDetached(a, source, live, scriptB64);
    await sweep();
    return;
  }

  const before = await sampleLocal();
  process.stdout.write(
    `remote-build: job=${a.job} fanout=${a.fanout} source=${source}\n` +
      `remote-build: local BEFORE — idle ${before.idle}%, load ${before.load}, ` +
      `local rustc=${before.rustc} cargo=${before.cargo}\n`,
  );

  // Sample the local host every 15s for the duration, so the contention claim carries a
  // measurement rather than an assertion.
  const samples: Array<{ idle: number; load: number; rustc: number; cargo: number }> = [];
  const sampler = setInterval(() => {
    sampleLocal().then((s) => samples.push(s)).catch(() => {});
  }, 15_000);

  const t0 = Date.now();
  const results = await Promise.all(
    Array.from({ length: a.fanout }, (_, i) => oneBuild(i + 1, a, source, live, scriptB64)),
  );
  clearInterval(sampler);
  const wall = (Date.now() - t0) / 1000;
  const after = await sampleLocal();

  const ok = results.filter((r) => r.ok);
  const failed = results.filter((r) => !r.ok);
  process.stdout.write(`\nremote-build: ${ok.length}/${results.length} succeeded in ${wall.toFixed(0)}s wall\n`);
  for (const r of results) {
    process.stdout.write(
      `  [${r.idx}] ${r.ok ? "ok" : "FAIL"} ${r.secs.toFixed(0)}s` +
        (r.error ? ` — ${r.error.split("\n")[0]}` : "") + "\n",
    );
  }
  if (samples.length) {
    const idles = samples.map((s) => s.idle).filter((n) => !Number.isNaN(n));
    const loads = samples.map((s) => s.load).filter((n) => !Number.isNaN(n));
    const avg = (xs: number[]) => xs.reduce((p, c) => p + c, 0) / (xs.length || 1);
    const maxRustc = Math.max(...samples.map((s) => s.rustc));
    const maxCargo = Math.max(...samples.map((s) => s.cargo));
    if (idles.length) {
      process.stdout.write(
        `remote-build: local DURING (${samples.length} samples) — idle min ${Math.min(...idles).toFixed(1)}% ` +
          `avg ${avg(idles).toFixed(1)}%, load avg ${avg(loads).toFixed(1)}\n`,
      );
    }
    // The attributable number. CPU/load on a shared box can move for reasons this tool did
    // not cause; a local compiler process during a REMOTE build cannot be caused by it.
    process.stdout.write(
      `remote-build: local compiler processes peaked at rustc=${maxRustc} cargo=${maxCargo} ` +
        `during ${results.length} remote build(s) — anything above zero came from OTHER work ` +
        `on this machine, not from these builds.\n`,
    );
  }
  process.stdout.write(
    `remote-build: local AFTER — idle ${after.idle}%, load ${after.load}, ` +
      `local rustc=${after.rustc} cargo=${after.cargo}\n`,
  );

  process.exitCode = failed.length ? 1 : 0;
}

// Same main-gate as scripts/ci-watch.ts: importing this module (tests) must not run it.
const isMain = process.argv[1] !== undefined && fileURLToPath(import.meta.url) === process.argv[1];
if (isMain) {
  main().catch((e) => {
    process.stderr.write(`remote-build: ${e?.message || e}\n`);
    process.exit(1);
  });
}
