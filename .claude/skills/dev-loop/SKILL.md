---
name: dev-loop
description: >-
  Build and test nub during development. Invoke (via the Skill tool) whenever
  you need to compile the dev `nub` binary, check that an edit compiles, run a
  specific test file or a single test, or get oriented in the codebase (the
  crate map). THE RULE IT CARRIES: nothing is built or tested on the dev Mac, a
  warm rebuild or a single test included — you edit in a worktree, and a
  `remote-build` job or CI compiles and runs it. Covers which job answers which
  question, the test invocations that go in an adhoc script, the exact CI cheap
  gates, and the `fast`-profile build for a machine where Nub may be built (the
  `rust-build` skill owns its shared target dir).
metadata:
  internal: true
---

# Building & testing nub

**Nothing compiles on the dev Mac.** Edit in a worktree, then send that tree to a builder VM (the `remote-build` skill) or to CI:

| Question | Job |
|---|---|
| Does it compile, and is it lint-clean? | `nub scripts/remote-build.ts --job clippy --detach` |
| Does this test pass? | `--job adhoc --script <file> --detach`, with a `cargo test` line from Step 3 in the script |
| Does the whole suite pass? | `--job test --detach` |
| Does the feature work on a fixture? | `--job adhoc --script <file> --detach`, where `NUB_BIN` names the fresh build (the `ad-hoc-test` skill) |
| Does it work on macOS or Windows? | a CI branch probe (the `ci-adhoc-test` skill) |

Collect a job with `nub scripts/remote-build.ts --attach <vm-name>`. Each job is its own VM, so batch your edits, and ask everything you want to know in one script. The rule and its reasons are in `AGENTS.md` → "Builds and tests never run on the dev Mac".

**A debug build enforces the safety half.** Every debug-assertion nub (`--profile fast`, `nub-dev`, `cargo run`, every `cargo test` build) carries a host guard: it refuses to write a persistent user location (shell profile, PATH dir, global package dir or bin, user config or credentials) outside the temp dir, and off a disposable host it refuses to download third-party code (tarballs, git deps, Node binaries, upgrades). A refusal means the fixture needs `sandbox_user_env` (`tests/lib/host-guard.sh`) — never work around it, and never set `__NUB_DISPOSABLE_HOST` on a developer machine.

nub is a Rust workspace — `nub-cli`, `nub-core`, `nub-native` plus the vendored aube PM engine (`vendor/aube`, plain in-tree files, its own Cargo workspace, linked in-process as a library).

## Step 1 — Set up a worktree

Create one with the `worktree` skill (`nub scripts/new-worktree.ts <slug>`) and edit there. `remote-build` sends the worktree it is started in.

## Step 2 — Build the dev binary (the `fast` profile)

An adhoc job has already built it: use `$NUB_BIN`. This step is for a machine where Nub may be built, such as a cloud box or a contributor's own. Build with `--profile fast` (never `release`) through `scripts/rust-build.sh`, not with a raw `export CARGO_TARGET_DIR`: the wrapper shares one target dir across worktrees and isolates one that would clobber a sibling. **The `rust-build` skill owns the target-dir decision.**

```bash
# The dev CLI binary -> $(scripts/rust-build.sh --print-target)/fast/nub. This is the iteration build.
scripts/rust-build.sh build -p nub-cli --profile fast

# Full dev binary + N-API addon, symlinked on PATH as nub-dev / nubx-dev:
make install-dev        # addon-fast, then `scripts/rust-build.sh build --profile fast`, then symlinks
                        # nub-dev/nubx-dev -> $(scripts/rust-build.sh --print-target)/fast/nub — the
                        # wrapper's hashed bucket under ~/.cache/nub/, NOT the repo's target/. The bucket
                        # id tracks depended-on crate content, so a change under vendor/aube or nub-core
                        # moves it: re-run install-dev or nub-dev keeps resolving to the previous bucket.

# Just the native addon (oxc transpiler), fast profile:
make addon-fast         # -> runtime/addons/nub-native.node
# Release-profile addon (only when you specifically need release behavior):
make addon
```

There is **no `nub build` command**.

**Why `fast`, never `release`, for iteration** (measured, macOS arm64):

| build | wall time |
|---|---|
| `--profile fast`, cold, empty shared target dir | **~3 min** |
| `--profile fast`, fresh worktree against a WARM shared target dir | only the ~10 workspace crates recompile |
| `--profile fast`, rebuild after a 1-file change, same target dir | **~5s** |
| `--profile release`, cold | **~15 min** (and re-LTOs the whole binary on every change) |

