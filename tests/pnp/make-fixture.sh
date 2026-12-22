#!/bin/bash
# Build a reproducible Yarn 4 Plug'n'Play fixture for exercising nub's PnP support.
#
# Why a real install (not a hand-rolled .pnp.cjs): PnP's behavior — the
# `_resolveFilename` patch, the `pnpapi` builtin, zip-stored packages, the
# conditions-rejection quirk, the ESM format-detection corner — only reproduces
# against a genuine `yarn install`. The whole point of this fixture is to test
# against the real thing. See wiki/research/pnp-preload-feasibility.md.
#
# The fixture deliberately spans the three dependency shapes that resolve through
# different Node code paths, because they fail independently:
#   - lodash  — CJS package, `require()`d AND `import`ed (CJS-from-ESM path)
#   - chalk@5 — pure ESM package (`"type":"module"`), zip-stored: the case that
#               needs the resolve hook to emit an explicit `format` or Node ≤20.11
#               mis-detects it as CJS → ERR_REQUIRE_ESM
#   - cowsay  — CJS package shipping a bin, zip-stored: exercises `nubx`
#
# Usage: tests/pnp/make-fixture.sh [dest-dir]   (default: /tmp/nub-pnp-fixture)
set -euo pipefail

# shellcheck source=../lib/host-guard.sh
. "$(cd "$(dirname "$0")" && pwd)/../lib/host-guard.sh"
require_disposable_host "the PnP fixture installs lodash, chalk and cowsay from the registry with Yarn 4"
# Corepack, Yarn's global cache and anything an install script writes per user
# land in a scratch HOME. A fixed path, not a fresh one: the fixture's .pnp.cjs
# points into that global cache, and a later run reuses the fixture.
sandbox_user_env "${TMPDIR:-/tmp}/nub-pnp-fixture-env"

DEST="${1:-/tmp/nub-pnp-fixture}"

if ! command -v corepack >/dev/null 2>&1; then
  echo "error: corepack not found (needed to run Yarn 4). Install Node 18.19+." >&2
  exit 1
fi

rm -rf "$DEST"
mkdir -p "$DEST"
cd "$DEST"

# Pin Yarn 4 (berry) via corepack and force PnP linking. Every call below goes
# through `corepack yarn`, so no `corepack enable` writes shims beside node.
cat > package.json <<'JSON'
{
  "name": "nub-pnp-fixture",
  "packageManager": "yarn@4.9.1",
  "scripts": { "start": "node script-runner.cjs" }
}
JSON
cat > .yarnrc.yml <<'YML'
nodeLinker: pnp
enableGlobalCache: true
YML

# A local DUAL package (distinct `import` vs `require` builds) — guards the
# condition-correctness bug where `import` of a dual package wrongly resolved to its
# CJS build. Added as a PnP `portal:` dependency.
mkdir -p dual-pkg
cat > dual-pkg/package.json <<'JSON'
{ "name": "dual-pkg", "version": "1.0.0", "type": "commonjs",
  "exports": { ".": { "import": "./esm.mjs", "require": "./cjs.cjs" } } }
JSON
echo 'export const flavor = "ESM-build";' > dual-pkg/esm.mjs
echo 'module.exports = { flavor: "CJS-build" };' > dual-pkg/cjs.cjs

corepack yarn add lodash chalk@5 cowsay >/dev/null 2>&1
corepack yarn add dual-pkg@portal:./dual-pkg >/dev/null 2>&1

# A `file:` package, which Yarn stores as a zip, whose entry imports a sibling with
# and without a query (two modules, as in Yarn's own loader) and a missing one.
mkdir -p sfx-zip-src
echo '{ "name": "sfx-zip", "version": "1.0.0", "type": "module", "exports": "./index.js" }' > sfx-zip-src/package.json
echo 'globalThis.sfxZip = (globalThis.sfxZip ?? 0) + 1;' > sfx-zip-src/leaf.mjs
cat > sfx-zip-src/index.js <<'JS'
await import("./leaf.mjs");
await import("./leaf.mjs?rev=1");
const absent = await import("./absent.mjs?rev=1").then(() => "loaded", (e) => e.code);
export const line = `${globalThis.sfxZip} ${absent}`;
export const load = (path) => import(path);
JS
corepack yarn add sfx-zip@file:./sfx-zip-src >/dev/null 2>&1

