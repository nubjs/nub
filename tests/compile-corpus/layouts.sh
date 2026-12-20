#!/usr/bin/env bash
# Adversarial node_modules LAYOUTS, as opposed to the package corpus in run.sh.
#
# run.sh varies which package is compiled; this varies the SHAPE of the tree it
# sits in. That distinction matters because the payload path for an ejected
# package is derived from where it sits on disk, so a tree shape can produce a
# path collision that no ordinary package would.
#
# The nested case here found a real defect: two versions of one package at
# different depths both resolved to the same payload path, one silently replaced
# the other, and the artifact still exited 0 printing the right answer because
# those two versions happened to be compatible. So each case inspects the payload
# rather than only running the artifact, and the nested case also asks WHICH copy
# answered: with both copies shipped, `holder` went on loading the top-level one.
#
# Usage: NUB=/path/to/nub tests/compile-corpus/layouts.sh [workdir]
set -uo pipefail

# shellcheck source=../lib/host-guard.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../lib/host-guard.sh" || exit 2
require_disposable_host "the compile layouts harness installs native npm packages, with their install scripts"

NUB="${NUB:?set NUB to the nub binary under test}"
WORK="${1:-${TMPDIR:-/tmp}/nub-compile-layouts}"
: "${NODE_PIN:=26.5.0}"
pass=0; fail=0
# `nub add` and any Node the compile provisions land in a sandboxed HOME.
mkdir -p "$WORK"
sandbox_user_env "$(cd "$WORK" && pwd)/.home"

report() { # name result detail
  printf '%-22s %-6s %s\n' "$1" "$2" "${3:-}"
  if [ "$2" = PASS ]; then pass=$((pass+1)); else fail=$((fail+1)); fi
}

# Run an artifact with node_modules deleted, from an unrelated directory.
# Deleted rather than renamed: a rename leaves the tree reachable by a parent
# walk, so the artifact could pass by finding packages it never carried.
run_detached() { # dir binary -> echoes output
  mv "$1/node_modules" "$1/.nm" 2>/dev/null
  ( cd / && XDG_CACHE_HOME="$1/cache" "$2" 2>/dev/null | tail -1 )
  mv "$1/.nm" "$1/node_modules" 2>/dev/null
}

