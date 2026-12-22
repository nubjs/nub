#!/usr/bin/env bash
# Exercise the POSIX self-heal launcher (npm/nub/bin/launch.js) against every on-PATH
# bin-entry shape, on the HOST. The heal is binary-agnostic, so a fake native
# (make-fixture.sh) stands in for a platform build. What each scenario and each style
# guards is documented in README.md.
#
# Styles: symlink (npm/bun/yarn) and the pnpm 10 / pnpm >=11 cmd-shims are what a real
# package manager writes. `scan`, `decl` and `declrel` are DERIVED — each withholds
# every route into leadsToUs but one, because leadsToUs returns on the trailer before
# it scans quotes, so a shape carrying both hazards cannot fail when either mechanism
# alone regresses. A style that cannot go red is not coverage; README.md carries the
# revert-to-red table that keeps that honest.
#
# Scenarios (all host-runnable; the non-owner staged-copy case needs Docker —
# docker-non-owner.sh):
#   heal           first call runs + heals the command into an sh trampoline; a
#                  symlink entry stays a symlink (its target is what is rewritten)
#   zero-node      second call spawns ZERO node (the shim-tax avoidance, ~50ms->~1ms)
#   polyglot       the healed entry, run AS a node script, still exec's native (race)
#   nubx-verb      nubx keeps its verb through the heal (bin/nubx, "nubx-mode")
#   ensure-chmod   a 0o644 native we OWN is chmod'd +x in place by ensureExecutable
#   foreign        `nub` files on PATH that do NOT resolve to us are left untouched —
#                  including ones that NAME our launcher without dispatching to it
#   concurrency    N concurrent first-calls -> 0 failures
#   readonly-pkg   a symlink entry whose package bin/ is read-only is left alone
#   linked-src     a symlink into a linked source checkout never rewrites the source
#
# Usage: run-launcher-matrix.sh [node-bin-dir ...]
# With no node dirs it sweeps ~/.nvm/versions/node/* (so the heal is validated on
# both the fast tier 22.15+ and the compat tier 18.19-22.14); pass explicit bin dirs
# to target specific versions (or a container's /usr/local/bin). The launcher is the
# same JS on every Node, but the version sweep is cheap insurance.
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=../lib/host-guard.sh
. "$SCRIPT_DIR/../lib/host-guard.sh" || exit 2
require_disposable_host "the launcher matrix rewrites generated wrappers on a temporary PATH and runs up to ${NUB_LAUNCHER_CONCURRENCY:-200} heals at once"
FIXTURE_BASE="${NUB_LAUNCHER_FIXTURE:-/tmp/nub-launcher-fixture}"
CONCURRENCY_N="${NUB_LAUNCHER_CONCURRENCY:-200}"

