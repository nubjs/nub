---
name: remote-build
description: >-
  Run a nub Rust build, clippy gate, test suite, or ad-hoc fixture script on an ephemeral
  Google Cloud spot VM instead of the dev Mac. Invoke (via the Skill tool) whenever you
  are about to start a COLD build, `cargo clippy --all-targets --all-features`, a full
  `cargo test`, a `release` build, or any fixture run or sweep. THE RULES THIS SKILL
  EXISTS TO CARRY: anything that runs third-party code (registry or Verdaccio packages,
  lifecycle scripts, external projects, dlx, global installs, Node downloads, other PMs)
  runs ONLY here or in CI, never on the dev Mac — safety, not load; and the VM is the
  DEFAULT for everything else too, with only the ~5s warm incremental loop and synthetic,
  offline macOS-native checks staying local. Jobs export `__NUB_DISPOSABLE_HOST=1`, so the
  host guard in a debug nub lets them fetch. Also the go-to when someone
  asks to "build this without hammering my machine" or to reclaim CPU from builds. For a
  macOS binary use scripts/mac-build.ts (a real macOS runner), never a cross-compile.
  Pairs with `dev-loop` (the local loop), `rust-build` (target-dir sharing),
  `rust-build-hygiene` (not orphaning builds), `ad-hoc-test` (what to put in an adhoc
  script), `cpu-reduction` (clearing residue that already accumulated), and `gcloud-vm`
  (the underlying VM mechanics).
metadata:
  internal: true
---

# Remote builds — get the heavy Rust jobs off the Mac

`scripts/remote-build.ts` dispatches a build/gate/probe to a throwaway GCE spot VM and reports the result. **The VM is the default home for every job listed below, and with CI the only home for third-party code; the Mac keeps only the warm incremental loop and synthetic, offline macOS-native checks that write nothing persistent** (AGENTS.md § Third-party code and persistent writes never run on a developer machine). A builder qualifies because it is disposable and carries no developer credentials (`--no-service-account --no-scopes`, a per-VM throwaway SSH key) and no real user filesystem. For a macOS binary use [`scripts/mac-build.ts`](../../../scripts/mac-build.ts) instead — it builds natively on a real macOS runner, with no stub TBDs, no pinned zig, and a correct deployment target. Read its file header before you run it: it carries the full rationale and the one trade-off that bites, which is that the transport is git, so your work must be PUSHED before it can be built. Measurements and decision record: `internal/research/remote-build-offload.md` (gitignored; absent in a clean checkout).

```sh
nub scripts/remote-build.ts --job clippy --detach        # start it, print the VM name, exit
nub scripts/remote-build.ts --attach <vm-name>           # stream + collect; deletes the VM
nub scripts/remote-build.ts --job clippy                 # foreground; only if you can wait
nub scripts/remote-build.ts --job test                   # every `cargo test` of CI's Linux test job
nub scripts/remote-build.ts --job adhoc --script f.sh    # build nub, then run YOUR script
nub scripts/remote-build.ts --fanout 10 --job clippy     # 10 builders at once
nub scripts/remote-build.ts --reap                       # delete stray builder VMs
nub scripts/remote-build.ts --build-image                # re-bake the golden image (rare)
nub scripts/remote-build.ts --self-test                  # check the sync locally; no VM, nothing sent
```

**Driving this from an agent harness? Use `--detach`, then `--attach`.** A foreground run is
SIGKILLed at the harness timeout — two minutes by default, ten at most — and SIGKILL cannot be
caught, so layer 1 never runs and the VM leaks until its server-side TTL. Measured twice: a cold
clippy killed at 2m13s, then again at 10m, each orphaning a builder. `--attach` polls in bounded
windows and exits **75** for "still running, call again"; re-run it until it returns anything else:
the job's own exit code, or 1 for a job that itself exited 75. It exits **69** without attaching
while another `--attach` owns the VM: collecting ends in deleting the VM, so one collector at a time
holds it, and the one already attached finishes the job. An `--attach` whose caller has gone (a
cancelled or killed tool call) lets go of the VM at its next poll and leaves it running.

## Build project

Set `PROJECT_ID` to the target Google Cloud project ID. Save it once from the root of the clone that contains the script:

```sh
env -u GIT_COMMON_DIR -u GIT_CONFIG git --git-dir=.git config --local nub.gcloudProject "${PROJECT_ID:?}"
```

Linked worktrees share the setting. A missing, invalid, or ambiguous value stops the script before it creates a VM. Keep the project unchanged until all detached jobs finish.

- The script passes `--project` explicitly, including for image lookup, collection, and cleanup. Neither `--source` nor the active Google Cloud configuration selects the project.
- Every Google Cloud command runs through `keyward --reason … -- gcloud …`. Check local operator instructions for access details.
- Builders and image bakes use `--no-service-account --no-scopes`. They need no Google API access.

### Every VM has its own throwaway SSH key

