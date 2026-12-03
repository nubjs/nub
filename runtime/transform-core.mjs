// Nub transform core — the single source of truth shared by both hook tiers.
//
// runtime/preload.cjs (fast path, Node 22.15+, sync `module.registerHooks`) and
// the compat-tier loader worker (Node 18.19–22.14, async `module.register` →
// runtime/preload-async-hooks.mjs) both import every resolution + transpile
// primitive from here. The tier files own only the parts that genuinely differ:
// hook registration (sync vs async signatures), polyfill preloading, the
// Temporal lazy global, watch-mode IPC, and the compat-tier CJS `require()`
// shim. EVERYTHING about how a file is resolved and transpiled — extension
// probing, the `.js`→`.ts` swap, tsconfig `paths`, module-format detection,
// transform options (including `target: 'es2022'` `using`-lowering), the
// Stage-3 decorator guard, the on-disk cache, data-format imports, package
// clobbering — lives here, so the two tiers can never drift. (They used to:
// separate copies diverged on probe order, `target` lowering, the decorator
// guard, module-format detection, the Temporal clobber's named exports, and the
// reserved-export filter — every one a real compat bug. This module is the fix.)
//
// Side effects are confined to: loading the N-API addon (data parsers + the
// in-process TS/JSX transpiler), and reading/writing the transpile cache. There is
// no top-level hook registration here — importing this module never augments the
// realm; the tier files do that.

// EVERY node: builtin this module needs is pulled in via CJS `require()` / `process
// .getBuiltinModule` (below), NOT via static ESM `import`. This is load-bearing for
// loader compatibility (R11): nub loads transform-core through `require(esm)`, and
// Node's `require(esm)` instantiates the module by walking its STATIC IMPORT graph
// through whatever ESM loader hooks are registered — including the USER's
// `--loader`/`register()` chain. Static `import get-tsconfig`/`./version.mjs`/`node:*`
// here therefore once leaked nub's entire internal graph (transform-core,
// version.mjs, get-tsconfig, their transitive node_modules deps, and the node:
// builtins) THROUGH the user's resolve/load hooks, which observed and corrupted it
// (a user load hook returning `source: 1` for version.mjs, a strict loader throwing
// on a bare specifier — see test-esm-loader-chaining, -example-loader,
// -preserve-symlinks-not-found, test-shadow-realm-custom-loaders). Verified: a CJS
// `require()` of a builtin does NOT route through the ESM loader chain, so loading
// off it bypasses the user chain entirely. As of this migration the point is
// stronger: transform-core `require()`s ZERO npm packages — the transpiler, TS/JSX
// detection, tsconfig discovery/parse, the additive TS-resolver, AND the transpile
// cache are ALL native calls into nub's own N-API addon (loaded by absolute `.node`
// path, off the loader chain), and the version.mjs text read is gone (the cache
// version is baked into the addon). So the worst historical leaks — oxc-transform's
// and then get-tsconfig's graphs pulled through the user chain — are gone by
// construction; only node: builtins remain, fetched off the chain. `process
// .getBuiltinModule` fetches node: builtins synchronously off the loader chain;
// `createRequire(import.meta.url)` resolves the (now CommonJS-only) vendored
// polyfills + the `@oxc-project/runtime` helpers from nub's distribution.
// This file keeps its `export`s (it stays an ES module) but has ZERO static
// imports — INCLUDING zero static `import` of any `node:` builtin — so `require(esm)`
// of transform-core finds no dependency graph to route through the user loader.
// This is load-bearing, not cosmetic: transform-core previously carried a static
// `import { createRequire } from "node:module"`. That import sat in transform-core's
// static graph, so when nub's fast-tier preload.cjs does `require("./transform-core
// .mjs")` (a `require(esm)`), Node instantiated transform-core by walking its static
// import graph THROUGH the user's pre-registered `--experimental-loader` /
// `module.register` chain — and a user resolve hook that rejects or rewrites
// `node:module` (e.g. the example-loader that throws on any non-`./`/`../`/URL
// specifier) then exploded nub's own load, while resolve-count loaders saw a phantom
// `node:module` hit. (Observed against es-module/test-esm-example-loader,
// -loader-chaining, -initialization, -preserve-symlinks-not-found, and
// parallel/test-shadow-realm-custom-loaders.) The earlier comment here claimed the
// `node:module` import was "never routed through a user loader hook" — that was
// FALSE for the fast-tier `require(esm)` path, and is the bug this rewrite fixes.
//
// `process.getBuiltinModule` (Node 22.3 / backported to 20.16 / 18.20.4) fetches a
// node: builtin synchronously OFF the loader chain, with no static import — so on
// the fast tier (22.15+, the only tier that loads transform-core via `require(esm)`,
// and where getBuiltinModule ALWAYS exists) there is nothing in the graph for a user
// loader to observe. On the narrow FLOOR below 22.3/20.16/18.20.4 (18.19.x,
// 20.11–20.15, 22.0–22.2) it's `undefined`; there, transform-core is loaded ONLY via
// static ESM `import` from the compat-tier entries (preload.mjs main thread /
// preload-async-hooks.mjs loader worker), both OFF any user loader chain — so the
// floor's `node:module` access cannot leak.
//
// BRAND BOUNDARY — the floor's `createRequire` is THREADED IN THROUGH MODULE SCOPE,
// not parked on `globalThis`. floor-builtin.mjs holds the lone static `import {
// createRequire } from "node:module"` and pushes the value in here via the
// `setBootstrapCreateRequire` setter below; nothing is ever written to the user's
// global object (a `globalThis.__nub*` sentinel is the same brand leak as a NUB_*
// env var — enumerable in user code AND worker realms — so it is forbidden). The
// floor's `node:module` import lives only in floor-builtin.mjs, which the fast tier
// never loads, so it never enters the fast-tier `require(esm)` graph.
//
// On the floor the threaded value isn't available at this module's top-level eval:
// the compat entry imports floor-builtin AHEAD of transform-core, but ES modules
// evaluate the importEE before the importer's body, so floor-builtin's setter call
// (made during ITS evaluation) lands AFTER transform-core's body has run. So on the
// floor every builtin is acquired LAZILY, on first hook use — by which point the
// setter has run. On the fast tier getBuiltinModule is present, so the builtins are
// acquired eagerly here at module eval (no setter, no floor path involved).
let _bootstrapCreateRequire = null;
// Called by floor-builtin.mjs (imported first by the compat entries) to hand in the
// floor's `createRequire` without any globalThis surface. NEVER called on the fast
// tier (getBuiltinModule covers it). The compat entries import floor-builtin ahead of
// transform-core, so by the time this fires transform-core's body has already
// evaluated (importEE before importer) — which is exactly why this setter also runs
// __ensureBuiltins() right now: it lands DURING floor-builtin's evaluation, before the
// entry's body and long before any hook fires, so every builtin binding is ready
// without ever consulting globalThis.
export function setBootstrapCreateRequire(fn) {
  _bootstrapCreateRequire = fn;
  __ensureBuiltins();
}

// node: builtins (lazy on the floor, eager on the fast tier — see above). On the
// floor `_bootstrapCreateRequire` is read at FETCH time (inside the thunk), never at
// definition time, so floor-builtin's setter has run before the first fetch fires.
function __getBuiltin(id) {
  if (typeof process.getBuiltinModule === "function") return process.getBuiltinModule(id);
  return _bootstrapCreateRequire(import.meta.url)(id);
}

// Builtin bindings + the native addon, populated by __ensureBuiltins(). They stay
// `let` (not `const`) because on the floor they are filled on first hook use rather
// than at module eval — see the lazy-vs-eager note above.
let createRequire, __require, module, readFileSync, writeFileSync, mkdirSync, statSync, realpathSync;
let fileURLToPath, pathToFileURL, join, dirname, isAbsolute, pathRelative, pathSep;
// Nub's N-API addon — the in-process TS/JSX transpiler (`transform`,
// `transformCached`, `detectModuleInfo`), the tsconfig reader + additive
// TS-resolver (`loadTsconfig`, `resolveTs`), AND the data-format parsers
// (`yamlToJs`/`tomlToJs`/`json5ToJs`/`jsoncToJs`), all native. Loaded once
// per module instance (= once per thread: the main thread and the loader worker
// each import this module separately). It is a `.node` binary resolved by absolute
// path off this file's dir, so it never touches the ESM loader chain — the
// historical require(esm)-of-an-ESM-npm-package leak (oxc-transform, and before
// this migration get-tsconfig) is gone: transpilation, tsconfig discovery, the
// additive resolution, and the transpile cache are synchronous native calls, no JS
// package, no static-import graph to route. nub now loads ZERO npm packages
// internally, so the user ESM loader chain can never observe a nub dependency.
let nubNative = null;

// Idempotent. Acquires the node: builtins + the native addon. Runs eagerly at module
// eval on the fast tier (getBuiltinModule present); on the floor it is invoked at the
// top of each exported entry point that needs them, where the threaded createRequire
// is ready.
let __builtinsReady = false;
function __ensureBuiltins() {
  if (__builtinsReady) return;
  __builtinsReady = true;
  ({ createRequire } = __getBuiltin("node:module"));
  __require = createRequire(import.meta.url);
  module = __getBuiltin("node:module");
  ({ readFileSync, writeFileSync, mkdirSync, statSync, realpathSync } = __getBuiltin("node:fs"));
  ({ fileURLToPath, pathToFileURL } = __getBuiltin("node:url"));
  ({ join, dirname, isAbsolute, relative: pathRelative, sep: pathSep } = __getBuiltin("node:path"));
  for (const rel of ["./addons/nub-native.node", "../runtime/addons/nub-native.node"]) {
    try { nubNative = __require(fileURLToPath(new URL(rel, import.meta.url))); break; } catch {}
  }
  // Standalone-loader distribution (`node --import <pkg>`): the addon rides a
  // per-platform npm package rather than a sibling addons/ dir; the loader entry
  // resolves it and hands the absolute path over via internal env plumbing
  // (loader-platform.cjs ensureAddonEnv). LAST in probe order, deliberately: a
  // nub-CLI process nested under the standalone loader inherits the env var, and
  // probing it first would load the outer loader's (possibly differently-
  // versioned) addon over the CLI's own bundled one.
  if (!nubNative && process.env.__NUB_ADDON_PATH) {
    try { nubNative = __require(process.env.__NUB_ADDON_PATH); } catch {}
  }
}
// Fast tier: getBuiltinModule is present, so acquire everything now (preserves the
// original eager-at-eval behavior). The floor defers to first-use — see above.
if (typeof process.getBuiltinModule === "function") __ensureBuiltins();

// The resolved `nub.jsonc` snapshot. The Rust frontend resolves it once, after
// the final cwd is known, and transports it unchanged through nested shim
// launches, so every process in a run transpiles against the same config. This
// is internal process plumbing, not a user-facing environment knob.
let runtimeConfig = {};
try { runtimeConfig = JSON.parse(process.env.__NUB_RUNTIME_CONFIG || "{}"); } catch {}
const RUNTIME_LOADER = runtimeConfig.loader || {};
// tsconfig `contentMappers` extensions and what became of each package's register.
const MAPPED_EXTENSIONS = runtimeConfig.contentMappers?.extensions || [];
const RUNTIME_TSCONFIG = runtimeConfig.tsconfig || undefined;
// Transform-only TypeScript options may live directly in `nub.jsonc`. They
// override the selected/nearest tsconfig because the project runtime config is
// the more specific source for what Nub executes; `baseUrl`/`paths` stay in the
// tsconfig reader, where editors and the resolver share them.
const RUNTIME_COMPILER_OPTIONS = {};
for (const key of [
  "jsx",
  "jsxFactory",
  "jsxFragmentFactory",
  "jsxImportSource",
  "experimentalDecorators",
  "emitDecoratorMetadata",
]) {
  if (runtimeConfig[key] !== null && runtimeConfig[key] !== undefined) {
    RUNTIME_COMPILER_OPTIONS[key] = runtimeConfig[key];
  }
}

// NOTE: the transpile-cache version component is no longer read here. nub's
// version is baked into the native addon at compile time (`env!("CARGO_PKG_VERSION")`
// in nub-native's cache.rs), which `make version` keeps in lockstep with
// runtime/version.mjs and Cargo.toml — so the cache key's version component lives
// natively now, and this file no longer needs to read version.mjs.

// ── Constants ───────────────────────────────────────────────────────
// TS/JSX exts ALWAYS transform (type-stripping is required), so they live in
// TRANSPILE_EXTS — the set every dispatch site checks to route a file to
// loadTranspile. Plain JS (.js/.mjs/.cjs) is DELIBERATELY NOT here: a plain-JS file
// is transpiled ONLY when it carries transformable syntax (`using`/`await using`,
// `v`-flag RegExp, decorators), and a no-op plain-JS file must take Node's OWN load
// path BYTE-FOR-BYTE — putting it in TRANSPILE_EXTS would route every `.js`/`.cjs`
// through nub's hook and change native CJS/ESM behavior (the `commonjs-sync` relabel,
// require.cache, the require-of-ESM-syntax-.cjs error). So plain JS is handled by a
// SEPARATE narrow path (`maybeTranspilePlainJs`) that fires only for transformable
// files and is a no-op (returns null) otherwise — see PLAIN_JS_EXTS below.
export const TRANSPILE_EXTS = new Set([".ts", ".tsx", ".mts", ".cts", ".jsx"]);
// Project-source plain JS. Routed to the transpiler ONLY when transformable (the
// `maybeTranspilePlainJs` gate); a no-op plain-JS file falls through to Node's
// native loader untouched, byte-identical. node_modules is excluded at the gate.
export const PLAIN_JS_EXTS = new Set([".js", ".mjs", ".cjs"]);
// A bare `commonjs`/`module` format on a file nub would transpile can only have
// been assigned by a hook layered ABOVE nub's. Node's resolver labels a `.ts` file
// `commonjs-typescript`/`module-typescript` (or `typescript` when the package has
// no `type`) and leaves `.jsx` unlabelled, and nub's own resolve returns no format;
// the bare form is what tsx's resolve hook writes (getFormatFromFileUrl), and its
// load hook then expects the RAW source back from `nextLoad` so it can run its own
// module-format transform — a mixed `import` + `require` file becomes CJS there,
// where nub's syntax detection would make it ESM and `require` undefined. Both
// tiers step aside on this signal, the fast tier only once the user registration
// is known to carry a load hook (preload-common.cjs). Plain JS is excluded: Node
// assigns those the bare form itself.
export function outerHookOwnsFormat(format, ext) {
  return (format === "commonjs" || format === "module") && TRANSPILE_EXTS.has(ext) && !PLAIN_JS_EXTS.has(ext);
}
// The data loaders nub SHIPS — a runtime feature, not a project setting, so they stay
// in force inside node_modules too (see dataExtsFor).
const BUILTIN_DATA_EXTS = { ".jsonc": "jsonc", ".json5": "json5", ".toml": "toml", ".yaml": "yaml", ".yml": "yaml", ".txt": "txt" };
// The built-ins with this project's `loader` config layered on top: an extension
// pointed at a TS/JSX dialect moves to TRANSPILE_EXTS, anything else becomes (or
// overrides) a data loader.
const PROJECT_DATA_EXTS = { ...BUILTIN_DATA_EXTS };
for (const [ext, loader] of Object.entries(RUNTIME_LOADER)) {
  if (loader === "ts" || loader === "tsx" || loader === "jsx") {
    delete PROJECT_DATA_EXTS[ext];
    TRANSPILE_EXTS.add(ext);
  } else {
    TRANSPILE_EXTS.delete(ext);
    PROJECT_DATA_EXTS[ext] = loader === "text" ? "txt" : loader;
  }
}

