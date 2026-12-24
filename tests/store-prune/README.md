# Store-prune test harness

This directory runs `nub store prune` against a store that real installs filled. The Rust unit tests in [`store.rs`](../../vendor/aube/crates/aube/src/commands/store.rs) and [`gvs_registry.rs`](../../vendor/aube/crates/aube/src/commands/gvs_registry.rs) cover the plan and the removal directly. This harness covers what they can't: the command line, a real `nub install` that registers its project, and whether a project still *loads its packages* after a prune.

That last check is the point. A prune that deletes a directory a live project links to reports success, and only a module resolution that fails at runtime shows it.

## The loop

On CI or the disposable builder only, never a developer machine: the sweep installs real packages, so the script exits 2 anywhere else (`tests/lib/host-guard.sh`).

```sh
scripts/rust-build.sh build -p nub-cli --profile fast
bash tests/store-prune/run-prune-sweep.sh target/fast/nub
```

The script takes the binary as its first argument (or `$NUB`), defaulting to `target/fast/nub`, and exits non-zero if a check fails. CI runs it after the brand sweep, on one Linux leg of [`ci.yml`](../../.github/workflows/ci.yml).

**It points `HOME` and every XDG directory into a `mktemp` sandbox and sets `CI=false`.** The sweep plants entries nobody uses and prunes them, so a real store would lose real packages. CI turns the global virtual store off, and most of the sweep is about that store.

## What it checks

| Rule | How |
| --- | --- |
| A store without its registry of projects is left alone | The prune fails and removes nothing, because no entry can be told from an old one. |
| An entry no project links to goes at once, the others stay | A planted entry goes, and three projects still load their packages from the store. `--dry-run` names it first and removes nothing. |
| An extracted tree is held for 30 days | A planted tree survives one prune and goes in the next, once its record is backdated. |
| A second prune finds nothing | It says so. |
| A deleted project counts no more | Its record goes, and so does what only it used. |
| An install with nothing to do registers its project | The record is deleted before such an install. The absence of `phase:link ` under `RUST_LOG=debug` proves that it took the short path, and an install that links proves that the line can appear. |
| A hoisted project registers too | It uses extracted trees, which only its own record protects. |
| `nubx` leaves no record | The folder it installs into is gone when it ends. |

## Known gaps

Only macOS on APFS builds extracted trees, so the one here is planted. Windows is uncovered: the harness is bash.
