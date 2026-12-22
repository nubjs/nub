#!/usr/bin/env bash
# Runs the checks of one variant whose image is built (nub-smoke:<variant>): smoke.sh
# in that image, then no-node.sh with the same binary on the distribution's stock image.
#
# Usage: run.sh <glibc|musl>
set -euo pipefail

# shellcheck source=../lib/host-guard.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../lib/host-guard.sh"
require_disposable_host "the Docker smoke installs a real package from the npm registry"

variant="${1:?usage: run.sh <glibc|musl>}"
case "$variant" in
  glibc) stock=debian:13-slim ;;
  musl) stock=alpine:3.22 ;;
  *) echo "error: unknown variant '$variant'" >&2; exit 2 ;;
esac
# The scripts refuse to run unless they see one of these (tests/lib/host-guard.sh).
in_container=(docker run --rm -e GITHUB_ACTIONS -e __NUB_DISPOSABLE_HOST)

"${in_container[@]}" "nub-smoke:$variant"

work="$(mktemp -d)"
built="$(docker create "nub-smoke:$variant")"
trap 'docker rm "$built" >/dev/null; rm -rf "$work"' EXIT
docker cp "$built:/opt/nub" "$work/nub"
echo "── the same binary on $stock, without a Node"
"${in_container[@]}" -v "$work/nub:/opt/nub:ro" "$stock" \
  /opt/nub/tests/docker-smoke/no-node.sh /opt/nub/bin/nub