PASS=0; FAIL=0
ok(){ echo "  ok: $1"; PASS=$((PASS+1)); }
no(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

# Resolve which Node versions to sweep.
NODE_DIRS=("$@")
if [ "${#NODE_DIRS[@]}" -eq 0 ]; then
  for d in "$HOME"/.nvm/versions/node/*/bin; do
    [ -x "$d/node" ] && NODE_DIRS+=("$d")
  done
fi
if [ "${#NODE_DIRS[@]}" -eq 0 ]; then
  # No nvm: fall back to whatever `node` is on PATH.
  NDIR="$(dirname "$(command -v node)")"
  NODE_DIRS=("$NDIR")
fi

# --- per-(style,node) scenario block --------------------------------------------
run_block() {
  local style="$1" nodedir="$2"
  local dest="$FIXTURE_BASE-$style"
  bash "$SCRIPT_DIR/make-fixture.sh" "$dest" "$style" >/dev/null
  local BIN="$dest/bin"
  local HOST="$dest/node_modules/@nubjs/nub-host/bin"
  # R: invoke through the fixture's PATH (on-PATH entry first, then the logging node).
  R(){ PATH="$BIN:$dest/fakenode:$nodedir:$PATH" "$@" 2>&1; }

  echo "== $style shim · node $("$nodedir/node" --version) =="

  # heal: first call runs and rewrites the on-PATH entry.
  : > "$dest/node.log"
  local o; o=$(R "$BIN/nub" --version)
  case "$o" in *9.9.9-ci*) ok "first call runs ($style)";; *) no "first call: $o";; esac
  case "$(head -1 "$BIN/nub")" in
    "#!/bin/sh") : ;;
    *) no "healed entry not #!/bin/sh ($style): $(head -1 "$BIN/nub")";;
  esac
  case "$(cat "$BIN/nub")" in
    *nub-host/bin/nub\'*) ok "entry healed -> sh trampoline ($style)";;
    *) no "entry not healed ($style): $(tail -1 "$BIN/nub")";;
  esac

  # zero-node: the second call must spawn ZERO node.
  : > "$dest/node.log"
  local o2; o2=$(R "$BIN/nub" --version)
  case "$o2" in *9.9.9-ci*) ok "second call runs ($style)";; *) no "second call: $o2";; esac
  if [ -s "$dest/node.log" ]; then no "node spawned post-heal ($style): $(wc -l <"$dest/node.log") spawn(s)"
  else ok "zero node post-heal ($style)"; fi

  # polyglot: the healed entry run AS a node script still exec's native (the race a
  # concurrent node mid-heal hits: it reads the JS fallback, not sh).
  local pn; pn=$(PATH="$nodedir:$PATH" node "$BIN/nub" --version 2>&1)
  case "$pn" in *9.9.9-ci*) ok "healed entry runs via node too (polyglot) ($style)";;
    *) no "polyglot-as-node ($style): $pn";; esac

  # nubx-verb: nubx keeps its verb through the heal, off ONE shipped binary.
  # The platform package has no bin/nubx any more, so the healed entry must exec
  # bin/nub and carry the verb in __NUB_ARGV0. Assert the trampoline's SHAPE...
  : > "$dest/node.log"
  local ox; ox=$(R "$BIN/nubx" foo)
  case "$ox" in *nubx-mode*) ok "nubx verb dispatch, first call ($style)";; *) no "nubx verb ($style): $ox";; esac
  case "$(cat "$BIN/nubx")" in
    *__NUB_ARGV0=\'nubx\'*nub-host/bin/nub\'*) ok "nubx healed -> bin/nub + __NUB_ARGV0 ($style)";;
    *) no "nubx heal shape wrong ($style): $(sed -n 2p "$BIN/nubx")";;
  esac
  # ...and then that it still dispatches as nubx THROUGH that healed path. This second
  # call is the one that regressed when the duplicate was simply deleted: the first
  # call succeeds via the node fallback either way, and only call 2 exposes a
  # trampoline that lost the verb (exit 0, silently running `nub`).
  : > "$dest/node.log"
  local ox2; ox2=$(R "$BIN/nubx" foo)
  case "$ox2" in *nubx-mode*) ok "nubx verb survives the heal, second call ($style)";;
    *) no "nubx verb LOST post-heal ($style): $ox2";; esac
  if [ -s "$dest/node.log" ]; then no "node spawned post-heal for nubx ($style)"
  else ok "zero node post-heal for nubx ($style)"; fi

  # ensure-chmod: the fake native lands 0o644 (no +x). Because the FIRST call already
  # ran successfully above, ensureExecutable must have recovered it. We own the file
  # here, so the recovery is an in-place chmod — assert the native is now +x.
  if [ -x "$HOST/nub" ]; then ok "native chmod'd +x in place by ensureExecutable ($style)"
  else no "native still not executable after first call ($style)"; fi

  # entry type: a symlink entry must STAY a symlink, healed through to the package file
  # it resolves to. Renaming a file over the symlink changes its type under a concurrent
  # Node's main-script realpath (lstat, then readlink -> EINVAL), which crashed 1 of 200
  # first calls on CI. The concurrency scenario only catches that by luck; this always does.
  if [ "$style" = symlink ]; then
    if [ -L "$BIN/nub" ] && [ -L "$BIN/nubx" ]; then ok "entries stay symlinks ($style)"
    else no "symlink entry replaced instead of healed through ($style)"; fi
  fi
}

# --- concurrency: N concurrent FIRST calls, 0 failures ---------------------------
# The headline claim: the sh/node polyglot heal needs no lock and survives a
# concurrent-first-call stampede with zero failures (pure-sh was ~6%/200). We fork N
# processes that all hit the UNHEALED on-PATH entry at once and assert every one
# prints the native's version line.
run_concurrency() {
  local style="$1" nodedir="$2"
  local dest="$FIXTURE_BASE-conc-$style"
  bash "$SCRIPT_DIR/make-fixture.sh" "$dest" "$style" >/dev/null
  local BIN="$dest/bin"
  local outdir="$dest/conc-out"; mkdir -p "$outdir"
  echo "== concurrency · $style · $CONCURRENCY_N first-calls · node $("$nodedir/node" --version) =="

  local i
  for i in $(seq 1 "$CONCURRENCY_N"); do
    ( PATH="$BIN:$dest/fakenode:$nodedir:$PATH" "$BIN/nub" --version >"$outdir/$i.out" 2>&1 ) &
  done
  wait

  local bad=0
  for i in $(seq 1 "$CONCURRENCY_N"); do
    if ! grep -q '9.9.9-ci' "$outdir/$i.out"; then
      bad=$((bad+1))
      [ "$bad" -le 3 ] && echo "    proc $i output: $(head -c 200 "$outdir/$i.out")"
    fi
  done
  if [ "$bad" -eq 0 ]; then ok "concurrency $CONCURRENCY_N/$CONCURRENCY_N first-calls OK ($style)"
  else no "concurrency: $bad/$CONCURRENCY_N first-calls FAILED ($style)"; fi
  # And the entry ended up healed (some winner rewrote it).
  case "$(cat "$BIN/nub")" in *nub-host/bin/nub\'*) ok "entry healed after stampede ($style)";;
    *) no "entry not healed after stampede ($style)";; esac
}

# --- foreign nub: verify-before-clobber (leadsToUs) ------------------------------
run_foreign() {
  local nodedir="$1"
  local dest="$FIXTURE_BASE-foreign"
  bash "$SCRIPT_DIR/make-fixture.sh" "$dest" symlink >/dev/null
  echo "== verify-before-clobber (foreign nub) =="
  local ourreal
  ourreal=$("$nodedir/node" -e 'console.log(require("fs").realpathSync(process.argv[1]))' \
    "$dest/node_modules/@nubjs/nub/bin/nub")

  # Each case: a foreign `nub` that must survive byte-for-byte. healPathEntry renames
  # over its match with no backup, so a false positive is unrecoverable loss in a file
  # we do not own — and an unrelated `nub@1.0.0` really is on npm.
  probe_foreign() {
    local label="$1" body="$2" mode="$3"
    # A fresh fixture per probe: the heal rewrites our own bin/nub, after which running
    # it never reaches the PATH walk again and the probe would pass without testing.
    bash "$SCRIPT_DIR/make-fixture.sh" "$dest" symlink >/dev/null
    mkdir -p "$dest/foreign"
    printf '%b' "$body" > "$dest/foreign/nub"
    chmod "$mode" "$dest/foreign/nub"
    local before; before=$(cat "$dest/foreign/nub")
    # Run OUR launcher with the foreign nub FIRST on PATH. Our launcher must heal only
    # an entry whose realpath leads to us; the foreign one must be left untouched. Our
    # own entry, behind it, being healed proves the walk judged the foreign one first.
    PATH="$dest/foreign:$dest/bin:$nodedir:$PATH" \
      "$dest/node_modules/@nubjs/nub/bin/nub" --version >/dev/null 2>&1
    if [ "$before" != "$(cat "$dest/foreign/nub")" ]; then no "foreign CLOBBERED: $label"
    elif [ "$(head -1 "$dest/bin/nub")" != "#!/bin/sh" ]; then no "heal never reached our entry: $label"
    else ok "foreign untouched: $label"; fi
  }

  probe_foreign "plain shim" '#!/bin/sh\necho foreign-untouched\n' 0755
  # A file that only MENTIONS our launcher is not a shim that dispatches to it. These
  # pin the two ways a `# cmd-shim-target=` line could be over-trusted: no `exec` in
  # the body at all, and a `\s`-class straddling the newline between `#` and the key.
  probe_foreign "declares our target, never execs" \
    "#!/bin/sh\necho foreign-untouched\n# cmd-shim-target=$ourreal\n" 0755
  probe_foreign "bare # then newline then key" \
    "#!/bin/sh\nexec echo foreign-untouched\n#\ncmd-shim-target=$ourreal\n" 0755
  # A file with no shebang is not a shim at all, whatever it declares. The `#!` check
  # is a clobber guard, not only the perf guard the size cap is — without this probe it
  # could be deleted with the matrix still green.
  probe_foreign "no shebang, declares our target" \
    "# cmd-shim-target=$ourreal\nexec echo foreign-untouched\n" 0644
}

# --- write-through limits: read-only package dir, linked source checkout ---------
# The heal writes through a symlink entry to our own bin/<verb> and never replaces the
# symlink. Where it must not write through, nothing is rewritten and the call still runs
# through the Node launcher: a read-only package bin/, and a package that is a linked
# source checkout (`npm link`, a workspace) rather than an installed copy under
# node_modules, whose bin/nub is a tracked file `npm pack` would ship.
untouched() { # label dest pkgbin
  local label="$1" dest="$2" pkgbin="$3"
  if [ -L "$dest/bin/nub" ] && [ "$(head -1 "$pkgbin/nub")" = "#!/usr/bin/env node" ]; then
    ok "entry and package file left alone ($label)"
  else no "$label: entry $(ls -l "$dest/bin/nub"), package file $(head -1 "$pkgbin/nub")"; fi
}
run_write_through_limits() {
  local nodedir="$1" dest o
  dest="$FIXTURE_BASE-readonly"
  bash "$SCRIPT_DIR/make-fixture.sh" "$dest" symlink >/dev/null
  echo "== read-only package dir =="
  if [ "$(id -u)" = 0 ]; then echo "  skip: root writes through a read-only directory"
  else
    chmod 555 "$dest/node_modules/@nubjs/nub/bin"
    o=$(PATH="$dest/bin:$dest/fakenode:$nodedir:$PATH" "$dest/bin/nub" --version 2>&1)
    chmod 755 "$dest/node_modules/@nubjs/nub/bin"
    case "$o" in *9.9.9-ci*) ok "first call runs (readonly-pkg)";; *) no "first call (readonly-pkg): $o";; esac
    untouched readonly-pkg "$dest" "$dest/node_modules/@nubjs/nub/bin"
  fi

  dest="$FIXTURE_BASE-linked"
  bash "$SCRIPT_DIR/make-fixture.sh" "$dest" symlink >/dev/null
  echo "== linked source checkout =="
  mv "$dest/node_modules/@nubjs/nub" "$dest/src-nub"
  ln -s ../../src-nub "$dest/node_modules/@nubjs/nub"
  o=$(PATH="$dest/bin:$dest/fakenode:$nodedir:$PATH" "$dest/bin/nub" --version 2>&1)
  case "$o" in *9.9.9-ci*) ok "first call runs (linked-src)";; *) no "first call (linked-src): $o";; esac
  untouched linked-src "$dest" "$dest/src-nub/bin"
}

# Sweep the matrix. Concurrency, foreign and the write-through limits run once per Node.
#
# `scan`/`decl`/`declrel` are parse-isolating styles, so they run through run_block
# only. The concurrency scenario guards the polyglot WRITE race, which is identical
# whichever route matched in leadsToUs — running it per parse style bought nothing
# and cost 200 forks each.
for nodedir in "${NODE_DIRS[@]}"; do
  for style in symlink pnpm pnpm11 scan decl declrel; do
    run_block "$style" "$nodedir"
  done
  for style in symlink pnpm pnpm11; do
    run_concurrency "$style" "$nodedir"
  done
  run_foreign "$nodedir"
  run_write_through_limits "$nodedir"
done

echo
echo "RESULT: $PASS ok, $FAIL failed"
[ "$FAIL" -eq 0 ]
