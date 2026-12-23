#!/usr/bin/env bash
# Records the reference answers on a disposable host and prints each file.
set -euo pipefail
cd "$(dirname "$0")"
. ../lib/host-guard.sh
require_disposable_host "installs npm's and pnpm's own packages and runs three pnpm releases"
tmp=$(mktemp -d)
sandbox_user_env "$tmp/home"
out=$tmp/answers
mkdir "$out"
node record.mjs "$out"
for file in "$out"/*.json; do
  echo "===== $(basename "$file")"
  cat "$file"
done
echo "===== end"
