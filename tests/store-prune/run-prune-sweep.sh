#!/bin/bash
# End-to-end sweep of `nub store prune`: what it removes, what it keeps, and whether every
# project still loads its packages afterwards.
# Runs entirely inside a throwaway HOME, so a developer's real store cannot be touched.
set -u
# shellcheck source=../lib/host-guard.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../lib/host-guard.sh" || exit 2
require_disposable_host "the store prune sweep installs real registry packages"
NUB=$(cd "$(dirname "${1:-${NUB:-target/fast/nub}}")" && pwd)/$(basename "${1:-${NUB:-target/fast/nub}}")
SANDBOX=$(mktemp -d /tmp/gvsgc.XXXXXX)
sandbox_user_env "$SANDBOX"
# CI turns the global virtual store off.
export CI=false
GVS="$HOME/.cache/nub/pm/store/v1"
TREES="$HOME/.local/share/nub/store/v1/trees"
ORPHAN=orphan@9.9.9-deadbeefdeadbeef
PASS=0; FAIL=0
ok(){ if [ "$2" = "$3" ]; then echo "PASS  $1"; PASS=$((PASS+1)); else echo "FAIL  $1: got [$2] want [$3]"; FAIL=$((FAIL+1)); fi; }
present(){ [ -e "$1" ] && echo present || echo gone; }
# Whether the last command said this.
said(){ grep -q "$1" "$SANDBOX/log" && echo said || echo "not said: $(tail -3 "$SANDBOX/log" | tr '\n' ' ')"; }
entries(){ ls "$GVS" 2>/dev/null | wc -l | tr -d ' '; }
records(){ ls "$GVS/.projects" 2>/dev/null | wc -l | tr -d ' '; }
prune(){ (cd "$SANDBOX" && "$NUB" store prune "$@") > "$SANDBOX/log" 2>&1; }
# project <name> <dependency> <version>: installed, under $SANDBOX
project(){
  mkdir -p "$SANDBOX/$1"
  printf '{"name":"%s","version":"1.0.0","dependencies":{"%s":"%s"}}' "$1" "$2" "$3" > "$SANDBOX/$1/package.json"
  install "$1"
}
install(){ (cd "$SANDBOX/$1" && RUST_LOG=debug "$NUB" install) > "$SANDBOX/log" 2>&1 || { echo "FAIL  install in $1: $(tail -3 "$SANDBOX/log")"; FAIL=$((FAIL+1)); }; }
# What the project loads a package from: the store, or somewhere else.
loads(){
  local path
  path=$(cd "$SANDBOX/$1" && node -e 'require(process.argv[1]); console.log(fs.realpathSync(require.resolve(process.argv[1])))' "$2" 2>&1 | tail -1)
  case "$path" in "$(cd "$GVS" && pwd -P)"/*) echo store;; *) echo "$path";; esac
}
plant(){ mkdir -p "$1/$ORPHAN/node_modules" && echo x > "$1/$ORPHAN/node_modules/marker"; }

echo "=== sandbox: $SANDBOX ==="

# ---------- a store whose registry of projects is lost is left alone ----------
# Nothing in it tells an entry in use from an old one.
plant "$GVS"
prune
ok "without a registry the prune stops" "$?/$(said 'is missing while entries exist')" "1/said"
ok "  ...and removes nothing" "$(present "$GVS/$ORPHAN")" "present"

# ---------- what no project links to goes, the rest stays ----------
project a debug 4.3.4
project b debug 4.3.4
project c semver 7.5.4
ok "every install registers its project" "$(records)" "3"
LIVE=$(($(entries) - 1))
plant "$TREES"
prune --dry-run
ok "a dry run names what would go" "$(said 'Would prune 1 package .* from the global virtual store')" "said"
ok "  ...and removes nothing" "$(present "$GVS/$ORPHAN")" "present"
prune
ok "an entry without a project goes at once" "$(present "$GVS/$ORPHAN")" "gone"
ok "  ...and nothing else does" "$(entries)" "$LIVE"
ok "a project loads its package from the store" "$(loads a debug)" "store"
ok "  ...and so does one that shares it" "$(loads b debug)" "store"
ok "  ...and one with a package of its own" "$(loads c semver)" "store"

# ---------- the extracted trees are held for 30 days ----------
# Only macOS builds them, so this one is planted.
ok "an extracted tree is held first" "$(said 'Holding 1 entry of the extracted-tree cache')/$(present "$TREES/$ORPHAN")" "said/present"
TAB=$(printf '\t')
sed "s/^[0-9]*$TAB/0$TAB/" "$TREES/.gc-state" > "$TREES/.aged" && mv "$TREES/.aged" "$TREES/.gc-state"
prune
ok "  ...and goes once the 30 days are over" "$(present "$TREES/$ORPHAN")" "gone"

# ---------- a second prune finds nothing more ----------
prune
ok "a prune after a prune finds nothing" "$(said 'Nothing to prune')" "said"

# ---------- a project that is gone counts no more ----------
rm -rf "$SANDBOX/b" "$SANDBOX/c"
prune
ok "the record of a deleted project goes" "$(said 'stale project record')/$(records)" "said/1"
ok "  ...and what only it used" "$(ls "$GVS" | grep -c '^semver@')" "0"
ok "  ...but not what another one uses" "$(loads a debug)" "store"

# ---------- an install with nothing to do registers its project again ----------
# It ends before the link phase, where the others register, and a project from before
# there was a registry takes no other path.
rm -f "$GVS"/.projects/*
install a
ok "an install with nothing to do" "$(grep -c 'phase:link ' "$SANDBOX/log")" "0"
ok "  ...registers its project" "$(records)" "1"
prune
ok "  ...so its packages stay" "$(loads a debug)" "store"
# The line it was told by does appear in an install that links.
project linked ms 2.1.3
ok "  ...and one that links is told apart" "$(grep -c 'phase:link ' "$SANDBOX/log")" "1"

# ---------- a project that is not linked to the store stays whole ----------
# It uses extracted trees all the same, which only its own record protects.
BEFORE=$(records)
mkdir -p "$SANDBOX/flat"; printf 'node-linker=hoisted\n' > "$SANDBOX/flat/.npmrc"
project flat ms 2.1.3
ok "a hoisted project registers too" "$(records)" "$((BEFORE + 1))"
prune
ok "  ...and loads its package after a prune" \
   "$(cd "$SANDBOX/flat" && node -p 'typeof require("ms")' 2>&1 | tail -1)" "function"

# ---------- nubx leaves no record of the folder it installed into ----------
BEFORE=$(records)
(cd "$SANDBOX/a" && "$NUB" x cowsay@1.6.0 moo) > "$SANDBOX/log" 2>&1
ok "nubx runs a package" "$(said '(oo)')" "said"
ok "  ...and leaves no record behind" "$(records)" "$BEFORE"

echo
echo "=== $PASS passed, $FAIL failed ==="
cd /; rm -rf "$SANDBOX"
[ "$FAIL" -eq 0 ]