Each VM gets a new ed25519 key at `~/.cache/nub/remote-build/projects/<project>/<vm-name>/id_ed25519`. Deleting the VM also deletes the key. With `--keep`, the script prints the SSH command and keeps the key.

`--attach` and `--reap` use only the configured project's directory. Finish jobs started by an older launcher with that version of the script. Their keys have no project label.

- **`--attach` finds the key by VM name**, so collect a detached job on the machine that ran `--detach`. A missing key fails with a message naming the VM before any gcloud call is made.
- **Offer only the VM’s key.** Use `-o IdentitiesOnly=yes -o IdentityAgent=none -i <key>` for manual SSH and rsync connections, just as the script does.
- **`--reap` also sweeps leftover keys**: any key directory older than 90 minutes whose VM is no longer listed (a `--keep` run, or a launcher SIGKILLed before its delete).

## What a job uploads

Every job's upload leaves through the dev machine's one upload link, which everything else on the machine shares. So the VM takes the tree from GitHub, and the machine sends only what differs.

- **The base is where `HEAD` meets `origin/main`.** The VM fetches it shallowly into `~/base.git`, outside the tree, and checks it out into `~/src`. The machine sends commits since, staged and unstaged edits, and untracked files that aren't ignored. The VM deletes the base's paths the tree lacks.
- **Both sides hash a manifest before the job starts.** It covers every path, its kind (file, executable, symlink, empty directory) and its content. A mismatch fails the job and names the paths.
- **A base GitHub can't serve sends the whole tree.** This happens when origin isn't `nubjs/nub` or `HEAD` shares no commit with `origin/main`. `--full-sync` forces it.
- **Every upload runs in one of 4 slots, at 96 KiB/s each.** The slots are `lockf` locks on files in `~/.cache/remote-build-upload-slots/`, shared with other projects' remote-build scripts, so the cap is machine-wide. The kernel frees a slot when its holder exits. Never delete those files: one removed while held lets a second upload into its slot.
- **Each sync fails if rsync sends more than its plan named.** The log line `… sent from this machine` gives the bytes.

A whole-tree sync is 3,741 files, 139 MB raw and about 50 MB compressed. A worktree a few edits from `main` sends a few kilobytes.

After changing the sync, run `--self-test`. It needs no VM and sends nothing. It plans and applies two worktrees of `origin/main`, one with a thread's kind of edits and one merge batch, and checks that each plans at most 256 KB and hashes as a full sync does. It also checks that the slots hold under contention. `scripts/remote-build.test.mts` checks the same delta on a synthetic repository in CI.

`--attach` polls the job over one SSH connection per poll.

## What goes remote, and what must NOT

Measured, `n2-standard-16` vs the Mac:

| Job | Remote | Mac | Verdict |
|---|---|---|---|
| warm incremental | 8.1s | ~5s | **stays local — remote loses** |
| `clippy --all-targets --all-features` | 35.3s | — | remote |
| `cargo test` (whole workspace) | 39.4s warm | — | remote |
| ad-hoc fixture runs (`--job adhoc`) | — | — | remote; anything with packages, lifecycle scripts, another PM, dlx, Node downloads or global/PATH/profile verbs is remote-only, however tight the loop (real macOS behavior → `ci-adhoc-test`) |

**The inner loop is deliberately not a job type.** Do not route `cargo build --profile fast` through this while iterating; you will make your loop slower.

**`--job adhoc` runs YOUR script against a freshly built binary.** The payload runs at the synced repo root with `NUB_BIN` naming a `--profile fast` build of the synced tree (real addon staged, not the placeholder), and its exit code is the job's. The image carries Node 26 + npm; install any other reference tool (pnpm, bun) inside the script, under a scratch prefix rather than globally. Each invocation is its own throwaway VM — batch a sweep into one script rather than one VM per fixture. What belongs in the script: the `ad-hoc-test` skill.

**Every job exports `__NUB_DISPOSABLE_HOST=1`.** A debug-assertion nub (the `NUB_BIN` fast build, every `cargo test` build) enforces a host guard: it refuses persistent user-location writes outside the temp dir on any host, and refuses third-party downloads unless the host is disposable — `GITHUB_ACTIONS=true`, or that marker on a non-macOS host. The marker is what lets a builder job install packages; it never relaxes the write rule, so a script still sandboxes each fixture with `sandbox_user_env` from `tests/lib/host-guard.sh` (HOME, `ZDOTDIR` and every XDG dir at a temp root), and harnesses that fetch still call `require_disposable_host`. Never export the marker on a developer machine (macOS ignores it).

**For builds and gates, why remote helps is disk, not cores** (for fixtures and anything third-party, the reason is safety). Under load the Mac sits at ~30% idle CPU with a load average of 155, sys ~25%, disk at 3000–4000 tps at 5–6 KB/transfer — cargo fingerprint/stat churn across a dozen multi-GB target dirs on one APFS volume. Each remote builder brings its own disk; more local cores would not have helped.

## Gotchas

