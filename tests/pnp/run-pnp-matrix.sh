#!/bin/bash
# Exercise nub's Yarn PnP support against a real fixture across multiple Node
# versions — the matrix that found (and now guards) every PnP corner.
#
# Each scenario probes a distinct resolution path that fails independently:
#   cjs          require() a CJS PnP dep                  (.pnp.cjs --require + _resolveFilename)
#   esm-cjsdep   import a CJS PnP dep from ESM            (CJS-from-ESM sub-loader)
#   esm-puredep  import a pure-ESM zip-stored PnP dep     (resolve hook must emit `format`)
#   query        import a path with a `?` query           (Node resolves it, not PnP)
#   sfx-*        imports of paths with a `?` or `#`       (same line as plain Node prints)
#   standalone-cjs  the standalone loader runs a `.ts` compiled to CommonJS
#                (`.pnp.cjs` loads before Nub's hooks; no `format` on a `.ts`)
#   zip-*        a zip-stored ES module with `#imports`, from a `"module": "commonjs"`
#                `.ts` and twice under two URLs
#
# Below 22.15 Nub's hooks run in a loader worker, where a `"module": "commonjs"` `.ts`
# runs as an ES module, as on 95138fdf4: there the query and standalone-cjs scenarios
# expect what 95138fdf4 printed. So do sfx-zip, sfx-zip-sa and zip-twice, and there that
# is a known failure, not the intended result: a path with a `?` or `#` inside a zip,
# which Yarn's own loader resolves, is not found, as on 95138fdf4. Sending it to PnP from
# the worker loaded the zip module under a second URL and broke a later import of the
# same package by name.
#   run          `nub run` a script using a PnP dep       (compute_augmentation_env path)
#   nubx         `nubx <bin>` for a zip-stored bin        (pnpapi resolve + require() load)
#   node-off     `nub --node` must NOT resolve the dep    (augmentation disabled)
#
# All scenarios pass across the full supported range (18.19+). nubx of a zip-stored
# bin works on every tier because the runner loads the bin via require() (zip-safe),
# mirroring `yarn exec`, not as a node entry. See wiki/research/pnp-preload-feasibility.md.
#
# Usage:
#   tests/pnp/run-pnp-matrix.sh [nub-binary] [node-bin-dir ...]
# With no node-bin-dirs it sweeps every ~/.nvm/versions/node/* it finds; otherwise
# pass explicit bin dirs (e.g. a container's /usr/local/bin). Defaults nub to
# target/release/nub, then target/debug/nub.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
# shellcheck source=../lib/host-guard.sh
. "$SCRIPT_DIR/../lib/host-guard.sh" || exit 2
require_disposable_host "the PnP matrix builds Yarn fixtures from the registry and runs cowsay through nub exec"
FIXTURE="${NUB_PNP_FIXTURE:-/tmp/nub-pnp-fixture}"

NUB="${1:-}"
if [ -z "$NUB" ]; then
  NUB="$REPO_DIR/target/release/nub"; [ -x "$NUB" ] || NUB="$REPO_DIR/target/debug/nub"
fi
shift || true
if [ ! -x "$NUB" ]; then echo "error: nub binary not found/executable at $NUB" >&2; exit 1; fi
# Absolutize — the probes `cd` into the fixture, so a relative nub path would break.
NUB="$(cd "$(dirname "$NUB")" && pwd)/$(basename "$NUB")"

# The bin scenario uses `nub exec <bin>`, which routes through the SAME run_exec PnP
# path as the `nubx` argv0 alias but needs no argv0 symlink — portable to Windows CI.

[ -f "$FIXTURE/.pnp.cjs" ] || "$SCRIPT_DIR/make-fixture.sh" "$FIXTURE"

# Workspace (monorepo) fixture — scenarios run from a member subdir.
WS_FIXTURE="${NUB_PNP_WS_FIXTURE:-/tmp/nub-pnp-ws}"
WS_MEMBER="$WS_FIXTURE/packages/a"
[ -f "$WS_FIXTURE/.pnp.cjs" ] || "$SCRIPT_DIR/make-fixture-ws.sh" "$WS_FIXTURE"

# Fail loudly if either fixture didn't build (e.g. a Yarn install error) — otherwise a
# build failure masquerades as every scenario failing, which is a confusing signal.
[ -f "$FIXTURE/.pnp.cjs" ]    || { echo "error: single-package fixture failed to build at $FIXTURE" >&2; exit 2; }
[ -f "$WS_FIXTURE/.pnp.cjs" ] || { echo "error: workspace fixture failed to build at $WS_FIXTURE" >&2; exit 2; }