`fast` (defined in `Cargo.toml`) inherits `dev` — debug-assertions + overflow checks stay on — drops LTO, uses `codegen-units=256`, line-tables-only debuginfo, `incremental=true`. `release` is a ship profile.

**sccache is NOT used** — measured at a 0% Rust cache-hit rate across separate target dirs (rustc embeds per-target-dir artifact paths in its cache keys; `--remap-path-prefix` + `CARGO_INCREMENTAL=0` doesn't fix it). One shared target dir sidesteps it entirely.

## Step 3 — Run tests

**Tests run on the builder, not here.** Put the invocation in a `remote-build --job adhoc` script (or use `--job test`), where the job's `__NUB_DISPOSABLE_HOST=1` lets the guarded debug build fetch for the suites that install packages. On the Mac the command hook (`scripts/host-guard-hook.mjs`) refuses `cargo test`, `cargo run` and any script under `tests/`, offline ones included. Every invocation below belongs in that script.

```bash
# A specific integration-test file (file stem under crates/nub-cli/tests/):
cargo test -p nub-cli --test pm_verbs
cargo test -p nub-cli --test install_engine

# A single test by name substring (across the crate):
cargo test -p nub-cli <substring>
# Pin exactly one test:
cargo test -p nub-cli -- --exact <full::module::path::to::test>

# A core crate's tests:
cargo test -p nub-core

# nub-native is its OWN workspace (excluded from the root one), so `-p nub-native`
# from the repo root fails — run it from inside the crate. The cdylib sets
# `test = false`, so this just compiles the addon; its unit-testable logic lives
# in the napi-free nub-cache-key crate (`cargo test -p nub-cache-key`).
(cd crates/nub-native && cargo test)

# The VENDORED AUBE crates are their own workspace, and here the CWD is load-bearing
# for CORRECTNESS. `vendor/aube/.cargo/config.toml` pins RUST_TEST_THREADS = "1" because
# several aube-util tests mutate the process env and setenv/getenv are not thread-safe.
# Cargo discovers config from the CWD, NOT from --manifest-path, so running from the repo
# root silently bypasses the pin, runs those tests in parallel, and produces failures CI
# never sees (`set_allow_builds_*`, `pnpmfile::tests::detect_*`) that look like real bugs.
(cd vendor/aube && cargo test -p aube-resolver)   # RIGHT — inherits the serial pin
# cargo test --manifest-path vendor/aube/Cargo.toml -p aube-resolver
#   ^ WRONG from the repo root: resolves the crate but drops the pin.

# Everything (`nub scripts/remote-build.ts --job test --detach`):
cargo test          # or `make test`
```

The `nub-cli` integration suite lives in `crates/nub-cli/tests/*.rs` — `pm_verbs`, `install_engine`, `info_engine`, `cli_grammar_parity`, `pm_identity`, `pm_two_mode`, `resolution_compat`, `node_compat`, `version_tiers`, `workspace_run`, the `pm_shim*` / `*_config` files. Use the file stem as `--test <stem>`.

### NEVER judge pass/fail from a piped `cargo test`

```bash
cargo test 2>&1 | tail -80        # ← the pipe's status is tail's, not cargo's
echo $?                           # 0, even with failures above
```

A pipeline reports the LAST command's status, so `| tail`, `| grep`, `| head` all
report success while tests were failing. The failure lines scroll past the window
you kept, and a green-looking `$?` is what you act on. This has produced a
confident "all green" on a red suite in this repo more than once.

Judge from the process itself:

```bash
cargo test; echo "EXIT=$?"                      # status is cargo's
cargo test > /tmp/t.log 2>&1; echo "EXIT=$?"    # then grep the file at leisure
set -o pipefail                                 # if you must pipe
```

Same trap for `clippy` and any gate whose verdict is its exit code. Grepping the
output for `FAILED` is not equivalent either: a suite that fails to COMPILE prints
`error[E…]` and no `FAILED` line at all, so a grep-based check reads it as clean.

## Step 4 — Before pushing: the exact CI cheap gates

Match `.github/workflows/ci.yml` exactly — a scoped `-p` without `--all-targets` misses test-code lints:

```bash
NUB_ALLOW_INCOMPLETE_RUNTIME=1 cargo clippy --all-targets --all-features --profile fast -- -D warnings
cargo fmt --check
cargo test -p <crate>        # on the builder; scoped to what you changed; DEFAULT profile, as CI runs it
```

`--all-features` turns on `embed-runtime`, which requires a fully staged `runtime/` — the addon plus the vendored `node_modules`. A lint ships nothing, so it opts out, exactly as CI's clippy job and `make verify` do. The `rust-build` skill carries the detail and the placeholder-addon recipe.

Keep `--profile fast` on clippy — it is what CI's check and clippy jobs run and it keeps the gates in the same artifact universe as the dev loop; without it, gating drives a second full dependency build under `dev`. `cargo test` stays on the default profile, matching CI's test jobs.

**`cargo fmt --check` is the one gate that runs here; clippy and the tests run on a builder** — `nub scripts/remote-build.ts --job clippy --detach`, then `--attach <vm-name>` to collect (the `remote-build` skill) — for a few cents each, with the byte-identical CI invocation. **Use `--detach`/`--attach`, not the plain foreground form**: a foreground run is SIGKILLed at the agent harness's timeout, which no handler can catch, so cleanup is skipped and the builder leaks until its server-side TTL. For a macOS binary, `nub scripts/mac-build.ts` builds natively on a real macOS runner and pulls the signed artifact back.

Then run the full [pre-push verification loop in AGENTS.md](../../../AGENTS.md). For the e2e probe loop, use the `ad-hoc-test` skill (a builder adhoc script). Get it green before pushing and push ONCE.

---

## Crate map

**`crates/nub-cli`** — the CLI (clap dispatch + PM verb routing).
- `src/cli.rs` — the clap command grammar + dispatch (the pnpm-compatible PM surface, `run`/`watch`/`nubx`/`upgrade`/`node`, the top-level file runner).
- `src/main.rs` — entry point.
- `src/pm_engine/` — routes PM verbs into the vendored aube engine in-process. `mod.rs` (`ENGINE_VERBS`), `present.rs` (rebrands engine output: `ERR_AUBE_*`→`ERR_NUB_*`, `aube`→`nub`), `config_scope.rs` (mirror-active-PM / brand-boundary config policy), `identity.rs` (PM-identity inference), `install_family.rs`, `info_family.rs`, `publish_family.rs`, `store_config_family.rs`, `use_*.rs`, and `bun_config.rs` / `yarn_*` / `unsupported_config.rs` for incumbent-PM compat.
- `src/agent/` — agent surface.
- `tests/*.rs` — integration tests.

**`crates/nub-core`** — runtime/orchestration.
- `src/node/` — `discovery.rs` (find the user's Node on PATH), `version.rs`, `flags.rs` (V8 / Node flag injection), `feature_matrix.rs` (tier + Node-version gating — the source of truth for version-gated feature claims), `spawn.rs`, `mod.rs`.
- `src/pm/`, `src/workspace/`, `src/version_management/`.
- `src/pnp.rs` — Yarn PnP support.

**`crates/nub-native`** — the N-API addon (a cdylib loaded into the user's Node process). oxc-based transpiler + resolver: `transform.rs`, `resolve.rs`, `tsconfig.rs`, `cache.rs`, `detect.rs`.

**`vendor/aube`** — the vendored PM engine. Its own Cargo workspace; nub takes path deps into `vendor/aube/crates/*` and calls `aube::commands::<verb>::run(...)` in-process, never as a subprocess. Changes are normal nub edits/PRs (no pin, no submodule). For upstream sync, see the `aube-bump` skill.

---

## Quick reference

```bash
# fresh worktree (see the `worktree` skill: nub scripts/new-worktree.ts <slug>)
cd ~/.cache/nub/worktrees/<slug>
cargo fmt --check                                              # the one gate that runs here

# compile and lint, the whole suite, or a script of your own — all on a VM
nub scripts/remote-build.ts --job clippy --detach
nub scripts/remote-build.ts --job test --detach
nub scripts/remote-build.ts --job adhoc --script probe.sh --detach
nub scripts/remote-build.ts --attach <vm-name>                 # again each time it exits 75

# lines for probe.sh
cargo test -p nub-cli --test <file_stem>                       # one file
cargo test -p nub-cli <substring>                              # one test by name
"$NUB_BIN" <file>                                              # the fresh build, on a fixture
```