// Node's "Unknown file extension" says nothing about why a file the type checker
// accepted will not load. `tsc` is satisfied by a mapper alone and never emits for
// these files, so the gap only shows at runtime: name it. Longest suffix wins, as
// TypeScript routes. Both `message` and `stack` change because an uncaught error
// prints the stack, which captured the message when it was created.
export function explainMappedExtension(err, url) {
  if (err?.code !== "ERR_UNKNOWN_FILE_EXTENSION" || typeof url !== "string") return;
  let entry;
  for (const candidate of MAPPED_EXTENSIONS) {
    if (url.endsWith(candidate.extension) && !(entry?.extension.length >= candidate.extension.length)) {
      entry = candidate;
    }
  }
  if (!entry) return;
  const why = {
    registered: `whose "./register" did not load it on Node ${process.version}`,
    missing: `which is not installed`,
    pnp: `which Nub does not discover under Yarn Plug'n'Play; add "${entry.package}/register" to \`preload\` in nub.jsonc`,
  }[entry.reason] ?? `which has no "./register" export to load it at runtime`;
  const message = `${err.message}\n"${entry.extension}" is mapped in ${entry.tsconfig} by "${entry.package}", ${why}.`;
  if (typeof err.stack === "string") err.stack = err.stack.replace(err.message, () => message);
  err.message = message;
}

// Which data-loader map governs `url`. A project's `loader` config must not reach code
// the project didn't write — `{".json": "text"}` would otherwise turn every dependency's
// JSON import into a string, and pointing a built-in extension at a transpile loader
// would DELETE a loader a dependency relies on. Same project/dependency boundary the
// TRANSPILE_EXTS and PLAIN_JS_EXTS dispatches draw with `!isNodeModules`, but as a map
// SWAP rather than a bail: the built-in half must keep serving deps. Both the dispatch
// sites and loadData() route through here, so "does this load?" and "as what?" can
// never disagree.
export function dataExtsFor(url) {
  return isNodeModules(url) ? BUILTIN_DATA_EXTS : PROJECT_DATA_EXTS;
}

// Packages resolved from Nub's distribution, not the user's.
export const VENDORED_PACKAGES = new Set(["@oxc-project/runtime"]);

// The name CommonJS output `require()`s Nub's transpile helpers by, in place of
// `@oxc-project/runtime`, so the resolvers can tell the emit's request from a
// project's own `require()` of that package, which keeps its installed copy as on
// plain Node. Nothing publishes it; only resolveSpec and resolveCjsPath answer it.
export const HELPERS_SPECIFIER = "@nubjs/oxc-runtime";

// Package clobbering: specifiers that resolve to the native global instead of the
// userland package. Each package's exports, in the order they are read: reading
// globalThis.Temporal triggers the lazy getter the tier file installs, which loads
// the polyfill by resolved path — that load is what installs
// Date.prototype.toTemporalInstant, so Temporal MUST be read first.
// @js-temporal/polyfill exports { Temporal, Intl, toTemporalInstant }; mirror all
// three so `import { Temporal, Intl, toTemporalInstant } from ...` binds.
//
// One table serves both module systems, so a static import compiled to CommonJS
// (`require()` replaced by `clobberCommonJs`) and an `import` of the same package
// get the same object.
const CLOBBERS = [
  ["@js-temporal/polyfill", [
    ["Temporal", "globalThis.Temporal"],
    ["default", "globalThis.Temporal"],
    ["Intl", "globalThis.Intl"],
    ["toTemporalInstant", "Date.prototype.toTemporalInstant"],
  ]],
  ["urlpattern-polyfill", [["URLPattern", "globalThis.URLPattern"]]],
  ["abort-controller", [
    ["AbortController", "globalThis.AbortController"],
    ["AbortSignal", "globalThis.AbortSignal"],
    ["default", "globalThis.AbortController"],
  ]],
];

// The ES module source each clobbered package resolves to.
export const CLOBBER_MAP = new Map(CLOBBERS.map(([pkg, exports]) => [pkg, () =>
  exports.map(([name, value], i) => `const c${i} = ${value}; export { c${i} as ${JSON.stringify(name)} };`).join(" ")]));

// The same packages for the CommonJS emit: what a `require()` of each becomes, an
// object shaped like the namespace above that `__importDefault` and `__importStar`
// pass through untouched. Read from CLOBBER_MAP's keys, so the standalone runner's
// `CLOBBER_MAP.clear()` turns these off too.
function clobberCommonJs() {
  const out = [];
  for (const [pkg, exports] of CLOBBERS) {
    if (!CLOBBER_MAP.has(pkg)) continue;
    const props = exports.map(([name, value]) => `${JSON.stringify(name)}: ${value}`);
    out.push({ specifier: pkg, expression: `{ __esModule: true, ${props.join(", ")} }` });
  }
  return out;
}

// ── Watch-mode hooks (injected by the main-thread tier) ─────────────
// `nub watch` needs config files (tsconfig.json, package.json) and `.env*` —
// which are not in any import graph — surfaced to Node's FilesWatcher. The main
// thread (preload.mjs) injects reporters; the loader worker injects nothing
// (watch IPC is main-thread only), so these default to no-ops.
let _reportDep = null;
let _reportEnvDir = null;
export function setWatchHooks({ reportDep, reportEnvDir } = {}) {
  if (reportDep) _reportDep = reportDep;
  if (reportEnvDir) _reportEnvDir = reportEnvDir;
}

// ── tsconfig + package-type caches ──────────────────────────────────
// tsconfig discovery / parse / `extends` resolution + the `paths` matcher all
// happen natively (nub-native `loadTsconfig`, the get-tsconfig@4.14.0 port). This
// JS wrapper exists only to (a) memoize per importer-dir — native ALSO memoizes,
// but a JS-side Map skips the napi boundary on a hit and lets watch-mode report
// the dep exactly once per dir — and (b) surface the resolved tsconfig path to the
// watch FilesWatcher. The returned shape exposes the transform-relevant
// `compilerOptions` slice and the `tsconfigHash` cache-key component; the `paths`
// matcher lives entirely in native (`resolveTs` runs it), so there is no JS matcher.
const tsconfigCache = new Map();
export function getTsconfigForDir(dir) {
  if (tsconfigCache.has(dir)) return tsconfigCache.get(dir);
  // { path, compilerOptions, tsconfigHash, customConditions, diagnostics }
  const result = nubNative
    ? nubNative.loadTsconfig(dir, RUNTIME_TSCONFIG)
    : { path: null, compilerOptions: null, tsconfigHash: "" };
  const compilerOptions = Object.keys(RUNTIME_COMPILER_OPTIONS).length > 0
    ? { ...(result.compilerOptions || {}), ...RUNTIME_COMPILER_OPTIONS }
    : result.compilerOptions;
  const resolved = { ...result, compilerOptions };
  tsconfigCache.set(dir, resolved);
  if (resolved.path) _reportDep?.(resolved.path);
  return resolved;
}

// The NEAREST package.json's `type` decides the format of ambiguous extensions
// (.ts/.tsx/.jsx, like Node's .js). The nearest one wins even when its `type`
// is absent — Node does not skip a typeless package.json to find a typed
// ancestor — so we stop at the first package.json found. Returns "module",
// "commonjs", or undefined.
const packageTypeCache = new Map();
export function getPackageType(dir) {
  if (packageTypeCache.has(dir)) return packageTypeCache.get(dir);
  let type;
  let current = dir;
  for (;;) {
    const pkgPath = join(current, "package.json");
    if (fileExists(pkgPath)) {
      // Keep the runtime package-type read aligned with the Rust tsconfig reader:
      // Windows editors and PowerShell may prefix valid JSON with one UTF-8 BOM.
      try { type = JSON.parse(readFileSync(pkgPath, "utf8").replace(/^\uFEFF/, "")).type; } catch {}
      // Watch this package.json (a `type`/script edit should restart) and the
      // `.env*` files alongside it (the package root is where they live).
      _reportDep?.(pkgPath);
      _reportEnvDir?.(current);
      break;
    }
    const parent = dirname(current);
    if (parent === current) break;
    current = parent;
  }
  packageTypeCache.set(dir, type);
  return type;
}

// ── Filesystem helpers ──────────────────────────────────────────────
// Is this a URL whose bytes nub may read off disk? Every branch of either load
// hook that claims a module ends in `fileURLToPath` + `readFileSync`, so `file:`
// is the whole answer. A load hook sees whatever scheme resolution produced:
// `node:`, `data:`, and — because a user `module.register` loader may serve any
// protocol it likes — `custom://x.js`, `byop://1/index.mjs`, an http-loader's
// `https://…/x.js`. None of those are nub's to claim.
export function isFileUrl(url) {
  return typeof url === "string" && url.startsWith("file:");
}