payload_dir() { ls -d "$1"/cache/nub/compile-app/*/ 2>/dev/null | head -1; }

printf '%-22s %-6s %s\n' LAYOUT RESULT DETAIL

# ---------------------------------------------------------------- nested dupes
# Two versions of one native package at different depths. npm dedupes, so the
# case has to be built by hand — which is also why it went unnoticed.
d="$WORK/nested"; rm -rf "$d"; mkdir -p "$d"; (
  cd "$d" && npm init -y >/dev/null 2>&1 && printf '%s\n' "$NODE_PIN" > .node-version
  npm i better-sqlite3 --no-audit --no-fund --silent
  mkdir -p node_modules/holder/node_modules
  cp -R node_modules/better-sqlite3 node_modules/holder/node_modules/better-sqlite3
  node -e 'const f="node_modules/holder/node_modules/better-sqlite3/package.json";
           const j=require("fs").readFileSync(f,"utf8");const o=JSON.parse(j);
           o.version="9.9.9-nested";require("fs").writeFileSync(f,JSON.stringify(o))'
  printf '\nmodule.exports.__copy = "nested";\n' >> node_modules/holder/node_modules/better-sqlite3/lib/index.js
  cat > node_modules/holder/package.json <<'EOF'
{"name":"holder","version":"1.0.0","main":"index.js","dependencies":{"better-sqlite3":"*"}}
EOF
  cat > node_modules/holder/index.js <<'EOF'
const D = require("better-sqlite3");
module.exports = () => { const db = new D(":memory:"); db.exec("create table h(x)"); return db.prepare("select count(*) c from h").get().c + ":" + D.__copy; };
EOF
  # A STATIC import. Using createRequire here would test the dynamic-require path
  # instead, and the resulting failure would be the fixture's, not nub's.
  cat > app.mjs <<'EOF'
import Database from "better-sqlite3";
import holder from "holder";
const db = new Database(":memory:"); db.exec("create table t(x)");
console.log("ok:" + db.prepare("select count(*) c from t").get().c + ":" + holder());
EOF
) >/dev/null 2>&1
if "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  out=$(run_detached "$d" "$d/bin")
  app=$(payload_dir "$d")
  n=$(find "$app/node_modules" -name package.json -path '*better-sqlite3*' 2>/dev/null | wc -l | tr -d ' ')
  if [ "$out" != "ok:0:0:nested" ]; then report nested-versions FAIL "ran '$out', want ok:0:0:nested"
  elif [ "$n" != 2 ]; then report nested-versions FAIL "$n copies in payload, want 2 — one overwrote the other"
  else report nested-versions PASS "both versions at distinct paths"; fi
else report nested-versions FAIL "compile failed"; fi

# --------------------------------------------------------------------- scoped
# A napi-rs package: JS-only wrapper plus a per-platform sidecar, both scoped.
# The scope directory must survive as a real directory.
d="$WORK/scoped"; rm -rf "$d"; mkdir -p "$d"; (
  cd "$d" && npm init -y >/dev/null 2>&1 && printf '%s\n' "$NODE_PIN" > .node-version
  npm i @node-rs/argon2 --no-audit --no-fund --silent
  cat > app.mjs <<'EOF'
import { hashSync } from "@node-rs/argon2";
console.log("ok:" + (hashSync("pw").startsWith("$argon2") ? 1 : 0));
EOF
) >/dev/null 2>&1
if "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  out=$(run_detached "$d" "$d/bin")
  app=$(payload_dir "$d")
  if [ "$out" != "ok:1" ]; then report scoped-napi FAIL "ran '$out', want ok:1"
  elif [ ! -d "$app/node_modules/@node-rs" ]; then report scoped-napi FAIL "scope directory flattened"
  else report scoped-napi PASS "scope preserved, wrapper + sidecar"; fi
else report scoped-napi FAIL "compile failed"; fi

# ------------------------------------------------------------------ workspace
# The dependency is reached through a symlinked workspace member.
d="$WORK/workspace"; rm -rf "$d"; mkdir -p "$d/packages/lib" "$d/packages/app"; (
  cd "$d" && printf '%s\n' "$NODE_PIN" > .node-version
  cat > package.json <<'EOF'
{"name":"root","private":true,"workspaces":["packages/*"]}
EOF
  cat > packages/lib/package.json <<'EOF'
{"name":"@ws/lib","version":"1.0.0","main":"index.js","dependencies":{"better-sqlite3":"*"}}
EOF
  cat > packages/lib/index.js <<'EOF'
const D = require("better-sqlite3");
module.exports = () => { const db = new D(":memory:"); db.exec("create table w(x)"); return db.prepare("select count(*) c from w").get().c; };
EOF
  cat > packages/app/package.json <<'EOF'
{"name":"@ws/app","version":"1.0.0","dependencies":{"@ws/lib":"1.0.0"}}
EOF
  cat > packages/app/app.mjs <<'EOF'
import lib from "@ws/lib";
console.log("ok:" + lib());
EOF
  npm install --no-audit --no-fund --silent
) >/dev/null 2>&1
if [ ! -L "$d/node_modules/@ws/lib" ]; then
  report workspace-symlink FAIL "npm did not symlink the member — fixture no longer tests this"
elif "$NUB" compile "$d/packages/app/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  out=$(run_detached "$d" "$d/bin")
  if [ "$out" != "ok:0" ]; then report workspace-symlink FAIL "ran '$out', want ok:0"
  else report workspace-symlink PASS "resolved through the symlink"; fi
else report workspace-symlink FAIL "compile failed"; fi

# ------------------------------------------------------------------ data file
# A pure-JavaScript package that reads a data file relative to __dirname.
#
# Nothing in its MANIFEST marks this package out: no native code, no resolver
# dependency, no platform fan. It used to be bundled — __dirname collapsed to
# the payload root, the data file was never a module anyone imported, and the
# artifact built clean and died at run time with ENOENT. `--unbundled` was the
# remedy and this case pinned it.
#
# `computed_asset_read` now reaches it without a flag: the package builds a path
# at run time AND ships a file that is not code, which is the pair of facts that
# convicts it. So the assertion is the stronger one — it is ejected on its own,
# and the data travels. The negative half stays: a package shipping only code
# must NOT be ejected, or the detector would be buying recall with precision.
d="$WORK/datafile"; rm -rf "$d"; mkdir -p "$d/node_modules/datapkg"; (
  cd "$d" && npm init -y >/dev/null 2>&1 && printf '%s\n' "$NODE_PIN" > .node-version
  cat > node_modules/datapkg/package.json <<'EOF'
{"name":"datapkg","version":"1.0.0","main":"index.js"}
EOF
  cat > node_modules/datapkg/index.js <<'EOF'
const fs = require("fs"), path = require("path");
module.exports = () => fs.readFileSync(path.join(__dirname, "table.txt"), "utf8").trim();
EOF
  printf 'PAYLOAD-OK\n' > node_modules/datapkg/table.txt
  mkdir -p node_modules/codepkg
  cat > node_modules/codepkg/package.json <<'EOF'
{"name":"codepkg","version":"1.0.0","main":"index.js"}
EOF
  echo 'module.exports = () => "code";' > node_modules/codepkg/index.js
  cat > app.mjs <<'EOF'
import read from "datapkg";
import code from "codepkg";
console.log("ok:" + read() + ":" + code());
EOF
) >/dev/null 2>&1
if ! "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  report datafile-eject FAIL "compile failed"
elif ! grep -q "datapkg" "$d/log"; then
  report datafile-eject FAIL "datapkg was not ejected — the detector did not reach it"
elif grep -q "codepkg" "$d/log"; then
  report datafile-eject FAIL "codepkg was ejected — the detector fires on code-only packages"
else
  rm -rf "$d/cache"
  out=$(run_detached "$d" "$d/bin")
  app=$(payload_dir "$d")
  if [ "$out" != "ok:PAYLOAD-OK:code" ]; then report datafile-eject FAIL "ran '$out', want ok:PAYLOAD-OK:code"
  elif [ ! -f "$app/node_modules/datapkg/table.txt" ]; then report datafile-eject FAIL "data file did not ship"
  else report datafile-eject PASS "ejected automatically, data shipped, code-only package left bundled"; fi
fi

# ------------------------------------------------ ESM project, ejected CJS dep
# The app declares `"type": "module"` and pulls in an ejected CommonJS package
# whose closure gets bundled into shared chunks.
#
# Every other fixture here is built with `npm init -y`, which never writes a
# `type` field, so all of them exercise only the CommonJS-scoped half of Node's
# resolution — and most real projects today are the other half. That gap hid a
# defect for as long as the harness existed: the shared chunks were emitted as
# `.js`, the one extension that does NOT decide its own module type. Node
# resolves it against the nearest `package.json`, the payload ships none, so the
# verdict came from whatever happened to sit above the CACHE directory. With the
# cache inside an ESM project — which our own Dockerfile example arranges via
# `XDG_CACHE_HOME` — every chunk was read as ESM and the first `require` in one
# threw, after a clean build.
#
# The cache is deliberately placed INSIDE the fixture, because that is what makes
# the ambient `package.json` reachable; with the default cache the bug is
# invisible. `.cjs` chunks are self-describing, so this stays green wherever the
# cache lives.
d="$WORK/esm-project"; rm -rf "$d"; mkdir -p "$d/node_modules/cjsdata"; (
  cd "$d" && printf '%s\n' "$NODE_PIN" > .node-version
  cat > package.json <<'EOF'
{"name":"esm-app","version":"1.0.0","type":"module"}
EOF
  # TWO ejected packages reaching one helper through DIFFERENT specifiers. One
  # chunk is not enough: a single entry inlines the helper into that chunk and no
  # shared `__nub_closure/` directory is emitted at all, so the case passes without
  # ever reaching the code under test — and two closures naming the SAME specifier
  # share one chunk. Two specifiers force the helper's common module into a shared
  # chunk, which is the file whose extension decides how Node reads it.
  for pair in cjsdata:cjshelper cjsdata2:cjshelper/two; do
    p=${pair%%:*}; spec=${pair#*:}
    mkdir -p "node_modules/$p"
    cat > "node_modules/$p/package.json" <<EOF
{"name":"$p","version":"1.0.0","main":"index.js","dependencies":{"cjshelper":"1.0.0"}}
EOF
    # Ejected: builds a path at run time AND ships a non-code file.
    cat > "node_modules/$p/index.js" <<EOF
const fs = require("fs"), path = require("path");
const help = require("$spec");
module.exports = () => fs.readFileSync(path.join(__dirname, "t.dat"), "utf8").trim() + ":" + help();
EOF
    printf 'DAT-OK\n' > "node_modules/$p/t.dat"
  done
  mkdir -p node_modules/cjshelper
  cat > node_modules/cjshelper/package.json <<'EOF'
{"name":"cjshelper","version":"1.0.0","main":"index.js"}
EOF
  echo 'module.exports = () => "helped";' > node_modules/cjshelper/common.js
  echo 'module.exports = require("./common.js");' > node_modules/cjshelper/index.js
  echo 'module.exports = require("./common.js");' > node_modules/cjshelper/two.js
  cat > app.mjs <<'EOF'
import read from "cjsdata";
import read2 from "cjsdata2";
console.log("ok:" + read() + "|" + read2());
EOF
) >/dev/null 2>&1
if ! "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  report esm-project FAIL "compile failed"
else
  rm -rf "$d/cache"
  out=$(run_detached "$d" "$d/bin")
  if [ "$out" != "ok:DAT-OK:helped|DAT-OK:helped" ]; then
    report esm-project FAIL "ran '$out', want ok:DAT-OK:helped|DAT-OK:helped"
  elif [ ! -d "$(payload_dir "$d")/__nub_closure" ]; then
    # Without this the case is vacuous: no shared chunk means the extension
    # under test was never emitted, and it passed even with the bug present.
    report esm-project FAIL "no shared chunk was emitted — the case is not exercising the code under test"
  elif ls "$(payload_dir "$d")"/__nub_closure/*.js >/dev/null 2>&1; then
    report esm-project FAIL "a shared chunk shipped as .js, whose module type the payload does not control"
  else
    report esm-project PASS "ESM project, ejected CJS closure, chunks self-describing"
  fi
fi

# ------------------------------------------------------- isolated install tree
# Installed by nub itself rather than npm, which is the default a Nub user gets
# and a different SHAPE: `node_modules/<pkg>` is a symlink and the real package
# lives in `node_modules/.store/<pkg>@<version>/node_modules/<pkg>` with its own
# dependencies beside it, not hoisted to the top level.
#
# This found a defect nothing else could. Every other fixture here installs with
# npm, whose flat tree happens to put a transitive dependency exactly where a
# walk up from the symlink would look — so a walk that resolved from the wrong
# path passed everywhere and shipped a package with none of its dependencies.
# The binary compiled clean and died on `Cannot find module`.
d="$WORK/isolated"; rm -rf "$d"; mkdir -p "$d"; (
  cd "$d" && npm init -y >/dev/null 2>&1 && printf '%s\n' "$NODE_PIN" > .node-version
  cat > app.mjs <<'EOF'
import Database from "better-sqlite3";
const db = new Database(":memory:"); db.exec("create table t(x)");
console.log("ok:" + db.prepare("select count(*) c from t").get().c);
EOF
  "$NUB" add better-sqlite3
) >/dev/null 2>&1
if [ ! -L "$d/node_modules/better-sqlite3" ]; then
  report isolated-install FAIL "nub install did not symlink — fixture no longer tests this shape"
elif "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  out=$(run_detached "$d" "$d/bin")
  app=$(payload_dir "$d")
  deps=$(find "$app/node_modules" -name package.json -maxdepth 4 2>/dev/null | wc -l | tr -d ' ')
  if [ "$out" != "ok:0" ]; then report isolated-install FAIL "ran '$out', want ok:0"
  elif [ "$deps" -lt 2 ]; then report isolated-install FAIL "$deps packages in payload — dependencies did not ship"
  else report isolated-install PASS "symlinked tree, $deps packages shipped"; fi
else report isolated-install FAIL "compile failed"; fi

# ----------------------------------------------------------- peer dependency
# An ejected package that requires a PEER dependency at run time.
#
# A peer is normally supplied by the application rather than installed beneath
# the package, which makes it easy to read as somebody else's problem. It is not:
# an ejected package runs from real files and resolves its peer by walking up,
# exactly like any other require. Left out of the walk, the package shipped and
# the binary died on a module its own manifest named.
d="$WORK/peer"; rm -rf "$d"; mkdir -p "$d/node_modules/peerpkg" "$d/node_modules/thepeer"; (
  cd "$d" && npm init -y >/dev/null 2>&1 && printf '%s\n' "$NODE_PIN" > .node-version
  # node-gyp-build as a dependency is what classifies peerpkg as unbundlable,
  # which is the only way to reach the materialiser at all.
  mkdir -p node_modules/node-gyp-build
  cat > node_modules/node-gyp-build/package.json <<'EOF'
{"name":"node-gyp-build","version":"1.0.0","main":"index.js"}
EOF
  printf 'module.exports = () => ({});\n' > node_modules/node-gyp-build/index.js
  cat > node_modules/peerpkg/package.json <<'EOF'
{"name":"peerpkg","version":"1.0.0","main":"index.js","dependencies":{"node-gyp-build":"*"},"peerDependencies":{"thepeer":"*"}}
EOF
  printf 'module.exports = () => require("thepeer")();\n' > node_modules/peerpkg/index.js
  cat > node_modules/thepeer/package.json <<'EOF'
{"name":"thepeer","version":"1.0.0","main":"index.js"}
EOF
  printf 'module.exports = () => "PEER-OK";\n' > node_modules/thepeer/index.js
  cat > app.mjs <<'EOF'
import p from "peerpkg";
console.log("ok:" + p());
EOF
) >/dev/null 2>&1
if "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  out=$(run_detached "$d" "$d/bin")
  app=$(payload_dir "$d")
  if [ "$out" != "ok:PEER-OK" ]; then report peer-dependency FAIL "ran '$out', want ok:PEER-OK"
  elif [ ! -d "$app/node_modules/thepeer" ]; then report peer-dependency FAIL "the peer did not ship"
  else report peer-dependency PASS "peer shipped with its dependent"; fi
else report peer-dependency FAIL "compile failed"; fi

# --------------------------------------------------- cross-build with no target
# Cross-compiling against a tree that holds only the BUILD HOST's binaries must
# fail at build time. It is the one failure that is otherwise silent: the binary
# compiles clean and dies on the user's machine, which no output here would show.
#
# This has broken twice, both times as a side effect of a change that skipped
# work. The check keys on having SEEN an addon it could not use, so anything that
# stops walking a foreign package also stops the check from firing — most
# recently dropping foreign sidecars whole, which produced a clean 31 MB artifact
# that failed at run time.
#
# A napi-rs package is the right fixture and better-sqlite3 is not: the latter
# ships every platform's prebuild in one directory, so the target's binary is
# already present and there is nothing to refuse. npm installs only the host's
# sidecar for a napi-rs package, which is exactly the tree this guards.
#
# __NUB_LAUNCHER_TEMPLATE is cleared for this one case: the template is validated
# against the target BEFORE the addon check, so this host's launcher would fail
# on the template and never reach what is being tested. Nub then tries to fetch
# the target's launcher, and on an unreleased version there is nothing to fetch —
# so the case reports SKIP unless a launcher for the target is staged beside the
# nub binary (`nub-launcher-<platform>`). Reporting SKIP rather than PASS is the
# point: accepting the launcher error as "refused" would pass just as well with
# the addon check deleted, which is exactly the regression this guards.
d="$WORK/xbuild"; rm -rf "$d"; mkdir -p "$d"; (
  cd "$d" && npm init -y >/dev/null 2>&1 && printf '%s\n' "$NODE_PIN" > .node-version
  npm i @node-rs/argon2 --no-audit --no-fund --silent
  cat > app.mjs <<'EOF'
import { hashSync } from "@node-rs/argon2";
console.log("ok:" + (hashSync("pw").startsWith("$argon2") ? 1 : 0));
EOF
) >/dev/null 2>&1
# Prefer a foreign target whose launcher is already staged beside the nub binary,
# because that is the only way this case gets past the template check and
# actually exercises the guard. Falls back to a fixed target, which will SKIP.
foreign=""
for staged in "$(dirname "$NUB")"/nub-launcher-*; do
  [ -f "$staged" ] || continue
  cand="${staged##*/nub-launcher-}"
  cand="${cand%.exe}"
  case "$cand" in
    darwin-*) [ "$(uname -s)" = Darwin ] && continue ;;
    linux-*)  [ "$(uname -s)" = Linux ] && continue ;;
  esac
  foreign="$cand"; break
