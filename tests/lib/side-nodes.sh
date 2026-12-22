#!/usr/bin/env bash
# Installs the Node versions that tests ask for by exact version, and prints the
# variables that name them, for `$GITHUB_ENV` or a shell to read:
#
#   tests/lib/side-nodes.sh <dir> > nodes.env
#
# A test finds one through TEST_NODE_BIN_<MAJOR>_<MINOR>_<PATCH>, the directory that holds
# its `node`. The prefix is not NUB_: a script that Nub runs sees no variable of that name.
# With TEST_NODE_BIN_REQUIRED set, version_tiers fails, and doesn't skip, on a version that
# this list lacks. Linux x64 only: what these tests check depends on the version, not the OS.
set -euo pipefail

# shellcheck source=host-guard.sh
. "$(dirname "${BASH_SOURCE[0]}")/../lib/host-guard.sh"
require_disposable_host "download Node versions"

versions=(
  18.18.0 # unsupported
  20.11.0 # still needs --experimental-detect-module
  22.13.0 # compat tier
  22.15.0 # the fast tier's floor
  22.16.0 # sync loader methods still missing
  22.23.3 # the async tier, with Node's permissive load validator
  24.2.0  # Node's own `.ts` require handlers
  24.4.0  # fast tier, without the native import-text flag
  24.8.0  # the ES module loader puts every module it runs in the CommonJS cache
  26.2.0  # sync loader methods fixed
  26.5.0  # the node:ffi, vfs and stream-iter modules
)

mkdir -p "$1"
dir="$(cd "$1" && pwd)"
downloads=()
for version in "${versions[@]}"; do
  name="node-v$version-linux-x64"
  [ -x "$dir/$name/bin/node" ] && continue
  curl -fsSL --retry 3 "https://nodejs.org/dist/v$version/$name.tar.xz" | tar -xJ -C "$dir" &
  downloads+=($!)
done
for download in ${downloads[@]+"${downloads[@]}"}; do wait "$download"; done

for version in "${versions[@]}"; do
  bin="$dir/node-v$version-linux-x64/bin"
  [ "$("$bin/node" --version)" = "v$version" ] || { echo "side-nodes: $bin has no Node $version" >&2; exit 1; }
  echo "TEST_NODE_BIN_${version//./_}=$bin"
done
echo "TEST_NODE_BIN_REQUIRED=1"