export function extname(url) {
  // Report an extension ONLY for a `file:` URL: the extension is what dispatches
  // both load hooks into their transpile/data branches, and a non-`file:` URL that
  // merely ENDS in something extension-shaped used to enter them anyway, where the
  // unguarded `fileURLToPath` threw ERR_INVALID_URL_SCHEME — masking Node's own
  // ERR_UNSUPPORTED_ESM_URL_SCHEME and killing every custom-protocol ESM loader
  // that plain Node runs fine. `data:` was the first face of this (its payload is
  // INLINE, so a trailing `//x.ts` comment or a sourceMappingURL reads as an
  // extension); testing for `file:` positively covers it and every other scheme at
  // once, and — unlike a "does this look like a scheme" test — cannot mistake a
  // Windows drive letter for one.
  if (!isFileUrl(url)) return "";
  // A literal `?` or `#` in a file URL starts the query or fragment: the path
  // spells them `%3F` and `%23`.
  const cut = url.search(/[?#]/);
  const path = cut < 0 ? url : url.slice(0, cut);
  const dot = path.lastIndexOf(".");
  return dot === -1 ? "" : path.slice(dot);
}

export function isNodeModules(url) {
  return url.includes("/node_modules/") || url.includes("\\node_modules\\");
}

// "Is this really a dependency?" — the ONE definition every gate that decides how a
// file LOADS uses, so the resolve step and each load step cannot disagree about the
// same file. (Watch-mode config reporting still uses the plain check: it asks which
// files to watch, not how they load.)
//
// A `/node_modules/` segment normally settles it: Node realpaths a resolved module,
// so the path we are handed IS the real one. Under `--preserve-symlinks` it does not
// — a workspace package symlinked into node_modules keeps that segment while its
// files genuinely live in the project, and calling it a dependency would refuse the
// TypeScript that is its build output. The stat therefore happens only under the
// flag, and only for paths that already look like a dependency; the default path
// stays the pure substring test it always was.
export function isDependency(url) {
  if (!isNodeModules(url)) return false;
  if (!PRESERVE_SYMLINKS) return true;
  try {
    return isNodeModules(pathToFileURL(realpathSync(fileURLToPath(url))).href);
  } catch {
    return true; // unreadable: trust the literal path
  }
}

// Whether Nub's hooks compile the file at `url`: TypeScript, JSX, and an extension a
// project `loader` maps to them, outside node_modules. The `import()` classifiers
// below decide by it what `require()` and `import` will load; the hooks keep their
// own copy of the same test on their hot path.
export function nubCompiles(url) {
  return TRANSPILE_EXTS.has(extname(url)) && !isDependency(url);
}

export function fileExists(filePath) {
  const s = statSync(filePath, { throwIfNoEntry: false });
  return s !== undefined && s.isFile();
}

function safeRequireResolve(specifier) {
  try { return __require.resolve(specifier); } catch { return null; }
}

// Resolved URL per vendored specifier (`null` = unresolvable), kept for the life
// of the realm. A vendored package lives in Nub's own distribution — the
// checkout's node_modules in dev, the content-keyed extracted runtime dir in a
// release — so its location cannot change under a running process, and `--watch`
// restarts the process rather than re-resolving in place. The resolve is not
// free: `__require` has a Nub-internal parent, so each call re-enters the resolve
// hook and pays a `createRequire` plus a nested hook round trip. Transpiled
// decorator output imports up to three helpers per decorated file, so unmemoized
// that cost scaled with the number of decorated files instead of the handful of
// distinct helpers (#795).
const vendoredResolutions = new Map();

function vendoredUrl(specifier) {
  let url = vendoredResolutions.get(specifier);
  if (url === undefined) {
    const resolved = safeRequireResolve(specifier);
    url = resolved ? pathToFileURL(resolved).href : null;
    vendoredResolutions.set(specifier, url);
  }
  return url;
}

// The vendored file a HELPERS_SPECIFIER request names, as a file: URL, or null.
function emittedHelperUrl(specifier) {
  if (!specifier.startsWith(`${HELPERS_SPECIFIER}/`)) return null;
  return vendoredUrl(`@oxc-project/runtime${specifier.slice(HELPERS_SPECIFIER.length)}`);
}

export function barePkg(specifier) {
  return specifier.startsWith("@")
    ? specifier.split("/").slice(0, 2).join("/")
    : specifier.split("/")[0];
}

// ── Resolution ──────────────────────────────────────────────────────
// The ADDITIVE TS resolution — tsconfig `paths` aliases, `.ts/.tsx/.mts/.cts/.jsx`
// extension probing, the `.js`→`.ts` (and `.jsx→.tsx`, `.mjs→.mts`, `.cjs→.cts`)
// emit-convention swap, directory-index probing, and reading a directory's
// `package.json#main` — all happens natively now (nub-native `resolveTs`). It
// returns an absolute path for the additive cases nub owns, or `null` for
// EVERYTHING Node owns (node_modules, `exports`/`imports`, conditions, scoped/bare
// specifiers), which the resolve hooks below turn into a fall-through to Node. That
// `null` is the byte-for-byte compat boundary; reimplementing Node's resolution in
// nub is forbidden. The `node:`/`data:`/builtin guards, the nub-internal-graph
// bypass, vendored packages, and the clobber map all stay in JS and run BEFORE the
// native resolver (see resolveSpec / resolveCjsPath).
// Node's `--preserve-symlinks` decides whether a resolved module is keyed by its
// real path or the path it was reached through, and the native resolver has to hand
// back whichever one Node itself would — otherwise a symlinked workspace package
// reached two ways instantiates twice. Node reads it as `NODE_PRESERVE_SYMLINKS=1`
// for the default, then `NODE_OPTIONS`, then argv, the last `--preserve-symlinks` or
// `--no-preserve-symlinks` winning; only argv shows up in `execArgv`.
// `--preserve-symlinks-main` is a different flag that governs only the entry point.
const PRESERVE_SYMLINKS = nodeOptionValue("preserve-symlinks",
  process.env.NODE_PRESERVE_SYMLINKS === "1");
const PRESERVE_SYMLINKS_MAIN = nodeOptionValue("preserve-symlinks-main", false);

function nodeOptionValue(name, initial) {
  let value = initial;
  const args = [...nodeOptionsArgs(process.env.NODE_OPTIONS || ""), ...process.execArgv];
  for (const arg of args) {
    if (!arg.startsWith("--")) continue;
    // Node reads `--preserve-symlinks=<anything>` as the bare switch.
    const eq = arg.indexOf("=");
    const flag = (eq < 0 ? arg : arg.slice(0, eq)).replace(/_/g, "-");
    if (flag === `--${name}`) value = true;
    else if (flag === `--no-${name}`) value = false;
  }
  return value;
}

// `NODE_OPTIONS` split as Node splits it: on spaces, with double quotes grouping and
// a backslash escaping the next character inside them.
function nodeOptionsArgs(text) {
  const args = [];
  let arg = null;
  let quoted = false;
  for (let i = 0; i < text.length; i++) {
    let c = text[i];
    if (c === "\\" && quoted && i + 1 < text.length) {
      c = text[++i];
    } else if (c === '"') {
      quoted = !quoted;
      if (arg === null) arg = "";
      continue;
    } else if (c === " " && !quoted) {
      if (arg !== null) args.push(arg);
      arg = null;
      continue;
    }
    arg = (arg ?? "") + c;
  }
  if (arg !== null) args.push(arg);
  return args;
}

function resolveTs(specifier, parentPath, lookupPaths) {
  if (!nubNative) return null;
  try {
    return nubNative.resolveTs(specifier, parentPath || "", RUNTIME_TSCONFIG, PRESERVE_SYMLINKS,
      lookupPaths ?? undefined);
  } catch {
    return null;
  }
}

// nub's own runtime directory (this file's dir, as a file: URL prefix). Any
// resolution whose IMPORTER lives here is one of nub's internal requires — the
// preload loading transform-core, the Temporal lazy getter resolving
// @js-temporal/polyfill — and must NEVER be routed through nub's own
// clobber/vendored/tsconfig logic: those are user-code conveniences, and applying
// them to nub's internals both breaks them (e.g. the Temporal clobber re-exports
// globalThis.Temporal, which IS the getter → a require of the polyfill from the
// getter would recurse into the clobber) and amplifies the user loader chain by
// re-walking nub's internal graph through user hooks (R11). Short-circuit to native
// resolution for these.
const RUNTIME_DIR_URL = new URL(".", import.meta.url).href;

// Is this importer part of nub's own internal module graph? Such imports must
// bypass the user ESM loader chain entirely (R11). nub now loads ZERO npm packages
// internally — tsconfig, the additive resolver, the transpile cache, the
// transpiler, and module detection are ALL native nub-native calls, and the only
// remaining JS deps (@oxc-project/runtime helpers, the polyfills) are CommonJS,
// whose `require()` graph already bypasses the ESM loader chain by construction. So
// the only nub-internal ESM importer left is nub's own runtime directory (this
// file, the preload tiers, the Temporal lazy getter resolving @js-temporal/
// polyfill). The historical "nub-dependency package roots" walk — which existed
// solely to catch an ESM hop into get-tsconfig (and before that oxc-transform) — is
// gone with those packages.
function isNubInternalParent(parentURL) {
  if (!parentURL) return false;
  return String(parentURL).startsWith(RUNTIME_DIR_URL);
}

// Set while resolveSpec is inside its own `require.resolve` for a nub-internal
// importer; see the re-entrancy guard there. Module-scoped, so each realm (the
// main thread, each worker, the async tier's loader worker) carries its own — and
// resolve hooks are synchronous, so a single flag cannot interleave.
let resolvingInternal = false;

// A relative or absolute path with a `?` or `#`, which an import reads as the start of
// a URL query or hash and `require()` as part of the file name.
export const PATH_WITH_SUFFIX = /^\.{0,2}\/[^?#]*[?#]/;

// The file an import of such a path names, percent-decoded, and the query and hash
// that follow it, as Node's file URL resolution splits them: an empty `?` or `#`
// drops out, so `./x.mjs?` is the module `./x.mjs` is. Null for any other
// specifier; `file` is null where Node refuses the URL (an encoded `/`).
export function suffixedImportPath(specifier, parentURL) {
  if (!PATH_WITH_SUFFIX.test(specifier)) return null;
  __ensureBuiltins();
  const parent = String(parentURL || "");
  try {
    const url = new URL(specifier, parent.startsWith("file:") ? parent : pathToFileURL(join(process.cwd(), "/")).href);
    return { file: fileURLToPath(url), suffix: url.search + url.hash };
  } catch {
    return { file: null, suffix: "" };
  }
}

// Resolve a specifier the way both hook tiers do. Returns `{ url, shortCircuit }`
// to short-circuit Node's resolver, `null` to fall through to `nextResolve`, or
// `{ redirect }` for Node to answer from installed packages (see `resolveRedirect`).
// `parentURL` is the importer (a file: URL string), or "" for the entry.
// `fromRequire` is true when the fast tier's hook is resolving a `require()`.
// `skipAdditive` leaves step 3 to the caller: a `require()` gets it from the
// `_resolveFilename` patch, which sees the parent module and any `require.resolve`
// options where a module hook sees only the parent's URL.
export function resolveSpec(specifier, parentURL, fromRequire = false, skipAdditive = false) {
  // nub's own internal graph (importer inside nub's runtime dir): resolve natively
  // and SHORT-CIRCUIT so nextResolve (the user's loader chain) never observes nub's
  // internals. This MUST run before the node:/data:/builtin early-returns below,
  // because those `return null` = DELEGATE to the user loader — and a nub-internal
  // `import "node:module"` delegated to a strict user loader is exactly the R11
  // leak. See isNubInternalParent.
  if (isNubInternalParent(parentURL)) {
    if (specifier.startsWith("node:") || module.isBuiltin(specifier)) {
      const url = specifier.startsWith("node:") ? specifier : `node:${specifier}`;
      return { url, shortCircuit: true };
    }
    if (specifier.startsWith("data:")) return { url: specifier, shortCircuit: true };
    // Re-entrancy guard. The `require.resolve` below runs through Node's CJS
    // resolver, which invokes the registered resolve hook — i.e. back into this
    // function with the same specifier and parent. Unguarded, the two call each
    // other until V8 exhausts the stack and the RangeError lands in the catch: every
    // nub-internal relative require cost ~849 nested hook invocations (measured on
    // the fast-tier preload's own `./navigator-shim.mjs` / `./worker-blob-url.cjs`),
    // ~50 CPU-ms per process, and produced the right answer only by accident of that
    // unwind. Delegating the RE-ENTRANT call is not a behavior change: the outer
    // frame still short-circuits the user chain, and Node's default resolver is what
    // `require.resolve` was going to consult anyway.
    if (resolvingInternal) return null;
    // A relative/bare import from inside nub's graph: resolve it natively from the
    // parent's own require() resolver (NOT nub's tsconfig/clobber/probe logic) and
    // short-circuit. Bare specifiers resolve from the parent package's location.
    resolvingInternal = true;
    try {
      const parentReq = createRequire(parentURL);
      const resolved = parentReq.resolve(specifier);
      return { url: pathToFileURL(resolved).href, shortCircuit: true };
    } catch {
      // Couldn't resolve from the parent (e.g. a non-file: parent): fall through to
      // the next resolver, which reports the failure as Node would.
      return null;
    } finally {
      resolvingInternal = false;
    }
  }

  // node: and data: protocols, and bare Node built-ins, are never ours.
  if (specifier.startsWith("node:") || specifier.startsWith("data:")) return null;
  if (module.isBuiltin(specifier)) return null;

  // 1. Vendored packages: the helpers CommonJS output requires, and the
  // `@oxc-project/runtime` imports of ES module output. A `require()` of the package
  // by name is a project's own and resolves as on plain Node.
  const helperUrl = emittedHelperUrl(specifier);
  if (helperUrl) return { url: helperUrl, shortCircuit: true };
  const bare = barePkg(specifier);
  if (VENDORED_PACKAGES.has(bare) && !fromRequire) {
    const url = vendoredUrl(specifier);
    if (url) return { url, shortCircuit: true };
  }

  // 2. Package clobbering, for `import` only. A `require()` loads the installed
  // package as it would on plain Node: CommonJS reads a data: URL as a file path
  // and fails with ENOENT, and a CommonJS caller expects the package's own export
  // shape (`require("abort-controller")` is the constructor, not a namespace).
  if (CLOBBER_MAP.has(bare) && !isDependency(parentURL || "") && !fromRequire) {
    return { url: `data:text/javascript,${encodeURIComponent(CLOBBER_MAP.get(bare)())}`, shortCircuit: true };
  }

  const parent = String(parentURL || "");

  // 3. The ADDITIVE TS resolution (tsconfig `paths`, extension probing, `.js`→`.ts`
  // swap, directory index/`main`) — native. `resolveTs` is handed the parent's
  // absolute FS path (or "" for a non-file: parent / the entry, where it falls back
  // to cwd, matching the old `process.cwd()` parentDir). A non-null result is an
  // additive hit nub owns; null falls through to Node's resolver (the compat
  // boundary — node_modules, `exports`, bare/scoped specifiers stay Node's).
  const parentPath = parent.startsWith("file:") ? fileURLToPath(parent) : "";
  if (skipAdditive) return null;
  // An import reads a path's `?` or `#` as the start of a URL query or hash, where a
  // `require()` reads the whole string as a path. A file the URL names is Node's to
  // resolve, decoded and keyed by its real path unless symlinks are preserved. Nub
  // probes only where Node would find nothing (`./y?t=1` naming `y.ts`), from the
  // decoded path, and keys its answer the same way. An absolute path stays absolute,
  // since the native resolver joins a relative one onto the importer's real directory
  // under `--preserve-symlinks`, and a decoded `?` or `#` (`%3F`) gets no probing,
  // since the native resolver would read it as a query.
  let path = specifier;
  const parts = fromRequire ? null : suffixedImportPath(specifier, parent);
  if (parts) {
    const { file } = parts;
    if (file === null || probe(file)?.isFile() || /[?#]/.test(file)) return null;
    if (specifier.startsWith("/")) {
      path = file;
    } else {
      path = pathRelative(parentPath ? dirname(parentPath) : process.cwd(), file).split(pathSep).join("/");
      if (path !== ".." && !path.startsWith("../")) path = `./${path}`;
      if (file.endsWith(pathSep)) path += "/";
    }
  }
  const resolved = resolveTs(path, parentPath);
  if (typeof resolved === "string") {
    if (!parts) return { url: pathToFileURL(resolved).href, shortCircuit: true };
    return { url: pathToFileURL(cjsRealPath(resolved, parentURL === undefined)).href + parts.suffix, shortCircuit: true };
  }
  // `paths` targets inside installed packages that declare `exports`, for Node to
  // answer (`resolveRedirect`).
  if (resolved) {
    const packages = resolved.packages.map((p) => ({
      specifier: p.specifier,
      parentURL: pathToFileURL(p.packageJson).href,
      fileURL: p.file ? pathToFileURL(p.file).href : null,
    }));
    const otherwiseURL = resolved.otherwise ? pathToFileURL(resolved.otherwise).href : null;
    return { redirect: { packages, otherwiseURL } };
  }

  return null;
}

// The `compilerOptions.customConditions` of the tsconfig governing an importer, the
// same config its `paths` come from. The CLI also passes the entry's set as
// `--conditions`, which covers the whole process; this covers an importer whose
// tsconfig is a different one, and the standalone loader, which has no CLI to read
// a tsconfig first. A dependency's imports get none, as with `paths`, and nor do
// nub's own runtime modules.
function tsconfigConditionsFor(parentURL) {
  const parent = String(parentURL || "");
  if (!parent.startsWith("file:") || isDependency(parent) || isNubInternalParent(parent)) {
    return null;
  }
  const conditions = getTsconfigForDir(dirname(fileURLToPath(parent))).customConditions;
  return conditions && conditions.length > 0 ? conditions : null;
}

// Add the importer's tsconfig conditions to a condition list Node already built.
// Returns the list unchanged (same object) when there is nothing to add.
function withTsconfigConditions(conditions, parentURL) {
  if (!Array.isArray(conditions)) return conditions;
  const extra = tsconfigConditionsFor(parentURL);
  if (!extra) return conditions;
  let merged = conditions;
  for (const condition of extra) {
    if (!condition || /\s/.test(condition) || merged.includes(condition)) continue;
    if (merged === conditions) merged = [...conditions];
    merged.push(condition);
  }
  return merged;
}

// The context a resolve hook hands `nextResolve` when nub did not answer: the
// importer's tsconfig conditions added.
export function nextResolveContext(context) {
  const conditions = withTsconfigConditions(context.conditions, context.parentURL);
  return conditions === context.conditions ? context : { ...context, conditions };
}

// An import from a file compiled to CommonJS (an `import()` with attributes) of a
// package or a `#` import resolves with the `require` export condition in place of
// `import`, the one the file's static imports take as `require()` calls, so both
// reach one copy of a dual package. Null when nothing changes. Memoized per
// importer, since deciding reads the file.
const commonJsImporters = new Map();
export function compiledToCommonJs(url) {
  __ensureBuiltins();
  let compiled = commonJsImporters.get(url);
  if (compiled === undefined) {
    try { compiled = emitsCommonJs(url); } catch { compiled = false; }
    commonJsImporters.set(url, compiled);
  }
  return compiled;
}

function requireSideContext(specifier, context) {
  const { conditions, parentURL } = context;
  if (/^[./]|^[a-z][a-z\d+.-]*:/i.test(specifier) || module.isBuiltin(specifier)) return null;
  if (!Array.isArray(conditions) || !conditions.includes("import")) return null;
  if (typeof parentURL !== "string" || !parentURL.startsWith("file:")) return null;
  if (!compiledToCommonJs(parentURL)) return null;
  return { ...context, conditions: conditions.map((c) => (c === "import" ? "require" : c)) };
}

// The file a package's `exports` maps `request` to under the `import` condition,
// for a `require()` from a file compiled to CommonJS that Node refused with
// ERR_PACKAGE_PATH_NOT_EXPORTED: an `import` of a package whose `exports` answers
// only `import`. Written as an ES module the file resolved it, so its `require()`
// loads that file, as an ES module where Node can. Null otherwise.
export function importOnlyExport(request, parentPath) {
  if (!parentPath || !compiledToCommonJs(pathToFileURL(parentPath).href)) return null;
  const file = importSideFile(request, parentPath);
  try { return file !== null && statSync(file).isFile() ? cjsRealPath(file) : null; } catch { return null; }
}

// The file an ES module `import` of the bare `request` from `parentPath` reaches
// through the package's `exports`, under the conditions an ES module import
// resolves with: Node's, the process's `--conditions`, and the importer's tsconfig
// `customConditions`. Null for a package without `exports` or with nothing for
// `import` there. Covers the shapes `exports` takes in practice: a string, an
// array, nested conditions, exact subpaths and one-`*` patterns.
function importSideFile(request, parentPath) {
  if (!parentPath || /^[./#]/.test(request) || /^[a-z][a-z\d+.-]*:/i.test(request) || module.isBuiltin(request)) return null;
  const parentURL = pathToFileURL(parentPath).href;
  const name = barePkg(request);
  const subpath = `.${request.slice(name.length)}`;
  const conditions = ["node", "import", ...(process.features?.require_module ? ["module-sync"] : []),
    ...userConditions(), ...(tsconfigConditionsFor(parentURL) ?? [])];
  // A package's own name resolves through its own `exports` before `node_modules`.
  const scope = packageScopeDir(dirname(parentPath));
  const self = scope && readPackageJson(scope);
  const dirs = self && self.name === name && self.exports != null
    ? [scope]
    : module._nodeModulePaths(dirname(parentPath)).map((dir) => join(dir, name));
  for (const pkgDir of dirs) {
    const pkg = pkgDir === scope ? self : readPackageJson(pkgDir);
    if (!pkg) continue;
    const target = exportsTarget(pkg.exports, subpath, conditions);
    return target ? join(pkgDir, target) : null;
  }
  return null;
}

// The CommonJS emit's `import()` (preload-common `importTarget`) decides before
// loading anything whether the file `require()` resolved to is an ES module, by the
// rules that `require()` loads it by: Node's for JavaScript (`nodeFileFormat`), and
// Nub's for TypeScript, where a file compiled to CommonJS is CommonJS and one with
// top-level `await` or `import.meta` is an ES module. `commonJsForRequire` is the
// tier without `registerHooks`, where an ES module `.ts` that a compiled file
// requires compiles to CommonJS too. A builtin, JSON, an addon and a data file are
// what `require()` loads. `usesModuleOnlySyntax` is the file's own top-level
// `await`, `import.meta` or import phase, which `require()` of it refuses or CommonJS
// can't hold; the rest of its graph is Node's to judge.
export const IMPORT_TARGET = "nub.importTarget";
export function usesModuleOnlySyntax(file) {
  __ensureBuiltins();
  try {
    return detectModuleInfo(file, readFileSync(file, "utf8"), langFor(extname(pathToFileURL(file).href))).blocksCommonjs === true;
  } catch {
    return false;
  }
}
// Whether Node's ES module loader runs `file`, under Nub's hooks, as CommonJS source,
// so that its namespace's `default` is `module.exports`: JavaScript Node gives the
// `commonjs` format, and TypeScript compiled to CommonJS with no `import` or
// `export`. A compiled file with them gets the facade, an ES module, and so does a
// data file.
export function importLoadsCommonJs(file) {
  __ensureBuiltins();
  const url = pathToFileURL(file).href;
  const ext = extname(url);
  if (ext in dataExtsFor(url)) return false;
  if (!nubCompiles(url)) return nodeFileFormat(url) === "commonjs";
  try {
    const source = readFileSync(file, "utf8");
    const pkgType = ext === ".mts" || ext === ".cts" ? undefined : getPackageType(dirname(file));
    const { format, info } = moduleFormatWithInfo(ext, pkgType, file, source);
    return format === "commonjs" && !(info ?? detectModuleInfo(file, source, langFor(ext))).hasValueEsmSyntax;
  } catch {
    return false;
  }
}
// A data document an import parses (YAML, TOML, JSON5, JSONC), not one read as text.
export function parsesAsData(file) {
  __ensureBuiltins();
  const url = pathToFileURL(file).href;
  const loader = dataExtsFor(url)[extname(url)];
  return loader !== undefined && loader !== "txt";
}

// One module of the graph a `require()` from compiled code loads below 22.15
// (preload-common `requireLoadsGraph`): its static value imports, and whether it is a
// JavaScript ES module, whose imports Node's `require(esm)` links itself, past Nub's
// hooks (`esmImportFile`). TypeScript compiles to CommonJS, whose imports are the
// `require()`s it makes. CommonJS, JSON, data files and addons have none to follow.
// Null where that `require()` can't load the module: top-level `await`,
// `import.meta` or an import phase, or a JavaScript ES module on a Node whose
// `require()` loads none.
export function requiredModuleImports(file, requireEsm) {
  __ensureBuiltins();
  const url = pathToFileURL(file).href;
  const ext = extname(url);
  const typescript = nubCompiles(url);
  if (!typescript) {
    if (ext in dataExtsFor(url)) return { esm: false, imports: [] };
    const format = nodeFileFormat(url);
    if (format === "wasm") return null;
    if (format !== "module") return { esm: false, imports: [] };
    if (!requireEsm) return null;
  }
  let source;
  try { source = readFileSync(file, "utf8"); } catch { return null; }
  const info = detectModuleInfo(file, source, typescript ? langFor(ext) : undefined);
  // What Nub's loader does for a JavaScript ES module, `require(esm)` skips: an
  // attribute on its import other than `type: "json"` (a `text` import), and syntax
  // Nub lowers outside node_modules.
  if (info.blocksCommonjs) return null;
  if (!typescript && info.loaderAttributes) return null;
  if (!typescript && (info.transformableSyntax || info.hasDecorators) && !isDependency(url)) return null;
  return { esm: !typescript, imports: info.imports ?? [] };
}

// The file Node's own resolver links for a static import in a JavaScript ES module
// that `require(esm)` loads below 22.15, past Nub's hooks, as Node keys it: "" for a
// builtin. Null where Node's resolver throws or warns, for a file Node doesn't load as
// JavaScript or JSON, and for one a project `loader` gives to Nub.
export function esmImportFile(request, parentPath) {
  __ensureBuiltins();
  let url;
  try {
    const parentURL = pathToFileURL(parentPath).href;
    if (request === "." || request === ".." || /^(\/|\.\.?\/)/.test(request)) url = new URL(request, parentURL).href;
    else if (request.startsWith("#")) url = esmImportsResolve(request, parentURL, esmConditions());
    else if (URL.canParse(request)) url = request;
    else url = esmPackageResolve(request, parentURL, esmConditions());
  } catch {
    return null;
  }
  if (url === "" || url.startsWith("node:")) return "";
  if (!url.startsWith("file:") || /%2F|%5C/i.test(new URL(url).pathname)) return null;
  let file;
  try {
    file = fileURLToPath(url);
    if (!statSync(file).isFile()) return null;
  } catch {
    return null;
  }
  file = cjsRealPath(file);
  url = pathToFileURL(file).href;
  const ext = extname(url);
  if (nubCompiles(url) || ext in dataExtsFor(url)) return null;
  return ext === ".js" || ext === ".mjs" || ext === ".cjs" || ext === ".json" ? file : null;
}

// The conditions Node's ES module resolver links with, `require(esm)`'s included:
// measured the same on 20.19, 22.13 and 22.14.
let esmConditionList;
function esmConditions() {
  if (esmConditionList) return esmConditionList;
  esmConditionList = ["node", "import", ...(process.features?.require_module ? ["module-sync"] : []),
    ...(nodeOptionValue("addons", true) ? ["node-addons"] : []), ...userConditions()];
  return esmConditionList;
}

// Node's ES module package resolution, ported from lib/internal/modules/esm/resolve.js
// (`packageResolve`, `packageExportsResolve`, `packageImportsResolve`,
// `resolvePackageTarget`), which is the same from 20.19 through 26. Each returns a URL
// and throws where Node throws. A target Node calls invalid is INVALID, which an array
// skips; a target that resolves to nothing is null, and no matching condition is
// undefined. A target that only resolves with a deprecation warning throws here.
const INVALID_TARGET = Symbol("invalid package target");
const INVALID_SEGMENT = /(^|\\|\/)((\.|%2e)(\.|%2e)?|(n|%6e|%4e)(o|%6f|%4f)(d|%64|%44)(e|%65|%45)(_|%5f)(m|%6d|%4d)(o|%6f|%4f)(d|%64|%44)(u|%75|%55)(l|%6c|%4c)(e|%65|%45)(s|%73|%53))?(\\|\/|$)/i;

function esmPackageResolve(specifier, baseURL, conditions) {
  if (!specifier.startsWith("node:") && module.isBuiltin(specifier)) return "";
  let sep = specifier.indexOf("/");
  if (specifier[0] === "@") {
    if (sep === -1) throw new Error(specifier);
    sep = specifier.indexOf("/", sep + 1);
  }
  const name = sep === -1 ? specifier : specifier.slice(0, sep);
  if (/^\.|%|\\/.test(name)) throw new Error(specifier);
  const subpath = `.${sep === -1 ? "" : specifier.slice(sep)}`;
  const baseDir = dirname(fileURLToPath(baseURL));
  let pkgDir = null;
  const scope = packageScopeDir(baseDir);
  const self = scope && readPackageJson(scope);
  if (self && self.exports != null && self.name === name) pkgDir = scope;
  // Unlike CommonJS lookup paths, this tries `node_modules/node_modules` too.
  for (let dir = baseDir; pkgDir === null; dir = dirname(dir)) {
    const candidate = join(dir, "node_modules", name);
    if (probe(candidate)?.isDirectory()) pkgDir = candidate;
    else if (dirname(dir) === dir) break;
  }
  if (pkgDir === null) throw new Error(specifier);
  const pkg = pkgDir === scope ? self : fileExists(join(pkgDir, "package.json")) ? readPackageJson(pkgDir) : {};
  if (pkg === null) throw new Error(specifier);
  const pjsonURL = pathToFileURL(join(pkgDir, "package.json")).href;
  if (pkg.exports != null) return esmExportsResolve(pjsonURL, subpath, pkg.exports, conditions);
  if (subpath !== ".") return new URL(subpath, pjsonURL).href;
  const main = legacyMain(pkgDir, pkg);
  if (main === null) throw new Error(specifier);
  return pathToFileURL(main).href;
}

function esmExportsResolve(pjsonURL, subpath, exports, conditions) {
  if (typeof exports === "string" || Array.isArray(exports)) {
    exports = { ".": exports };
  } else if (exports !== null && typeof exports === "object") {
    const sugar = Object.getOwnPropertyNames(exports).map((key) => key === "" || key[0] !== ".");
    if (sugar.some((each) => each !== sugar[0])) throw new Error(subpath);
    if (sugar[0]) exports = { ".": exports };
  }
  if (Object.hasOwn(exports, subpath) && !subpath.includes("*") && !subpath.endsWith("/")) {
    return esmResolved(esmPackageTarget(pjsonURL, exports[subpath], "", false, false, conditions));
  }
  if (subpath.endsWith("/")) throw new Error(subpath);
  const best = esmBestPattern(exports, subpath);
  if (best === null) throw new Error(subpath);
  return esmResolved(esmPackageTarget(pjsonURL, exports[best.key], best.match, true, false, conditions));
}

function esmImportsResolve(name, parentURL, conditions) {
  if (name === "#" || name.endsWith("/")) throw new Error(name);
  const scope = packageScopeDir(dirname(fileURLToPath(parentURL)));
  const pkg = scope && readPackageJson(scope);
  const imports = pkg?.imports;
  if (!imports || typeof imports !== "object") throw new Error(name);
  const pjsonURL = pathToFileURL(join(scope, "package.json")).href;
  if (Object.hasOwn(imports, name) && !name.includes("*")) {
    return esmResolved(esmPackageTarget(pjsonURL, imports[name], "", false, true, conditions));
  }
  const best = esmBestPattern(imports, name);
  if (best === null) throw new Error(name);
  return esmResolved(esmPackageTarget(pjsonURL, imports[best.key], best.match, true, true, conditions));
}

function esmResolved(result) {
  if (result == null || result === INVALID_TARGET) throw new Error("not exported");
  return result;
}

function esmBestPattern(map, request) {
  let best = "";
  let match;
  for (const key of Object.getOwnPropertyNames(map)) {
    const star = key.indexOf("*");
    if (star === -1 || !request.startsWith(key.slice(0, star))) continue;
    const trailer = key.slice(star + 1);
    if (request.length >= key.length && request.endsWith(trailer) &&
        esmPatternKeyCompare(best, key) === 1 && key.lastIndexOf("*") === star) {
      best = key;
      match = request.slice(star, request.length - trailer.length);
    }
  }
  return best ? { key: best, match } : null;
}

function esmPatternKeyCompare(a, b) {
  const aStar = a.indexOf("*");
  const bStar = b.indexOf("*");
  const aBase = aStar === -1 ? a.length : aStar + 1;
  const bBase = bStar === -1 ? b.length : bStar + 1;
  if (aBase > bBase) return -1;
  if (bBase > aBase) return 1;
  if (aStar === -1) return 1;
  if (bStar === -1) return -1;
  if (a.length > b.length) return -1;
  if (b.length > a.length) return 1;
  return 0;
}

function esmPackageTarget(pjsonURL, target, subpath, pattern, internal, conditions) {
  if (typeof target === "string") return esmTargetString(pjsonURL, target, subpath, pattern, internal, conditions);
  if (Array.isArray(target)) {
    if (target.length === 0) return null;
    let last;
    for (const item of target) {
      const result = esmPackageTarget(pjsonURL, item, subpath, pattern, internal, conditions);
      if (result === INVALID_TARGET || result === null) last = result;
      else if (result !== undefined) return result;
    }
    return last;
  }
  if (target !== null && typeof target === "object") {
    const keys = Object.getOwnPropertyNames(target);
    if (keys.some((key) => `${+key}` === key && +key >= 0 && +key < 0xFFFF_FFFF)) throw new Error("numeric key");
    for (const key of keys) {
      if (key !== "default" && !conditions.includes(key)) continue;
      const result = esmPackageTarget(pjsonURL, target[key], subpath, pattern, internal, conditions);
      if (result !== undefined) return result;
    }
    return undefined;
  }
  return target === null ? null : INVALID_TARGET;
}

function esmTargetString(pjsonURL, target, subpath, pattern, internal, conditions) {
  if (subpath !== "" && !pattern && !target.endsWith("/")) return INVALID_TARGET;
  if (!target.startsWith("./")) {
    if (internal && target[0] !== "/" && !target.startsWith("../") && !URL.canParse(target)) {
      return esmPackageResolve(pattern ? target.replace(/\*/g, () => subpath) : target + subpath, pjsonURL, conditions);
    }
    return INVALID_TARGET;
  }
  if (INVALID_SEGMENT.test(target.slice(2))) throw new Error(target);
  const resolved = new URL(target, pjsonURL);
  if (!resolved.pathname.startsWith(new URL(".", pjsonURL).pathname)) return INVALID_TARGET;
  if (subpath === "") return resolved.href;
  if (INVALID_SEGMENT.test(subpath)) throw new Error(subpath);
  return pattern ? new URL(resolved.href.replace(/\*/g, () => subpath)).href : new URL(subpath, resolved).href;
}

// Node's entry for a package with no `exports`, in the order its ES module resolver
// tries them.
function legacyMain(dir, pkg) {
  const main = typeof pkg?.main === "string" && pkg.main !== "" ? join(dir, pkg.main) : null;
  const tries = main
    ? [main, `${main}.js`, `${main}.json`, `${main}.node`, join(main, "index.js"), join(main, "index.json"), join(main, "index.node")]
    : [];
  tries.push(join(dir, "index.js"), join(dir, "index.json"), join(dir, "index.node"));
  return tries.find((file) => probe(file)?.isFile()) ?? null;
}

// A path's stats, or undefined where Node's own probe fails: missing, or under a
// file (ENOTDIR).
function probe(path) {
  try { return statSync(path, { throwIfNoEntry: false }); } catch { return undefined; }
}

export function requireLoadsEsModule(file, commonJsForRequire) {
  __ensureBuiltins();
  if (!isAbsolute(file)) return false;
  const url = pathToFileURL(file).href;
  const ext = extname(url);
  if (nubCompiles(url)) return requireTargetIsEsm(file, ext, { commonJsForRequire });
  const format = nodeFileFormat(url);
  return format === "module" || format === "wasm";
}

function readPackageJson(dir) {
  try { return JSON.parse(readFileSync(join(dir, "package.json"), "utf8")); } catch { return null; }
}

// The directory of the package.json Node's package scope lookup finds for `dir`.
function packageScopeDir(dir) {
  for (let current = dir; ; ) {
    if (current.slice(Math.max(current.lastIndexOf("/"), current.lastIndexOf("\\")) + 1) === "node_modules") return null;
    if (fileExists(join(current, "package.json"))) return current;
    const parent = dirname(current);
    if (parent === current) return null;
    current = parent;
  }
}

let userConditionList;
function userConditions() {
  if (userConditionList) return userConditionList;
  const args = [...nodeOptionsArgs(process.env.NODE_OPTIONS || ""), ...process.execArgv];
  userConditionList = [];
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--conditions" || arg === "-C") userConditionList.push(args[++i]);
    else if (arg.startsWith("--conditions=")) userConditionList.push(arg.slice("--conditions=".length));
  }
  return userConditionList;
}

function exportsTarget(exports, subpath, conditions) {
  if (exports == null) return null;
  const map = typeof exports === "string" || Array.isArray(exports) ||
    !Object.keys(exports).some((key) => key.startsWith("."))
    ? { ".": exports }
    : exports;
  if (Object.hasOwn(map, subpath) && !subpath.includes("*")) return conditionalTarget(map[subpath], null, conditions);
  let best = null;
  for (const key of Object.keys(map)) {
    const star = key.indexOf("*");
    if (star < 0 || key.indexOf("*", star + 1) >= 0) continue;
    const prefix = key.slice(0, star);
    const suffix = key.slice(star + 1);
    if (subpath.length >= key.length && subpath.startsWith(prefix) && subpath.endsWith(suffix) &&
        (best === null || prefix.length > best.prefix.length)) {
      best = { key, prefix, match: subpath.slice(prefix.length, subpath.length - suffix.length) };
    }
  }
  return best ? conditionalTarget(map[best.key], best.match, conditions) : null;
}

function conditionalTarget(target, match, conditions) {
  if (typeof target === "string") {
    if (!target.startsWith("./")) return null;
    return match === null ? target : target.replaceAll("*", match);
  }
  if (Array.isArray(target)) {
    for (const item of target) {
      const hit = conditionalTarget(item, match, conditions);
      if (hit) return hit;
    }
    return null;
  }
  if (target !== null && typeof target === "object") {
    for (const key of Object.keys(target)) {
      if (key !== "default" && !conditions.includes(key)) continue;
      const hit = conditionalTarget(target[key], match, conditions);
      if (hit) return hit;
    }
  }
  return null;
}

// Before 22.19 and 24.5, Node's default resolver behind a `registerHooks` resolve
// hook ignores the `conditions` the hook passes on (nodejs/node#59011), so there
// the `require` side is resolved as the importer's own `require()` resolves it.
const [nodeMajor, nodeMinor] = process.versions.node.split(".").map(Number);
const SYNC_HOOK_CONDITIONS = nodeMajor > 24 || (nodeMajor === 24 && nodeMinor >= 5) ||
  (nodeMajor === 22 && nodeMinor >= 19);

// `nextResolve` under `requireSideContext`, then, where the package refuses the
// `require` side (an `import`-only export), under the importer's own conditions.
// Node copies each context `nextResolve` is given onto the one the chain shares, so
// the retry passes a copy taken before the first try.
export function nextResolveRequireSide(specifier, context, nextResolve) {
  __ensureBuiltins();
  const side = requireSideContext(specifier, context);
  if (!side) return nextResolve(specifier, context);
  const own = { ...context };
  try {
    if (SYNC_HOOK_CONDITIONS) return nextResolve(specifier, side);
    return { url: pathToFileURL(createRequire(context.parentURL).resolve(specifier)).href, shortCircuit: true };
  } catch {
    return nextResolve(specifier, own);
  }
}

export async function nextResolveRequireSideAsync(specifier, context, nextResolve) {
  __ensureBuiltins();
  const side = requireSideContext(specifier, context);
  if (!side) return nextResolve(specifier, context);
  const own = { ...context };
  try {
    return await nextResolve(specifier, side);
  } catch {
    return nextResolve(specifier, own);
  }
}

// Node declining a `paths` target in a package: not exported, or nothing at the
// mapped path. Anything else is a real error in that package and surfaces.
export function isPackageRefusal(err) {
  const code = err && err.code;
  return code === "ERR_PACKAGE_PATH_NOT_EXPORTED" || code === "ERR_MODULE_NOT_FOUND" ||
    code === "MODULE_NOT_FOUND";
}

// A self-reference Node would answer with one of its own modules: it checks bare
// builtins before packages, so a package whose manifest names itself `events`
// resolves to `node:events`. Such a target loads the file it names instead. A
// prefix-only builtin (`node:test`) is not one: a bare `test` is a package to Node.
export function namesABuiltin(specifier) {
  return module.isBuiltin(specifier);
}

// Resolve a `resolveSpec` redirect through an `import` hook's `nextResolve`. Each
// package is asked for its own self-reference from its own `package.json`, so
// `exports` and the import conditions apply to the exact copy `paths` named. A
// refusal falls to the file the target names, then to the next target. Null: none
// answered, and the caller resolves the original specifier.
export function resolveRedirect(redirect, context, next) {
  for (const p of redirect.packages) {
    if (namesABuiltin(p.specifier)) {
      if (p.fileURL) return { url: p.fileURL, shortCircuit: true };
      continue;
    }
    try {
      return next(p.specifier, { ...context, parentURL: p.parentURL });
    } catch (err) {
      if (!isPackageRefusal(err)) throw err;
      if (p.fileURL) return { url: p.fileURL, shortCircuit: true };
    }
  }
  return redirect.otherwiseURL ? { url: redirect.otherwiseURL, shortCircuit: true } : null;
}

// `resolveRedirect` for an async `nextResolve` (the `module.register` tier).
export async function resolveRedirectAsync(redirect, context, next) {
  for (const p of redirect.packages) {
    if (namesABuiltin(p.specifier)) {
      if (p.fileURL) return { url: p.fileURL, shortCircuit: true };
      continue;
    }
    try {
      return await next(p.specifier, { ...context, parentURL: p.parentURL });
    } catch (err) {
      if (!isPackageRefusal(err)) throw err;
      if (p.fileURL) return { url: p.fileURL, shortCircuit: true };
    }
  }
  return redirect.otherwiseURL ? { url: redirect.otherwiseURL, shortCircuit: true } : null;
}

// CommonJS `require()` resolution for the compat-tier Module._resolveFilename
// patch. Returns an absolute file path for a require specifier nub should
// redirect (tsconfig `paths`, extensionless `.ts`, `.js`→`.ts` swap, Nub's
// transpile helpers), or null to defer to Node's resolver. Mirrors resolveSpec
// steps 1 and 3 but returns a path (not a URL) and never handles clobber/builtin
// — those are import-only, and a clobber's data: URL can't be a require target. `parentPath` is the requiring
// file's absolute path (from the CJS parent Module), or null for the entry.
// A `{ packages, otherwise }` object is the native `paths` redirect: the caller asks
// Node for each package's self-reference from inside it (see `resolveRedirect`).
export function resolveCjsPath(request, parentPath, lookupPaths) {
  if (request.startsWith("node:") || request.startsWith("data:") ||
      module.isBuiltin(request)) {
    return null;
  }
  // Nub's transpile helpers, which CommonJS output requires by HELPERS_SPECIFIER:
  // from Nub's distribution, since the standalone runner puts nothing on NODE_PATH.
  const helperUrl = emittedHelperUrl(request);
  if (helperUrl) return fileURLToPath(helperUrl);
  // The SAME native additive resolver as resolveSpec, returning an absolute path
  // (not a URL). Clobber/builtin are import-only and never reach here. A null
  // result (node_modules / `exports` / a plain bare package) falls through to
  // Node's CJS resolver — the compat boundary.
  return resolveTs(request, parentPath || "", lookupPaths);
}

// A file Nub found for a `require()`, keyed as Node keys it: joined as spelled,
// then realpathed unless symlinks are preserved (`--preserve-symlinks-main` for
// the entry). Node joins a request lexically, so `..` steps out of a link as
// spelled, and only the file it lands on is realpathed.
export function cjsRealPath(file, isMain = false) {
  if (isMain ? PRESERVE_SYMLINKS_MAIN : PRESERVE_SYMLINKS) return file;
  try {
    return realpathSync(file);
  } catch {
    return file;
  }
}

// A bare specifier with a subpath (`pkg/sub`, `@scope/pkg/sub`): the one shape whose
// native answer depends on which `node_modules` directories are searched.
export function isBareSubpath(specifier) {
  const c = specifier[0];
  // A `:` is a URL scheme or a Windows drive.
  if (c === "." || c === "/" || c === "\\" || c === "#" || specifier.includes(":")) {
    return false;
  }
  const slash = specifier.indexOf("/");
  if (slash < 0) return false;
  return c !== "@" || specifier.indexOf("/", slash + 1) > slash + 1;
}

// The first line of the not-found error Node's CommonJS resolver raises for a
// package target (`main`, `exports`, `imports`) and for the entry. The `main` form
// carries the suffix. Greedy, because the path may itself contain a quote.
const CJS_NOT_FOUND = /^Cannot find module '(.*)'(\. Please verify that the package\.json has a valid "main" entry)?$/;

// When Node cannot find a module a package named — its `main`, an `exports` or
// `imports` target, a subpath into it — or the entry file, and that path lies in the
// owning package's tsconfig `outDir`, answer with the matching source under
// `rootDir`, as tsc does. This is the unbuilt workspace package: `main` points at
// `dist/index.js` and nothing has been built. Returns an absolute path, or null to
// keep Node's error. It runs only after Node has failed, so a built file always wins
// and a successful resolve pays nothing; the mapping itself is native
// (`resolveOutDirSource`).
//
// The missing path comes from Node's own error, so Node stays the one evaluating
// `exports`/`imports` and conditions: ESM's `ERR_MODULE_NOT_FOUND` carries it as
// `url`, and CommonJS names it in the message, with `path` set to the package. Two
// shapes carry neither, and native re-derives the path from the package's manifest:
// ESM's failed legacy `main` (`Cannot find package …`, raised on Node 18 as an
// internal assertion), and a CommonJS subpath into an `exports`-less package.
//
// A relative or absolute specifier is a path the author wrote and gets no mapping,
// as in tsc. The entry is the exception: `node dist/index.js` is the `start`
// script a workspace package runs from its build.
//
// `lookupPaths` (CommonJS only) returns the `node_modules` directories Node searched,
// which a `require.resolve` `paths` option points away from the importer.
export function outDirSource(err, specifier, parentPath, isEntry, lookupPaths) {
  const found = outDirTarget(err, specifier, parentPath, isEntry, lookupPaths);
  return found && found.path;
}

// The ESM form: a URL carrying the target's query and fragment exactly as Node wrote
// them, an empty `?` or `#` included. The caller hands it back to Node's resolver,
// which then keys the module as it would the built file.
export function outDirSourceURL(err, specifier, parentPath, isEntry) {
  const found = outDirTarget(err, specifier, parentPath, isEntry, null);
  return found && pathToFileURL(found.path).href + found.suffix;
}

function outDirTarget(err, specifier, parentPath, isEntry, lookupPaths) {
  if (!nubNative || typeof nubNative.resolveOutDirSource !== "function") return null;
  if (typeof specifier !== "string" || !err) return null;
  if (specifier.startsWith("./") || specifier.startsWith("../") || specifier === "." || specifier === "..") {
    return null;
  }
  const isPath = specifier.startsWith("file:") || isAbsolute(specifier);
  if (isPath && !isEntry) return null;
  const code = err.code;
  let missing = null;
  let suffix = "";
  let paths = null;
  let probe = !!isEntry;
  if (code === "ERR_MODULE_NOT_FOUND" && typeof err.url === "string") {
    if (!err.url.startsWith("file:")) return null;
    const cut = err.url.search(/[?#]/);
    if (cut >= 0) suffix = err.url.slice(cut);
    try { missing = fileURLToPath(cut < 0 ? err.url : err.url.slice(0, cut)); } catch { return null; }
  } else if (code === "MODULE_NOT_FOUND" && (typeof err.path === "string" || isEntry)) {
    const m = CJS_NOT_FOUND.exec(String(err.message).split("\n", 1)[0]);
    if (!m || !isAbsolute(m[1])) return null;
    missing = m[1];
    if (m[2]) probe = true;
  } else if (code === "MODULE_NOT_FOUND") {
    // A subpath into an `exports`-less package (`pkg/dist/x`), named by specifier only.
    if (isPath || specifier.startsWith("#") || typeof lookupPaths !== "function") return null;
    try { paths = lookupPaths(); } catch { return null; }
    probe = true;
  } else if (code === "ERR_MODULE_NOT_FOUND" ||
             (code === "ERR_INTERNAL_ASSERTION" && String(err.message).includes("ERR_MODULE_NOT_FOUND"))) {
    if (isPath || specifier.startsWith("#")) return null;
  } else {
    return null;
  }
  try {
    const path = nubNative.resolveOutDirSource(missing, specifier, parentPath || "", probe,
      RUNTIME_TSCONFIG, paths);
    return path ? { path, suffix } : null;
  } catch {
    return null;
  }
}

// Would `require()`-ing this resolved TS file need Node's require(esm)? An
// ESM-syntax `.ts`/`.mts` (or a `.ts` in a `type: module` package) transpiles to
// ESM, which `require()` can only load via require(esm). On the compat tier that
// path is the loader-worker's CJS translator, which on Node below the #60380 fix
// crashes cryptically (`cjsCache.get(job.url)` is undefined) instead of erroring.
// The compat CJS shim calls this so it can surface a clean ERR_REQUIRE_ESM
// instead. (`.cts` is always CommonJS → false; non-transpiled extensions → false.)
export function requireTargetIsEsm(filePath, ext, { commonJsForRequire = false } = {}) {
  if (ext === ".cts") return false;
  if (!TRANSPILE_EXTS.has(ext)) return false;
  let source;
  try { source = readFileSync(filePath, "utf8"); } catch { return false; }
  if (ext !== ".mts" && moduleFormatFor(ext, getPackageType(dirname(filePath)), filePath, source) !== "module") {
    return false;
  }
  return !commonJsForRequire || detectModuleInfo(filePath, source, langFor(ext)).blocksCommonjs;
}

// ── Module-format detection ─────────────────────────────────────────
// The oxc `lang` for a transpiled extension: the project's `loader` config wins
// where it turns JSX on (`tsx`/`jsx`), otherwise the extension decides. Shared by
// the format probe and the transform itself so the parse that DECIDES the format
// and the parse that PRODUCES the output can never disagree about what a file is.
// The one pairing this would silently discard — `ts` on `.tsx`/`.jsx`, which
// still parses as JSX — is refused by the config parser (`validate_loader`), so
// reaching the extension fallback here always means the config asked for nothing
// different, never that a request was dropped.
function langFor(ext) {
  const configuredLoader = RUNTIME_LOADER[ext];
  return configuredLoader === "tsx" || configuredLoader === "jsx"
    ? configuredLoader
    : ext === ".tsx" ? "tsx" : ext === ".jsx" ? "jsx" : "ts";
}

// Both signals nub needs to read off a file's syntax — the absent-`type` module
// format and the Stage-3-decorator guard — come from ONE native call into nub's
// N-API addon (`detectModuleInfo`, the oxc parser compiled in-process). There is
// no JS parser package anymore: `oxc-parser` (ESM-only, which used to need
// `require(esm)` on the fast tier and a dynamic-`import()` `ensureParser()` dance
// on the 18.19 compat tier) is gone, and with it the whole "is require(esm)
// available here?" fork. The native call is synchronous and works identically on
// every supported Node, so there is nothing to preload and no async warm-up — the
// former `ensureParser()` export is removed (its compat-tier callers just stop
// calling it). Used only for ambiguous extensions / the decorator guard; explicit
// `type` and `.mts`/`.cts` short-circuit before the parser runs.
function detectModuleInfo(filePath, source, lang) {
  // Addon missing (should never happen in a real install): default to ESM for
  // format (the common case) and "no decorators" for the guard — the same fallback
  // the old oxc-parser-unavailable branches used.
  if (!nubNative) return { hasValueEsmSyntax: true, hasDecorators: false, transformableSyntax: false };
  try {
    return nubNative.detectModuleInfo(filePath, source, lang);
  } catch {
    // Unparseable → CJS for format + no decorators (the transpile/V8 surfaces the
    // real error), matching the old per-call catch blocks. `transformableSyntax:
    // false` is the SAFE plain-JS default — the verbatim path hands the raw bytes
    // back, so V8 surfaces the real syntax error exactly where Node would.
    return { hasValueEsmSyntax: false, hasDecorators: false, transformableSyntax: false };
  }
}

// The format Node's default load gives a `file:` URL, by the rules of its
// `get_format.js`: `.cjs`, `.mjs` and `.json` by extension, and a `.js` or
// extensionless file by its package's `type` or, with none, by its syntax. An
// extensionless WebAssembly binary is `wasm`. Null for any other extension, which
// Node gives a format only behind a flag or refuses.
export function nodeFileFormat(url) {
  if (!isFileUrl(url)) return null;
  const filePath = fileURLToPath(url);
  const base = filePath.slice(Math.max(filePath.lastIndexOf("/"), filePath.lastIndexOf("\\")) + 1);
  const dot = base.lastIndexOf(".");
  const ext = dot > 0 ? base.slice(dot) : "";
  if (ext === ".cjs") return "commonjs";
  if (ext === ".mjs") return "module";
  if (ext === ".json") return "json";
  if (ext !== ".js" && ext !== "") return null;
  const type = nodePackageType(dirname(filePath));
  if (ext === ".js" && (type === "commonjs" || type === "module")) return type;
  if (ext === "" && type === "commonjs") return "commonjs";
  let source;
  try { source = readFileSync(filePath); } catch { return null; }
  if (ext === "" && source.length >= 4 && source[0] === 0 && source[1] === 0x61 &&
      source[2] === 0x73 && source[3] === 0x6d) {
    return "wasm";
  }
  if (ext === "" && type === "module") return "module";
  return moduleFormatFor(".js", undefined, filePath, source.toString("utf8"));
}

// The `type` of the package.json Node's package scope lookup finds for `dir`: the
// nearest one, never past a `node_modules` directory, so a file in `node_modules`
// with no package.json of its own has no type.
function nodePackageType(dir) {
  for (let current = dir; ; ) {
    const name = current.slice(Math.max(current.lastIndexOf("/"), current.lastIndexOf("\\")) + 1);
    if (name === "node_modules") return undefined;
    const pkgPath = join(current, "package.json");
    if (fileExists(pkgPath)) {
      try {
        return JSON.parse(readFileSync(pkgPath, "utf8").replace(/^\uFEFF/, "")).type;
      } catch {
        return undefined;
      }
    }
    const parent = dirname(current);
    if (parent === current) return undefined;
    current = parent;
  }
}

// Map a transpiled file's extension + nearest package.json "type" to the module
// format Node's loader should use. `.mts`/`.cts` are explicit; an explicit
// `type` is authoritative; otherwise (ambiguous) we detect from source syntax —
// full Node parity (`--experimental-detect-module`), so a CJS-syntax `.ts` with
// no `type` runs as CJS on nub exactly as on Node. See internal/runtime/module-format.md.
// `.mjs`→module / `.cjs`→commonjs are explicit (mirroring `.mts`/`.cts`), so the
// plain-JS gate gets the right format without a needless detect.
export function moduleFormatFor(ext, pkgType, filePath, source) {
  return moduleFormatWithInfo(ext, pkgType, filePath, source).format;
}

// Same format decision as moduleFormatFor, but ALSO returns the `ModuleInfo`
// (`detectModuleInfo`) result when a parse was needed — `{ format, info }`, with
// `info` null on the no-parse short-circuits (`.mts`/`.mjs`/`.cts`/`.cjs`, explicit
// `type`). loadTranspile uses this so its ONE parse serves BOTH readers — the
// format decision (`hasValueEsmSyntax`) and the Stage-3 decorator guard
// (`hasDecorators`) — instead of `moduleFormatFor` + `hasDecoratorSyntax` each
// parsing the same source. On a short-circuit (`info` null) no parse happened, so
// the decorator guard runs its own single parse: still ≤1 detect per file.
function moduleFormatWithInfo(ext, pkgType, filePath, source) {
  if (ext === ".mts" || ext === ".mjs") return { format: "module", info: null };
  if (ext === ".cts" || ext === ".cjs") return { format: "commonjs", info: null };
  if (pkgType === "module") return { format: "module", info: null };
  if (tsconfigEmitsCommonJs(ext, pkgType, filePath)) {
    // What CommonJS cannot express (top-level `await`, `import.meta`, import
    // phases) runs as an ES module, as it did before the CommonJS emit existed,
    // rather than failing to compile.
    const info = detectModuleInfo(filePath, source, langFor(ext));
    return { format: info.blocksCommonjs ? "module" : "commonjs", info, emit: !info.blocksCommonjs };
  }
  if (pkgType === "commonjs") return { format: "commonjs", info: null };
  const info = detectModuleInfo(filePath, source, langFor(ext));
  return { format: info.hasValueEsmSyntax ? "module" : "commonjs", info };
}

// ── CommonJS emit (`"module": "commonjs"`) ──────────────────────────
// A `.ts`/`.tsx` file whose tsconfig says `"module": "commonjs"`, outside a
// `"type": "module"` package, runs as the CommonJS `tsc` would emit for it: its
// `import`/`export` compile to `require`/`exports` (nub-native `cjs.rs`), so
// `__dirname`, `require` and `module` work, as they do under ts-node. This
// overrides both Node's syntax detection (no `"type"`) and an explicit
// `"type": "commonjs"`, where Node would refuse the `import` outright. `.mts` and
// `.cts` keep their extension's format, and `node16`/`nodenext` keep Node's rules.
function tsconfigEmitsCommonJs(ext, pkgType, filePath) {
  if (!commonJsEmit || (ext !== ".ts" && ext !== ".tsx") || pkgType === "module") return false;
  const module_ = getTsconfigForDir(dirname(filePath)).compilerOptions?.module;
  return typeof module_ === "string" && module_.toLowerCase() === "commonjs";
}

// The emit's `require()` calls need Nub's `require()` side: TypeScript, extension
// probing, `paths`. Where it is not installed (`@nubjs/runner/esm`, `require(esm)`
// turned off under the CLI), these files run as ES modules, as before the emit.
let commonJsEmit = true;
export function setCommonJsEmit(on) {
  commonJsEmit = on;
}

// The same question for a load hook holding only a URL: is this file's output the
// CommonJS emit? Decided by the same `moduleFormatWithInfo` call loadTranspile makes.
export function emitsCommonJs(url) {
  const ext = extname(url);
  if (ext !== ".ts" && ext !== ".tsx") return false;
  const filePath = fileURLToPath(url);
  const pkgType = getPackageType(dirname(filePath));
  if (!tsconfigEmitsCommonJs(ext, pkgType, filePath)) return false;
  let source;
  try { source = readFileSync(filePath, "utf8"); } catch { return false; }
  return moduleFormatWithInfo(ext, pkgType, filePath, source).emit === true;
}

// ── ES module importers of the CommonJS emit ────────────────────────
// A file compiled to CommonJS is always run by Node's CommonJS loader, as `tsc`'s
// output is under plain Node: a `require()` loads it there directly, and an
// `import` of it (from an ES module, the entry run through the ES module loader,
// a dependency) gets this facade instead of the CommonJS source. Handing the ES
// module loader CommonJS source made it run the file in its wrapper for imported
// CommonJS, whose `require()` is not Node's: import-in-the-middle (Sentry,
// OpenTelemetry) wrapped every module that `require()` reached and then failed to
// link them, a symlinked file loaded twice, and an ES module importer saw
// `{ default: { __esModule, default } }` where it saw the default before.
//
// The facade loads the file through the main thread's `Module._load` (preload-common
// `installCommonJsLoader`, as the entry when it is the program's main), then exports
// what the file's ES module source exports, read off the emit's
// `//# nubCjsExports=` comment: each name, `default` only where the file has one,
// and `export * from` for each star source, resolved the way the emit's `require()`
// resolves it so both reach one copy. The bindings are a snapshot taken when the
// file finishes running, as Node's own import of CommonJS takes them. `export =`
// replaces `module.exports`, which is then the default and nothing else.
//
// An ES module runs what it imports before its own body, so a star source would run
// before the file and its other imports. Where one is not an ES module, the load
// sits in a `data:` module imported ahead of it, and the file's `require()` runs it
// in place. An ES module star source stays ahead of the load: the file's `require()`
// of it, inside that graph, would be a cycle Node refuses.
export const COMMONJS_LOADER = "nub.loadCommonJs";
export const MANIFEST_PREFIX = "//# nubCjsExports=";
export function commonJsFacade(url, code) {
  __ensureBuiltins();
  const at = code.lastIndexOf(MANIFEST_PREFIX);
  if (at < 0) return null;
  const end = code.indexOf("\n", at);
  let manifest;
  try {
    manifest = JSON.parse(code.slice(at + MANIFEST_PREFIX.length, end < 0 ? code.length : end));
  } catch {
    return null;
  }
  const filePath = fileURLToPath(url);
  const loadFile = `globalThis[Symbol.for(${JSON.stringify(COMMONJS_LOADER)})](${JSON.stringify(filePath)})`;
  const stars = manifest.assign ? [] : manifest.stars.map((source) => starTarget(source, filePath)).filter(Boolean);
  const first = stars.filter(runsAsEsModule);
  const after = stars.filter((target) => !first.includes(target));
  const lines = first.map((target) => `export * from ${JSON.stringify(target)};`);
  lines.push(after.length === 0
    ? `const m = ${loadFile};`
    : `import m from ${JSON.stringify(`data:text/javascript,${encodeURIComponent(`export default ${loadFile};`)}`)};`);
  if (manifest.assign) {
    lines.push("export default m;");
    return lines.join("\n");
  }
  const names = manifest.names.filter((name) => typeof name === "string");
  names.forEach((name, i) => {
    lines.push(`const e${i} = m[${JSON.stringify(name)}];`);
    lines.push(`export { e${i} as ${JSON.stringify(name)} };`);
  });
  for (const target of after) lines.push(`export * from ${JSON.stringify(target)};`);
  return lines.join("\n");
}

// The load result an `import` of a transpiled file gets: the facade in place of the
// CommonJS emit, anything else as it stands.
export function forImport(url, result) {
  if (!result || result.format !== "commonjs" || typeof result.source !== "string") return result;
  const facade = commonJsFacade(url, result.source);
  return facade === null ? result : { format: "module", source: facade, responseURL: url, shortCircuit: true };
}

// Whether a star source's URL loads as an ES module rather than through Node's
// CommonJS loader.
function runsAsEsModule(url) {
  if (!isFileUrl(url)) return false;
  try {
    const ext = extname(url);
    const filePath = fileURLToPath(url);
    const pkgType = ext === ".mts" || ext === ".cts" ? undefined : getPackageType(dirname(filePath));
    return moduleFormatFor(ext, pkgType, filePath, readFileSync(filePath, "utf8")) === "module";
  } catch {
    return false;
  }
}

// Where the emit's `require()` of an `export *` source lands, as a URL the facade
// can re-export from; null where it lands nowhere a module can (a missing file,
// which the emit's own `require()` reports when the file runs).
function starTarget(source, filePath) {
  if (source.startsWith("node:") || module.isBuiltin(source)) {
    return source.startsWith("node:") ? source : `node:${source}`;
  }
  try {
    const resolved = resolveCjsPath(source, filePath, undefined);
    if (typeof resolved === "string") return pathToFileURL(cjsRealPath(resolved)).href;
    return pathToFileURL(createRequire(filePath).resolve(source)).href;
  } catch (err) {
    // The loader thread's `require` has no `_resolveFilename` patch to fall back
    // to a package's `import` target, as the emit's `require()` does.
    const esm = err && err.code === "ERR_PACKAGE_PATH_NOT_EXPORTED" ? importOnlyExport(source, filePath) : null;
    return esm ? pathToFileURL(esm).href : null;
  }
}

// `esModuleInterop` as `tsc` applies it to this project. An explicit value wins.
// Absent, its default depends on the compiler: TypeScript 6 turned it on, and 5
// and earlier left it off, so the project's own `typescript` decides, read from
// the nearest `node_modules` above its tsconfig. With none found, on, which is
// also how Node's own `import` of CommonJS behaves.
const interopDefaultCache = new Map();
function esModuleInteropFor(tsconfig) {
  const explicit = tsconfig.compilerOptions?.esModuleInterop;
  if (typeof explicit === "boolean") return explicit;
  const key = tsconfig.path || "";
  if (interopDefaultCache.has(key)) return interopDefaultCache.get(key);
  let interop = true;
  let dir = tsconfig.path ? dirname(tsconfig.path) : null;
  while (dir) {
    const manifest = join(dir, "node_modules", "typescript", "package.json");
    if (fileExists(manifest)) {
      try {
        const major = Number.parseInt(JSON.parse(readFileSync(manifest, "utf8")).version, 10);
        if (major < 6) interop = false;
      } catch {}
      break;
    }
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  interopDefaultCache.set(key, interop);
  return interop;
}

// The Stage-3-decorator rejection diagnostic. oxc does not lower TC39 Stage 3
// decorators yet (oxc-project/oxc#9170) — it passes the `@decorator` syntax
// through verbatim with errors:[], so without this check V8 throws a bare
// `SyntaxError: Invalid or unexpected token`. See internal/runtime/stage3-decorators.md.
function stage3DecoratorError(filePath) {
  return new Error(
    `Nub: Stage 3 decorators are not supported by the transpiler yet.\n` +
    `This is an upstream limitation in oxc (oxc-project/oxc#9170).\n` +
    `  in ${filePath}\n\n` +
    `Workarounds:\n` +
    `  1. Set "decorators": "legacy" in nub.jsonc, or set\n` +
    `     "experimentalDecorators": true in tsconfig.json\n` +
    `     (the shape NestJS / TypeORM / class-validator are written against).\n` +
    `  2. Wait for Stage 3 decorator support in oxc; tracked upstream at\n` +
    `     https://github.com/oxc-project/oxc/issues/9170.\n\n` +
    `See: https://www.typescriptlang.org/tsconfig/#experimentalDecorators`,
  );
}

// Does the source contain TC39 decorator syntax (`@expr` on a class or class
// member)? Used ONLY when legacy decorators are off, to surface a clear
// diagnostic instead of oxc's verbatim passthrough → V8 SyntaxError. The cheap
// `source.includes("@")` pre-filter in the caller keeps decorator-free files off
// the native parser. The walk now happens in Rust (detectModuleInfo's AST visit).
function hasDecoratorSyntax(filePath, source, lang) {
  return detectModuleInfo(filePath, source, lang).hasDecorators;
}

// ── Transpile cache ─────────────────────────────────────────────────
// The transpile cache — `cacheGet` + transform-on-miss + post-processing
// (CJS empty-export strip, inline sourceMap, `//# sourceURL=`) + `cacheSet` — is
// ONE native call now (nub-native `transformCached`): the cache key (NUB_VERSION
// is the sole version component — a new release ships any emit change + a rebuilt
// addon), the 16-hex integrity prefix, the `c`/`m` format byte, and the atomic
// `*.tmp`-then-rename write all live in Rust, byte-identical to the old JS cache so
// warm caches survive. This JS file keeps only (a) the cache enable/disable signal
// and (b) the cache directory it passes IN, so the policy stays in JS and native
// just does the I/O against the dir nub hands it.
//
// Disable the transpile cache when (a) the permission model is active (writing a
// cache file may not be granted), or (b) the user set `NODE_COMPILE_CACHE=0` —
// Node's compile-cache disable signal, which nub honors as "no caching in this
// pipeline" (one knob for both V8's compile cache and nub's transpile cache; no
// nub-specific env var). Per internal/runtime/transpile-cache.md (the maintainer 2026-05-18).
const CACHE_DISABLED =
  process.permission?.has !== undefined || process.env.NODE_COMPILE_CACHE === "0";
// Resolved lazily (memoized) rather than at module eval, because on the floor the
// node:path builtins it needs aren't bound until __ensureBuiltins() runs on first
// hook use. `null` = disabled / no writable dir; a false `cacheDirResolved` means
// "not yet computed".
let cacheDir = null;
let cacheDirResolved = false;
// nub's cache ROOT (`<cache>/nub`), computed WITHOUT creating anything, so the
// sweep-due probe and the compile-cache check can name a directory without a
// mkdir side effect on every startup.
function cacheRoot() {
  const base = process.env.XDG_CACHE_HOME || (process.env.HOME ? join(process.env.HOME, ".cache") : null);
  return base ? join(base, "nub") : null;
}
function getCacheDir() {
  if (cacheDirResolved) return cacheDir;
  cacheDirResolved = true;
  if (CACHE_DISABLED) return cacheDir;
  __ensureBuiltins();
  const root = cacheRoot();
  if (root) {
    cacheDir = join(root, "transpile");
    try { mkdirSync(cacheDir, { recursive: true }); } catch { cacheDir = null; }
  }
  return cacheDir;
}

// ── Bounded-cache maintenance ───────────────────────────────────────
const CACHE_MAX_BYTES = 512 * 1024 * 1024; // 512 MiB — bounds runaway growth, not normal use
const SWEEP_INTERVAL_MS = 24 * 60 * 60 * 1000; // ≤ one sweep per day

// Is a sweep DUE right now? Deliberately cheap and side-effect-free: one
// `statSync` against a path built without `mkdir`, loading no module the preload
// has not already loaded. The caller uses this to decide whether to schedule the
// sweep AT ALL, which is what lets the scheduled work be ref'd instead of
// unref'd — see preload.cjs for why that mattered.
//
// It deliberately does NOT test for the main thread. The tempting cheap test —
// "is worker_threads in `process.moduleLoadList`?" — is simply WRONG here:
// nub's own preload already pulls worker_threads in on the MAIN thread
// (verified), so it reports every run as a worker and nothing ever sweeps.
// `maybeSweepCache` asks `isMainThread` authoritatively, so the worst a worker
// thread costs is one statSync and a scheduled immediate that no-ops.
export function sweepDue() {
  if (CACHE_DISABLED) return false;
  __ensureBuiltins();
  const root = cacheRoot();
  if (!root) return false;
  const s = statSync(join(root, "transpile", ".sweep"), { throwIfNoEntry: false });
  return !s || Date.now() - s.mtimeMs >= SWEEP_INTERVAL_MS;
}

export function maybeSweepCache() {
  __ensureBuiltins();
  const dir = getCacheDir();
  if (!dir) return;
  // Workers inherit this preload (via execArgv); only the main thread sweeps.
  try {
    if (!__require("node:worker_threads").isMainThread) return;
  } catch {
    return;
  }
  const sentinel = join(dir, ".sweep");
  const s = statSync(sentinel, { throwIfNoEntry: false });
  if (s && Date.now() - s.mtimeMs < SWEEP_INTERVAL_MS) return;
  try {
    writeFileSync(sentinel, "");
  } catch {
    return;
  }
  // nub's OWN default V8 compile-cache dir gets the same daily treatment. The
  // Rust spawn layer creates it and points NODE_COMPILE_CACHE at it for every
  // augmented run (spawn.rs `default_compile_cache_dir`), it gains an entry per
  // distinct module path plus a whole subdirectory per Node build, and nothing
  // ever removed any of it — 6.9 GB across ~594k files after ~12 days on a
  // working machine. Swept ONLY when NODE_COMPILE_CACHE is exactly nub's own
  // dir: a dir the USER chose is theirs, and nub must not evict from it.
  const root = cacheRoot();
  const ownCompileCache = root ? join(root, "v8-compile-cache") : null;
  const compileDir =
    ownCompileCache && process.env.NODE_COMPILE_CACHE === ownCompileCache ? ownCompileCache : null;
  import("./cache-evict.mjs")
    .then((m) => {
      // Below Node 22.3 the module cannot reach `process.getBuiltinModule`; hand it
      // the same createRequire-backed getter this file uses. See cache-evict.mjs's
      // no-static-imports note.
      m.setBuiltinGetter(__getBuiltin);
      m.sweepCache(dir, CACHE_MAX_BYTES);
      if (compileDir) m.sweepCompileCache(compileDir, CACHE_MAX_BYTES);
    })
    .catch(() => {});
}

// ── Runtime V8 flags (`Mitigation::RuntimeV8Flag`) ──────────────────
// A V8 syntax flag nub does NOT put on argv. The Rust spawn layer names it in
// `__NUB_RUNTIME_V8_FLAGS` (`<node-version> <flag>…`, flags.rs RUNTIME_V8_FLAGS_ENV)
// and both load hooks route every result through `noteRuntimeV8FlagSource`, which
// turns the flag on with `v8.setFlagsFromString` the first time a source uses the
// syntax. V8 consults such a flag per parse (`v8_flags.js_defer_import_eval` is read
// in the parser alone, with an empty bootstrapper hook) and Node runs V8 with
// `--no-freeze-flags-after-init`, so a flip made before the hook returns is in force
// when Node compiles that module — verified on 26.4.0 and 26.7.0, identical deferral
// to the argv flag.
//
// What it buys: a V8 flag that is non-default at STARTUP enters V8's flag hash, and
// the code cache Node embeds for its own internals is keyed on that hash, so every
// builtin compiled after startup (`node:http`, `crypto`, `zlib`, …) is rejected and
// rebuilt from source — ~20 ms for a program loading those, measured on 26.7.0. The
// flip charges that only to a program that actually uses the syntax, and only for
// the internals loaded after it. The flag also never appears in `process.execArgv`,
// where forwarding it into a Worker once killed a Next.js 16 + Turbopack build.
//
// Every Nub launch sets or removes the var, so a child that re-enters Nub carries its
// own decision; it is NOT deleted here, so a process that makes no such decision — a
// Worker, the `module.register` loader worker, a child spawned by absolute path —
// starts from a copy of this env and gets the feature too. Two guards close the gaps
// inheritance leaves: a polarity already on this process's own `process.execArgv`
// wins, either sign (V8 has the flag, or the user negated it, and the parent's signal
// must not override that); and the version stamp makes a descendant on a different
// Node (an inherited-NODE_OPTIONS grandchild) ignore a set computed for another
// binary, because a flag V8 does not know is an "Error: unrecognized flag" on stderr.
// `v8_flags` is process-global, so one flip from any thread serves every isolate.
// Node documents a post-init flag change as unsupported; for a flag the parser reads
// as one bool at the `import` token, the exposure is a benign race with a worker
// parsing concurrently, which sees the old value for that one parse.
//
// Detection is textual. The static form is always `import defer * as` — V8 allows
// `defer` with a namespace import only — so the pattern requires the `*`, which
// keeps prose that merely names the two words (a comment, a docs string) from
// arming the flag. Whitespace or comments between the tokens still match. A false
// positive that survives (the three tokens inside a string) only recreates the
// state every program had when the flag rode argv. The dynamic form
// `import.defer()` is NOT matched, on purpose: it aborts the process on every 26.x
// measured (a V8 fatal in Node's phase wiring), so a program that uses only that
// form keeps bare Node's catchable SyntaxError.
const TOKEN_GAP = String.raw`(?:\s|/\*[\s\S]*?\*/|//[^\n]*\n)`;
const IMPORT_DEFER_RE = new RegExp(String.raw`\bimport${TOKEN_GAP}+defer${TOKEN_GAP}*\*`);
const RUNTIME_V8_FLAG_DETECTORS = {
  "--js-defer-import-eval": sourceUsesImportDefer,
};
// Formats whose source Node compiles as an ES module. `import defer` is module-only
// syntax, so a CommonJS, JSON or wasm result can never need the flip; a null format
// is still undecided and is scanned.
const ESM_FORMATS = new Set(["module", "module-typescript", "typescript"]);

// The source as a string, or null when a byte-level scan for `needle` misses — so a
// file that cannot match is never decoded.
function sourceText(source, needle) {
  if (typeof source === "string") return source.includes(needle) ? source : null;
  let buf = null;
  if (ArrayBuffer.isView(source)) {
    buf = Buffer.from(source.buffer, source.byteOffset, source.byteLength);
  } else if (source instanceof ArrayBuffer) {
    buf = Buffer.from(source);
  }
  return buf !== null && buf.includes(needle) ? buf.toString("utf8") : null;
}

// Whether `source` (string, Buffer, TypedArray or ArrayBuffer) carries a static
// `import defer` declaration.
export function sourceUsesImportDefer(source) {
  const text = sourceText(source, "defer");
  return text !== null && IMPORT_DEFER_RE.test(text);
}

// `-e`/`-p` code never passes through a load hook, so it is scanned once at
// arm time: the preload runs before Node compiles the eval string.
function evalSourceFromExecArgv(execArgv) {
  if (!Array.isArray(execArgv)) return null;
  for (let i = 0; i < execArgv.length; i++) {
    const arg = execArgv[i];
    if (typeof arg !== "string") continue;
    if (arg === "-e" || arg === "--eval" || arg === "-p" || arg === "--print" || arg === "-pe" || arg === "-ep") {
      return i + 1 < execArgv.length && typeof execArgv[i + 1] === "string" ? execArgv[i + 1] : null;
    }
    if (arg.startsWith("--eval=") || arg.startsWith("--print=")) return arg.slice(arg.indexOf("=") + 1);
  }
  return null;
}

// Flags still to turn on, or null once nothing is armed — the hot path is one null
// check per load. An array walked by index, never spread or iterated: the scan
// runs inside the load hook, after user code may have deleted
// `Array.prototype[Symbol.iterator]` (Node's own suite does, then imports).
let pendingRuntimeV8Flags = null;

function turnOnRuntimeV8Flag(flag) {
  const i = pendingRuntimeV8Flags.indexOf(flag);
  if (i !== -1) pendingRuntimeV8Flags.splice(i, 1);
  if (pendingRuntimeV8Flags.length === 0) pendingRuntimeV8Flags = null;
  try {
    __getBuiltin("node:v8").setFlagsFromString(flag);
  } catch {
    // The module then fails exactly as it would on bare Node.
  }
}

// Route a load result through the runtime-flag scan and hand it back unchanged.
export function noteRuntimeV8FlagSource(result) {
  if (pendingRuntimeV8Flags === null || result == null || result.source == null) return result;
  if (result.format != null && !ESM_FORMATS.has(result.format)) return result;
  const flags = pendingRuntimeV8Flags.slice();
  for (let i = 0; i < flags.length; i++) {
    if (RUNTIME_V8_FLAG_DETECTORS[flags[i]](result.source)) turnOnRuntimeV8Flag(flags[i]);
  }
  return result;
}

{
  const raw = process.env.__NUB_RUNTIME_V8_FLAGS;
  if (raw) {
    const [stampedVersion, ...flags] = raw.split(" ").filter(Boolean);
    const execArgv = Array.isArray(process.execArgv) ? process.execArgv : [];
    const armed = stampedVersion === process.versions.node
      ? flags.filter((flag) =>
          Object.hasOwn(RUNTIME_V8_FLAG_DETECTORS, flag) &&
          !execArgv.includes(flag) && !execArgv.includes(`--no-${flag.slice(2)}`))
      : [];
    if (armed.length > 0) {
      pendingRuntimeV8Flags = armed;
      const evalSource = evalSourceFromExecArgv(execArgv);
      if (evalSource !== null) noteRuntimeV8FlagSource({ format: "module", source: evalSource });
    }
  }
}

// ── Transpile ───────────────────────────────────────────────────────
// Transpile a TS/JSX file to JS, returning `{ format, source, shortCircuit }` in
// the shape both hook tiers hand back to Node. Format is detected (not derived
// from extension alone), so a CommonJS-syntax `.ts` is reported `commonjs` — the
// fix that makes `require()` of a TS file work on the compat tier, where Node's
// CJS translator loads it via this hook and keys on the returned format.
// `commonJsForRequire`: the file is a static import of compiled output, which the
// emit made a `require()`, on a Node whose `require()` of an ES module cannot run
// Nub's hooks for that module's own imports (below 22.15 and 23.5) or cannot load
// one at all. An ES module file is then compiled to CommonJS, as a
// `"module": "commonjs"` file is, unless it uses what CommonJS cannot express. An
// `import` of the same file still loads it as an ES module.
export function loadTranspile(url, ext, source, { commonJsForRequire = false } = {}) {
  __ensureBuiltins();
  const filePath = fileURLToPath(url);
  source ??= readFileSync(filePath, "utf8");
  const dir = dirname(filePath);
  // The transform-relevant compilerOptions slice + the byte-for-byte cache-key
  // component (`tsconfigHash`) both come from the native tsconfig reader.
  const { compilerOptions: co, tsconfigHash } = getTsconfigForDir(dir);

  // The nearest package.json `type` decides the format of an ambiguous extension
  // (.ts/.tsx/.jsx); .mts/.cts are explicit so its lookup is skipped. The chosen
  // format is folded into the cache key (and the entry's leading byte) by native.
  const pkgType = ext === ".mts" || ext === ".cts" ? undefined : getPackageType(dir);
  // ONE detectModuleInfo parse for both the format decision and the decorator
  // guard below: `moduleInfo` is the parsed ModuleInfo when the format needed a
  // parse (ambiguous ext, no explicit `type`), else null (a no-parse short-circuit).
  let { format, info: moduleInfo, emit } = moduleFormatWithInfo(ext, pkgType, filePath, source);
  if (commonJsForRequire && format === "module") {
    moduleInfo ??= detectModuleInfo(filePath, source, langFor(ext));
    if (!moduleInfo.blocksCommonjs) {
      format = "commonjs";
      emit = true;
    }
  }

  const lang = langFor(ext);
  const cjs = emit
    ? {
        esModuleInterop: esModuleInteropFor(getTsconfigForDir(dir)),
        verbatimModuleSyntax: co?.verbatimModuleSyntax === true,
        clobber: isDependency(url) ? [] : clobberCommonJs(),
      }
    : undefined;

  const opts = {
    lang,
    sourceType: format === "commonjs" ? "commonjs" : "module",
    sourcemap: true,
    // Lower syntax newer than the 22.15 floor. Critically this downlevels
    // `using`/`await using` (Explicit Resource Management) — unparseable on Node
    // 22's V8 — into the vendored `@oxc-project/runtime/helpers/usingCtx` shape,
    // which resolves from Nub's distribution (resolveSpec step 1). Without a
    // target, oxc leaves `using` verbatim and Node 22 throws a SyntaxError. es2022 is the highest target
    // that still lowers `using` while leaving everything Node 22 already supports
    // (top-level await, class fields, private methods) untouched.
    target: "es2022",
    typescript: {},
    // Decorators default to OFF (Stage-3 mode), matching tsc: legacy semantics
    // and metadata are opt-in via tsconfig. See internal/runtime/non-erasable-syntax.md.
    decorator: co?.experimentalDecorators === true
      ? { legacy: true, emitDecoratorMetadata: co?.emitDecoratorMetadata === true }
      : undefined,
    cjs,
    // CommonJS output `require()`s its helpers by a name of Nub's own (see
    // HELPERS_SPECIFIER); ES module output imports `@oxc-project/runtime`.
    helpers: format === "commonjs" ? { moduleName: HELPERS_SPECIFIER } : undefined,
  };
  if (lang === "tsx" || lang === "jsx") {
    opts.jsx = {
      runtime: co?.jsx === "react" ? "classic" : "automatic",
      development: co?.jsx === "react-jsxdev",
      importSource: co?.jsxImportSource || "react",
    };
    if (co?.jsxFactory) opts.jsx.pragma = co.jsxFactory;
    if (co?.jsxFragmentFactory) opts.jsx.pragmaFrag = co.jsxFragmentFactory;
  }

  // Stage-3 decorators: oxc returns errors:[] and emits the `@decorator` syntax
  // verbatim, so the result-error check below never fires and V8 throws a bare
  // SyntaxError. When legacy mode is off and decorator syntax is present, reject
  // with the documented Option-A diagnostic instead. (Cheap `source.includes("@")`
  // pre-filter keeps decorator-free files off the native parser; runs BEFORE the
  // cache so the diagnostic surfaces even on what would be a warm hit.) Reuse the
  // `hasDecorators` flag from the format parse above when it ran (`moduleInfo`
  // non-null), so the ambiguous-ext + `@` path detects ONCE; on a no-parse
  // short-circuit (`.mts`/`.cts`/explicit `type`) it does its own single parse.
  if (co?.experimentalDecorators !== true && source.includes("@") &&
      (moduleInfo ? moduleInfo.hasDecorators : hasDecoratorSyntax(filePath, source, lang))) {
    throw stage3DecoratorError(filePath);
  }

  // cacheGet + transform-on-miss + post-process (CJS empty-export strip, inline
  // sourceMap, sourceURL append) + cacheSet — ALL native, byte-identical on-disk.
  // The cache key folds in ext + tsconfigHash + pkgType (same source, different
  // type → different format → distinct entry). `cacheDir: null/undefined` is the
  // JS enable/disable signal: native then skips all cache I/O and just transforms.
  const formatByte = format === "commonjs" ? "c" : "m";
  // The RAW configured loader, not `lang`: a non-TS/JSX loader (`text`, `json5`)
  // changes the output without changing `lang`, so the key must see it.
  // `cjs` too: its interop default comes from the installed TypeScript, which the
  // tsconfig hash cannot see.
  const runtimeHash = JSON.stringify({
    loader: RUNTIME_LOADER[ext] || null,
    tsconfig: RUNTIME_TSCONFIG || null,
    compilerOptions: RUNTIME_COMPILER_OPTIONS,
    cjs: cjs || null,
  });
  // process.version decides how the appended `//# sourceURL` is percent-encoded:
  // it is spelled to match THIS host's pathToFileURL, whose escape set widened
  // mid-release-line, so the same file has two valid spellings across hosts.
  // Native derives the band from it and folds that band into the cache key.
  const result = nubNative.transformCached(
    filePath, source, opts, ext, `${tsconfigHash || ""}\0${runtimeHash}`, pkgType || "", formatByte, getCacheDir() ?? undefined, process.version,
  );
  if (result.errors.length > 0) {
    const details = result.errors.map((e) => e.codeframe || e.message).join("\n\n");
    throw new Error(`Transpile error in ${filePath}:\n${details}`);
  }
  // `responseURL` is what an OUTER user hook keys on. Node's default load sets it
  // to the file URL, and tsx's load hook takes its CommonJS branch only when the
  // result `nextLoad` hands back carries a `file:` responseURL — without it, tsx
  // re-transformed a `.ts` file nub had already emitted as CJS in its ESM branch,
  // and `require` was undefined at run time (`tsx script.ts` under `nub run`).
  // Node itself defaults a missing responseURL to the URL, so only a hook layered
  // above nub's can observe the difference; every file-URL result nub
  // short-circuits carries it for that reason.
  return { format: result.format, source: result.code, responseURL: url, shortCircuit: true };
}

// Project-source plain JS (`.js`/`.mjs`/`.cjs`) gate. Returns a transpiled load
// result ONLY when the file carries syntax oxc lowers at nub's es2022 target
// (`using`/`await using`, a `v`-flag RegExp, or decorators); otherwise returns
// `null`, meaning "this file needs no transform — handle it with Node's OWN loader,
// exactly as a non-listed extension." This is why `.js`/`.mjs`/`.cjs` are NOT in
// TRANSPILE_EXTS: a no-op plain-JS file must take Node's native load path
// byte-for-byte (preserving the `commonjs-sync` relabel, require.cache, the
// require-of-ESM-syntax-`.cjs` error — all of which intercepting the file would
// break), and oxc would reformat it (quotes/semicolons/whitespace + a sourcemap
// footer) if we ran it through anyway. The verdict rides ONE parse (the same one
// `detectModuleInfo` does for format detection). node_modules is gated at the call
// sites (the byte-parity boundary). JSX-in-`.js` is out of scope for the syntax
// gate (lang is "ts", which does not parse JSX); use `.jsx`, or say so explicitly
// with a `loader` entry, which takes the unconditional path below instead.
export function maybeTranspilePlainJs(url, ext, source) {
  __ensureBuiltins();
  // An explicit `loader` entry pointing this extension at a code dialect moved it
  // into TRANSPILE_EXTS, which for every other member means "always compile". Only
  // a plain-JS extension can reach here, so this is true ONLY when the project
  // configured one, and it must not fall through to the syntax gate below: that
  // gate asks "does this file NEED lowering", answers no for JSX (it detects with
  // lang "ts", which cannot parse it), and hands raw JSX to Node for V8 to reject —
  // while the ESM path transpiles the same file on both tiers. The registration
  // loop deliberately skips `.js`/`.cjs` because this wrapper owns them, so there
  // is nothing else downstream to catch it.
  if (TRANSPILE_EXTS.has(ext)) return loadTranspile(url, ext, source);
  const filePath = fileURLToPath(url);
  try {
    source ??= readFileSync(filePath, "utf8");
  } catch {
    // Unreadable here → let Node's loader surface its own error.
    return null;
  }
  // lang "ts" parses all JS (a TS superset) but NOT JSX — JSX-in-.js is out of scope.
  const info = detectModuleInfo(filePath, source, "ts");
  if (!info.transformableSyntax && !info.hasDecorators) {
    return null; // no-op: Node's native loader handles it, byte-identical.
  }
  // Transformable: run the SAME pipeline as TS/JSX (target es2022 lowering, tsconfig,
  // source maps, the Stage-3 decorator guard, format detection, cache), reusing
  // the bytes already inspected by the gate.
  try {
    return loadTranspile(url, ext, source);
  } catch (err) {
    // #225: a plain-JS file the transformable verdict flagged (a `using` decl or
    // `v`-flag RegExp somewhere) but whose transform oxc then REJECTS — V8 tolerates
    // constructs oxc's stricter ES grammar forbids, e.g. `set x(v = []) {}` in pnpm
    // 11.x's bundled `pnpm.mjs`. Falling back to `null` hands the file to Node's
    // native loader running the ORIGINAL source: a V8-tolerated file runs, and a
    // GENUINELY broken one still surfaces V8's own SyntaxError at the same spot Node
    // would — so no real error is masked. Plain-JS only (the `.ts`/`.tsx`/`.jsx` path
    // keeps hard-erroring, since those MUST transpile to run); the cost is that
    // down-leveling is forfeited for THIS one file. The Stage-3 decorator diagnostic
    // is a deliberate nub error and must not be swallowed — a decorator file can't
    // run on V8 raw regardless, so re-throw nub's guidance.
    if (info.hasDecorators) throw err;
    return null;
  }
}

// ── Data-format imports ─────────────────────────────────────────────
function lazyRequire(pkg) {
  try { return __require(pkg); } catch {
    throw new Error(`Nub: importing this file requires the "${pkg}" package.\nInstall it: npm install ${pkg}`);
  }
}

function stripJsonComments(text) {
  let result = "", i = 0, inString = false, escape = false;
  while (i < text.length) {
    const ch = text[i];
    if (escape) { result += ch; escape = false; i++; continue; }
    if (inString) { if (ch === "\\") escape = true; if (ch === '"') inString = false; result += ch; i++; continue; }
    if (ch === '"') { inString = true; result += ch; i++; continue; }
    if (ch === "/" && text[i + 1] === "/") { while (i < text.length && text[i] !== "\n") i++; continue; }
    if (ch === "/" && text[i + 1] === "*") { i += 2; while (i < text.length && !(text[i] === "*" && text[i + 1] === "/")) i++; i += 2; continue; }
    result += ch; i++;
  }
  return result;
}

/// Every data extension either tier may serve — the built-ins plus whatever this
/// project's `loader` added. The classic `require.extensions` shim registers from
/// this so the CJS path covers exactly what the ESM path does; `dataExtsFor` still
/// decides per-URL which of them is live inside `node_modules`.
export function allDataExts() {
  return new Set([...Object.keys(BUILTIN_DATA_EXTS), ...Object.keys(PROJECT_DATA_EXTS)]);
}

/// The JavaScript expression a data module's default export is. Split out of
/// [`loadData`] so the classic `require()` handler resolves a file through the
/// SAME parser dispatch and the same `dataExtsFor` node_modules pinning — two
/// tiers cannot disagree about what a document means if only one function reads it.
///
/// Source text rather than a value, because the ESM path has to emit source and
/// JSON cannot spell NaN, -0, a BigInt, a Date or an own `__proto__` key. The
/// native parsers emit it in Rust, sharing that emitter with `nub compile`;
/// the JavaScript fallback goes through `toJsLiteral`, which matches it.
export function dataExpression(url, ext) {
  const raw = readFileSync(fileURLToPath(url), "utf8");
  const kind = dataExtsFor(url)[ext];
  if (kind === "txt") return JSON.stringify(raw);

  if (nubNative) {
    if (kind === "yaml") return nubNative.yamlToJs(raw);
    if (kind === "toml") return nubNative.tomlToJs(raw);
    if (kind === "json5") return nubNative.json5ToJs(raw);
    if (kind === "jsonc") return nubNative.jsoncToJs(raw);
    return "undefined";
  }
  let value;
  // `@iarna/toml` already returns a BigInt only past 2^53, and `yaml`'s
  // defaults are the core schema the native parser implements.
  if (kind === "yaml") value = lazyRequire("yaml").parse(raw);
  else if (kind === "toml") value = lazyRequire("@iarna/toml").parse(raw);
  else if (kind === "json5") value = lazyRequire("json5").parse(raw);
  else if (kind === "jsonc") value = JSON.parse(stripJsonComments(raw));
  return value == null ? "undefined" : toJsLiteral(value);
}

/// The JavaScript fallback's twin of the Rust emitter in `nub-data-formats`.
/// `@iarna/toml` marks a local date as `isDate` and a local time as `isTime`;
/// its `toISOString` then returns the forms the Rust side writes.
function toJsLiteral(v) {
  if (v === null || v === undefined) return "null";
  switch (typeof v) {
    case "number":
      return Object.is(v, -0) ? "-0" : String(v);
    case "bigint":
      return `${v}n`;
    case "boolean":
      return String(v);
    case "string":
      return JSON.stringify(v);
  }
  if (v instanceof Date) {
    return v.isTime ? JSON.stringify(v.toISOString()) : `new Date(${JSON.stringify(v.toISOString())})`;
  }
  if (Array.isArray(v)) return `[${v.map(toJsLiteral).join(",")}]`;
  const entries = Object.keys(v).map((k) => `${k === "__proto__" ? '["__proto__"]' : JSON.stringify(k)}:${toJsLiteral(v[k])}`);
  return `{${entries.join(",")}}`;
}

export function loadData(url, ext) {
  // Default export only. Data modules deliberately do NOT emit per-key named
  // exports: named imports of data are categorically un-typeable in TypeScript
  // (a `declare module "*.yaml"` wildcard has no per-key export index signature),
  // and default-only matches Node's own JSON modules. Consumers destructure the
  // default — `import cfg from "./c.yaml"; const { host } = cfg;` — which the
  // `@nubjs/types` `Record<string, unknown>` default type makes sound.
  const code = `export default ${dataExpression(url, ext)};\n`;
  return { format: "module", source: code, responseURL: url, shortCircuit: true };
}

// Import Text: `import s from "./any.file" with { type: "text" }` → the raw file
// contents as a default-export string, on ANY extension. This is nub's own
// implementation of the import-attribute text feature Node standardized upstream
// (translators.js textStrategy); it is attribute-KEYED (the load hooks call this
// when `context.importAttributes?.type === "text"`), orthogonal to the
// EXTENSION-keyed `.txt` data loader above. Semantics match Node's textStrategy:
// decode via TextDecoder (UTF-8, strips a leading BOM — unlike readFileSync utf8,
// which keeps it) and expose ONLY a `default` export (a named import errors, as on
// Node). shortCircuit so this fully owns the module and Node's own
// unknown-'text'-attribute validation never runs.
const __textDecoder = new TextDecoder();
export function readTextImport(filePath) {
  return __textDecoder.decode(readFileSync(filePath));
}
export function loadTextImport(url) {
  const text = readTextImport(fileURLToPath(url));
  return { format: "module", source: `export default ${JSON.stringify(text)};\n`, responseURL: url, shortCircuit: true };
}
