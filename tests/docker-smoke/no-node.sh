#!/bin/sh
# First run on a distribution's stock image, which has no Node (and no bash).
#
# Nub downloads a Node there, and Node links system libraries that such an image can
# lack. A file and a package.json script have to run anyway. Where every Node lacks a
# library (Alpine), or the project names one that does, Nub may stop, and then the one
# command it prints has to be all it takes.
#
# Usage: no-node.sh <path-to-nub-binary>, called by run.sh inside the container
set -eu

# shellcheck source=../lib/host-guard.sh
. "$(dirname "$0")/../lib/host-guard.sh"
require_disposable_host "the smoke downloads a Node and installs system packages"

NUB="${1:?usage: no-node.sh <path-to-nub>}"
fail() { printf 'FAIL: %s\n' "$*"; exit 1; }

command -v node >/dev/null && fail "this image has a Node; the smoke is about one without"

SANDBOX="$(mktemp -d)"
sandbox_user_env "$SANDBOX"
cd "$SANDBOX"
cat > hello.ts <<'TS'
const word: string = "TS-OK";
console.log(word, process.version);
TS
# `nub run` echoes the command, so what it prints differs from what it says.
cat > package.json <<'JSON'
{ "private": true, "scripts": { "go": "node -p \"'RUN-' + 6 * 7\"" } }
JSON

# runs <what> <expected output> <command…>
runs() {
  what="$1" want="$2"
  shift 2
  out="$("$@" 2>&1)" || fail "$what: $out"
  case "$out" in *"$want"*) ;; *) fail "$what did not print $want: $out" ;; esac
  printf 'ok: %s\n%s\n' "$what" "$out"
}

# The same, for a command that has to stop first and name what to install.
runs_once_installed() {
  what="$1" want="$2"
  shift 2
  if out="$("$@" 2>&1)"; then fail "$what ran, so nothing here tests the message: $out"; fi
  case "$out" in *"loading shared"*) fail "$what ended in the loader's own error: $out" ;; esac
  install="$(printf '%s\n' "$out" | sed -n 's/^ *Install it: //p')"
  [ -n "$install" ] || fail "$what named nothing to install: $out"
  printf 'ok: %s stops first\n%s\n' "$what" "$out"
  log="$(sh -c "$install" 2>&1)" || fail "the command Nub names does not work: $install
$log"
  runs "$what after '$install'" "$want" "$@"
}

if [ -e /etc/alpine-release ]; then
  # Every Node for Alpine links libstdc++ or libgcc, and the image has neither.
  runs_once_installed "a file" "TS-OK v" "$NUB" hello.ts
  runs "a script" RUN-42 "$NUB" run go
else
  # A slow mirror is not what this tests, and the command Nub names uses it too.
  echo 'Acquire::Retries "3";' > /etc/apt/apt.conf.d/80-retries
  log="$(apt-get update 2>&1)" || fail "could not read the package lists, before Nub ran: $log"
  # The image has no CA certificates either, and Nub brings its own.
  [ ! -e /etc/ssl/certs/ca-certificates.crt ] || fail "this image has CA certificates"
  runs "a file" "TS-OK v" "$NUB" hello.ts
  runs "a script" RUN-42 "$NUB" run go
  # The first line that links libatomic and is still released. Installing it works,
  # because the library can come in a later step, as in a Dockerfile.
  runs "node install" "Install it: apt-get" "$NUB" node install 26
  echo 26 > .node-version
  runs_once_installed "a file on a pinned Node" "TS-OK v26." "$NUB" hello.ts
  runs "a script on a pinned Node" RUN-42 "$NUB" run go
fi

echo "docker-smoke: a first run without Node works"