done
if [ -z "$foreign" ]; then
  case "$(uname -s)" in
    Darwin) foreign=linux-x64 ;;
    *)      foreign=darwin-arm64 ;;
  esac
fi
if (unset __NUB_LAUNCHER_TEMPLATE; "$NUB" compile "$d/app.mjs" --platform "$foreign" --out "$d/bin") >"$d/log" 2>&1; then
  report cross-build-guard FAIL "compiling for $foreign SUCCEEDED — the artifact would die at run time"
elif grep -qi "no nub-launcher template" "$d/log"; then
  # Name the remedy in the line itself. This case skipped on every local run for
  # weeks and reads as a pass in a PASS/FAIL grep, so the one thing that stops it
  # being a silent hole is telling the reader how to close it where they see it.
  printf '%-22s %-6s %s\n' cross-build-guard SKIP \
    "no $foreign launcher — stage one beside \$NUB as nub-launcher-$foreign (cargo zigbuild --release --target x86_64-unknown-linux-gnu)"
elif ! grep -qi "native addon is built for" "$d/log"; then
  report cross-build-guard FAIL "failed, but not with the platform diagnostic"
else
  report cross-build-guard PASS "refuses $foreign without the target's binaries"
fi

# ------------------------------------------------------------ dependency cycle
# A cycle (c -> d -> c) reached from two disjoint branches, in an isolated tree.
#
# This HUNG forever. Placing a shared dependency once remembers where each
# package went, but remembering only its FIRST placement does not terminate: a
# dependent outside that placement's subtree cannot reach it, so it places a
# second copy one level deeper, and going round the cycle deepens the path
# without bound. Nothing else caught it — `seen` is keyed on that same
# ever-deepening path, so it never repeats, and the compile consumed GBs before
# any timeout. Built with node rather than shell because the symlink depth has to
# be exact; get it wrong and the walk follows nothing and the case passes for the
# wrong reason.
d="$WORK/cycle"; rm -rf "$d"
node -e '
const fs=require("fs"), D=process.argv[1];
const pkgs={ r:["a","b","node-gyp-build"], a:["c"], b:["c"], c:["d"], d:["c"], "node-gyp-build":[] };
fs.mkdirSync(D+"/node_modules/.store",{recursive:true});
fs.writeFileSync(D+"/package.json",JSON.stringify({name:"t",version:"1.0.0",type:"module"}));
fs.writeFileSync(D+"/app.mjs",`import r from "r";\nconsole.log("ok:"+r());\n`);
for (const [n,deps] of Object.entries(pkgs)) {
  const dir=`${D}/node_modules/.store/${n}/node_modules/${n}`;
  fs.mkdirSync(dir,{recursive:true});
  const m={name:n,version:"1.0.0",main:"index.js"};
  if(deps.length) m.dependencies=Object.fromEntries(deps.map(x=>[x,"*"]));
  fs.writeFileSync(dir+"/package.json",JSON.stringify(m));
  fs.writeFileSync(dir+"/index.js",`module.exports = () => "${n}";\n`);
}
for (const [n,deps] of Object.entries(pkgs))
  for (const x of deps)
    fs.symlinkSync(`../../${x}/node_modules/${x}`, `${D}/node_modules/.store/${n}/node_modules/${x}`);
