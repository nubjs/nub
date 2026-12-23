# Cross-format lockfile conversion harness

This harness proves that `nub pm use <target>` produces a lockfile that the real target PM accepts frozen. It is the standing proof that cross-format lockfile migration actually works — not just "nub pm use exits 0" but "the real PM is satisfied."

## The conversion matrix

For each ordered pair of a source out of {npm, pnpm, bun, yarn, yarn4} and a target out of {npm, pnpm, bun, yarn}, where `yarn` is Yarn 1, except yarn4→yarn:

1. **Generate** — the source PM installs into a clean fixture copy, writing its native lockfile. A workspace fixture lists its projects both in `pnpm-workspace.yaml` and in `package.json`; the copy keeps only the list the source PM reads, so a target that finds the projects got the list from the switch.
2. **Convert** — `nub pm use <target>[@<pin>]` reads the source lockfile and writes the target format.
3. **Judge** — the target PM frozen-installs from the converted lockfile (the real PM is the honest judge).
4. **Assert** — every direct dep from `package.json` exists in `node_modules`, and every project loads the version the source PM locked, as does each package it loads for its own dependencies. A fixture's `older/` holds manifests that pin older releases: the source PM installs from those first, so its lockfile holds versions a target that picks afresh would not install. Yarn drops them once the ranges are back, so `older-pins.mjs` puts them under the ranges in its lockfile. A leg whose source lockfile doesn't hold them fails, because it would prove nothing.

**yarn-as-target** converts the source lockfile into a classic (v1) yarn.lock and checks that real `yarn install --frozen-lockfile` leaves it alone and installs the versions it lists. The second half matters: Yarn 1 exits 0 over an entry without the archive's URL, and picks that package's version afresh. `yarn→yarn` keeps the existing yarn.lock as-is.

**yarn-as-source→yarn-as-target** exercises the "lockfile kept as-is" path — nub should succeed without converting anything.

**yarn4-as-source** installs with Yarn 4 and `nodeLinker: node-modules`. Its lockfile has `npm:` before every range and every alias, and no archive URLs. Yarn 4 is no target, because a switch writes the Yarn 1 format only, and there is no yarn4→yarn, because Nub refuses to take a project back to Yarn 1.

Same-format pairs (npm→npm etc.) are skipped since no conversion occurs — those are tested by `tests/conformance/`.

## Result matrix (as of 2026-06-18)

