#!/usr/bin/env bash
# Brand-boundary sweep for the embedded PM engine (vendor/aube).
#
# Runs a REAL `nub install` in a sandboxed temp fixture (HOME + every XDG_* dir
# pointed inside the sandbox) and asserts the engine never leaks its upstream
# identity through nub's surface:
#
#   1. output is clean — no ERR_AUBE_* / WARN_AUBE_* codes, no aube.jdx.dev URLs
#      on stdout or stderr (nub's presentation layer must rewrite them);
#   2. AUBE_* env vars are dead — an AUBE_VIRTUAL_STORE_DIR canary pointing into
#      the sandbox must have zero effect (engine_preflight enables only the
#      NPM + EXTERNAL env families, never the engine's own AUBE family);
#   3. layout is nub-branded — the isolated virtual store lands at
#      node_modules/.store, and no node_modules/.aube or ~/.local/share/aube
#      (or any other aube-named path) appears anywhere in the sandbox;
#   4. lifecycle identity is nub — npm_config_user_agent observed by a real
#      postinstall script starts with "nub/".
#
# Usage: tests/brand-sweep/run.sh <path-to-nub-binary>
# CI: a step on one ubuntu leg of the `test` job (see .github/workflows/ci.yml).
# Network: installs one tiny real package (left-pad) from registry.npmjs.org.
set -euo pipefail

# shellcheck source=../lib/host-guard.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../lib/host-guard.sh"
require_disposable_host "the brand sweep installs a real registry package and runs a lifecycle script"

NUB_ARG=${1:?usage: run.sh <path-to-nub>}
NUB=$(cd "$(dirname "$NUB_ARG")" && pwd)/$(basename "$NUB_ARG")
[ -x "$NUB" ] || { echo "FAIL: nub binary not executable: $NUB"; exit 1; }

SANDBOX=$(mktemp -d)
trap 'rm -rf "$SANDBOX"' EXIT

fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "ok: $*"; }

# Everything user-dirs lands inside the sandbox so a leak is observable, not a
# write into the dev box / runner home.
sandbox_user_env "$SANDBOX"

# Canary: if the engine's own AUBE_* env family were honored, this would
# relocate the virtual store into the sandbox at an aube-named path.
export AUBE_VIRTUAL_STORE_DIR="$SANDBOX/aube-canary-vsd"

PROJ="$SANDBOX/proj"
mkdir -p "$PROJ"
cd "$PROJ"
# postinstall writes the UA it observed to a file — file, not stdout, so the
# assertion doesn't depend on how install output is streamed/prefixed.
cat > package.json <<'EOF'
{
  "name": "brand-sweep-fixture",
  "private": true,
  "scripts": {
    "postinstall": "node -e \"require('fs').writeFileSync('ua-seen.txt', process.env.npm_config_user_agent || '<unset>')\""
  },
  "dependencies": {
    "left-pad": "1.3.0"
  }
}
EOF

out_file="$SANDBOX/install-output.txt"
if ! "$NUB" install >"$out_file" 2>&1; then
  echo "--- nub install output ---"
  cat "$out_file"
  fail "nub install exited non-zero"
fi

# 1. No engine-branded identity in combined stdout+stderr — not just the
# ERR_AUBE_/WARN_AUBE_ codes and aube.jdx.dev URLs, but ANY 'aube' token and
# the 'by jdx.dev' attribution (which caught the real leak this assertion is
# scar tissue from: the engine's no-op banner printed
# 'aube 1.18.2-DEBUG by jdx.dev · ✓ Already up to date' verbatim). The fixture
# is aube-free by construction, so zero occurrences is the right bar.
if grep -inE 'aube|jdx\.dev' "$out_file"; then
  fail "engine-branded identity reached nub's output (above)"
fi
pass "no aube/jdx.dev identity in install output"

# 2. The AUBE_* canary had no effect.
[ ! -e "$AUBE_VIRTUAL_STORE_DIR" ] || fail "AUBE_VIRTUAL_STORE_DIR was honored — AUBE_* env family is live"
pass "AUBE_VIRTUAL_STORE_DIR canary ignored"

# 3a. The install actually ran through the engine with nub's layout policy:
# no lockfile detected -> isolated linker, virtual store at node_modules/.store.
[ -d node_modules/.store ] || fail "expected isolated virtual store at node_modules/.store"
[ -e node_modules/left-pad ] || fail "left-pad was not installed"
pass "isolated install landed at node_modules/.store"

# 3b. No aube-named paths anywhere in the sandbox — node_modules/.aube,
# ~/.local/share/aube, XDG dirs, and anything else. The allowlist is EMPTY:
# the former residual entries are all fixed in vendor/aube (sidecar stems
# follow the registered product identity; the cache root moved via the
# set_cache_root seam to $XDG_CACHE_HOME/nub/pm — asserted below). The find
# only excludes the AUBE_* env-canary path, which this script itself created.
leaks=$(find "$SANDBOX" -name '*aube*' ! -path "$AUBE_VIRTUAL_STORE_DIR" 2>/dev/null || true)
if [ -n "$leaks" ]; then
  echo "$leaks"
  fail "aube-named paths created in the sandbox (above)"
