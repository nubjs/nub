#!/usr/bin/env bash
# Stage one package directory for publishing: `npm stage publish` through OIDC trusted publishing.
#
# A staged version is not installable until a maintainer approves it with 2FA (`pnpm stage
# approve`, or the Staged Packages tab on npmjs.com). CI can only stage, because the trusted
# publisher on every @nubjs package is stage-only: a stolen push credential that cuts a tag can
# fill the staged queue and nothing else — which is what the 2026-09-21 v0.9.4 incident needed.
#
# Idempotent on a re-run. A version already live is skipped by the `npm view` check; a version
# already sitting in the staged queue makes `npm stage publish` refuse (npm reserves the number
# while it is staged), and that refusal is a success here: release.yml's npm-served job still
# gates on the registry serving the version after the approval. The refusal's exact wording is
# matched loosely because the first stage-only release is where it gets observed; anything else
# stays fatal.
set -euo pipefail
dir="${1:?usage: npm-stage-publish.sh <package-dir>}"
version="${VERSION:?VERSION must name the version being released}"
# A relative directory is resolved to a path first: a bare `require('artifacts/x/package.json')`
# is a package lookup in node_modules, and it took v0.9.5's first staging run down.
name="$(node -p "require(require('node:path').resolve('$dir', 'package.json')).name")"
if [ "$(npm view "$name@$version" version 2>/dev/null)" = "$version" ]; then
  echo "✓ $name@$version already published — skipping"
  exit 0
fi
out="$(mktemp)"
trap 'rm -f "$out"' EXIT
for attempt in 1 2 3; do
  echo "→ staging $name@$version"
  if (cd "$dir" && npm stage publish --access public) >"$out" 2>&1; then
    cat "$out"; exit 0
  fi
  cat "$out"
  if grep -qiE 'already (been )?staged|staged version|E409|EPUBLISHCONFLICT|previously published' "$out"; then
    echo "✓ $name@$version is already staged or published — the approval wait decides the rest"
    exit 0
  fi
  # Signing the provenance fails before npm gets the package, so it is safe to repeat. Each attempt
  # signs with a new key: a log entry that a timed-out attempt left behind can't collide with it.
  grep -qE 'code (CA|TLOG|TSA)_[A-Z_]+_ERROR' "$out" && [ "$attempt" -lt 3 ] || break
  echo "::warning::Sigstore did not sign $name@$version (attempt $attempt of 3) — trying again"
  sleep "$((attempt * ${RETRY_SECONDS:-20}))"
done
echo "::error::staging $name@$version failed"
exit 1