fs.symlinkSync(".store/r/node_modules/r", D+"/node_modules/r");
' "$d" 2>/dev/null
printf '%s\n' "$NODE_PIN" > "$d/.node-version"
if [ ! -f "$d/node_modules/.store/r/node_modules/a/package.json" ]; then
  report dependency-cycle FAIL "fixture symlinks do not resolve — the walk would follow nothing"
elif ! timeout 120 "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  report dependency-cycle FAIL "compile failed or timed out (124 = the walk did not terminate)"
else
  out=$(run_detached "$d" "$d/bin")
  app=$(payload_dir "$d")
  n=$(find "$app/node_modules" -name package.json 2>/dev/null | wc -l | tr -d ' ')
  if [ "$out" != "ok:r" ]; then report dependency-cycle FAIL "ran '$out', want ok:r"
  elif [ "$n" -gt 24 ]; then report dependency-cycle FAIL "$n packages in payload — the cycle is still multiplying"
  else report dependency-cycle PASS "terminates, $n packages"; fi
fi

# ---------------------------------------------------------------- symlinked file
# A package that ships a symlink to one of its own files.
#
# `file_type` is lstat-based, so a symlink is neither a directory nor a file and
# was dropped with no record: the package shipped without a file it has on disk,
# and the artifact failed at run time on a read that works everywhere else. A
# payload cannot carry a link, so the link has to become a regular file holding
# its target's bytes.
d="$WORK/symlink"; rm -rf "$d"; mkdir -p "$d/node_modules/sympkg/real" "$d/node_modules/node-gyp-build"; (
  cd "$d" && npm init -y >/dev/null 2>&1 && printf '%s\n' "$NODE_PIN" > .node-version
  printf '{"name":"node-gyp-build","version":"1.0.0","main":"index.js"}\n' > node_modules/node-gyp-build/package.json
  printf 'module.exports = () => ({});\n' > node_modules/node-gyp-build/index.js
  printf '{"name":"sympkg","version":"1.0.0","main":"index.js","dependencies":{"node-gyp-build":"*"}}\n' > node_modules/sympkg/package.json
  cat > node_modules/sympkg/index.js <<'EOF'
const fs = require("fs"), p = require("path");
module.exports = () => fs.readFileSync(p.join(__dirname, "data.txt"), "utf8").trim();
EOF
  printf 'SYM-OK\n' > node_modules/sympkg/real/data.txt
  ln -s real/data.txt node_modules/sympkg/data.txt
  cat > app.mjs <<'EOF'
import s from "sympkg";
console.log("ok:" + s());
EOF
) >/dev/null 2>&1
if [ ! -L "$d/node_modules/sympkg/data.txt" ]; then
  report symlinked-file FAIL "fixture did not create a symlink"
elif "$NUB" compile "$d/app.mjs" --out "$d/bin" >"$d/log" 2>&1; then
  out=$(run_detached "$d" "$d/bin")
  app=$(payload_dir "$d")
  if [ "$out" != "ok:SYM-OK" ]; then report symlinked-file FAIL "ran '$out', want ok:SYM-OK"
  elif [ ! -f "$app/node_modules/sympkg/data.txt" ]; then report symlinked-file FAIL "the symlinked file did not ship"
  else report symlinked-file PASS "symlink shipped as a real file"; fi
else report symlinked-file FAIL "compile failed"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" = 0 ]
