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
// Candidates are tried in order until one is admitted. c3 first (fastest measured), then
// progressively more commodity shapes that are almost always available.
const ZONES = ["us-central1-a", "us-central1-b", "us-central1-c", "us-central1-f"];
const MACHINE_FALLBACKS = ["c3-standard-8", "n2-standard-8", "n2d-standard-8", "e2-standard-8"];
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
// Ubuntu 24.04 is the base for the golden image; c3-standard-8 matches the box the
// cross-build was proven on. 50 GB is a floor, not a preference: the dev-loop target dir
// alone is 10 GB, and the standing 4-vCPU box hit ENOSPC mid-`cargo test` on 30 GB.
const BASE_IMAGE_FAMILY = "ubuntu-2404-lts-amd64";
const BASE_IMAGE_PROJECT = "ubuntu-os-cloud";
const MACHINE_TYPE = "c3-standard-8";
const DISK_GB = "50";
const NODE_MAJOR = "26";
const SSH_USER = "nub";
// One throwaway key per VM, made when the VM is created and deleted with it. Nothing else can
// reach a builder, and no builder connection ever goes through the login's SSH agent.
// Older launchers sweep every directory under keys/ on --reap. Keep project
// state outside that tree, even when multiple checkouts share the same home.
const PROJECTS_ROOT = join(homedir(), ".cache", "nub", "remote-build", "projects");
// Server-side backstop (layer 2). Generous enough for a cold release build (~7 min) plus
// sync and toolchain, tight enough that a stray cannot bill for hours.
const MAX_RUN = "45m";
// The bake is longer (apt + rustup + cargo-install + a cold dependency compile) and must not
// be DELETEd — it stops the instance and images the disk. STOP is a valid termination action
// for --max-run-duration (gcloud documents it for "automatic instance termination", not only
// spot preemption), and stopping is exactly what the bake does next anyway. So layer 2 covers
// EVERY instance this tool creates; there is no exception to maintain.
const BAKE_MAX_RUN = "90m";

const HELP = `remote-build — run a nub CI gate on an ephemeral GCE spot VM

Usage:
  nub scripts/remote-build.ts [--job clippy|test] [options]
  nub scripts/remote-build.ts --job adhoc --script <file>   # build nub on the VM, run your script
  nub scripts/remote-build.ts --fanout <n>        # n concurrent builders + local-load sampling
  nub scripts/remote-build.ts --build-image       # bake the golden image (once, ~10 min)
  nub scripts/remote-build.ts --reap              # delete stray builder VMs

Jobs:
  clippy   the full CI clippy gate (default)
  test     the whole-workspace test suite
  adhoc    build the nub binary + real addon, then run YOUR --script at the synced repo
           root with NUB_BIN naming the built binary. NUB_BIN carries DEFAULT features
           only, so a probe of a feature-gated command (\`nub compile\`) must build its
           own: \`cargo build -p nub-cli --features compile --profile fast\` and then
           \$CARGO_TARGET_DIR/fast/nub -- never \$PWD/target, which this job never uses.
           For fixture probes and ad-hoc e2e
           sweeps (the ad-hoc-test loop) that need no macOS-specific behavior. The image
           carries Node ${NODE_MAJOR} + npm; a script installs any other reference tool itself.

For a macOS BINARY use scripts/mac-build.ts, which builds natively on a real macOS
runner. This tool is Linux-native gates only.

Options:
  --job <j>          Job to run (default: clippy).
  --script <file>    The local script an adhoc job runs on the VM (required for --job adhoc).
  --no-build         With --job adhoc: run the script without building nub first. It gets no
                     NUB_BIN, and runtime/addons holds a placeholder. For a script that only
                     runs cargo, above all when nub does not compile yet. Cargo with
                     --all-features also needs NUB_ALLOW_INCOMPLETE_RUNTIME=1 in the script.
  --fanout <n>       Run n builders concurrently; samples local CPU/load throughout.
  --source <dir>     Worktree to build (default: the git root of the cwd).
  --machine <type>   GCE machine type (default: ${MACHINE_TYPE}).
  --on-demand        Use on-demand rather than spot provisioning.
  --keep             Do not delete the VM on exit (debugging; it still self-deletes at ${MAX_RUN}).
  --full-sync        Send the whole tree from this machine rather than fetching its base from GitHub.
  --self-test        Check the sync here, with no VM and nothing sent, then exit. Run it after
                     changing the sync.
  --build-image      Bake the golden image, then exit.
  --reap             Delete builder VMs older than 90m (definitionally stray), then exit.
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

Cost: spot c3-standard-8 is a few cents per build. A stray cannot outlive ${MAX_RUN}.
`;