- **macOS ships openrsync ("2.6.9 compatible"), not rsync 3.x.** Any 3.x-only flag fails the whole sync. Sync uses a `--files-from` **allowlist** built from `git ls-files`; an `--exclude` blocklist makes rsync walk ~99 GB of gitignored tree and time out at 120s. The VM deletes stale paths itself, so no rsync deletion flag is needed.
- **A builder can silently degrade the binary three ways** — `aube-resolver/build.rs` ships an *empty primer* (falling back to network packument fetches, exit 0) if `node` is missing, if `generate-primer.mjs` fails to spawn, or if it exits non-zero. The job script’s `command -v node` check catches only the first, and that is deliberate: it does **not** set `AUBE_REQUIRE_PRIMER=1`. That guard protects a *shipped binary*, which is why `release.yml` sets it and `ci.yml` does not — a lint or test gate ships nothing. Setting it here made every remote job die in `build.rs`, because the primer JSON is gitignored (so the `git ls-files`-driven sync cannot carry it) and regenerating it needs the networked registry crawl only the release pipeline runs.
- **Under `--all-features`, `crates/nub-core/build.rs` panics** unless `runtime/addons/nub-native.node` is staged AND the vendored `runtime/node_modules` are present. The job script stages a placeholder addon and grants `NUB_ALLOW_INCOMPLETE_RUNTIME=1`, as CI's clippy job does — a gate ships nothing, so it opts out rather than vendoring npm packages onto the builder. The image bake carries the same grant; without it the warm-up legs fail best-effort and publish a cold image.
- **`cmake` is mandatory** on the builder — `libz-ng-sys` fails ~35s in without it.

## Orphaned builders cannot outlive their TTL (three layers)

A local `finally` is defeated by SIGKILL, so it is not trusted alone:

1. `finally` + SIGINT/SIGTERM handlers delete the VM on normal and interrupted paths.
2. Every builder carries `--max-run-duration=45m --instance-termination-action=DELETE`, so **GCE deletes it server-side even if the launching process dies outright.** This is the layer that holds.
3. Every VM is labelled `nub-builder=1`, so `nub scripts/remote-build.ts --reap` sweeps strays with no local state.

Layer 2 covers every instance, including the image bake. `--instance-termination-action` applies to `--max-run-duration`, not only spot preemption, and accepts `STOP` as well as `DELETE` — so the bake gets `--max-run-duration=90m` with `STOP` (what it does to itself anyway before imaging the disk) and a builder gets 45m with `DELETE` (a merely-stopped VM still bills its disk). The create window is not covered by layer 1 — GCE can have the VM up before `gcloud` returns — but layer 2 is set at create time.

**`--reap` will not touch a VM younger than 90 minutes.** With many agents sharing one GCP project, an unfiltered sweep would destroy a sibling's in-flight build. Layer 2 guarantees a healthy instance is gone by its TTL, so age *is* the definition of stray. `--reap-all` forces the unfiltered sweep. `--reap` exits non-zero if any delete fails, so "no output, exit 0" genuinely means clean.

A build is never detached **locally** — a detached local build reparents to PID 1, outlives its launcher, holds locks, and is not reaped (see `rust-build-hygiene`). `--detach` is not that: it detaches on the disposable **remote** VM, which is single-purpose and carries a hard `--max-run-duration`, so a forgotten job cannot outlive its TTL or contend with anything on the dev host.

## The golden image

The `--build-image` job prepares the `nub-builder` image family for the configured project. Rebuild the image when the toolchain, dependency graph, or warm-up commands change.

- Keep the Cargo cache at `$HOME/.cargo-shared-target`. The bake removes `~/src` before imaging the disk.
- Match the driver, profile, packages, and features in `jobScript`. The warm-up covers Clippy, the launcher, the native addon, the workspace and compile-feature tests, and the ad hoc binary.

The image only changes on a manual bake. Check its date against the last change to the warm-up commands:

```sh
PROJECT=$(env -u GIT_COMMON_DIR -u GIT_CONFIG git --git-dir=.git config --local --get-all nub.gcloudProject)
keyward --reason "nub: check the nub-builder image date" -- \
  gcloud compute images list --project "${PROJECT:?}" --no-standard-images \
  --format='table(name,family,creationTimestamp)' --sort-by=~creationTimestamp
```

## What this does NOT give you

- **No provenance binding.** The artifact is checked for being a runnable arm64 Mach-O with a valid ad-hoc signature — which attests *runnability*, not origin. Nothing cryptographically ties the binary to the source that was sent.
- **Every build trusts the golden image.** Restrict write access to the image family in the configured project.
- **`StrictHostKeyChecking=no`.** Unavoidable with ephemeral VMs on recycled IPs. Closing it properly means `--no-address` + IAP tunnelling.

## Cost

Spot `c3-standard-8` is a few cents per build; a 7-minute release build is about $0.03, and a stray cannot outlive 45 minutes. Cost is not a reason to hesitate — contention, and third-party code on a developer machine, are what you are spending money to avoid.
