#!/usr/bin/env bash
# The parts of the probe. Each takes what `build` left in the output directory.
#
#   probe.sh build | tests | tests-before | fixtures | kit | kit-before | unpacked | time | shapes
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
# shellcheck source=../lib/host-guard.sh
. "$repo/tests/lib/host-guard.sh" || exit 2
require_disposable_host "the probe downloads Nodes, installs packages and runs compiled programs"

# The start times are compared with the ones at this commit.
before=18103c0cc765d99c8fc0389244fc7238fb44d684
exe=""
case "$(uname -s)" in
  Darwin) platform=darwin-arm64 ;;
  MINGW* | MSYS* | CYGWIN*) platform=win-x64 exe=.exe ;;
  *) platform=linux-x64 ;;
esac
if [ -n "$exe" ]; then
  # The runner's own temp directory is on a drive where the launcher refuses a cache.
  out="$(cygpath -m "$LOCALAPPDATA")/Temp/probe"
  repo="$(cygpath -m "$repo")"
  export __NUB_BUSYBOX_EXE="$repo/vendor/busybox-w32/busybox64u.exe"
else
  out="${PROBE_OUT:-${RUNNER_TEMP:-/tmp}/probe}"
fi
versions="26.15.1 24.24.0"
launcher="$out/after/launcher$exe"
bad=0
since=$SECONDS

say() { echo "=== [$(((SECONDS - since) / 60))m$(((SECONDS - since) % 60))s] $*"; }

# Run a command with its output in a log, and say how it went. A long log is cut.
step() {
  local name="$1" log rc
  shift
  log="$out/logs/${name// /_}.log"
  "$@" > "$log" 2>&1
  rc=$?
  say "$name: exit $rc"
  if [ "$rc" != 0 ]; then
    bad=1
    grep -v '^{' "$log" | tail -c 12000
  fi
  return "$rc"
}

node_directory() {
  if [ -n "$exe" ]; then echo "$out/node/$1"; else echo "$out/node/$1/bin"; fi
}

get_nodes() {
  local version name
  for version in $versions; do
    [ -d "$out/node/$version" ] && continue
    name="node-v$version-$platform"
    mkdir -p "$out/node/get"
    if [ -n "$exe" ]; then
      curl -sSfL --retry 3 -o "$out/node/get/$name.zip" "https://nodejs.org/dist/v$version/$name.zip" &&
        "$(cygpath -u "$SYSTEMROOT")/System32/tar.exe" -xf "$out/node/get/$name.zip" -C "$out/node/get" || exit 1
    else
      curl -sSfL --retry 3 "https://nodejs.org/dist/v$version/$name.tar.gz" | tar -xz -C "$out/node/get" || exit 1
    fi
    mv "$out/node/get/$name" "$out/node/$version" || exit 1
  done
}

# PATH with one Node in front.
path_with() {
  if [ -n "$exe" ]; then echo "$(cygpath -u "$(node_directory "$1")"):$PATH"; else echo "$(node_directory "$1"):$PATH"; fi
}

# The library that Node loads for `nub <file>`.
build_addon() {
  local library=libnub_native.so
  (cd crates/nub-native && cargo build) || return 1
  case "$platform" in darwin*) library=libnub_native.dylib ;; win*) library=nub_native.dll ;; esac
  mkdir -p runtime/addons
  cp "target/debug/$library" runtime/addons/nub-native.node
}

stage_runtime() {
  rm -rf "${repo:?}/runtime/node_modules"
  mkdir -p runtime/node_modules/@js-temporal runtime/node_modules/@oxc-project runtime/node_modules/@petamoriken
  cp -R node_modules/@js-temporal/polyfill runtime/node_modules/@js-temporal/ &&
    cp -R node_modules/@oxc-project/runtime runtime/node_modules/@oxc-project/ &&
    cp -R node_modules/@petamoriken/float16 runtime/node_modules/@petamoriken/ &&
    cp -R node_modules/jsbi node_modules/urlpattern-polyfill runtime/node_modules/
}

# The launcher that ships is a release build. The rest of Nub only writes the executables.
build_nub() {
  local name="$1"
  shift
  step "$name launcher" bash -c 'cd crates/nub-launcher && cargo build --locked --release' || return 1
  step "$name nub" cargo test --no-run --message-format=json-render-diagnostics -p nub-cli --features compile "$@" || return 1
  mkdir -p "$out/$name"
  cp "target/debug/nub$exe" "$out/$name/nub$exe"
  cp "crates/nub-launcher/target/release/nub-launcher$exe" "$out/$name/launcher$exe"
  cp -R runtime "$out/$name/runtime"
}

# Copy the test programs that a build made.
keep_tests() {
  mkdir -p "$out/tests"
  node -e '
    const fs = require("fs"), path = require("path");
    const [log, to, prefix] = process.argv.slice(1);
    for (const line of fs.readFileSync(log, "utf8").split("\n")) {
      if (!line.startsWith("{")) continue;
      const { reason, executable, target, profile } = JSON.parse(line);
      if (reason !== "compiler-artifact" || !executable || !profile.test) continue;
      const name = prefix + target.name + (executable.endsWith(".exe") ? ".exe" : "");
      fs.copyFileSync(executable, path.join(to, name));
      console.log("kept", name);
    }' "$out/logs/$1.log" "$out/tests" "$2"
}

