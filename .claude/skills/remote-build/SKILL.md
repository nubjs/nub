---
name: remote-build
description: >-
  Run a nub Rust build, clippy gate, test suite, or ad-hoc fixture script on an ephemeral
  Google Cloud spot VM. Invoke (via the Skill tool) whenever you are about to build nub,
  run clippy or `cargo test`, or run a fixture or sweep. THE RULE THIS SKILL EXISTS TO
  CARRY: nothing is built or tested on the dev Mac, a warm rebuild or a single test
  included; every build and test runs here or in CI, and so does anything that runs
  third-party code (registry or Verdaccio packages, lifecycle scripts, external projects,
  dlx, global installs, Node downloads, other PMs). Jobs export
  `__NUB_DISPOSABLE_HOST=1`, so the host guard in a debug nub lets them fetch. For a
  macOS binary use scripts/mac-build.ts (a real macOS runner), never a cross-compile.
  Pairs with `dev-loop` (the test and gate invocations), `rust-build` (target-dir sharing),
  `rust-build-hygiene` (not orphaning builds), `ad-hoc-test` (what to put in an adhoc
  script), `cpu-reduction` (clearing residue that already accumulated), and `gcloud-vm`
  (the underlying VM mechanics).
metadata:
  internal: true
---

# Remote builds — where nub is built and tested

`scripts/remote-build.ts` dispatches a build/gate/probe to a throwaway GCE spot VM and reports the result. **Every nub build and test runs here or in CI, and nothing is built or tested on the dev Mac** (AGENTS.md § Builds and tests never run on the dev Mac). A builder qualifies because it is disposable and carries no developer credentials (`--no-service-account --no-scopes`, a per-VM throwaway SSH key) and no real user filesystem. For a macOS binary use [`scripts/mac-build.ts`](../../../scripts/mac-build.ts) instead — it builds natively on a real macOS runner, with no stub TBDs, no pinned zig, and a correct deployment target. Read its file header before you run it: it carries the full rationale and the one trade-off that bites, which is that the transport is git, so your work must be PUSHED before it can be built. Measurements and decision record: `internal/research/remote-build-offload.md` (gitignored; absent in a clean checkout).

