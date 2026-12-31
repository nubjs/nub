#!/usr/bin/env bash
# node-gyp header-cache end-to-end harness.
#
# nub seeds node-gyp's header cache from the Node it provisioned, so node-gyp
# compiles an addon without downloading `node-v<ver>-headers.tar.gz`
# (crates/nub-core/src/node/headers.rs). This proves the whole path in one
# falsifiable run: the fixture builds with node-gyp's download host pointed at a
# port nothing listens on, so a build that reaches the network FAILS instead of
# passing quietly. Three builds: a dependency's with the node-gyp that nub brings,
# the project's own script with a node-gyp of its own, and a dependency's in the
# build jail, which has no network and a temporary home.
#
# It also guards an assumption nub does not own: the cache layout node-gyp
# accepts (`<devdir>/<version>/include` plus an `installVersion` marker). A
# node-gyp that changes either would silently send every native build back to
# downloading, and this harness is what says so.
#
# Usage: tests/node-gyp-headers/run.sh <path-to-nub>
# Env:   NODE_VERSION=<x.y.z>  the version to provision (default below)
#
# Prerequisites: a C++ compiler and Python 3, as node-gyp itself requires.
set -euo pipefail

# shellcheck source=../lib/host-guard.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../lib/host-guard.sh"
require_disposable_host "the node-gyp header harness downloads a Node release from nodejs.org"

NUB_ARG="${1:?usage: run.sh <path-to-nub>}"
NUB="$(cd "$(dirname "$NUB_ARG")" && pwd)/$(basename "$NUB_ARG")"
NODE_VERSION="${NODE_VERSION:-26.8.2}"
DEAD_HOST="http://127.0.0.1:9"

fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "ok: $*"; }

for tool in python3 make; do
  command -v "$tool" >/dev/null 2>&1 || fail "$tool is required (node-gyp needs it)"
done
command -v c++ >/dev/null 2>&1 || command -v g++ >/dev/null 2>&1 || fail "a C++ compiler is required"

SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/nub-node-gyp-headers-XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT
DEVDIR="$SANDBOX/devdir"
# The provisioned Node lands in the sandbox's data dir, not the runner's.
sandbox_user_env "$SANDBOX"

# The seeding reads an installed Node, so provision it first. On a machine that
# has never seen this version, the install that provisions it still downloads
# headers once — that is the documented limit, not a failure.
"$NUB" node install "$NODE_VERSION" >"$SANDBOX/provision.log" 2>&1 ||
  fail "could not provision Node $NODE_VERSION: $(tail -3 "$SANDBOX/provision.log")"
pass "provisioned Node $NODE_VERSION"

cat > "$SANDBOX/probe.cc" <<'CC'
#include <node_api.h>
static napi_value Init(napi_env env, napi_value exports) { return exports; }
NAPI_MODULE(NODE_GYP_MODULE_NAME, Init)
CC

# addon <dir>: the files that node-gyp needs for a real compile, with no registry.
addon() {
  mkdir -p "$1"
  cp "$SANDBOX/probe.cc" "$1/probe.cc"
  printf '{"targets":[{"target_name":"probe","sources":["probe.cc"]}]}' > "$1/binding.gyp"
}

# Every build logs to a file beside its binding.gyp: the jail passes no variable of ours.
BUILD='node-gyp rebuild --verbose > node-gyp.log 2>&1'

# dependency <app>: a local package that compiles when it's installed.
dependency() {
  addon "$1/dep"
  printf '{ "name": "dep", "version": "1.0.0-%s", "scripts": { "install": "%s" } }\n' "$$" "$BUILD" > "$1/dep/package.json"
  echo "$NODE_VERSION" > "$1/.nvmrc"
}

# built_offline <what> <package dir> <log of the command>
built_offline() {
  local log="$2/node-gyp.log"
  [ -f "$2/build/Release/probe.node" ] || fail "$1: no addon was built: $(tail -5 "$3")
node-gyp said: $(grep -m2 'http GET\|ECONNREFUSED\|gyp ERR' "$log" 2>/dev/null)"
  if grep -q 'http GET' "$log"; then
    fail "$1: node-gyp still tried to download: $(grep -m1 'http GET' "$log")"
  fi
  grep -q 'version is good' "$log" ||
    fail "$1: node-gyp did not accept the entry: $(grep -m2 'install\|node dir' "$log" | tr '\n' ' ')"
  # The counterpart: nothing exports npm_config_nodedir, which would override a
  # target that a caller — or a tool it spawns — selected for another runtime.
  if grep -q -- '--nodedir dev files' "$log"; then
    fail "$1: a nodedir reached node-gyp: $(grep -m1 -- '--nodedir dev files' "$log")"
  fi
  pass "$1: compiled from Nub's headers"
}

export npm_config_disturl="$DEAD_HOST"

APP="$SANDBOX/app"
dependency "$APP"
printf '{ "name": "app", "version": "1.0.0", "private": true, "dependencies": { "dep": "file:./dep" }, "allowScripts": { "dep@file:./dep": true } }\n' > "$APP/package.json"
(cd "$APP" && npm_config_devdir="$DEVDIR" "$NUB" install) >"$SANDBOX/install.log" 2>&1 || true
built_offline "a dependency" "$APP/node_modules/dep" "$SANDBOX/install.log"
[ -f "$DEVDIR/$NODE_VERSION/installVersion" ] ||
  fail "no cache entry at $DEVDIR/$NODE_VERSION"
[ -f "$DEVDIR/$NODE_VERSION/include/node/node_version.h" ] ||
  fail "the cache entry carries no headers"

OWN="$SANDBOX/own"
addon "$OWN"
echo "$NODE_VERSION" > "$OWN/.nvmrc"
printf '{ "name": "own", "version": "1.0.0", "private": true, "devDependencies": { "node-gyp": "12.1.0" }, "scripts": { "build:addon": "%s" } }\n' "$BUILD" > "$OWN/package.json"
(cd "$OWN" && "$NUB" install --ignore-scripts && "$NUB" run build:addon) >"$SANDBOX/own.log" 2>&1 || true
built_offline "the project's own node-gyp" "$OWN" "$SANDBOX/own.log"

JAIL="$SANDBOX/jail"
dependency "$JAIL"
printf '{ "name": "jail", "version": "1.0.0", "private": true, "packageManager": "pnpm@10.20.0", "dependencies": { "dep": "file:./dep" } }\n' > "$JAIL/package.json"
printf 'packages: []\ndangerouslyAllowAllBuilds: true\njailBuilds: true\n' > "$JAIL/pnpm-workspace.yaml"
(cd "$JAIL" && "$NUB" install) >"$SANDBOX/jail.log" 2>&1 || true
built_offline "a jailed dependency" "$JAIL/node_modules/dep" "$SANDBOX/jail.log"

echo "node-gyp header cache: all checks passed"