# Test entries, one per resolution shape.
cat > cjs-test.cjs <<'JS'
const _ = require("lodash");
console.log("CJS-OK", _.capitalize("pnp works"));
JS
cat > esm-test.mjs <<'JS'
import _ from "lodash"; // CJS dep imported from ESM (CJS-from-ESM path)
console.log("ESM-OK", _.capitalize("pnp works"));
JS
cat > esm-pure.mjs <<'JS'
import chalk from "chalk"; // pure-ESM dep, zip-stored
console.log("PURE-ESM-OK", typeof chalk.green);
JS
cat > ts-test.ts <<'TS'
import _ from "lodash"; // TS entry (nub transpiles) importing a PnP dep
const msg: string = _.capitalize("ts pnp works");
console.log("TS-OK", msg);
TS
cat > dual-esm.mjs <<'JS'
import { flavor } from "dual-pkg"; // dual package: `import` must pick the ESM build
console.log("DUAL-IMPORT", flavor);
JS
cat > dual-cjs.cjs <<'JS'
console.log("DUAL-REQUIRE", require("dual-pkg").flavor); // must pick the CJS build
JS
cat > script-runner.cjs <<'JS'
const _ = require("lodash");
console.log("SCRIPT-OK", _.kebabCase("Pnp Script Runner"));
JS
# An import's `?` starts a URL query, so this loads query-x.mjs, as on Yarn's own
# ESM loader, and never the path the query spells.
echo 'export const flavor = "QUERY-x";' > query-x.mjs
echo 'exports.flavor = "QUERY-y";' > query-y.cjs
cat > query.mts <<'TS'
import { flavor } from "./query-x.mjs?a=b/../query-y.cjs";
console.log("QUERY", flavor);
TS
# A path with a `?` or `#` is Node's to resolve under PnP too. Each script below
# prints one line that must match what plain Node prints for it.
cat > sfx-zip.mjs <<'JS'
const m = await import("sfx-zip").catch((e) => ({ line: e.code }));
console.log("SFX-ZIP", m.line);
JS
echo 'globalThis.sfxAbs = (globalThis.sfxAbs ?? 0) + 1;' > sfx-abs.mjs
ln -s sfx-abs.mjs sfx-abs-link.mjs
mkdir -p sfx-maindir
echo '{ "main": "index.js" }' > sfx-maindir/package.json
echo 'export {};' > sfx-maindir/index.js
cat > sfx-zip-abs.mjs <<'JS'
// Run with --preserve-symlinks. The zip's `load` imports an absolute project path,
// which is Node's to resolve although the importer is in the zip.
const { load } = await import("sfx-zip");
const code = (p) => p.then(() => "loaded", (e) => e.code);
await load(process.cwd() + "/sfx-abs.mjs?cache=1");
await load(process.cwd() + "/sfx-abs-link.mjs?cache=1");
console.log("SFX-ZIP-ABS", globalThis.sfxAbs, await code(load(process.cwd() + "/sfx-maindir?cache=1")));
JS
echo 'export const named = "N";' > sfx-leaf.js
cat > sfx-untyped.mjs <<'JS'
// An untyped package's `.js` keeps Node's syntax detection, with a query or without.
const named = (p) => p.then((m) => m.named, (e) => e.name);
console.log("SFX-UNTYPED", await named(import("./sfx-leaf.js?rev=1")), await named(import("./sfx-leaf.js")));
JS
echo 'import { named } from "./sfx-leaf.js"; console.log("SFX-STATIC", named);' > sfx-static-inner.mjs
cat > sfx-static.mjs <<'JS'
// The same for a static import, which links against the file's named exports.
await import("./sfx-static-inner.mjs").catch((e) => console.log("SFX-STATIC", e.name));
JS
echo 'module.exports = "cjs-extension";' > sfx-absent.mjs.js
mkdir -p sfx-dir
echo 'module.exports = "dir-index";' > sfx-dir/index.js
cat > sfx-esm-rules.mjs <<'JS'
// No CommonJS extension or directory-index lookup for an import.
const code = (p) => p.then(() => "loaded", (e) => e.code);
console.log("SFX-ESM-RULES", await code(import("./sfx-absent.mjs?rev=1")), await code(import("./sfx-dir?rev=1")));
JS
echo 'globalThis.sfxCount = (globalThis.sfxCount ?? 0) + 1;' > sfx-count.mjs
cat > sfx-once.mjs <<'JS'
// An empty `?` or `#` names the same module.
await Promise.all([import("./sfx-count.mjs"), import("./sfx-count.mjs?"), import("./sfx-count.mjs#")]);
console.log("SFX-ONCE", globalThis.sfxCount);
JS
echo 'globalThis.sfxLinks = (globalThis.sfxLinks ?? 0) + 1;' > sfx-target.mjs
ln -s sfx-target.mjs sfx-alias.mjs
cat > sfx-links.mjs <<'JS'
// Run with --preserve-symlinks: the link and its target are two modules.
await import("./sfx-target.mjs?rev=1");
await import("./sfx-alias.mjs?rev=1");
console.log("SFX-LINKS", globalThis.sfxLinks);
JS
# A `"module": "commonjs"` TypeScript entry, for the standalone loader.
mkdir -p cjs-ts
echo '{ "compilerOptions": { "module": "commonjs" } }' > cjs-ts/tsconfig.json
cat > cjs-ts/entry.ts <<'TS'
export {};
console.log("STANDALONE-CJS", typeof require);
TS
# chalk 5 is an ES module in a zip whose own imports use `#imports`.
cat > cjs-ts/zip-dynamic.ts <<'TS'
export {};
import("chalk").then((m: any) => console.log("ZIP-DYNAMIC", typeof m.default), (e: any) => console.log("ZIP-DYNAMIC", e.code));
TS
cat > cjs-ts/zip-static.ts <<'TS'
import chalk from "chalk";
console.log("ZIP-STATIC", typeof chalk);
TS
cat > zip-twice.mjs <<'JS'
// The same zip module by its path with a query, then by its name.
import { createRequire } from "node:module";
const code = (p) => p.then(() => "ok", (e) => e.code);
const file = createRequire(import.meta.url).resolve("chalk");
console.log("ZIP-TWICE", await code(import(`${file}?t=1`)), await code(import("chalk")));
JS

echo "PnP fixture ready at $DEST (yarn $(corepack yarn --version), .pnp.cjs $( [ -f .pnp.cjs ] && echo present || echo MISSING ))"
