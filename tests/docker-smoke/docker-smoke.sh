#!/usr/bin/env bash
# Run the Docker install smoke against all libc variants: glibc (node:22-slim)
# and musl (node:22-alpine). Each variant builds a fresh Linux nub from source
# and verifies it in a clean container — the honest first-run environment — and
# then on the distribution's stock image, which has no Node (no-node.sh).
#
# Usage: tests/docker-smoke/docker-smoke.sh [glibc|musl ...]
# Defaults to both. Requires Docker.
#
# What each variant tests:
#   glibc  — node:22-slim (Debian bookworm) + glibc nub binary
#   musl   — node:22-alpine + musl nub binary (rust:alpine builder)
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
# shellcheck source=../lib/host-guard.sh
. "$SCRIPT_DIR/../lib/host-guard.sh" || exit 2
# Checked on the host; the markers are forwarded so smoke.sh's check agrees.
require_disposable_host "the Docker smoke installs a real package from the npm registry"
VARIANTS=("$@")
[ ${#VARIANTS[@]} -gt 0 ] || VARIANTS=(glibc musl)

if ! docker version >/dev/null 2>&1; then echo "error: Docker not available" >&2; exit 1; fi

fails=0
for v in "${VARIANTS[@]}"; do
  echo "── $v ────────────────────────────────────────────────────────────────"
  dockerfile="$SCRIPT_DIR/Dockerfile.$v"
  if [ ! -f "$dockerfile" ]; then
    echo "error: no Dockerfile for variant '$v' at $dockerfile" >&2
    fails=$((fails+1))
    continue
  fi
  if docker build -f "$dockerfile" -t "nub-smoke:$v" "$REPO_DIR"; then
    "$SCRIPT_DIR/run.sh" "$v" || fails=$((fails+1))
  else
    echo "FAIL: Docker build for $v failed" >&2
    fails=$((fails+1))
  fi
done

echo ""
[ "$fails" -eq 0 ] \
  && echo "docker-smoke: all variants passed." \
  || { echo "docker-smoke: $fails variant(s) FAILED."; exit "$fails"; }