fi
[ ! -e "$HOME/.local/share/aube" ] || fail "engine wrote ~/.local/share/aube"
[ ! -e node_modules/.aube ] || fail "engine created node_modules/.aube"
# The engine's freshness sidecar must carry nub's stem (product-identity
# derivation in vendor/aube): .nub-state under the virtual store, and no
# .aube-state anywhere (covered by the find above).
[ -d node_modules/.store/.nub-state ] || fail "expected install state at node_modules/.store/.nub-state"
# The engine cache must land in nub's namespace (set_cache_root seam):
# packument caches under $XDG_CACHE_HOME/nub/pm/.
[ -d "$XDG_CACHE_HOME/nub/pm" ] || fail "expected engine cache at \$XDG_CACHE_HOME/nub/pm"
pass "no aube-named paths anywhere in the sandbox"

# 4. Lifecycle UA identity (role-first model, 2026-06-10): a FRESH project has
# no incumbent PM, so the first token is nub's — in the runner's full dialect
# (`nub/<v> npm/? node/v<ver> <os> <arch>`), one UA format across `nub run`
# and engine verbs.
[ -f ua-seen.txt ] || fail "postinstall did not run (ua-seen.txt missing)"
ua=$(cat ua-seen.txt)
if echo "$ua" | grep -qE '^nub/[0-9][^ ]* npm/\? node/v[0-9][^ ]* [a-z0-9]+ [a-z0-9]+$'; then
  pass "fresh-project npm_config_user_agent is nub-first in the runner dialect: $ua"
else
  fail "fresh-project npm_config_user_agent is not nub-first runner-dialect: '$ua'"
fi

# 4b. Compat mode: a project DECLARING pnpm is served in pnpm's role — the UA
# leads with pnpm's token at the pinned version, the nub token is ALWAYS
# second (honesty survives as the second token), and the dialect matches the
# runner's. The AUBE_* canary from above stays exported, so the dead-env
# assertion covers this mode through the sandbox-wide find below.
PROJ_COMPAT="$SANDBOX/proj-compat"
mkdir -p "$PROJ_COMPAT"
cat > "$PROJ_COMPAT/package.json" <<'EOF'
{
  "name": "brand-sweep-compat",
  "private": true,
  "packageManager": "pnpm@10.12.1",
  "scripts": {
    "postinstall": "node -e \"require('fs').writeFileSync('ua-seen.txt', process.env.npm_config_user_agent || '<unset>')\""
  },
  "dependencies": {
    "left-pad": "1.3.0"
  }
}
EOF
cd "$PROJ_COMPAT"
if ! "$NUB" install >"$SANDBOX/install-output-compat.txt" 2>&1; then
  cat "$SANDBOX/install-output-compat.txt"
  fail "nub install (compat fixture) exited non-zero"
fi
if grep -inE 'aube|jdx\.dev' "$SANDBOX/install-output-compat.txt"; then
  fail "engine-branded identity reached nub's output in compat mode (above)"
fi
[ -f ua-seen.txt ] || fail "compat postinstall did not run (ua-seen.txt missing)"
ua=$(cat ua-seen.txt)
if echo "$ua" | grep -qE '^pnpm/10\.12\.1 nub/[0-9][^ ]* node/v[0-9]'; then
  pass "compat npm_config_user_agent is pnpm-first with nub second: $ua"
else
  fail "compat npm_config_user_agent is not pnpm-first/nub-second: '$ua'"
fi
cd "$PROJ"

# 5. Second install pass with the CI mode INVERTED. The engine's linker takes
# a different path under CI (the global-virtual-store gate flips on `CI`),
# and the paths can leak independently: the original node_modules/.aube CI
# leak (probe linker missing the virtualStoreDir override in the non-GVS
# streaming materializer) reproduced ONLY with CI set. Run the on-disk
# assertions in both modes so local runs and CI runs each cover the other's
# mode.
PROJ2="$SANDBOX/proj2"
mkdir -p "$PROJ2"
cp "$PROJ/package.json" "$PROJ2/"
cd "$PROJ2"
if [ -n "${CI:-}" ]; then other_mode_env=(env CI=false); other_mode="CI=false"; else other_mode_env=(env CI=1); other_mode="CI=1"; fi
if ! "${other_mode_env[@]}" "$NUB" install >"$SANDBOX/install-output2.txt" 2>&1; then
  cat "$SANDBOX/install-output2.txt"
  fail "nub install ($other_mode) exited non-zero"
fi
if grep -inE 'aube|jdx\.dev' "$SANDBOX/install-output2.txt"; then
  fail "engine-branded identity reached nub's output under $other_mode (above)"