build() {
  local paths="crates runtime vendor Cargo.toml Cargo.lock"
  cd "$repo" || exit 1
  export NUB_ALLOW_INCOMPLETE_RUNTIME=1
  # No cache is restored on macOS, where debug information is a good part of the build.
  case "$platform" in darwin*) export CARGO_PROFILE_DEV_DEBUG=0 ;; esac
  step "polyfills" stage_runtime || return 1
  step "addon" build_addon || return 1
  git cat-file -e "$before^{commit}" 2> /dev/null ||
    step "fetch" git fetch --quiet --depth 1 origin "$before" || return 1
  # Both are built in one place, so the second takes what the first compiled.
  # shellcheck disable=SC2086
  git restore --source="$before" --staged --worktree -- $paths || return 1
  if [ -n "$exe" ]; then
    # A test may fail on Windows for longer than this change exists.
    build_nub before --test process_versions_nub --bin nub --test integration || return 1
    keep_tests before_nub before-
  else
    build_nub before --test process_versions_nub || return 1
  fi
  # shellcheck disable=SC2086
  git restore --source=HEAD --staged --worktree -- $paths || return 1
  build_nub after --test process_versions_nub --bin nub --test integration || return 1
  keep_tests after_nub nub-cli-
  step "nub-core tests" cargo test --no-run --message-format=json-render-diagnostics -p nub-core &&
    keep_tests nub-core_tests core-
  step "launcher tests" bash -c 'cd crates/nub-launcher && cargo test --no-run --locked --message-format=json-render-diagnostics' &&
    keep_tests launcher_tests launcher-
  git status --short | head
  du -sh "$out"/* target
}

# A test program, started where cargo starts it.
run_tests() {
  local name="$1" crate="$2" version="$3" program="$4" log rc
  shift 4
  log="$out/logs/${name// /_}.log"
  [ -f "$out/tests/$program$exe" ] || { say "$name: there is no $program"; bad=1; return; }
  (
    cd "$repo/$crate" || exit 1
    PATH="$(path_with "$version")" CARGO_MANIFEST_DIR="$repo/$crate" \
      __NUB_LAUNCHER_TEMPLATE="$launcher" \
      "$out/tests/$program$exe" "$@"
  ) > "$log" 2>&1
  rc=$?
  say "$name: exit $rc, $(grep -E '^test result' "$log" | tail -1)"
  if [ "$rc" != 0 ]; then
    bad=1
    grep -E '^test .* FAILED' "$log"
    grep -E -A25 '^---- ' "$log" | cut -c1-1200 | head -260
  fi
}

# Put the program and its runtime where cargo built them, since the tests start it there.
use_build() {
  mkdir -p "$repo/target/debug" "$repo/runtime"
  cp "$out/$1/nub$exe" "$repo/target/debug/nub$exe"
  cp -R "$out/$1/runtime/." "$repo/runtime/"
}

compile_tests() {
  local name="$1" programs="$2" version
  run_tests "unit$name" crates/nub-cli 26.15.1 "${programs}nub" compile::
  for version in $versions; do
    run_tests "integration$name on $version" crates/nub-cli "$version" "${programs}integration" \
      compile unbundled code_cache a_single_executable a_smol a_transport an_external an_untraced artifact_runner
  done
}

tests() {
  local program
  get_nodes
  use_build after
  for program in "$out"/tests/launcher-*; do
    program="$(basename "$program" "$exe")"
    run_tests "$program" crates/nub-launcher 26.15.1 "$program"
  done
  for program in "$out"/tests/core-*; do
    program="$(basename "$program" "$exe")"
    run_tests "$program" crates/nub-core 26.15.1 "$program"
  done
  compile_tests "" nub-cli-
}

tests_before() {
  get_nodes
  use_build before
  launcher="$out/before/launcher$exe"
  compile_tests " before" before-
  use_build after
}

fixtures() {
  local version flags name log rc
  get_nodes
  for version in $versions; do
    for flags in "" --smol; do
      name="fixtures ${flags:-default} $version"
      log="$out/logs/${name// /_}.log"
      (
        PATH="$(path_with "$version")"
        export PATH
        [ -n "$exe" ] || export TMPDIR="$out"
        NUB="$out/after/nub$exe" __NUB_LAUNCHER_TEMPLATE="$out/after/launcher$exe" COMPILE_FLAGS="$flags" \
          NUB_NATIVE_ADDON="$out/after/runtime/addons/nub-native.node" "$here/../compile-augmentation/run.sh" "$version"
      ) > "$log" 2>&1
      rc=$?
      say "$name: exit $rc"
      if [ "$rc" = 0 ]; then
        tail -2 "$log"
      else
        bad=1
        grep -vE ' ok$' "$log" | tail -c 9000
      fi
    done
  done
}

kit() {
  local version
  get_nodes
  for version in $versions; do
    __NUB_LAUNCHER_TEMPLATE="$out/$1/launcher$exe" script kit/run.mjs \
      "$out/$1/nub$exe" "$(node_directory "$version")/node$exe" "$version" "$out/kit-$1-$version"
    say "kit on $version"
  done
}

# A script of the probe, run by the Node of the first version.
script() {
  local name="$1"
  shift
  PROBE_OUT="$out" PROBE_NODES="$out/node" "$(node_directory 26.15.1)/node$exe" "$here/$name" "$@" || bad=1
}

part="${1:-}"
say "$platform, $part, $(getconf _NPROCESSORS_ONLN 2> /dev/null || echo "${NUMBER_OF_PROCESSORS:-?}") CPUs"
mkdir -p "$out/logs"
case "$part" in
  build) build || bad=1 ;;
  tests) tests ;;
  tests-before) tests_before ;;
  fixtures) fixtures ;;
  kit) kit after ;;
  # Only what has nothing to do with child processes, which are what the change is about.
  kit-before) KIT_ONLY=asks.mjs,shared.mjs kit before ;;
  unpacked) get_nodes && script unpacked.mjs ;;
  time) get_nodes && script time.mjs ;;
  shapes) get_nodes && script shapes.mjs ;;
  *) echo "no part is called '$part'" >&2; exit 2 ;;
esac
say "$part done, bad=$bad"
exit "$bad"
