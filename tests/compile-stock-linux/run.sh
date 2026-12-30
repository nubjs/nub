#!/usr/bin/env bash
# A program with the current Node inside, on images as their distributions publish them.
#
# Node links libatomic there, and most images lack it. Containers can also have read-only
# files, where a program that unpacks its Node finds no folder for it.
#
# Usage: run.sh <nub> <nub-launcher>
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lib/host-guard.sh
. "$HERE/../lib/host-guard.sh"
require_disposable_host "the test downloads a Node and runs containers"
NUB="$(realpath "${1:?usage: run.sh <nub> <nub-launcher>}")"
__NUB_LAUNCHER_TEMPLATE="$(realpath "${2:?usage: run.sh <nub> <nub-launcher>}")"
export __NUB_LAUNCHER_TEMPLATE
WORK="$(realpath "$(mktemp -d)")"
sandbox_user_env "$WORK"
cd "$WORK"
"$NUB" compile "$HERE/app.mjs" --target 26 --out app 2>&1 | tee build.txt
! grep -q "needs libatomic" build.txt || { echo "FAIL: the build says that a machine needs libatomic"; exit 1; }
chmod 755 "$WORK"

# has <what> <JSON the output has to contain> <docker arguments…>
has() {
  what="$1" want="$2"
  shift 2
  out="$(docker run --rm -v "$WORK/app:/app:ro" "$@" 2>&1)" || true
  case "$out" in
    *"$want"*'"forked":"ran","started":"ran","inherited":3,"env":[]'*) echo "ok: $what" ;;
    *) printf 'FAIL: %s\n%s\n' "$what" "$out"; exit 1 ;;
  esac
}

WITHOUT=debian:stable-slim WITH=node:26-slim
OWN='"memory":false,"library":"/cache/nub/' SYSTEM='"memory":false,"library":"/usr/lib/'
NAME="stock-linux-$$"
CACHE=(-v "$NAME:/cache" -e XDG_CACHE_HOME=/cache)
trap 'docker volume rm "$NAME" > /dev/null; docker rmi -f "$NAME" > /dev/null 2>&1' EXIT
# One cache for machines with the system's library and without: each keeps to its own.
has "an image without libatomic" "$OWN" "${CACHE[@]}" "$WITHOUT" /app
has "an image with it, and the same cache" "$SYSTEM" "${CACHE[@]}" "$WITH" /app
has "the first image again" "$OWN" "${CACHE[@]}" "$WITHOUT" /app
has "no folder for Node" '"memory":true,"library":"/usr/lib/' --read-only "$WITH" /app
has "a /tmp without programs" '"memory":true,"library":"/usr/lib/' --read-only --tmpfs /tmp "$WITH" /app
has "a /tmp too small for Node" '"memory":true,"library":"/usr/lib/' --read-only --tmpfs /tmp:exec,size=64m "$WITH" /app

# Where memory doesn't do either, the program says so, and what does.
for case in "memory limit:-m 200m $WITH" "no libatomic.so.1:$WITHOUT"; do
  # shellcheck disable=SC2086
  out="$(docker run --rm --read-only -v "$WORK/app:/app:ro" ${case#*:} /app 2>&1)" && { echo "FAIL: ran with ${case#*:}"; exit 1; }
  case "$out" in
    *"${case%%:*}"*"while building the image"*"--target 24"*) echo "ok: the message with ${case#*:}" ;;
    *) printf 'FAIL: the message with %s\n%s\n' "${case#*:}" "$out"; exit 1 ;;
  esac
done

# A program that gives up root's rights stays one file, which every user can read.
"$NUB" compile "$HERE/drop-root.mjs" --target 26 --out drop-root 2>&1 | tee build.txt
grep -q "Node 26 needs libatomic" build.txt || { echo "FAIL: the build doesn't say what drop-root needs"; exit 1; }
out="$(docker run --rm -v "$WORK/drop-root:/app:ro" "$WITH" /app 2>&1)" || true
[ "$out" = "chunk ran, worker ran, fork ran" ] || { printf 'FAIL: drop-root\n%s\n' "$out"; exit 1; }
echo "ok: a program that gives up root's rights"

# Rights that the file has end where Node starts. Only then is there something to say.
[ "$(./app started 2>&1)" = ran ] || { echo "FAIL: a start says more than its program"; exit 1; }
cp app granted
sudo setcap cap_net_bind_service+ep granted
out="$(./granted started 2>&1)" || true
case "$out" in
  *setcap*AmbientCapabilities=*"--target 24"*ran) echo "ok: a program with rights of its file" ;;
  *) printf 'FAIL: a program with rights of its file\n%s\n' "$out"; exit 1 ;;
esac

# Where the image's build ran the program once, a start writes nothing, whoever starts it.
mkdir image
cp app image/
docker build -q -t "$NAME" -f - image > /dev/null <<EOF
FROM $WITHOUT
COPY app /usr/local/bin/app
ENV XDG_CACHE_HOME=/var/cache/app
RUN app started && chmod -R go+rX /var/cache/app
EOF
for user in root nobody; do
  out="$(docker run --name "$NAME" -u "$user" "$NAME" app started 2>&1)" || true
  written="$(docker diff "$NAME")"
  docker rm "$NAME" > /dev/null
  [ "$out$written" = ran ] || { printf 'FAIL: unpacked into the image, started by %s\n%s\n%s\n' "$user" "$out" "$written"; exit 1; }
  echo "ok: unpacked into the image, started by $user"
done
echo "compile-stock-linux: passed"
