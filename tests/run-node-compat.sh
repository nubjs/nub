#!/bin/bash
# Node.js compatibility test runner for Nub.
# Runs tests from tests/node-suite/test/ through both `node` and `nub`,
# comparing exit codes and output.
#
# Usage: ./tests/run-node-compat.sh [--mode nub|node|both] [--filter pattern]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
SUITE_ROOT="$REPO_DIR/tests/node-suite"   # cwd, as in Node's own runner: flag paths are ./test/...-relative
SUITE_DIR="$SUITE_ROOT/test"
CONFIG="$REPO_DIR/tests/node-compat-config.jsonc"
NUB="$REPO_DIR/target/release/nub"

# Node's own test files are third-party code.
. "$SCRIPT_DIR/lib/host-guard.sh"
require_disposable_host "runs Node's own test suite through node and nub"
sandbox_user_env "$(mktemp -d "${TMPDIR:-/tmp}/nub-node-compat-env.XXXXXX")"

MODE="${1:-both}"
FILTER="${2:-}"

if [ ! -d "$SUITE_DIR" ]; then
  echo "Error: Node test suite not found at $SUITE_DIR"
  echo "Run: git submodule update --init --checkout --depth 1"
  exit 1
fi

if [ ! -f "$NUB" ]; then
  echo "Building nub (release)..."
  cargo build --release -p nub-cli
fi

# Parse config.jsonc (strip comments, extract test paths)
TESTS=$(node -e "
const fs = require('fs');
const src = fs.readFileSync('$CONFIG', 'utf8');
const stripped = src.replace(/\/\/.*$/gm, '').replace(/\/\*[\s\S]*?\*\//g, '');
const config = JSON.parse(stripped);
// RUN_IGNORED=1 → run the WHOLE corpus with zero skips (the raw, no-exclusions
// conformance number); default still honors the curated ignore list.
const runIgnored = process.env.RUN_IGNORED === '1';
for (const [path, opts] of Object.entries(config)) {
  if ((opts.ignore || opts.untriaged) && !runIgnored) continue;
  console.log(path);
}
")

passed_node=0
failed_node=0
passed_nub=0
failed_nub=0
skipped=0

for test in $TESTS; do
  if [ -n "$FILTER" ] && [[ "$test" != *"$FILTER"* ]]; then
    continue
  fi

  full="$SUITE_DIR/$test"
  if [ ! -f "$full" ]; then
    echo "SKIP $test (not found)"
    skipped=$((skipped + 1))
    continue
  fi

  # The test's own `// Flags:` go on the command line, with NODE_SKIP_FLAG_CHECK
  # so test/common does not re-spawn the test under process.execPath (which
  # under nub is plain node, i.e. without the augmentation being measured).
  flags=$(sed -n 's#^// Flags: ##p' "$full" | head -1)

  if [ "$MODE" = "node" ] || [ "$MODE" = "both" ]; then
    if (cd "$SUITE_ROOT" && NODE_SKIP_FLAG_CHECK=1 timeout 10 node $flags "test/$test" >/dev/null 2>&1); then
      passed_node=$((passed_node + 1))
    else
      echo "FAIL (node) $test"
      failed_node=$((failed_node + 1))
    fi
  fi

  if [ "$MODE" = "nub" ] || [ "$MODE" = "both" ]; then
    if (cd "$SUITE_ROOT" && NODE_TEST_KNOWN_GLOBALS=0 NODE_SKIP_FLAG_CHECK=1 timeout 10 "$NUB" $flags "test/$test" >/dev/null 2>&1); then
      passed_nub=$((passed_nub + 1))
    else
      echo "FAIL (nub)  $test"
      failed_nub=$((failed_nub + 1))
    fi
  fi
done

echo ""
echo "=== Results ==="
if [ "$MODE" = "node" ] || [ "$MODE" = "both" ]; then
  total_node=$((passed_node + failed_node))
  echo "node: $passed_node/$total_node passed ($failed_node failed)"
fi
if [ "$MODE" = "nub" ] || [ "$MODE" = "both" ]; then
  total_nub=$((passed_nub + failed_nub))
  echo "nub:  $passed_nub/$total_nub passed ($failed_nub failed)"
fi
echo "skipped: $skipped"