# Node bin dirs to sweep.
NODE_DIRS=("$@")
if [ ${#NODE_DIRS[@]} -eq 0 ]; then
  for d in "$HOME"/.nvm/versions/node/*/bin; do [ -d "$d" ] && NODE_DIRS+=("$d"); done
fi
[ ${#NODE_DIRS[@]} -gt 0 ] || { echo "error: no node bin dirs to test" >&2; exit 1; }

# The probes run the fixture's packages, so from here on HOME and every per-user
# dir live in the sandbox make-fixture.sh installed with, where Corepack's Yarn
# and the global package cache already sit. (The nvm default above needs the
# real HOME, so it comes first.)
sandbox_user_env "${TMPDIR:-/tmp}/nub-pnp-fixture-env"

# The standalone loader from this checkout, as the file URL `--import` takes.
LOADER="$("${NODE_DIRS[0]}/node" -p 'require("url").pathToFileURL(process.argv[1]).href' "$REPO_DIR/runtime/loader-register.mjs")"

# probe <node-bin-dir> <invocation...> -> grep token; prints OK/X
run() { ( cd "$FIXTURE" && PATH="$1:$PATH" "${@:2}" ) 2>&1; }
# Same, but from the workspace MEMBER dir (cwd is a subdir; .pnp.cjs is at an ancestor).
runws() { ( cd "$WS_MEMBER" && PATH="$1:$PATH" "${@:2}" ) 2>&1; }
fails=0

printf "nub: %s\n\n" "$NUB"
for bin in "${NODE_DIRS[@]}"; do
  nv="$("$bin/node" -v 2>/dev/null)"; nv="${nv#v}"; [ -n "$nv" ] || continue
  maj="${nv%%.*}"; rest="${nv#*.}"; min="${rest%%.*}"
  [ "$maj" -gt 18 ] 2>/dev/null || { [ "$maj" -eq 18 ] && [ "$min" -ge 19 ]; } || { printf "%-12s SKIP (below 18.19 floor)\n" "v$nv"; continue; }

  ok=0; tot=0; line=""; diags=""
  # On a miss, stash the scenario's actual output so the run is self-debugging in CI
  # (where the failing command isn't rerunnable). Printed under the version row.
  check() {
    tot=$((tot+1))
    if echo "$2" | grep -q "$3"; then ok=$((ok+1)); line+=" $1:✓"
    else line+=" $1:✗"; fails=$((fails+1)); diags+="
  ── $1 (expected /$3/) ──
$(echo "$2" | sed 's/^/    /')"
    fi
  }
  # same <scenario> <plain Node's line> <nub's line>: the two must be equal.
  same() {
    tot=$((tot+1))
    if [ -n "$2" ] && [ "$2" = "$3" ]; then ok=$((ok+1)); line+=" $1:✓"
    else line+=" $1:✗"; fails=$((fails+1)); diags+="
  ── $1 (plain Node printed: $2) ──
    $3"
    fi
  }
  # The script's own line, without the warnings either runtime may print.
  sfx() { run "$bin" "$@" | grep '^SFX-'; }
  # Whether Nub's hooks are `registerHooks` hooks here (22.15+, 23.5+).
  sync=0
  if [ "$maj" -gt 23 ] || { [ "$maj" -eq 23 ] && [ "$min" -ge 5 ]; } || { [ "$maj" -eq 22 ] && [ "$min" -ge 15 ]; }; then sync=1; fi
  pick() { if [ "$sync" -eq 1 ]; then echo "$1"; else echo "$2"; fi; }

  check cjs         "$(run "$bin" "$NUB" cjs-test.cjs)"  "CJS-OK"
  check esm-cjsdep  "$(run "$bin" "$NUB" esm-test.mjs)"  "ESM-OK"
  check esm-puredep "$(run "$bin" "$NUB" esm-pure.mjs)"  "PURE-ESM-OK"
  check ts          "$(run "$bin" "$NUB" ts-test.ts)"    "TS-OK"
  check query       "$(run "$bin" "$NUB" query.mts)"     "$(pick "QUERY QUERY-x" "QUERY QUERY-y")"
  check standalone-cjs "$(run "$bin" node --require ./.pnp.cjs --import "$LOADER" cjs-ts/entry.ts)" "$(pick "STANDALONE-CJS function" "STANDALONE-CJS undefined")"
  check zip-dynamic "$(run "$bin" "$NUB" cjs-ts/zip-dynamic.ts)" "^ZIP-DYNAMIC function$"
  check zip-static  "$(run "$bin" "$NUB" cjs-ts/zip-static.ts)"  "^ZIP-STATIC function$"
  # An absolute POSIX path with a query; on Windows it starts with a drive letter. Below
  # 22.15 the first import fails as on 95138fdf4 (see the header), and the second works.
  if [[ "$OSTYPE" != msys* && "$OSTYPE" != cygwin* ]]; then
    check zip-twice "$(run "$bin" "$NUB" zip-twice.mjs)" "$(pick "^ZIP-TWICE ok ok$" "^ZIP-TWICE ERR_MODULE_NOT_FOUND ok$")"
  fi
  for script in sfx-untyped sfx-static sfx-esm-rules sfx-once; do
    same "$script" "$(sfx node --require ./.pnp.cjs "$script.mjs")" "$(sfx "$NUB" "$script.mjs")"
  done
  same sfx-links "$(sfx node --preserve-symlinks --require ./.pnp.cjs sfx-links.mjs)" "$(sfx "$NUB" --preserve-symlinks sfx-links.mjs)"
  # Inside a zip, which Node's resolver can't read, PnP resolves the path, as Yarn's
  # own loader does: two modules for `./leaf.mjs` and `./leaf.mjs?rev=1`. Below 22.15
  # the suffixed path isn't found, as on 95138fdf4 (see the header).
  check sfx-zip    "$(sfx "$NUB" sfx-zip.mjs)" "$(pick "^SFX-ZIP 2 ERR_MODULE_NOT_FOUND$" "^SFX-ZIP ERR_MODULE_NOT_FOUND$")"
  check sfx-zip-sa "$(sfx node --require ./.pnp.cjs --import "$LOADER" sfx-zip.mjs)" "$(pick "^SFX-ZIP 2 ERR_MODULE_NOT_FOUND$" "^SFX-ZIP ERR_MODULE_NOT_FOUND$")"
  # An absolute POSIX path; on Windows `process.cwd()` starts with a drive letter.
  if [ "$sync" -eq 1 ] && [[ "$OSTYPE" != msys* && "$OSTYPE" != cygwin* ]]; then
    check sfx-zip-abs "$(sfx "$NUB" --preserve-symlinks sfx-zip-abs.mjs)" "^SFX-ZIP-ABS 2 ERR_UNSUPPORTED_DIR_IMPORT$"
  fi
  # Dual package: `import` must pick the ESM build, `require` the CJS build (condition
  # correctness — `import` resolving to the require build is the bug this guards).
  check dual-import "$(run "$bin" "$NUB" dual-esm.mjs)"  "DUAL-IMPORT ESM-build"
  check dual-req    "$(run "$bin" "$NUB" dual-cjs.cjs)"  "DUAL-REQUIRE CJS-build"
  check run         "$(run "$bin" "$NUB" run start)"     "SCRIPT-OK"
  # --node must DISABLE PnP: the dep must NOT resolve.
  check node-off    "$(run "$bin" "$NUB" --node cjs-test.cjs)" "Cannot find module"

  # bin of a zip-stored package — a hard PASS on every tier: pnp-bin-run.cjs loads
  # the bin via require() (zip-safe) instead of as a node entry, mirroring `yarn
  # exec`. `nub exec` and the `nubx` argv0 alias share this run_exec path.
  check exec "$(run "$bin" "$NUB" exec cowsay hi)" "< hi >"

  # ── Workspace (monorepo), run from a member subdir ──────────────────────────────
  # ws-esm/ws-cjs: resolve a workspace sibling + an external dep from the member.
  # ws-sib-bin: nubx the sibling package's bin. ws-mem-bin: nubx the member's OWN
  # devDep bin — both must enumerate the MEMBER's deps (not the workspace root), the
  # bug this guards.
  check ws-esm     "$(runws "$bin" "$NUB" ws-esm.mjs)"            "WS-ESM-OK"
  check ws-cjs     "$(runws "$bin" "$NUB" ws-cjs.cjs)"            "WS-CJS-OK"
  check ws-sib-bin "$(runws "$bin" "$NUB" exec pkg-b-bin)"        "WS-SIBLING-BIN-OK"
  check ws-mem-bin "$(runws "$bin" "$NUB" exec cowsay wsmember)"  "< wsmember >"
  # ws-run: `nub run <script>` from a member (PnP augmentation injected from a subdir).
  # ws-scoped-bin: nubx a SCOPED package's string bin (named after its unscoped tail).
  check ws-run        "$(runws "$bin" "$NUB" run start)"          "WS-RUN-OK"
  check ws-scoped-bin "$(runws "$bin" "$NUB" exec tool)"          "SCOPED-STRING-BIN-OK"

  printf "%-12s %d/%d %s\n" "v$nv" "$ok" "$tot" "$line"
  [ -n "$diags" ] && printf "%s\n" "$diags"
done

echo
if [ "$fails" -eq 0 ]; then echo "PnP matrix: all required scenarios passed."; else echo "PnP matrix: $fails required scenario(s) FAILED."; fi
exit $fails
