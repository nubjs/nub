# shellcheck shell=bash
# Sourced by the harnesses that fetch sources from github.com. An anonymous fetch from a
# shared CI runner fails now and then and passes on the next try (a 403 cloning one pinned
# project, nubjs/nub#1207), so it is retried as actions/checkout retries its own fetch:
# three attempts, 10-20s apart. Each failed attempt is reported on stderr.
#
#   retry <command...>   0 on the first success, else the last attempt's exit status
retry() {
  local attempt rc wait
  for attempt in 1 2 3; do
    "$@" && return 0
    rc=$?
    [ "$attempt" -lt 3 ] || break
    wait=$((10 + RANDOM % 11))
    echo "retry: attempt $attempt of 3 failed (exit $rc), trying again in ${wait}s: $*" >&2
    sleep "$wait"
  done
  return "$rc"
}
