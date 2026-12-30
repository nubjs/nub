#!/usr/bin/env bash
# run-compile-tests.sh <program> [filter...]: run a test program that cargo built, with times
set -euo pipefail
name="$1"
shift
program="$(node -e '
  const lines = require("fs").readFileSync(process.argv[1], "utf8").split("\n").filter((line) => line.startsWith("{"));
  const built = lines.map((line) => JSON.parse(line)).filter((m) => m.executable && m.profile.test && m.target.name === process.argv[2]);
  console.log(built.at(-1).executable);' "$RUNNER_TEMP/tests.json" "$name")"
root="$PWD"
if [[ "$RUNNER_OS" == Windows ]]; then root="$(cygpath -w "$root")"; fi
cd crates/nub-cli
export CARGO_MANIFEST_DIR="$root/crates/nub-cli"
RUSTC_BOOTSTRAP=1 "$program" "$@" -Z unstable-options --report-time
