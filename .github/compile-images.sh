#!/usr/bin/env bash
# A small program with Node 26 and one with Node 24, in each shape, on every image below.
set -euo pipefail
. tests/lib/host-guard.sh
require_disposable_host "it downloads Nodes and runs containers"
NUB="$(realpath "$1")"
__NUB_LAUNCHER_TEMPLATE="$(realpath "$2")"
export __NUB_LAUNCHER_TEMPLATE
WORK="$(realpath "$(mktemp -d)")"
sandbox_user_env "$WORK"
cd "$WORK"
chmod 755 .
echo 'hello' > data.txt
cat > plain.mjs <<'JS'
import { fork } from "node:child_process";
if (process.argv[2] === "child") { process.send("fork ran"); process.disconnect(); }
else fork(process.argv[1], ["child"]).on("message", (said) => console.log(process.version, said));
JS
cat > files.mjs <<'JS'
import { readFileSync } from "node:fs";
console.log(process.version, readFileSync(new URL("./data.txt", import.meta.url), "utf8").trim());
JS
for line in 26 24; do
  for name in plain files; do
    "$NUB" compile "$name.mjs" --target "$line" --out "$name-$line" > "$name-$line.txt" 2>&1 || { cat "$name-$line.txt"; exit 1; }
    ls -l "$name-$line" | awk '{ print $5, $9 }'
    cat "$name-$line.txt"
  done
done
IMAGES="debian:11 debian:12 debian:13-slim ubuntu:20.04 ubuntu:22.04 ubuntu:24.04 ubuntu:26.04 rockylinux:8 rockylinux:9 almalinux:10 amazonlinux:2023 fedora:latest opensuse/leap:15.6 archlinux:latest gcr.io/distroless/cc-debian12 node:26-slim node:26 redhat/ubi9-minimal"
bad=0
one() {
  image="$1"
  docker pull -q "$image" > /dev/null 2>&1 || { echo "-- $image: no such image here"; return; }
  for app in plain-26 files-26 plain-24 files-24; do
    for how in "" "--read-only --tmpfs /tmp:exec" "--read-only" "-u 1234 -e HOME=/nowhere"; do
      # shellcheck disable=SC2086
      out="$(timeout 60 docker run --rm $how -v "$WORK/$app:/app:ro" "$image" /app 2>&1)" && rc=0 || rc=$?
      echo "$image | $app | ${how:-as it is} | rc=$rc | $(echo "$out" | head -2 | tr '\n' ' ' | cut -c1-160)"
    done
  done
}
export -f one
export WORK
printf '%s\n' $IMAGES | xargs -P 4 -I{} bash -c 'one {}' > table.txt || bad=1
sort table.txt
# What has to work: everything as it is, and with a /tmp that can hold programs.
if grep -v 'no such image' table.txt | grep -E '\| (as it is|--read-only --tmpfs /tmp:exec) \|' | grep -v 'rc=0'; then
  echo "FAIL: the lines above"
  bad=1
fi
exit "$bad"
