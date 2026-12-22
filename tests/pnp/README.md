# Yarn PnP test harness — how this feature is iterated on

This directory is the working system for developing and regression-testing nub's Yarn Plug'n'Play support. It exists because PnP behavior cannot be faithfully unit-tested in Rust: the `.pnp.cjs` `_resolveFilename` patch, the `pnpapi` builtin, zip-stored packages, and Node's per-version ESM format-detection quirks only reproduce against a real `yarn install`, exercised by a real nub binary, on a real Node. The design rationale and the decision record live in `wiki/research/pnp-preload-feasibility.md`; this README documents the *iteration loop* so a future agent can reproduce it in minutes instead of rediscovering it.

## The loop

1. `make-fixture.sh [dest]` builds a reproducible Yarn 4 PnP project (default `/tmp/nub-pnp-fixture`). It installs three deps chosen because they resolve through paths that fail *independently*: `lodash` (CJS, required and imported), `chalk@5` (pure ESM, `"type":"module"`, zip-stored), and `cowsay` (CJS package shipping a bin, zip-stored).
2. `run-pnp-matrix.sh [nub-binary] [node-bin-dir ...]` runs every scenario against the fixture for each Node version. With no node dirs it sweeps `~/.nvm/versions/node/*`; pass explicit bin dirs to target specific versions (or a container's `/usr/local/bin`).
3. `docker-matrix.sh [version ...]` does the same on Linux, one container per Node version (see `Dockerfile.pnp`), building a Linux nub once and layering it onto each `node:<ver>` base.

All three run on CI or the disposable builder only, never a developer machine: the fixture is a real `yarn install` of registry packages, so each script exits 2 anywhere else (`tests/lib/host-guard.sh`), and `docker-matrix.sh` forwards the disposable-host signal into its containers.

The fast inner loop during development is: edit `runtime/*.cjs|mjs` (read at spawn — no rebuild needed for JS-only changes), then `run-pnp-matrix.sh target/debug/nub <dir1> <dir2> …`. Rust changes need `cargo build` first. The Docker leg is for Linux/floor confirmation before relying on a result, per the repo's "use Docker instead of declaring things untestable" rule in `AGENTS.md`.

## Why version-switching via PATH

nub discovers its Node from `PATH`, so `PATH="<nvm-version>/bin:$PATH" nub …` is the cheapest way to drive nub onto a specific Node and flip between the **fast tier** (Node 22.15+, sync `module.registerHooks`) and the **compat tier** (18.19–22.14, async loader-worker via `module.register`). Those two tiers take different PnP code paths and broke differently, so every scenario must be checked on both. The dev box runs a single modern Node (often 26), which masks every compat-tier and floor-only defect — version-switching (and Docker) is how you stop trusting a green run on one Node.

## The scenarios, and what each guards

| Scenario | Path exercised |
| --- | --- |
| `cjs` | `require()` of a CJS PnP dep — `--require .pnp.cjs` + the fast-tier `_resolveFilename` PnP branch |
| `esm-cjsdep` | `import` of a CJS dep from ESM — the CJS-from-ESM sub-loader (where PnP's fs patch is live) |
| `esm-puredep` | `import` of a pure-ESM **zip-stored** dep — the resolve hook must emit an explicit `format`, or Node ≤20.11 mis-tags it CJS → `ERR_REQUIRE_ESM` |
| `ts` | a `.ts` entry that imports a PnP dep — nub's transpile hook **and** PnP resolution composing (nub's core value × PnP) |
| `query` | an import of `./x.mjs?a=b/../y.cjs` — Node resolves a path with a query, so it loads `x.mjs` |
| `sfx-*` | imports of paths with a `?` or `#` — each prints the same line as plain Node: an untyped package's `.js` keeps syntax detection, no CommonJS extension or directory lookup, an empty `?` or `#` is the same module, and `--preserve-symlinks` keeps a link and its target apart |
| `sfx-zip`, `sfx-zip-sa` | a zip-stored package importing `./leaf.mjs` and `./leaf.mjs?rev=1`, through the CLI and the standalone loader — Node's resolver can't read a zip, so PnP resolves a path in it with no extension probing and keeps the query, as Yarn's own loader does |
| `sfx-zip-abs` | from inside that zip, an absolute project path with `?cache=1` under `--preserve-symlinks` — a file and a symlink to it are two modules, and a directory with a `main` is `ERR_UNSUPPORTED_DIR_IMPORT`, since a path outside a zip is Node's whoever imports it |
| `standalone-cjs` | `node --require ./.pnp.cjs --import <runtime/loader-register.mjs>` running a `"module": "commonjs"` `.ts` entry — the standalone loader, with `.pnp.cjs` loaded before Nub's hooks |
| `zip-dynamic`, `zip-static` | `import()` and a static import of chalk 5, a zip-stored ES module whose own imports use `#imports`, from a `"module": "commonjs"` `.ts` |
| `zip-twice` | chalk's entry by its zip path with `?t=1`, then by its name |
| `run` | `nub run` of a script using a PnP dep — the `compute_augmentation_env` NODE_OPTIONS path |
| `exec` | `nub exec <bin>` for a zip-stored bin — `pnpapi` resolution + `require()` load (`runtime/pnp-bin-run.cjs`). The `nubx` argv0 alias shares this path |
| `node-off` | `nub --node` must **not** resolve the dep — proves augmentation (and PnP) is fully disabled |

## No remaining gaps

Every scenario, including `nub exec` of a zip-stored bin, passes across the whole supported range (Node 18.19+) on Linux, macOS, and Windows (the CI `pnp` job in `.github/workflows/ci.yml`). On the compat tier, `query` and `standalone-cjs` expect what 95138fdf4 printed, since a `"module": "commonjs"` `.ts` runs there as an ES module. So do `sfx-zip`, `sfx-zip-sa`, and `zip-twice`, where that is a known failure rather than the intended result: a path with a `?` or `#` inside a zip is not found there, as on 95138fdf4. `sfx-zip-abs` runs on the fast tier only, and `sfx-zip-abs` and `zip-twice` run off Windows only. The two corners that initially failed and how they were closed:

- **Pure-ESM zip dep on Node <20.19** (`ERR_REQUIRE_ESM`) — the resolve hook now emits an explicit module `format` (via `runtime/pnp-util.cjs`), so older Node doesn't mis-tag a zip-stored ESM `.js` as CommonJS.
- **`nubx` of a zip-stored bin on the compat tier** (`ERR_MODULE_NOT_FOUND`) — `runtime/pnp-bin-run.cjs` loads the resolved bin via `require()` (the zip-safe CJS path where PnP's `fs` patch is live) instead of running it as a node entry (which the compat tier's `--import` would route through the ESM loader, whose existence check bypasses the patch). This mirrors `yarn exec`.