Every leg passes for both fixtures. The npm→pnpm (BUG-1, #19) and npm→bun (BUG-2, #20) legs that failed under nub v0.0.33 are now fixed (the npm lockfile reader populates the importer/packages graph the pnpm/bun writers need). The expected-failures mechanism is wired in (`expected-failures.txt`) and currently empty. Note: the yarn-as-target legs are now the classic-yarn convert→frozen-accept path (the old "must refuse" contract was lifted), not a refusal assertion.

| fixture | conversion | result | notes |
| --- | --- | --- | --- |
| simple | npm→pnpm | PASS | (was BUG-1 #19: empty importer — fixed) |
| simple | npm→bun | PASS | (was BUG-2 #20: empty packages — fixed) |
| simple | npm→yarn | PASS | (classic yarn.lock, frozen-accepted) |
| simple | pnpm→npm | PASS | |
| simple | pnpm→bun | PASS | |
| simple | pnpm→yarn | PASS | (classic yarn.lock, frozen-accepted) |
| simple | bun→npm | PASS | |
| simple | bun→pnpm | PASS | |
| simple | bun→yarn | PASS | (classic yarn.lock, frozen-accepted) |
| simple | yarn→npm | PASS | |
| simple | yarn→pnpm | PASS | |
| simple | yarn→bun | PASS | |
| simple | yarn→yarn | PASS | (lockfile kept as-is) |
| peers | npm→pnpm | PASS | (was BUG-1 #19 — fixed) |
| peers | npm→bun | PASS | (was BUG-2 #20 — fixed) |
| peers | npm→yarn | PASS | (classic yarn.lock, frozen-accepted) |
| peers | pnpm→npm | PASS | |
| peers | pnpm→bun | PASS | |
| peers | pnpm→yarn | PASS | (classic yarn.lock, frozen-accepted) |
| peers | bun→npm | PASS | |
| peers | bun→pnpm | PASS | |
| peers | bun→yarn | PASS | (classic yarn.lock, frozen-accepted) |
| peers | yarn→npm | PASS | |
| peers | yarn→pnpm | PASS | |
| peers | yarn→bun | PASS | |
| peers | yarn→yarn | PASS | (lockfile kept as-is) |

Tool/version matrix (2026-06-18): npm 11.13.0, pnpm 10.15.1, yarn 1.13.0, bun 1.3.14.

## Findings

### BUG-1 (#19) and BUG-2 (#20) — FIXED

The two npm-source conversion bugs documented below are fixed as of 2026-06-18: npm→pnpm now writes a fully-populated importer block, and npm→bun a populated packages block. Both legs pass for the simple and peers fixtures (pnpm/bun frozen-accept the converted file). The original analysis is retained below for the record; the `expected-failures.txt` entries that gated them have been removed.

### BUG-1: npm→pnpm — importer block written empty, pnpm rejects with ERR_PNPM_OUTDATED_LOCKFILE

When converting from `package-lock.json` to `pnpm-lock.yaml`, the converter writes an empty importer block (`.: {}`), omitting the `dependencies` and `devDependencies` specifiers. pnpm's frozen-lockfile check compares these specifiers against `package.json` and errors:

```
ERR_PNPM_OUTDATED_LOCKFILE  Cannot install with "frozen-lockfile" because pnpm-lock.yaml is not up to date with package.json
  Failure reason:
  specifiers in the lockfile don't match specifiers in package.json:
* 4 dependencies were added: type-fest@^4.0.0, debug@^4.4.0, kleur@^4.1.5, ms@^2.1.3
```

**What nub writes (converted from package-lock.json):**
```yaml
importers:
  .: {}
```

**What pnpm requires:**
```yaml
importers:
  .:
    dependencies:
      kleur:
        specifier: ^4.1.5
        version: 4.1.5
      ms:
        specifier: ^2.1.3
        version: 2.1.3
    devDependencies:
      type-fest:
        specifier: ^4.0.0
        version: 4.41.0
```

The packages block (resolution + snapshots) is written correctly; only the importer specifier map is missing. Note this only affects npm→pnpm; the inverse (pnpm→npm, pnpm→bun, bun→pnpm, yarn→pnpm) all pass, meaning the pnpm reader correctly populates the graph and the npm/bun writers write correct output. The npm lockfile reader is not propagating specifier data into the `LockfileGraph` importers.

Affected paths: npm→pnpm only (both fixtures).

### BUG-2: npm→bun — packages block written empty, bun rejects with InvalidPackageInfo

When converting from `package-lock.json` to `bun.lock`, the converter writes an empty `packages` block. Bun tries to resolve the root workspace's dev dependency (`type-fest`) but finds no package entry:

```
error: Failed to resolve root dev dependency 'type-fest'
    at bun.lock:5:9
InvalidPackageInfo: failed to parse lockfile: 'bun.lock'
```

**What nub writes (converted from package-lock.json):**
```json
{
  "workspaces": { "": { "dependencies": {...}, "devDependencies": {...} } },
  "packages": {}
}
```

**What bun requires:** a package entry per resolved package, e.g.:
```json
"packages": {
  "kleur": ["kleur@4.1.5", "", {}, "sha512-..."],
  "ms": ["ms@2.1.3", "", {}, "sha512-..."]
}
```

Same root cause pattern as BUG-1: the npm lockfile reader is not populating the graph data that the bun writer needs. The workspace dep/devDep lists are written (the metadata from `package.json` comes through), but the resolved package versions + integrity hashes are lost.

Affected paths: npm→bun only (both fixtures). Note that bun→npm, pnpm→bun, yarn→bun all pass — meaning the bun writer works when reading from non-npm graphs.

### Fidelity note: resolved URL loss in →npm conversions

When converting to `package-lock.json` (from pnpm or bun), the `resolved` field (tarball URL) is absent from each package entry — only `integrity` is written. npm `ci` still passes because npm re-derives the registry URL from the package name + version + registry config. This means the converted npm lockfile does not reproduce the source PM's pinned registry URL, which could be a problem for projects using a private registry without a matching `.npmrc`. npm accepts it for public registry packages; document as a known limitation.

Example diff (from pnpm→npm, simple fixture):
- Native npm lockfile: `"resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz", "integrity": "sha512-..."`
- Converted lockfile: only `"integrity": "sha512-..."` — `resolved` key absent.

## How to run

On CI or the disposable builder only (for example from a `nub scripts/remote-build.ts --job adhoc --script <file> --detach` script), never a developer machine: these are real installs, so `run.sh` exits 2 anywhere else (`tests/lib/host-guard.sh`).

```sh
tests/conversion/run.sh                          # auto-detect target/release/nub
tests/conversion/run.sh target/debug/nub         # explicit binary
tests/conversion/run.sh target/release/nub peers # one fixture
KEEP=1 tests/conversion/run.sh                   # keep sandbox for forensics
SANDBOX_ROOT=/tmp/my-sandbox tests/conversion/run.sh  # fixed sandbox path
SKIP_YARN=1 tests/conversion/run.sh              # skip yarn legs
PNPM_PIN=10.15.1 tests/conversion/run.sh         # override pnpm pin

# Yarn 4 has Yarn 1's name on PATH, so it goes elsewhere
npm install --prefix /tmp/yarn4 @yarnpkg/cli-dist@4.19.0
YARN4=/tmp/yarn4/node_modules/.bin/yarn tests/conversion/run.sh
```

Requirements: network access to the npm registry (real installs — that is the point), `node` on PATH, and each source/target PM on PATH. Missing PMs print a `NOTE:` line and their legs are skipped. The sandbox redirects `HOME` and all `XDG_*` dirs to a fresh temp root so no dev-box config leaks in or out. On failure the sandbox is kept and per-leg logs (`logs/<fixture>--<src>-to-<tgt>.log`) plus staged runs (`runs/<fixture>--<src>-to-<tgt>/`) are available.

## Fixtures

| fixture | what it exercises |
| --- | --- |
| `simple` | plain registry deps, direct + transitive overlap (`debug`→`ms` and `ms` direct), devDep |
| `peers` | peer dependencies — `react-dom@18` with a peerDep on `react@18`, exercising peer resolution across formats |
| `aliases` | packages under another name (`"semver-6": "npm:semver@^6.0.0"`): one that the project declares, and three that `@isaacs/cliui` does, below `glob` too |
| `empty-root-importer` | a workspace whose root declares nothing |
| `workspace-versions` | three projects that each want another major of `semver`, two of them another `ms` the root lacks; every project must load its own (`tests/lib/declared-versions.mjs`), at the older release its lockfile holds |
| `project-lockfiles` | a pnpm workspace with `sharedWorkspaceLockfile: false`, where the root's lockfile lists the root alone; pnpm is the only source (`sources`) |
| `overrides` | one override in every field a package manager reads it from, deciding a transitive dependency and a project's own; the converted lockfile must record it where the target does |
| `folders` | a folder of the project as a `file:` dependency, with a major of `is-number` the root doesn't have; npm links it, the others copy it |

The first two are adapted from `tests/conformance/fixtures/` and kept small for fast iteration.

## Relation to other harnesses

- `tests/conformance/` — bidirectional drop-in: real PM writes → nub frozen-reads (Dir A); nub writes → real PM frozen-reads (Dir B). Does not test cross-format conversion.
- `tests/aube-conformance/` — nub writes → real PM judges, plus the `pm use nub` / `pm use pnpm` round-trip within pnpm format. Does not test npm or bun as conversion source.
- **This harness** adds the cross-format dimension: every (source, target) combination over {npm, pnpm, bun, yarn}, and Yarn 4 as a source.