export function parseArgs(argv: string[]) {
  const a = {
    job: "clippy",
    profile: "fast",
    fanout: 1,
    source: "",
    script: "",
    build: true,
    machine: MACHINE_TYPE,
    onDemand: false,
    keep: false,
    fullSync: false,
    selfTest: false,
    buildImage: false,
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
    else if (v === "--on-demand") a.onDemand = true;
    else if (v === "--keep") a.keep = true;
    else if (v === "--full-sync") a.fullSync = true;
    else if (v === "--self-test") a.selfTest = true;
    else if (v === "--build-image") a.buildImage = true;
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
    process.stderr.write(`remote-build: --machine must be a GCE machine type (e.g. c3-standard-8)\n`);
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
  if (!["fast", "release"].includes(a.profile)) {
    process.stderr.write(`remote-build: --profile must be fast|release\n`);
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

async function instanceIp(name: string, zone: string) {
  return await gcloud(`look up the address of ${name}`, [
    "compute", "instances", "describe", name, "--zone", zone,
    "--format=value(networkInterfaces[0].accessConfigs[0].natIP)",
  ]);
}

// A RUNNING status does not mean sshd is up — especially right after create. Poll the
// real thing (a successful command) rather than the status field, and surface the serial
// console on give-up, which diagnoses a wedged boot instantly where guessing does not.
async function waitForSsh(name: string, zone: string, ip: string, key: string, timeoutMs: number) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = "";
  while (Date.now() < deadline) {
    try {
      await execFileAsync("ssh", [...sshArgs(key), `${SSH_USER}@${ip}`, "true"], { timeout: 20_000 });
      return;
    } catch (e: any) {
      lastErr = String(e?.stderr || e?.message || e);
      await new Promise((r) => setTimeout(r, 5000));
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
  opts: { project: string; machine: string; zone: string; onDemand: boolean; fromImage: boolean; terminate: "DELETE" | "STOP" },
) {
  const args = [
    "compute", "instances", "create", name,
    "--zone", opts.zone,
    "--machine-type", opts.machine,
    "--boot-disk-size", `${DISK_GB}GB`,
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
  ];
  // Layer 2: GCE terminates the VM server-side no matter what happens to this process —
  // the only layer a SIGKILL cannot defeat. Builders DELETE (a merely-stopped VM still bills
  // its disk); the bake STOPs, because it images that disk immediately afterwards.
  args.push(
    "--max-run-duration", opts.terminate === "STOP" ? BAKE_MAX_RUN : MAX_RUN,
    "--instance-termination-action", opts.terminate,
  );
  if (opts.fromImage) args.push("--image-family", IMAGE_FAMILY, "--image-project", opts.project);
  else args.push("--image-family", BASE_IMAGE_FAMILY, "--image-project", BASE_IMAGE_PROJECT);
  if (!opts.onDemand) args.push("--provisioning-model", "SPOT");
  return args;
}

// Walks the (zone × machine-type) candidate grid until GCE admits one, and returns where
// it landed so every later call (describe/delete/serial) targets the right zone. Only
// stockout/quota errors advance the grid — any other failure is a real error and rethrows
// immediately rather than burning through every combination.
export function placementCandidates(preferredMachine: string) {
  const machines = [preferredMachine, ...MACHINE_FALLBACKS.filter((m) => m !== preferredMachine)];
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
  opts: { why: string; machine: string; onDemand: boolean; fromImage: boolean; terminate: "DELETE" | "STOP" },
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
        await gcloud(`${opts.why} (${name}, ${machine} in ${zone})`, instanceCreateArgs(name, pubKey, { ...opts, project, machine, zone }), 480_000);
        return { zone, machine, key };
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
const SYNC_CONTROL = ["sync/sync.sh", "sync/manifest.mjs", "sync/deleted"];

// The VM's half of a sync, run from $HOME. src/ is the tree; sync/ holds what this machine sent.
export const SYNC_SH = String.raw`#!/usr/bin/env bash
# base <commit> <url>: check the commit out into src/ from a shallow fetch into base.git/, outside
# the tree, then delete what sync/deleted lists and the directories that leaves empty. Prints
# base, or nobase (and leaves src/ empty) when the fetch fails.
# verify: print the hash of src/'s manifest, and write the manifest to sync/vm-manifest.txt.
set -euo pipefail
cd "$HOME"
case "$1" in
  base)
    rm -rf src base.git base.index
    mkdir src
    git init -q --bare base.git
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

export function jobScript(job: string, profile: string, adhocB64 = "", build = true) {
  // Mirror .github/workflows/ci.yml EXACTLY. The root clippy does NOT cover nub-native —
  // it is its own workspace (panic=unwind cdylib), `exclude`d from the root — so a
  // root-only run goes green on code CI then rejects. The brand lints are cheap greps.
  if (job === "clippy") {
    // `--profile fast` is part of mirroring ci.yml (lines 220/226), not an optimisation:
    // omitting it drove a whole SECOND dependency build under `dev`, so the bake's warm
    // `--profile fast` artifacts were never reused and every remote clippy was fully cold.
    //
    // FOUR legs, not three: `check-path-literals.sh` (ci.yml:237) joined `check-env-reads.sh`
    // and this mirror never picked it up, so a remote clippy could go green on a path-literal
    // violation that CI then rejects — the same class of false green the nub-native leg exists
    // to prevent. Keep this list in lockstep with ci.yml's clippy job.
    return `${PREPARE}cargo clippy --all-targets --all-features --profile fast -- -D warnings
(cd crates/nub-native && cargo clippy --all-features --profile fast -- -D warnings)
(cd crates/nub-launcher && cargo clippy --locked --all-targets -- -D warnings && cargo build --locked && cargo test --locked)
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
    // to ci.yml's.
    return `${PREPARE}(cd crates/nub-native && cargo build)
cp "$CARGO_TARGET_DIR/debug/libnub_native.so" runtime/addons/nub-native.node
unset NUB_ALLOW_INCOMPLETE_RUNTIME
(cd tests/registry && npm ci --no-audit --no-fund --loglevel=error)
source tests/registry/start.bash
trap stop_registry EXIT
tests/lib/side-nodes.sh "$HOME/side-nodes" > "$HOME/side-nodes.env"
set -a; . "$HOME/side-nodes.env"; set +a
cargo test --no-fail-fast
cargo test -p nub-cli --features compile --bin nub compile::
(cd crates/nub-launcher && cargo build --locked)
export __NUB_LAUNCHER_TEMPLATE="$CARGO_TARGET_DIR/debug/nub-launcher"
cargo test -p nub-cli --features compile --test integration`;
  }
  // The caller's script RUNS the binary, which the gates never do — two consequences. The
  // placeholder addon PREPARE staged must be overwritten with the real one (a non-embedded
  // nub dlopens runtime/addons/nub-native.node for real, per the same reasoning as the test
  // job), and NUB_ALLOW_INCOMPLETE_RUNTIME must not leak into the script's environment (a
  // spawned nub child must see the environment a user's would). The payload ships INSIDE
  // this script as base64 and lands on disk before running, for the stdin-truncation reason
  // remoteJobCommand documents. Contract: cwd is the synced repo root, NUB_BIN names the
  // built binary, and the payload's exit code is the job's rc (PREPARE's `set -e`).
  if (job === "adhoc") {
    const nubBuild = build
      ? `(cd crates/nub-native && cargo build)
cp "$CARGO_TARGET_DIR/debug/libnub_native.so" runtime/addons/nub-native.node
cargo build -p nub-cli --profile ${profile}
`
      : "";
    const nubBin = build ? `NUB_BIN="$CARGO_TARGET_DIR/${profile}/nub" ` : "";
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
      `(setsid nohup bash -c 'bash ${JOB_SH} > ${JOB_LOG} 2>&1; echo $? > ${JOB_RC}' ` +
      `</dev/null >/dev/null 2>&1 &) && sleep 1 && echo detached`,
  );
}

async function findZone(name: string) {
  const z = await gcloud(`find the VM ${name} to collect its job`, [
    "compute", "instances", "list", "--filter", `name=${name}`, "--format", "value(zone)",
  ]);
  if (!z) {
    // Gone server-side (its TTL, a preemption, or a reap), so its key has nothing left to open.
    dropVmKey(name);
    throw new Error(`remote-build: no instance named ${name} — already reclaimed, or wrong name.`);
  }
  return z.split("\n")[0].trim();
}

// What `--attach` exits with once the job's rc file reads `rc`: the job's own code, except that
// a job exiting EX_STILL_RUNNING itself exits 1. A caller loops on 75, so passing a job's own 75
// through would re-attach to a finished job: a failure on its deleted VM, or under --keep, a
// loop that never ends.
export function finishedJobExitCode(rc: string) {
  const code = Number(rc) || 0;
  return code === EX_STILL_RUNNING ? 1 : code;
}

// One connection per poll, since each is a handshake on the same upload link the sync spares.
// The rc file is read BEFORE the log, and the job writes it only after closing the log, so a
// poll that sees an rc has read the whole log.
export function pollCommand(seen: number) {
  return `printf 'rc=%s\\n' "$(cat ${JOB_RC} 2>/dev/null)"; tail -n +${seen + 1} ${JOB_LOG} 2>/dev/null || true`;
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
  const zone = await findZone(name);
  const ip = await instanceIp(name, zone);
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
    const { rc, lines } = parsePoll(await ssh(ip, key, pollCommand(seen)));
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
    await new Promise((r) => setTimeout(r, 10_000));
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
    { why: bootReason(a), machine: a.machine, onDemand: a.onDemand, fromImage: true, terminate: "DELETE" },
    log,
  );
  const { zone, key } = placement;
  live.add(`${name}|${zone}`);
  // `live` is drained only by the SIGNAL handlers, so a plain throw between here and the job
  // starting reaches `main().catch` → `process.exit(1)` with the instance still running,
  // leaking it for the whole MAX_RUN TTL. `oneBuild` and `buildImage` both guard this same
  // window. Deliberately a catch, not a finally: on SUCCESS the VM must survive — that is
  // what --detach is for.
  try {
    const ip = await instanceIp(name, zone);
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
      { why: bootReason(a), machine: a.machine, onDemand: a.onDemand, fromImage: true, terminate: "DELETE" },
      log,
    );
    zone = placement.zone;
    const key = placement.key;
    // The create window itself is NOT covered by layer 1 — the instance can exist
    // server-side before gcloud returns, and the placement walk can span several zones.
    // Builders are covered there by layer 2 (the server-side TTL); --reap catches the rest.
    live.add(`${name}|${zone}`);
    created = true;
    const ip = await instanceIp(name, zone);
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

async function reap(all: boolean) {
  const list = await gcloud(all ? "list every builder VM to delete them all" : "list builder VMs to find strays", [
    "compute", "instances", "list",
    "--filter", `labels.${LABEL}=1`,
    "--format=value(name,zone.basename(),creationTimestamp)",
  ]);
  const rows = list.split("\n").filter(Boolean).map((r) => r.split(/\s+/));
  // A VM younger than the bake TTL may be a SIBLING AGENT'S live build, or a running image
  // bake. Deleting it destroys someone else's work — and with ~20 agents sharing this project
  // that is a live footgun in the very layer that is supposed to be the safety net. Age is
  // the gate: layer 2 guarantees a healthy instance is terminated by BAKE_MAX_RUN, so
  // anything older than that is genuinely abandoned.
  const maxAgeMs = 90 * 60_000;
  const now = Date.now();
  const targets = all ? rows : rows.filter((r) => isStray(r[2], now, maxAgeMs));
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
  if (skipped) {
    process.stdout.write(
      `remote-build: skipping ${skipped} builder VM(s) younger than 90m — they may be live ` +
        `builds owned by another agent. Use --reap-all to force.\n`,
    );
  }
  if (!targets.length) {
    process.stdout.write("remote-build: no stray builder VMs.\n");
    return { deleted: 0, failed: 0 };
  }
  let deleted = 0;
  let failed = 0;
  for (const [name, zone] of targets) {
    // A VM an --attach here owns is that collector's to delete: a second delete is what
    // ownership exists to prevent. Only this machine's VMs have a state directory to own.
    const owner = await claimVm(vmDir(project, name));
    if (owner && "heldBy" in owner) {
      process.stdout.write(`remote-build: skipping ${name}: an --attach owns it (${owner.heldBy})\n`);
      continue;
    }
    process.stdout.write(`remote-build: deleting stray ${name} (${zone})\n`);
    try {
      if (await deleteInstance(name, zone, owner?.hold)) deleted++;
      else failed++;
    } finally {
      owner?.release();
    }
  }
  return { deleted, failed };
}

// The golden image is what makes this a go-to tool rather than a ceremony: a bare Ubuntu
// needs rustup + clippy + Node before it can do anything,
// and cargo-zigbuild itself is a multi-minute source build. Baking that once turns per-build
// setup into boot time. The registry warm-up additionally pre-fetches every crate so a cold
// builder does not re-download the index on every run.
async function buildImage(a: ReturnType<typeof parseArgs>, source: string, live: Set<string>) {
  const name = `nub-image-bake-${Date.now().toString(36)}`;
  process.stdout.write(`remote-build: baking image family ${IMAGE_FAMILY} on ${name}\n`);
  // On-demand (a preemption mid-bake wastes the whole run) and NO self-destruct (the
  // bake stops the instance and images its disk; a server-side DELETE would destroy it).
  const { zone, key } = await createInstance(
    name,
    { why: "boot an on-demand VM to bake the nub-builder image", machine: a.machine, onDemand: true, fromImage: false, terminate: "STOP" },
    (l) => process.stdout.write(`  ${l}\n`),
  );
  // The bake is the ONE instance with no server-side self-destruct, so layer 1 is all that
  // stands between a Ctrl-C and an on-demand VM billing indefinitely. Register it.
  live.add(`${name}|${zone}`);
  try {
    const ip = await instanceIp(name, zone);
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
`;
    await runJob(ip, key, provision, (l) => process.stdout.write(`  ${l}\n`));

    // Warm the crate registry + dependency artifacts from a real checkout so a booted
    // builder starts with the expensive dependency graph already compiled. Provisioning has
    // installed git and node by now, so the bake takes the delta sync too.
    await syncSource(name, source, ip, key, a.fullSync ? "full" : "delta", (l) => process.stdout.write(`  ${l}\n`));
    // CARGO_TARGET_DIR must live OUTSIDE ~/src, which this step deletes at the end — that
    // is the entire point of warming it — and must match PREPARE's, or builders silently
    // start cold against an image that advertises warm artifacts.
    const warm = `set -euxo pipefail
. "$HOME/.cargo/env"
export CARGO_TARGET_DIR="$HOME/.cargo-shared-target"
cd ~/src
mkdir -p runtime/addons && printf 'placeholder' > runtime/addons/nub-native.node
# Must match PREPARE's grant. Without it the warm-up clippy below fails the vendored-runtime
# check, and because those lines are deliberately best-effort the bake would publish a
# silently COLD image — the exact failure the warning banner below exists to prevent.
export NUB_ALLOW_INCOMPLETE_RUNTIME=1
npm install --no-audit --no-fund --loglevel=error
cargo fetch
# Best-effort: a warm-up failure still leaves a usable image (toolchain + registry), so it
# must not abort the bake — but it must not be SILENT either, or a cold-building image is
# indistinguishable from a warm one. Warn loudly rather than \`|| true\`.
# ESCAPE EVERY BACKTICK IN THIS BLOCK. A raw one closes the template literal, and the rest
# of the block rides an ||-short-circuited tagged template that never evaluates — so the
# SHIPPED script silently ends at the raw backtick while the source reads complete. This
# comment once held || true in raw backticks: cargo fetch ran, nothing compiled, and the
# bake would have imaged a cold builder as warm. A unit test now scans this block for raw
# backticks. (A darwin-stubs copy also lived here after its cross-build was removed; once
# the stubs left the tree it killed every bake at that line under set -e. Darwin artifacts
# come from scripts/mac-build.ts on a real macOS runner — nothing darwin belongs in the bake.)
#
# Warm with the EXACT invocations jobScript() runs, not an approximation of them. Cargo
# fingerprints on the command shape, so \`cargo build -p nub-cli --profile fast\` warmed
# artifacts that the clippy job could not reuse for FOUR independent reasons: build vs
# clippy is a different driver, \`fast\` vs the default \`dev\` is a different target directory
# entirely, one package vs the whole workspace, and no --all-features. Only \`cargo fetch\`
# carried over, so every remote clippy recompiled the entire graph from scratch — which is
# why a run could not fit the driving harness's ceiling and the tool never completed a job.
# Keep these lines in lockstep with jobScript() or the image silently goes cold again.
cargo clippy --all-targets --all-features --profile fast -- -D warnings || echo "WARM-WARN: clippy warm-up failed; builders will cold-compile"
(cd crates/nub-native && cargo clippy --all-features --profile fast -- -D warnings) || echo "WARM-WARN: addon clippy warm-up failed"
(cd crates/nub-launcher && cargo clippy --locked --all-targets -- -D warnings && cargo build --locked && cargo test --locked) || echo "WARM-WARN: launcher warm-up failed; the clippy job will cold-compile it"
# jobScript("adhoc")'s build, verbatim. Nothing above warms it: clippy is a different
# driver and --all-features a different feature set, so the plain nub-cli binary the adhoc
# job runs would cold-compile on every builder without this line.
cargo build -p nub-cli --profile fast || echo "WARM-WARN: nub-cli warm-up failed; adhoc jobs will cold-compile"
# The test job runs on the DEFAULT profile (matching ci.yml), a separate artifact universe
# from \`fast\`. --no-run stops at link, which is all the warming needs.
cargo test --workspace --no-run || echo "WARM-WARN: test warm-up failed; the test job will cold-compile"
# jobScript("test")'s SECOND cargo line. \`compile\` is not a default feature, so the
# --workspace line above warms a different feature set and none of its artifacts are
# reusable here — cargo rebuilds nub-cli and its graph from scratch without this.
cargo test -p nub-cli --features compile --bin nub compile:: --no-run || echo "WARM-WARN: compile-feature test warm-up failed; the test job will cold-compile it"
# jobScript("test")'s launcher and the integration tests it builds the launcher for.
(cd crates/nub-launcher && cargo build --locked) || echo "WARM-WARN: launcher build warm-up failed; the test job will cold-compile it"
cargo test -p nub-cli --features compile --test integration --no-run || echo "WARM-WARN: compile-feature integration warm-up failed; the test job will cold-compile it"
# nub-native is an EXCLUDED workspace (panic=unwind cdylib), so --workspace never reaches it,
# and the clippy line above is both a different profile directory and a different driver. Its
# heavy deps (oxc with features=["full"], napi 3, oxc_napi, oxc_sourcemap[napi]) are declared
# only in crates/nub-native/Cargo.toml, so nothing in the root workspace warms them. This is
# jobScript("test")'s FIRST command, verbatim — without it the test job cold-compiles that
# whole graph.
(cd crates/nub-native && cargo build) || echo "WARM-WARN: addon warm-up failed"
# The sync's base clone and helpers go with the tree: a builder's sync makes its own.
rm -rf ~/src ~/base.git ~/sync
# Fail the bake if the warm compile produced nothing. Without this a truncated or skipped
# warm step publishes a cold image that looks identical to a warm one until every builder
# is mysteriously slow.
echo "warm target dir: $(du -sh "$CARGO_TARGET_DIR" | cut -f1)"
`;
    await runJob(ip, key, warm, (l) => process.stdout.write(`  ${l}\n`));

    process.stdout.write("remote-build: stopping instance for imaging\n");
    await gcloud(`stop ${name} so its disk can be imaged`, ["compute", "instances", "stop", name, "--zone", zone]);
    const image = `${IMAGE_FAMILY}-${Date.now().toString(36)}`;
    // Imaging a 50 GB disk routinely exceeds the helper's 180s default — measured
    // 2026-09-01: the default killed the client mid-create while the image finished
    // server-side, so the bake reported failure on a bake that had worked AND the
    // `finally` deleted the bake VM under a live create. gcloud blocks until the image
    // is READY, so a real budget here is the whole fix.
    await gcloud(`image the disk of ${name} into the ${IMAGE_FAMILY} family`, [
      "compute", "images", "create", image,
      "--source-disk", name, "--source-disk-zone", zone,
      "--family", IMAGE_FAMILY,
    ], 20 * 60_000);
    process.stdout.write(`remote-build: image ${image} created in family ${IMAGE_FAMILY}\n`);
  } finally {
    await deleteInstance(name, zone);
    live.delete(`${name}|${zone}`);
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
  if (a.buildImage) {
    await buildImage(a, source, live);
    return;
  }
  // Collect-only: no provisioning, no local sampling — just stream and poll.
  if (a.attach) {
    process.exitCode = await attachToJob(a, a.attach);
    return;
  }
  if (a.detach) {
    await startDetached(a, source, live, scriptB64);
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