fi
[ -d node_modules/.store ] || fail "($other_mode) expected isolated virtual store at node_modules/.store"
[ ! -e node_modules/.aube ] || fail "($other_mode) engine created node_modules/.aube"
[ -d node_modules/.store/.nub-state ] || fail "($other_mode) expected install state at node_modules/.store/.nub-state"
leaks=$(find "$SANDBOX" -name '*aube*' ! -path "$AUBE_VIRTUAL_STORE_DIR" 2>/dev/null || true)
if [ -n "$leaks" ]; then
  echo "$leaks"
  fail "($other_mode) aube-named paths in the sandbox (above)"
fi
pass "no engine identity leaks with $other_mode either"

# 6. The engine's WARNING CHANNEL surfaces, rewritten. Two leak classes that
# bypassed the report-path rewrite live here (both were real, found 2026-06-10):
#   - tracing::warn! events (ignored build scripts): swallowed entirely by the
#     old no-op subscriber, and leaked raw WARN_AUBE_*/`aube approve-builds`
#     under RUST_LOG=warn. The pm_engine::log bridge must surface them
#     rewritten BY DEFAULT.
#   - direct-stderr stream lines (the transitive-deprecation hint): printed
#     mid-install where no fd capture runs; the fork drives the product name
#     from the registered UA token (aube_util::ua::product_name).
# core-js = unreviewed dep build (default-deny; NOT on the vendored
# default-trust list); esbuild = floor-allowed build (listed — nub ships
# defaultTrust=on, so its build runs and the disclosure line must surface
# rewritten, never silently); request = transitively deprecated deps
# (har-validator, uuid@3). All version-pinned.
PROJ3="$SANDBOX/proj3"
mkdir -p "$PROJ3"
cat > "$PROJ3/package.json" <<'EOF'
{
  "name": "brand-sweep-warnings",
  "private": true,
  "dependencies": {
    "core-js": "3.40.0",
    "esbuild": "0.28.0",
    "request": "2.88.2"
  }
}
EOF
# The warning channel is what this fixture checks; the default
# `strictDepBuilds` would report core-js as an error instead.
echo 'strict-dep-builds=false' > "$PROJ3/.npmrc"
cd "$PROJ3"
out3="$SANDBOX/install-output3.txt"
if ! "$NUB" install >"$out3" 2>&1; then
  cat "$out3"
  fail "nub install (warning fixture) exited non-zero"
fi
# On failure, dump the captured install output — a CI log without it
# leaves the miss undiagnosable (which line fired, which spelling leaked).
fail_with_output() { echo "---- install output ($out3):"; cat "$out3"; fail "$@"; }
grep -q 'WARN ignored build scripts' "$out3" || fail_with_output "ignored-build-scripts warning was swallowed (tracing bridge dead)"
grep -q 'WARN_NUB_IGNORED_BUILD_SCRIPTS' "$out3" || fail_with_output "warning code not rewritten to WARN_NUB_*"
# The defaultTrust floor (on by default under nub) must never be a silent
# allow path: the one-line disclosure names esbuild, rewritten like every
# other warning-channel line.
grep -q 'WARN defaultTrust: running build scripts for esbuild@' "$out3" || fail_with_output "defaultTrust disclosure line missing (floor allowed builds silently)"
grep -q 'core-js' "$out3" || fail_with_output "deny-side probe (core-js) missing from ignored-builds warning"
# NB: plain backticks inside single quotes — '\`' would be a literal
# backslash-backtick, which GNU grep parses as the buffer-start anchor
# (never matches mid-line) while BSD grep treats it as an escaped
# backtick. The mismatch made these two greps pass on macOS and fail on
# every Linux runner.
grep -q 'Run `nub approve-builds`' "$out3" || fail_with_output "approve-builds hint not rebranded"
grep -q 'deprecation warnings. Run `nub deprecations' "$out3" || fail_with_output "transitive-deprecation hint not rebranded"
if grep -inE 'aube|jdx\.dev' "$out3"; then
  fail "engine-branded identity reached the warning channel (above)"
fi
pass "warning channel surfaces rewritten (ignored builds + deprecation hint)"

# 7. Help/usage text is leak-free for every wired engine verb. Help renders
# through present::rewrite_help (config-vocabulary pass + brand rewrite);
# this loop is the rot-guard for engine help drift after a pin bump.
for verb in add remove update import dedupe prune rebuild fetch link unlink \
  approve-builds ignored-builds dlx patch patch-commit patch-remove \
  create init recursive list la ll \
  outdated why licenses audit peers query view deprecations check bin root \
  search publish pack version deprecate undeprecate dist-tag unpublish \
  login logout whoami owner token stage \
  store cache cat-file cat-index find-hash config get set pkg set-script \
  install ci; do
  if "$NUB" "$verb" --help 2>&1 | grep -qiE 'aube|jdx\.dev'; then
    "$NUB" "$verb" --help 2>&1 | grep -inE 'aube|jdx\.dev' | head -3
    fail "engine branding in \`nub $verb --help\` (above)"
  fi
done
pass "all wired verb helps are leak-free"

echo "brand-sweep: all assertions passed"