```sh
nub scripts/remote-build.ts --job clippy --detach        # start it, print the VM name, exit
nub scripts/remote-build.ts --attach <vm-name>           # stream + collect; deletes the VM
nub scripts/remote-build.ts --job clippy                 # foreground; only if you can wait
nub scripts/remote-build.ts --job test                   # every `cargo test` of CI's Linux test job
nub scripts/remote-build.ts --job adhoc --script f.sh    # build nub, then run YOUR script
nub scripts/remote-build.ts --fanout 10 --job clippy     # 10 builders at once
nub scripts/remote-build.ts --reap                       # delete stray builder VMs
nub scripts/remote-build.ts --build-image                # re-bake the golden image
nub scripts/remote-build.ts --upkeep                     # re-bake it if main has moved enough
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

- **The base is where `HEAD` meets `origin/main`.** The VM fetches it shallowly into `~/base.git`, outside the tree, and checks it out into `~/src`. The image holds the commit it was baked from, so the fetch brings only what differs from it. The machine sends commits since, staged and unstaged edits, and untracked files that aren't ignored. The VM deletes the base's paths the tree lacks.
- **Both sides hash a manifest before the job starts.** It covers every path, its kind (file, executable, symlink, empty directory) and its content. A mismatch fails the job and names the paths.
- **The VM then dates every file by its content**, which is what lets a warm image compile only what changed. See [The golden image](#the-golden-image).
- **A base GitHub can't serve sends the whole tree.** This happens when origin isn't `nubjs/nub` or `HEAD` shares no commit with `origin/main`. `--full-sync` forces it.
- **Every upload runs in one of 4 slots, at 96 KiB/s each.** The slots are `lockf` locks on files in `~/.cache/remote-build-upload-slots/`, shared with other projects' remote-build scripts, so the cap is machine-wide. The kernel frees a slot when its holder exits. Never delete those files: one removed while held lets a second upload into its slot.
- **Each sync fails if rsync sends more than its plan named.** The log line `… sent from this machine` gives the bytes.

A whole-tree sync is 3,741 files, 139 MB raw and about 50 MB compressed. A worktree a few edits from `main` sends a few kilobytes.

After changing the sync, run `--self-test`. It needs no VM and sends nothing. It plans and applies two worktrees of `origin/main`, one with a thread's kind of edits and one merge batch, and checks that each plans at most 256 KB and hashes as a full sync does. It also checks that the slots hold under contention. `scripts/remote-build.test.mts` checks the same delta on a synthetic repository in CI.

`--attach` polls the job over one SSH connection per poll. The poll waits on the VM for the job to end, so a finished VM is deleted at once.

## What a job costs

Everything that compiles or runs nub goes here. Measured on `n2-standard-16`:

| Job | Time |
|---|---|
| warm incremental build | 8.1s |
| `clippy --all-targets --all-features` | 35.3s |
| `cargo test` (whole workspace, warm) | 39.4s |

A bare compile check has no job type of its own: `--job clippy` type-checks every target. Each job is its own VM, so batch edits rather than sending one job per edit. Real macOS or Windows behavior goes to `ci-adhoc-test`.

**`--job adhoc` runs YOUR script against a freshly built binary.** The payload runs at the synced repo root with `NUB_BIN` naming a debug build of the synced tree (real addon staged, not the placeholder), and its exit code is the job's. On a branch that touches the engine, that build is the longest step of a short job, so the launcher reads the script to see which one it needs:

- A script that never names `NUB_BIN` starts without one, so it needs no flag to reach its first line on a tree where nub doesn't compile. A harness it runs that uses `NUB_BIN` still finds it: the first use builds it. `--no-build` skips the addon as well, for a tree where that doesn't compile.
- Otherwise it is a dev-profile build, and a `cargo test -p nub-cli` in the script compiles only what that left.
- A script that says `fast` gets the fast-profile build, in `$CARGO_TARGET_DIR/fast/nub`, as every script did before 2026-12-22. Say it only to rebuild that profile yourself, since a `cargo test` beside it compiles the engine a second time.

Two habits make a script compile the whole dependency graph again, which is five minutes or more:

- **Setting `CARGO_PROFILE_*` or `RUSTFLAGS`.** `CARGO_PROFILE_DEV_DEBUG=0`, for one, gives every crate a profile the image holds nothing for.
- **Building in a target directory of its own.** Leave `CARGO_TARGET_DIR` as the job sets it, and give the engine `$HOME/aubet`.

To run a test executable yourself, take its path from what `cargo test --no-run` prints. Cargo 1.100 puts it in `debug/build/<crate>/<hash>/out/`, no longer in `debug/deps/`.

The image carries Node 26 + npm; install any other reference tool (pnpm, bun) inside the script, under a scratch prefix rather than globally. Each invocation is its own throwaway VM, and booting it and sending the tree cost as much as a short script does, so batch a sweep into one script rather than one VM per fixture. What belongs in the script: the `ad-hoc-test` skill.

**Every job exports `__NUB_DISPOSABLE_HOST=1`.** A debug-assertion nub (the `NUB_BIN` build, every `cargo test` build) enforces a host guard: it refuses persistent user-location writes outside the temp dir on any host, and refuses third-party downloads unless the host is disposable — `GITHUB_ACTIONS=true`, or that marker on a non-macOS host. The marker is what lets a builder job install packages; it never relaxes the write rule, so a script still sandboxes each fixture with `sandbox_user_env` from `tests/lib/host-guard.sh` (HOME, `ZDOTDIR` and every XDG dir at a temp root), and harnesses that fetch still call `require_disposable_host`. Never export the marker on a developer machine (macOS ignores it).

**For builds and gates, why remote helps is disk, not cores** (for fixtures and anything third-party, the reason is safety). Under load the Mac sits at ~30% idle CPU with a load average of 155, sys ~25%, disk at 3000–4000 tps at 5–6 KB/transfer — cargo fingerprint/stat churn across a dozen multi-GB target dirs on one APFS volume. Each remote builder brings its own disk; more local cores would not have helped.

## Gotchas

- **macOS ships openrsync ("2.6.9 compatible"), not rsync 3.x.** Any 3.x-only flag fails the whole sync. Sync uses a `--files-from` **allowlist** built from `git ls-files`; an `--exclude` blocklist makes rsync walk ~99 GB of gitignored tree and time out at 120s. The VM deletes stale paths itself, so no rsync deletion flag is needed.
- **A builder can silently degrade the binary three ways** — `aube-resolver/build.rs` ships an *empty primer* (falling back to network packument fetches, exit 0) if `node` is missing, if `generate-primer.mjs` fails to spawn, or if it exits non-zero. The job script’s `command -v node` check catches only the first, and that is deliberate: it does **not** set `AUBE_REQUIRE_PRIMER=1`. That guard protects a *shipped binary*, which is why `release.yml` sets it and `ci.yml` does not — a lint or test gate ships nothing. Setting it here made every remote job die in `build.rs`, because the primer JSON is gitignored (so the `git ls-files`-driven sync cannot carry it) and regenerating it needs the networked registry crawl only the release pipeline runs.
- **Under `--all-features`, `crates/nub-core/build.rs` panics** unless `runtime/addons/nub-native.node` is staged AND the vendored `runtime/node_modules` are present. The job script stages a placeholder addon and grants `NUB_ALLOW_INCOMPLETE_RUNTIME=1`, as CI's clippy job does — a gate ships nothing, so it opts out rather than vendoring npm packages onto the builder. The image bake carries the same grant.
- **`cmake` is mandatory** on the builder — `libz-ng-sys` fails ~35s in without it.

## Orphaned builders cannot outlive their TTL (three layers)

A local `finally` is defeated by SIGKILL, so it is not trusted alone:

1. `finally` + SIGINT/SIGTERM handlers delete the VM on normal and interrupted paths.
2. Every builder carries `--max-run-duration=75m --instance-termination-action=DELETE`, so **GCE deletes it server-side even if the launching process dies outright.** This is the layer that holds.
3. Every VM is labelled `nub-builder=1`, so `nub scripts/remote-build.ts --reap` sweeps strays with no local state.

Layer 2 covers every instance, including the image bake. `--instance-termination-action` applies to `--max-run-duration`, not only spot preemption, and accepts `STOP` as well as `DELETE` — so the bake gets `--max-run-duration=90m` with `STOP` (what it does to itself anyway before imaging the disk) and a builder gets 75m with `DELETE` (a merely-stopped VM still bills its disk). The create window is not covered by layer 1 — GCE can have the VM up before `gcloud` returns — but layer 2 is set at create time.

**`--reap` will not touch a VM younger than 90 minutes.** With many agents sharing one GCP project, an unfiltered sweep would destroy a sibling's in-flight build. Layer 2 guarantees a healthy instance is gone by its TTL, so age *is* the definition of stray. `--reap-all` forces the unfiltered sweep. `--reap` exits non-zero if any delete fails, so "no output, exit 0" genuinely means clean.

A build is never detached **locally** — a detached local build reparents to PID 1, outlives its launcher, holds locks, and is not reaped (see `rust-build-hygiene`). `--detach` is not that: it detaches on the disposable **remote** VM, which is single-purpose and carries a hard `--max-run-duration`, so a forgotten job cannot outlive its TTL or contend with anything on the dev host.

## The golden image

Every job boots from the newest image in the `nub-builder` family of the configured project. The image holds the toolchain and the compiled output of every cargo command a job runs, for one commit of `main`. A job compiles only the crates its tree changes from that commit, and the ones above them: for a branch that touches the engine's lower crates, all of the repository's crates, in each profile the job uses.

**Why a warm image can't hide an edit.** Cargo calls a crate, or a build script that watches a file, up to date when the file is no newer than the compiled output. A file edited before the bake and sent after it would look older than the output, and the job would test the baked code and pass. So file times on a builder come from content:

- The bake dates all compiled output 1981, and keeps a manifest of the tree it compiled.
- After the sync, the VM dates each file whose content is in that manifest 1980, and every other file now. A deleted file dates its directory now.
- A launcher from before 2026-12-22 sets no times. Its files all carry real ones, newer than 1981, so every crate of the repository compiles again and only the registry's crates stay warm. That is slower and just as safe.

**`--upkeep` keeps the image fresh.** It bakes `origin/main` when `crates/`, `vendor/`, `runtime/`, `.cargo/` or the root manifest or lockfile has changed since the last bake and that was over 6 hours ago, and otherwise says that nothing is due. No launch starts it. It runs in the foreground, for about 30 minutes when it bakes, and its gcloud calls may ask for a fingerprint, so one coordinating session runs it after merges and a job never needs to. A launch prints how long ago the last bake was.

- **A bake proves itself before anything boots from it.** It repeats the warm-up until a pass compiles nothing, then runs the same commands in a job on the new image, which must compile nothing either. A bake that fails publishes no image, and jobs keep the one they have.
- **The commands are the jobs' own.** `WARMED` in the script lists them, jobs and bake share the constants, and a test compares the two. Add a command there when scripts keep running one that compiles registry crates.
- **An image takes at most 24 GB of disk,** and the bake's own job fails if it takes more. A job has 80 GB, but a launcher from before 2026-12-22 asks for 50, and a job that builds a second tree or target directory fills nearly half of that. So the bake drops the incremental caches and strips debug info from the executables.
- **Try a changed bake in a family of its own:** `--build-image --image-family nub-builder-next`, then any job with the same `--image-family`.

**To step back to the previous image,** deprecate the newest. The family then resolves to the one before it, and the next bake replaces both:

```sh
PROJECT=$(env -u GIT_COMMON_DIR -u GIT_CONFIG git --git-dir=.git config --local --get-all nub.gcloudProject)
keyward --reason "nub: list the builder images" -- \
  gcloud compute images list --project "${PROJECT:?}" --no-standard-images \
  --format='table(name,family,creationTimestamp)' --sort-by=~creationTimestamp
keyward --reason "nub: step back from a bad builder image" -- \
  gcloud compute images deprecate <newest-image> --state DEPRECATED --project "${PROJECT:?}"
```

## What this does NOT give you

- **No provenance binding.** The artifact is checked for being a runnable arm64 Mach-O with a valid ad-hoc signature — which attests *runnability*, not origin. Nothing cryptographically ties the binary to the source that was sent.
- **Every build trusts the golden image.** Restrict write access to the image family in the configured project.
- **`StrictHostKeyChecking=no`.** Unavoidable with ephemeral VMs on recycled IPs. Closing it properly means `--no-address` + IAP tunnelling.

## Cost

A spot `c3d-standard-4` costs about 5 cents an hour with its disk, and most jobs take a few minutes. `--machine c3d-standard-8` makes the test job a fifth quicker for half as much again. A VM whose job has ended and that nobody has polled for 5 minutes powers itself off; `--attach` starts it again to read the log. After 30 minutes off it is deleted, by `--reap`, `--upkeep` or the end of a `--detach` launch, which looks at most every 30 minutes. No VM outlives 75 minutes, so split a script that needs longer. Cost is not a reason to hesitate: contention, and third-party code on a developer machine, are what you are spending money to avoid.
