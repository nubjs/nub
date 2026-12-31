// Shared preload machinery for BOTH tiers — CommonJS, zero top-level await.
//
// The fast tier (Node 22.15+, minus 23.0–23.4) loads this from a `--require` CJS
// preload (preload.cjs) so Node keeps its synchronous `Module.runMain` CJS entry path
// (top-level `executionAsyncId()===1`, sync exception origin, `require.main.id`
// `'.'`, `module.parent` `null`) — all of which the old `--import` ESM preload
// broke by forcing eager ESM-loader init that routed even a CJS entry through the
// async ESM module-job (R1). The compat tier (18.19–22.14 and 23.0–23.4) loads this from its
// async `--import` preload.mjs and reuses the same hook/require/watch/Temporal
// logic; only hook REGISTRATION differs (sync `module.registerHooks` on the fast
// tier vs async `module.register` loader worker on compat), which each entry owns.
//
// EVERYTHING here is synchronous and import-of-transform-core is a plain
// `require()` — transform-core.mjs has no top-level await and is require(esm)-able
// on the fast tier; the compat entry passes its already-imported core bindings in
// (it imported them as ESM), so this module never require()s the core there.

const {
  ArrayIsArray,
  ArrayPrototypeIncludes,
  ArrayPrototypeJoin,
  ArrayPrototypeSome,
  ArrayPrototypePush,
  ArrayPrototypeSplice,
  AtomicsStore,
  Boolean,
  Date,
  Int32Array,
  JSONParse,
  JSONStringify,
  Map,
  MapPrototypeDelete,
  MapPrototypeGet,
  MapPrototypeSet,
  Number,
  ObjectCreate,
  ObjectDefineProperty,
  ObjectFreeze,
  ObjectGetOwnPropertyDescriptor,
  ObjectGetOwnPropertyNames,
  ObjectGetOwnPropertySymbols,
  ObjectHasOwn,
  ObjectKeys,
  Promise,
  PromisePrototypeThen,
  PromiseResolve,
  ReflectApply,
  RegExpPrototypeTest,
  Set,
  SetPrototypeAdd,
  SetPrototypeDelete,
  SetPrototypeHas,
  SharedArrayBuffer,
  String,
  StringPrototypeIncludes,
  StringPrototypeReplace,
  StringPrototypeReplaceAll,
  StringPrototypeSplit,
  StringPrototypeStartsWith,
  SymbolFor,
  SymbolToStringTag,
  WeakMap,
  WeakMapPrototypeDelete,
  WeakMapPrototypeGet,
  WeakMapPrototypeSet,
} = require("./primordials.cjs");
const { LOADER_OPTIONS, optionName, optionValues, splitNodeOptions, startupArgs } = require("./node-options.cjs");

const compileBootstrap = process[SymbolFor("nub.compile.bootstrap")];
const getBuiltin = typeof compileBootstrap?.getBuiltin === "function"
  ? compileBootstrap.getBuiltin
  : require;
const module_ = getBuiltin("node:module");
const { readdirSync, existsSync } = getBuiltin("node:fs");
const { fileURLToPath, pathToFileURL } = getBuiltin("node:url");
const { join, dirname, extname: pathExtname, isAbsolute: pathIsAbsolute, resolve: pathResolve } = getBuiltin("node:path");

// Hide nub's ARGV-only V8 flags from `process.execArgv`, FIRST — before any user
// code, and before anything here can hand the array out.
//
// Those flags are precisely the ones Node REFUSES in NODE_OPTIONS, which is why nub
// puts them on argv. But a lot of real tooling forwards `process.execArgv` into a
// Worker or into a child's NODE_OPTIONS, and Node then rejects nub's own flag with
// ERR_WORKER_INVALID_EXEC_ARGV and kills the build — that is exactly how a Next.js
// 16 + Turbopack build died on `--js-defer-import-eval`. V8 parses these flags at
// startup, so dropping them here keeps the feature ON while restoring the execArgv a
// plain-Node user would have seen. Only flags NUB injected are removed; a user's own
// `v8Flags` stay visible, because those are the user's choice to reason about. (The
// set is empty today — `--js-defer-import-eval` moved to a runtime flip, see
// transform-core `noteRuntimeV8FlagSource` — but the hygiene stays for any future
// argv-only row.)
// The flags have to be hidden on two boundaries, and no single channel spans both.
//
// The ENV VAR crosses a PROCESS boundary: the Rust spawn layer sets it on a Node it
// starts. Deleting it after use is what stops a descendant from hiding a flag its own
// user passed, so that hygiene stays.
//
// WORKER ENVIRONMENT DATA crosses a THREAD boundary, which the env var cannot. Node
// starts a worker from the process's REAL exec argv — flags and all — whatever the main
// thread filtered, so the worker has to filter again, and this preload runs there to do
// it. Three measured properties make this the right channel and an env copy the wrong
// one (verified on 18.19 and 26.7): it survives `new Worker(…, { env: {} })`, which
// REPLACES the environment outright and would otherwise strand that worker with the flags
// visible; it is transitive to nested workers; and it does NOT cross a process boundary,
// so a thread of this process is separated from a descendant structurally rather than by
// guesswork.
const ARGV_ONLY_FLAGS_KEY = "nub.argv-only-flags";
// A compiled artifact whose sealed graph cannot reach Worker or worker_threads has
// no second thread, so nothing can have written this channel and nobody can read
// what we publish to it — only the env var below carries flags into such a process.
// Asking anyway loads the builtin, and its subgraph is eight internal modules on
// every run. This module's EVALUATION is part of the compile preamble's static
// import graph, so no call-gating reaches that cost; the same signal and the same
// deliberately over-detecting build-time scan gate the preamble's own Worker branch.
// The record is published by the bootstrap's `--require`, ahead of any ESM here,
// and is absent outside a compiled artifact — so this reads false there and the
// load stays eager, which is the only behaviour an ordinary run ever had.
const workerless = compileBootstrap?.needsWorker === false;
try {
  const workerThreads = workerless ? null : getBuiltin("node:worker_threads");
  const fromEnv = process.env.__NUB_ARGV_ONLY_FLAGS;
  const injectedArgvFlags = fromEnv || workerThreads?.getEnvironmentData(ARGV_ONLY_FLAGS_KEY);
  if (injectedArgvFlags) {
    if (fromEnv) {
      delete process.env.__NUB_ARGV_ONLY_FLAGS;
      workerThreads?.setEnvironmentData(ARGV_ONLY_FLAGS_KEY, fromEnv);
    }
    const injected = new Set(String(injectedArgvFlags).split(" ").filter(Boolean));
    if (ArrayIsArray(process.execArgv)) {
      process.execArgv = process.execArgv.filter((arg) => !injected.has(arg));
    }
  }
} catch {
  // Never let execArgv hygiene break startup.
}

// Internal `__NUB_*` plumbing var carrying the running binary's version (set by
// the Rust spawn layer, coupled to preload injection). Read by installVersionMarker.
const VERSION_ENV = "__NUB_VERSION";

// Whether this Node natively supports import-text (`--experimental-import-text`,
// added Node 26.5.0 (#62300), backported to 24.19.0). Feature-DETECTED via the
// accepted-flag set rather than version-parsed — the flag is in
// `allowedNodeEnvironmentFlags` iff Node knows it. When true, the load hook steps
// aside and lets Node's own textStrategy own `type:"text"` imports (nub injects the
// flag in spawn.rs), per the additive contract; where the flag does not exist nub
// polyfills them via `loadTextImport`. Stepping aside is only safe while the
// feature-matrix `import-text` bands cover every release that KNOWS the flag: on a
// version nub steps aside on but does not inject for, the import falls through to
// Node's default loader and dies with ERR_UNKNOWN_FILE_EXTENSION (#688).
// Read LAZILY. The first touch of `process.allowedNodeEnvironmentFlags` materialises
// Node's entire accepted-flag set, and as a top-level const that cost 0.355 ms of
// this module's evaluation (child CPU, 200 runs, against a 0.000 ms control) on
// every nub process and inside every compiled artifact — where this module is a
// static import of the preamble, so nothing call-gated can reach it. Both readers
// sit inside the load hook's `type: "text"` arm, which most programs never take.
let __nativeImportText;
const nativeImportText = () =>
  (__nativeImportText ??= process.allowedNodeEnvironmentFlags.has("--experimental-import-text"));

// ── data: URL unknown-format fidelity helpers ───────────────────────
// Mirror Node's internal/modules/esm/get_format.js so nub's sync registerHooks load
// hook surfaces ERR_UNKNOWN_MODULE_FORMAT for an unsupported `data:` MIME exactly as
// plain Node does (see the load hook for why the sync tier needs this pre-check).
// `mimeToFormat`: text/application javascript -> module, application/json -> json,
// application/wasm -> wasm, anything else -> null (unknown).
function dataUrlMimeToFormat(mime) {
  if (mime == null) return null;
  if (/^\s*(text|application)\/javascript\s*(;\s*charset=utf-?8\s*)?$/i.test(mime)) return "module";
  if (mime === "application/json") return "json";
  if (mime === "application/wasm") return "wasm";
  return null;
}

// Returns true when `url` is a `data:` URL whose MIME maps to no module format —
// i.e. the case where Node would ultimately throw ERR_UNKNOWN_MODULE_FORMAT.
function unknownDataUrlFormat(url) {
  // With no comma Node's load refuses the URL itself (ERR_INVALID_URL) first.
  if (url.indexOf(",") === -1) return false;
  // Strip the `data:` scheme; Node parses the pathname (everything after `data:`).
  const m = /^([^/]+\/[^;,]+)(?:[^,]*?)(;base64)?,/.exec(url.slice(5));
  const mime = m ? m[1] : null;
  return dataUrlMimeToFormat(mime) === null;
}

// Yarn PnP API handle, fetched lazily via Node's `module.findPnpApi`. `.pnp.cjs`
// (injected by the Rust spawn layer via --require, ahead of nub's preload) sets
// `process.versions.pnp` and installs `findPnpApi`, which returns the pnpapi object
// governing a given path. Unlike a bare `require("pnpapi")` — which throws here,
// since this preload lives in nub's install dir, OUTSIDE the user's PnP tree —
// `findPnpApi` resolves by the queried path, so an out-of-tree issuer works. Being
// a plain query it never re-enters nub's resolve hooks, so there is no ordering
// constraint with `module.registerHooks` (the reason the previous abs-path require
// was load-bearing-fragile). nub resolves PnP specifiers through
// `pnpapi.resolveRequest` (its public, conditions-free resolver) in both the
// registerHooks resolve hook and the `_resolveFilename` override below. No env var
// (brand boundary); `null` when this is not a PnP run.
let __pnpApi;
function pnpApi() {
  if (__pnpApi) return __pnpApi; // cache only a SUCCESSFUL lookup (see below)
  if (!process.versions.pnp) return null;
  // `findPnpApi` matches by the queried path. A single synthesized `cwd + sep` anchor
  // can miss on Windows (drive-letter casing, 8.3 short paths, trailing separator),
  // and a transient early miss must NOT be cached sticky — otherwise every later
  // resolution falls through to PnP's `_resolveFilename`, which rejects the
  // `conditions` option Node injects under a registered hook (the intermittent
  // Windows `conditions` crash). So try several real in-tree anchors and cache only
  // on success: `argv[1]` is the user's entry file (in-tree for `nub <file>`); cwd
  // covers `nub run` / `nub exec`.
  for (const anchor of [process.argv[1], cwdIssuer(), process.cwd()]) {
    if (!anchor) continue;
    try {
      const api = module_.findPnpApi(anchor);
      if (api) return (__pnpApi = api);
    } catch {}
  }
  return null;
}

// Shared PnP ESM resolution (resolveRequest + format) + the directory-issuer
// helper, identical to the compat worker's — see runtime/pnp-util.cjs.
const { pnpResolveEsm, cwdIssuer } = require("./pnp-util.cjs");

// ── Watch-mode dependency reporting (main thread only) ──────────────
// Under `nub watch`, Node's FilesWatcher only watches files in the import graph;
// config files (tsconfig.json, package.json) and `.env*` are NOT in any graph, so
// an edit to them otherwise goes stale. Node accepts incremental
// `process.send({'watch:require': [...]})` over its WATCH_REPORT_DEPENDENCIES IPC
// at ANY point in the child's life (it adds each path to the watch set), so we
// report config paths AS the core loader discovers them. The reporters are
// injected into the core via setWatchHooks so getTsconfigForDir / getPackageType
// self-report. The flush is coalesced via setImmediate.
function installWatchReporting(core) {
  const WATCH_REPORTING =
    process.env.WATCH_REPORT_DEPENDENCIES === "1" && typeof process.send === "function";
  const watchReported = new Set();
  const watchPending = [];
  let watchFlushScheduled = false;
  function flushWatchDeps() {
    watchFlushScheduled = false;
    if (watchPending.length === 0) return;
    const batch = ArrayPrototypeSplice(watchPending, 0, watchPending.length);
    try { process.send({ "watch:require": batch }); } catch {}
  }
  function reportWatchDep(path) {
    if (!WATCH_REPORTING || !path || SetPrototypeHas(watchReported, path)) return;
    SetPrototypeAdd(watchReported, path);
    ArrayPrototypePush(watchPending, path);
    if (!watchFlushScheduled) {
      watchFlushScheduled = true;
      // A scheduled immediate is drained before the loop would exit, so even a
      // script that finishes synchronously flushes its deps. (Don't unref: an
      // unref'd immediate is skipped on a synchronous exit, dropping the report.)
      setImmediate(flushWatchDeps);
    }
  }
  // Report a directory's `.env*` files (the natural watch targets). Scanned once
  // per directory, lazily.
  const watchEnvScannedDirs = new Set();
  function reportEnvFilesIn(dir) {
    if (!WATCH_REPORTING || SetPrototypeHas(watchEnvScannedDirs, dir)) return;
    SetPrototypeAdd(watchEnvScannedDirs, dir);
    let entries;
    try { entries = readdirSync(dir); } catch { return; }
    for (const name of entries) {
      if (name === ".env" || name.startsWith(".env.")) reportWatchDep(join(dir, name));
    }
  }
  core.setWatchHooks({ reportDep: reportWatchDep, reportEnvDir: reportEnvFilesIn });
  return WATCH_REPORTING;
}

// ── Resolve / load hooks (sync `module.registerHooks` shape) ────────
// Returns `{ resolve, load }` closing over `core` + the watch flag. The compat
// tier does NOT use these (its hooks run async in the loader worker via
// preload-async-hooks.mjs); only the fast tier's `module.registerHooks` does.

// True once USER code registers its own `module.registerHooks` (a ts-node/tsx-style
// transpiler). nub registers exactly one hook set from the preload (the FIRST call
// after the wrap below); every later call is the user's. This lets the load hook
// tell apart a bare `'typescript'` format that a USER resolve hook set (defer — the
// user's own load hook will transpile) from the bare `'typescript'` that Node's
// NATIVE CJS loader assigns to a `.ts` entry/require in a package with no explicit
// `type` (transpile — there is no user hook to do it, and Node's strip-only mode
// can't handle enums/namespaces). See makeHooks().load.
let __userHooksRegistered = false;
// Narrower: a user registration that brought a `load` hook, so it can transform
// what nub hands back. A resolve-only user hook that labels a `.ts` file with a
// bare `commonjs`/`module` still relies on nub as the transformer.
let __userLoadHookRegistered = false;
function installUserHookDetector(core) {
  if (typeof module_.registerHooks !== "function") return;
  const orig = module_.registerHooks;
  if (orig.__nubWrapped) return;
  let seen = 0;
  const wrapped = function (...args) {
    // Call #1 is nub's own preload registration; #2+ are user hooks.
    const user = seen >= 1;
    if (user) {
      __userHooksRegistered = true;
      if (args[0] && typeof args[0].load === "function") __userLoadHookRegistered = true;
    }
    seen += 1;
    const handle = ReflectApply(orig, this, args);
    if (!user) {
      nubHooksRegistered = true;
    } else {
      if (commonJsEmit) armFacadeHooks(orig, core);
      armOutDirFallback(orig);
    }
    return handle;
  };
  wrapped.__nubWrapped = true;
  try { module_.registerHooks = wrapped; } catch {}
  // A user's `import { registerHooks } from "node:module"` reads the live binding.
  try { module_.syncBuiltinESMExports(); } catch {}
}

// An ES module's import of a file compiled to CommonJS gets a facade, which runs the
// file through Node's CommonJS loader (transform-core `commonJsFacade`). Under a
// user's `registerHooks` hooks, the facade is made above them, so they see the file
// once, as the CommonJS a `require()` of it gets, as under plain Node with `tsc`'s
// output: nub's load hook hands the import the CommonJS (`facadesPending`), this
// hook turns what the user's hooks made of it into the facade, and answers the
// facade's own `require()` of the file with that same source, past their hooks.
// Re-registered after each user registration, since the last one registered runs
// first.
let facadeHooks = null;
let facadeRequire = null;
const facadesPending = new Map();
const requireSources = new Map();
function armFacadeHooks(register, core) {
  if (facadeHooks !== null) facadeHooks.deregister();
  facadeHooks = ReflectApply(register, module_, [{
    resolve(specifier, context, nextResolve) {
      if (facadeRequire !== null && specifier === facadeRequire && context.importAttributes === undefined) {
        return { url: pathToFileURL(specifier).href, format: "commonjs", shortCircuit: true };
      }
      return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
      if (context.importAttributes === undefined) {
        const source = MapPrototypeGet(requireSources, url);
        if (source === undefined) return nextLoad(url, context);
        MapPrototypeDelete(requireSources, url);
        return { format: "commonjs", source, shortCircuit: true };
      }
      const result = nextLoad(url, context);
      const compiled = MapPrototypeGet(facadesPending, url);
      if (compiled === undefined) return result;
      MapPrototypeDelete(facadesPending, url);
      if (!result || result.format !== "commonjs" || result.source == null) return result;
      const facade = core.forImport(url, { format: "commonjs", source: compiled });
      // As in nub's load hook: the CommonJS loader runs a compiled file, whichever
      // thread its source came from.
      if (facade.format !== "module") return { ...result, format: "commonjs-sync" };
      MapPrototypeSet(requireSources, url, result.source);
      return facade;
    },
  }]);
}

// The unbuilt workspace package's source (transform-core `outDirSource`) is the last
// answer a resolution gets, after every resolver a user put in front of Node's: a
// `registerHooks` hook, a `module.register` hook, a wrapper around
// `Module._resolveFilename`. So the layer that sees Node fail only RECORDS the
// source, keyed by the very error Node raised, and the outermost layer answers with
// it when that same error reaches it. A user's fallback runs first, and an error a
// user's hook raises itself maps to nothing.
//
// The outermost layer is nub's own resolve hook until a user registers one, and from
// then on this fallback-only hook, re-registered after each user registration since
// the last one registered runs first. Below nub's hook sits the `_resolveFilename`
// patch, which records instead of answering while a `require()` is inside the hooks
// (`requireHookDepth`). The loader-worker tier maps only while no user async hook
// exists (`userAsyncHooks`).
const outDirPending = new WeakMap();
let outDirFallbackHooks = null;
let requireHookDepth = 0;
function armOutDirFallback(register) {
  if (outDirFallbackHooks !== null) outDirFallbackHooks.deregister();
  outDirFallbackHooks = ReflectApply(register, module_, [{
    resolve(specifier, context, nextResolve) {
      try {
        return nextResolve(specifier, context);
      } catch (err) {
        const source = takeOutDirSource(err);
        if (source !== null) return source;
        throw err;
      }
    },
  }]);
}

function takeOutDirSource(err) {
  const source = WeakMapPrototypeGet(outDirPending, err);
  if (source === undefined) return null;
  WeakMapPrototypeDelete(outDirPending, err);
  return source;
}

// The loader-worker tier's rule is simpler: once the user has an async hook of their
// own, a `module.register` hook or a `--loader`, the worker's resolve hook stops
// mapping, which is how Node behaves without nub. Any layer nub put above such a hook
// would be a module that hook resolves and loads itself, and so sees, and a hook that
// logs, counts or transforms every module would see one the program never imported.
// The flag goes up once `register()` has returned, so the hook and its own imports
// still load with the fallback, and a registration that throws leaves it on. The
// worker reads it with no round trip and checks for a `--loader` itself
// (preload-async-hooks.mjs `resolve`). A hook registered before nub's, from a
// `--require` preload, or a command-line `--import` on 18.19, is invisible here, and
// nub's hook runs above it.
const userAsyncHooks = new Int32Array(new SharedArrayBuffer(4));
function watchUserAsyncHooks() {
  const register = module_.register;
  if (typeof register !== "function" || register.__nubUserHooksWatched) return;
  const wrapped = function (...args) {
    const result = ReflectApply(register, this, args);
    AtomicsStore(userAsyncHooks, 0, 1);
    return result;
  };
  wrapped.__nubUserHooksWatched = true;
  wrapped.__nubRegister = register;
  try { module_.register = wrapped; } catch {}
  try { module_.syncBuiltinESMExports(); } catch {}
}

// True once a USER async ESM loader is active — registered via `module.register()`
// at runtime (the tsx / ts-node/esm pattern, incl. via `--import`). On the FAST tier
// nub itself NEVER calls `module.register()` (it uses sync `module.registerHooks`),
// so on that tier any `module.register()` call is the user's. We wrap it to observe
// runtime registrations; the static CLI-flag forms (`--experimental-loader`/`--loader`
// /`--import`) are read separately from `process.execArgv` (see userAsyncLoaderActive).
let __userAsyncLoaderRegistered = false;
// `beforeFirst(register)` runs once, ahead of the user's first registration, with the
// unwrapped `register` (`registerBeneathUserHooks`).
function installUserAsyncLoaderDetector(beforeFirst = null) {
  if (typeof module_.register !== "function") return;
  const orig = module_.register;
  if (orig.__nubAsyncWrapped) return;
  const wrapped = function (...args) {
    // On the fast tier nub never calls module.register, so every call here is the
    // user's. (registerLoaderWorker — nub's only register caller — is the compat /
    // require(esm)-off path, which does not run the fast-tier sync load hook that
    // performs the commonjs-sync relabel, so a false positive there is harmless.)
    if (beforeFirst !== null && !insideNubRegister) {
      const first = beforeFirst;
      beforeFirst = null;
      first(orig);
    }
    const result = ReflectApply(orig, this, args);
    __userAsyncLoaderRegistered = true;
    return result;
  };
  wrapped.__nubAsyncWrapped = true;
  try { module_.register = wrapped; } catch {}
  // A user's `import { register } from "node:module"` reads the live binding.
  try { module_.syncBuiltinESMExports(); } catch {}
}

// Did the process start with a CLI flag that registers a user async ESM loader?
// `--experimental-loader` / `--loader` register a loader directly; `--import` runs a
// module that commonly calls `module.register()` (tsx, ts-node/esm). Read once from
// `process.execArgv` — these flags appear before any user code runs, so this is a
// reliable preload-time signal FOR THAT CHANNEL ONLY: `execArgv` carries the flags
// passed on the command line, and NONE of the NODE_OPTIONS ones (verified on Node
// 26.5.0 for `--import`/`--loader`/`--experimental-loader`/`--require`). Callers that
// must see a loader however it was delivered want foreignAsyncLoaderFlagPresent(),
// which scans both channels — reading only this one is what caused #669.
// Conservative on `--import`: a `--import` that does NOT register a loader is harmless
// to relabel, but presence of the flag declines the optimization rather than risk
// interop breakage (correctness over coverage).
let __cliAsyncLoaderCache;
function cliAsyncLoaderPresent() {
  if (__cliAsyncLoaderCache !== undefined) return __cliAsyncLoaderCache;
  let present = false;
  try {
    const argv = process.execArgv;
    if (ArrayIsArray(argv)) present = optionValues(argv, LOADER_OPTIONS).length > 0;
  } catch { /* execArgv unavailable — treat as no loader */ }
  __cliAsyncLoaderCache = present;
  return present;
}

// The guard for the `commonjs-sync` relabel: is a USER async ESM loader active on the
// import-of-CJS path? Relabel ONLY when nub is the sole loader (the common case —
// next build/dev) so we never route a user loader's inner require()s through its own
// ESM resolve hook (the interop break documented at the load hook below). Either a
// loader flag OR a runtime module.register() disqualifies the optimization.
//
// Goes through foreignAsyncLoaderFlagPresent (BOTH delivery channels), not the
// execArgv-only cliAsyncLoaderPresent: `--experimental-loader` registers its loader
// NATIVELY, so it never calls module.register() and never trips the runtime detector
// either. With the flag delivered via NODE_OPTIONS — which is how OpenTelemetry's own
// docs prescribe the ESM attach — both of the old channels missed it, the relabel ran
// against a user async loader, and Node rejected the `commonjs-sync`+null-source pair
// (#669). That helper also excludes nub's OWN preload chainer, which rides NODE_OPTIONS
// as `--import`; a raw scan here would read it as a user loader and silently decline
// the relabel for every chained project. The standalone loader supplies its
// value-aware flag scan instead, excluding its own --import entrypoint too.
function userAsyncLoaderActive(foreignLoaderFlagPresent) {
  return __userAsyncLoaderRegistered || foreignLoaderFlagPresent;
}

// The Node band where the async `module.register` loader's `resolveSync`/`loadSync`
// are unimplemented stubs that throw `ERR_METHOD_NOT_IMPLEMENTED`: 22.15.0 up to
// 24.12.0, plus 25.0 and 25.1 (fixed in 24.12.0 and 25.2.0, nodejs/node#59666; 24.11.1,
// 25.0.0 and 25.1.0 measured with tsx). Mirrors the Rust `node_hook_compose_broken`
// (spawn.rs) for every RELEASE version; a pre-release like `22.15.0-rc.1` reads as in-band
// here (the numeric parse ignores the `-rc` tag) where the Rust semver sorts it just below
// the 22.15.0 floor — a harmless over-selection (the async tier is always correct and the
// two signals are OR'd), never a crash. Outside this band a foreign async loader composes
// with nub's sync hooks natively, so the fast tier stays.
function nodeHookComposeBroken() {
  const p = String(process.versions.node).split(".");
  const maj = parseInt(p[0], 10) || 0;
  const min = parseInt(p[1], 10) || 0;
  if (maj === 25) return min < 2;
  const geFloor = maj > 22 || (maj === 22 && min >= 15);
  return geFloor && (maj < 24 || (maj === 24 && min < 12));
}

// Does a foreign async ESM loader flag (`--import` / `--loader` / `--experimental-loader`)
// ride in THIS process's own startup flags, via EITHER channel? tsx/ts-node deliver their
// loader through one of two paths, and they land in different places:
//   • re-exec argv → `process.execArgv` (tsx's bin re-execs `node --import <loader>`), and
//   • `NODE_OPTIONS="--import tsx/esm"` → `process.env.NODE_OPTIONS` (NOT hoisted into
//     execArgv — verified on Node 24.x), the common CI/shell-config delivery.
// Both must be scanned. nub's own fast-tier injection is `--require` (never `--import`/
// `--loader`) on this band, and its compat-tier `--import preload.mjs` lives below 22.15
// (outside the broken band this gates on), so any such flag here is FOREIGN.
// nub's OWN preload chainer is not a foreign loader. It rides `--import` like one, so
// a scan for loader flags finds it and nub forces ITSELF onto the async
// tier — which spawns a loader worker, and Node re-runs every `--require` preload in
// that worker's realm, so the CJS chain runs twice. Recognise and skip it. A launch file
// is not one: it stands in for nub's own preload token, and reads here as that does.
const NUB_CHAIN_MARKER = /[\\/]\.nub[\\/]preload-chain\.(?!runtime-)/;
const NUB_LAUNCH_MARKER = /[\\/]\.nub[\\/]preload-chain\.runtime-/;
// A chainer holding an `--import` the launcher folded out of an inherited NODE_OPTIONS.
const NUB_IMPORTS_CHAIN_MARKER = /[\\/]\.nub[\\/]preload-chain\.imports-/;

// Memoized like cliAsyncLoaderPresent, and for the same reason: the flags are fixed
// before any user code runs, and the relabel guard now calls this per import-of-CJS,
// so a later mutation of process.env.NODE_OPTIONS must not make two modules in one
// process take different branches.
let __foreignAsyncLoaderCache;
function foreignAsyncLoaderFlagPresent() {
  if (__foreignAsyncLoaderCache !== undefined) return __foreignAsyncLoaderCache;
  __foreignAsyncLoaderCache = computeForeignAsyncLoaderFlagPresent();
  return __foreignAsyncLoaderCache;
}

function computeForeignAsyncLoaderFlagPresent() {
  if (cliAsyncLoaderPresent()) return true; // execArgv channel
  const values = optionValues(splitNodeOptions(process.env.NODE_OPTIONS), LOADER_OPTIONS);
  return ArrayPrototypeSome(values, (value) => !RegExpPrototypeTest(NUB_CHAIN_MARKER, value));
}

// Should nub auto-select its async loader-worker tier at PRELOAD time because a foreign
// async ESM loader (tsx/ts-node) rides in THIS process's own startup flags, on the
// broken-compose band? This is the INTRINSIC counterpart to the launcher's predictive argv
// scan (`__NUB_FORCE_ASYNC_TIER`, spawn.rs): because it reads the process's OWN flags, it
// fires regardless of how the process was launched — a nested `nub run`, a `child_process`
// spawn (Playwright's globalSetup), or a shell wrapper — all spawn shapes the launcher-side
// scan cannot see (nub#460). nub's `--require` preload runs before `--import` executes, so
// the flag is observable here before the foreign loader registers, letting nub pick the
// composable tier up front (a mid-flight sync→async swap is impossible — the loader-worker
// cannot be registered from inside another loader's registration on this band). Deliberately
// conservative: any such flag on the band takes the async tier, even the rare one that
// registers no loader — a small worker-startup cost on a shrinking Node band, never a crash.
//
// An inherited `--import` the launcher folded into its preload chainer counts as the flag
// would, and the chainer's name says it holds one. The launcher routes preloads on the
// same fact (`async_tier_coming` in prepare_preload_chain).
function shouldAutoAsyncTierAtPreload() {
  return nodeHookComposeBroken() && (foreignAsyncLoaderFlagPresent() || foldedImportPresent());
}

function foldedImportPresent() {
  const values = optionValues(splitNodeOptions(process.env.NODE_OPTIONS), LOADER_OPTIONS);
  return ArrayPrototypeSome(values, (value) => RegExpPrototypeTest(NUB_IMPORTS_CHAIN_MARKER, value));
}

// Does this Node's load validator refuse a missing source for CommonJS? Measured per
// release: every registerHooks release through 22.22.2, 23.x, and 24.x through 24.11.0.
function nodeLoadValidatorStrict() {
  const p = StringPrototypeSplit(String(process.versions.node), ".");
  const maj = parseInt(p[0], 10) || 0;
  const min = parseInt(p[1], 10) || 0;
  const pat = parseInt(p[2], 10) || 0;
  if (maj === 22) return min < 22 || (min === 22 && pat < 3);
  return maj === 23 || (maj === 24 && (min < 11 || (min === 11 && pat === 0)));
}

// On the async tier a user's `registerHooks` call moves every load onto `#loadSync`,
// whose default step asks the async default load, and that returns no source for
// CommonJS (nodejs/node#57327). Where Node's validator is strict it then throws inside
// the register's own `next()`, so one pass-through hook breaks every CJS file in a run
// where plain `node --import` works. Answer that one failure from disk, beneath every
// user hook, as `commonjs`, which matches plain Node there: `commonjs-sync` would give a
// real `require.cache` but dies on a required `.cts`, because this tier has no
// main-thread require shim. Beside a foreign loader on the broken-compose band it has
// one (`classicRequire`), and the loader worker answers a file Nub compiles as
// `commonjs-sync`, with Nub's compiled CommonJS, shown to user hooks as `commonjs` as
// below; any other file keeps plain Node's answer. Where the validator is permissive the missing source passes
// and a hook reading `source` finds nothing, so fill it in, as `commonjs-sync` because
// plain Node keeps a real `require.cache` on those releases.
//
// This hook lives exactly as long as a user load hook does, because on a strict release
// it moves CommonJS onto the translator whose `require` has no `.cache`: a run with no
// user load hook, whether it never registered one, registered only `resolve`, or
// deregistered it, must keep Node's own path, as plain Node does.
//
// Only Node's own "no source" result qualifies: a user loader's wrong-typed `source`
// names that loader's hook and surfaces as under plain Node. A loader's nullish `source`
// on a CommonJS file reads the same and cannot be told apart on a strict release, and
// elsewhere the only failure this message can name is a loader's, so it stays an error
// there. Matching the message is tolerable because this validator exists only on frozen
// release lines, and a change in its wording fails closed to the crash.
const ASYNC_TIER_NO_SOURCE = /"source" from the "load" hook but got (undefined|null)\b/;
// Beside Nub's classic `require()`, what the user's sync load hooks returned for an
// import of a file Nub compiles to CommonJS, keyed by path, for the `require()` that
// import hands the file to: the hooks run once per load, as under Node.
const hookSources = new Map();
// Paths Nub's classic `require()` is loading through Node's own handler, so the user's
// sync load hooks run for it, and the number of those hooks.
const requiringThroughHooks = new Set();
let classicUserLoadHooks = 0;
// `core` is passed where `require()` takes Nub's classic path with the CommonJS
// compile (`classicRequire` in preload.cjs).
function installAsyncTierCjsSource(core = null) {
  if (typeof module_.registerHooks !== "function") return;
  const classicRequire = core !== null;
  const orig = module_.registerHooks;
  const strict = nodeLoadValidatorStrict();
  const isFileUrl = (url) => typeof url === "string" && StringPrototypeStartsWith(url, "file:");
  const readSource = (url) => getBuiltin("node:fs").readFileSync(fileURLToPath(url));
  const textOf = (source) => (typeof source === "string" ? source : new TextDecoder().decode(source));
  // Beside Nub's classic `require()`, a file it compiles is shown to hooks as that
  // CommonJS, as Nub's sync hooks show it, and Node reads its export names from it.
  const compiles = (url) => classicRequire && !core.isDependency(url) &&
    SetPrototypeHas(core.TRANSPILE_EXTS, pathExtname(fileURLToPath(url)));
  const sourceFor = (url) => (compiles(url) ? core.loadTranspile(url, pathExtname(fileURLToPath(url))).source : readSource(url));
  // A user hook sees what plain Node and Nub's sync hooks show it: `commonjs`, never the
  // `commonjs-sync` beneath it, and for an import of a file compiled to CommonJS, that
  // CommonJS rather than the facade that loads it (`armFacadeHooks` on the sync tier).
  // Each is restored for Node on the way back out, and Nub's classic `require()`, which
  // the import hands the file to, compiles what the hooks returned (`hookSources`).
  const showCommonjsFormat = (load) => function (url, context, next) {
    let filled = false;
    let facade;
    const result = ReflectApply(load, this, [url, context, (...args) => {
      const inner = ReflectApply(next, undefined, args);
      if (classicRequire && core.isFacade(url, inner)) {
        facade = inner;
        const path = fileURLToPath(url);
        const source = MapPrototypeGet(hookSources, path) ?? core.loadTranspile(url, pathExtname(path)).source;
        return { format: "commonjs", source, responseURL: url };
      }
      if (inner?.format !== "commonjs-sync") return inner;
      filled = true;
      return { ...inner, format: "commonjs" };
    }]);
    if ((!filled && facade === undefined) || result?.format !== "commonjs" || result.source == null) return result;
    // Kept only for a file Node is about to compile: one already loaded answers from
    // `require.cache`, and a source kept for it would outlive this load.
    const path = compiles(url) ? fileURLToPath(url) : undefined;
    if (path !== undefined && !module_._cache[path]?.loaded) MapPrototypeSet(hookSources, path, textOf(result.source));
    return facade ?? { ...result, format: "commonjs-sync" };
  };
  let recovery = null;
  let userLoadHooks = 0;
  const release = () => {
    if (classicRequire) classicUserLoadHooks--;
    if (--userLoadHooks === 0) {
      recovery.deregister();
      recovery = null;
    }
  };
  module_.registerHooks = function (hooks) {
    if (typeof hooks?.load !== "function") return ReflectApply(orig, this, arguments);
    userLoadHooks++;
    if (classicRequire) classicUserLoadHooks++;
    // Registered first, because hooks run last-registered first and this one has to
    // sit beneath every user hook.
    recovery ??= ReflectApply(orig, this, [{
      load(url, context, next) {
        // Nub's classic `require()` asking through Node's handler gets Nub's compile here,
        // beneath the user's hooks, in place of Node's read of the file.
        if (classicRequire && isFileUrl(url) && SetPrototypeHas(requiringThroughHooks, fileURLToPath(url))) {
          const { format, source } = core.loadTranspile(url, pathExtname(fileURLToPath(url)));
          return { format, source, responseURL: url, shortCircuit: true };
        }
        let result;
        try {
          result = next(url, context);
        } catch (err) {
          if (strict && err && err.code === "ERR_INVALID_RETURN_PROPERTY_VALUE" &&
              RegExpPrototypeTest(ASYNC_TIER_NO_SOURCE, err.message) &&
              context.format !== "module" && isFileUrl(url)) {
            return {
              format: compiles(url) ? "commonjs-sync" : "commonjs",
              source: sourceFor(url),
              shortCircuit: true,
            };
          }
          throw err;
        }
        // A permissive release lets the missing source through, which leaves a user
        // hook that reads or rewrites `source` with nothing where plain Node has bytes.
        if (result && result.format === "commonjs" && result.source == null && isFileUrl(url)) {
          return { ...result, format: "commonjs-sync", source: sourceFor(url) };
        }
        return result;
      },
    }]);
    let handle;
    try {
      handle = strict && !classicRequire
        ? ReflectApply(orig, this, arguments)
        : ReflectApply(orig, this, [{ resolve: hooks.resolve, load: showCommonjsFormat(hooks.load) }]);
    } catch (err) {
      release();
      throw err;
    }
    // Node freezes the handle, so its `deregister` can only be shadowed by a new object.
    let released = false;
    return ObjectFreeze(ObjectCreate(handle, {
      deregister: {
        value() {
          handle.deregister();
          if (!released) {
            released = true;
            release();
          }
        },
      },
    }));
  };
  // A register's `import { registerHooks } from "node:module"` reads the live binding.
  module_.syncBuiltinESMExports();
}

// ── Internal `module.register()` without the DEP0205 leak ────────────
// `module.register()` is the loader-WORKER registration surface (async ESM hooks in
// a dedicated thread). nub uses it for the compat tier (18.19–22.14, where the sync
// `module.registerHooks` doesn't exist) and for the fast tier's
// `--no-experimental-require-module` fallback (where `require(esm)` is off, so the
// in-thread sync hooks can't load transform-core.mjs synchronously). On Node 26+,
// `module.register()` emits a one-shot `[DEP0205]` DeprecationWarning steering callers
// to `module.registerHooks()` — but nub CANNOT use `registerHooks` on these paths
// (no sync surface on compat; no sync core load when require(esm) is disabled), and
// the deprecation is for nub's OWN internal call, not anything the user wrote: the
// user has no action to take, so the warning is pure noise on their stderr. Suppress
// exactly that DEP0205 emission for the duration of nub's own register() call, then
// restore `process.emitWarning` untouched, so a user's later `module.register()` (or
// any other deprecation) still warns normally. Default-preserving: only nub's
// internal call is silenced, only for DEP0205, only on the versions that emit it.
function registerLoaderWorker(specifier, parentURL, options) {
  const register = module_.register.__nubRegister ?? module_.register;
  const withFlag = { ...options, data: { ...(options && options.data), userAsyncHooks } };
  let result;
  try {
    result = withoutRegisterDeprecation(() => ReflectApply(register, module_, [specifier, parentURL, withFlag]));
  } catch (err) {
    if (err?.code === "ERR_ACCESS_DENIED" && err.permission === "WorkerThreads") throw hookWorkerDeniedError();
    throw err;
  }
  watchUserAsyncHooks();
  return result;
}

// `module.register` starts Node's hook thread, a worker the permission model refuses
// without `--allow-worker`.
function hookWorkerDeniedError() {
  const err = new Error(
    `Cannot start Nub's hooks — the permission model blocks worker threads.\n` +
    `On Node ${process.versions.node}, Nub's hooks run in a worker thread. Add ` +
    `--allow-worker to the permission flags.`,
  );
  err.code = "ERR_ACCESS_DENIED";
  err.permission = "WorkerThreads";
  return err;
}

// In the hook thread a user's `module.register` starts, put Nub's async hooks first in
// that thread's chain (async-hooks.cjs has why), so Node's chaining holds: a hook
// registered earlier serves the modules of hooks registered after it. `data` goes to
// the hooks' `initialize`, as a `module.register` call's would.
//
// Node adds a hook module to the chain only once its import finishes, a few microtasks
// after this preload returns, while the `--require` preloads after this one (and the
// user's `preload` entries) run straight away and could import TypeScript or register
// hooks of their own before Nub's are in. So they wait: Node's preload loop calls
// `require` on its `internal/preload` module, which defers those calls until the
// chain holds Nub's hooks, signalled by Node calling the hook module's `initialize`
// right after it adds them. That happens within the same microtask run, before the
// thread serves the main thread or reads a message. They then go through Node's own
// preload loop, so they still see `module.isPreloading`, and each other's wrappers.
//
// `require()` here can't use the thread's ESM default step through 24.11 and 25.1,
// where Node's `resolveSync` is a stub, so on every release CommonJS loads the way it
// does on 22.14 and below:
// through `require.extensions` (installCjsRequireHooks's classic path), with
// Nub-transpiled CommonJS handed to Node as `commonjs-sync`, which Node evaluates
// with the CommonJS loader, not the ESM translator's `require`.
// Node's hook thread, where a `--require` preload runs again once a user's
// `module.register` starts it. 23.5 and 23.6 have no `isInternalThread`; on every
// release the hook thread is the one thread off the main one with no `parentPort`,
// which every user Worker has.
function inNodeHookThread() {
  const { isInternalThread, isMainThread, parentPort } = getBuiltin("node:worker_threads");
  return isInternalThread ?? (!isMainThread && parentPort === null);
}

const HOOK_THREAD_HOOKS = SymbolFor("nub.hookThreadHooks");
const HOOK_THREAD_MODULE = "data:text/javascript," + encodeURIComponent(
  "const k = Symbol.for('nub.hookThreadHooks'), h = globalThis[k]; delete globalThis[k];" +
  "export const resolve = h.resolve, load = h.load, initialize = h.ready;");
function registerFirstInHookThread(core, data) {
  const protoRequire = module_.prototype.require;
  const chain = userPreloadChain();
  const deferred = chain === null ? [] : [chain];
  let registered = false;
  const gate = function require(id) {
    if (!registered && this && this.id === "internal/preload") {
      ArrayPrototypePush(deferred, id);
      return;
    }
    return ReflectApply(protoRequire, this, arguments);
  };
  module_.prototype.require = gate;
  // A preload that throws here would have failed the thread's start-up, which Node
  // reports by throwing the error on the main thread. Start-up is over by now, so the
  // hooks throw it instead, and the main thread's next request reports it.
  let failure = null;
  const ready = () => {
    registered = true;
    if (module_.prototype.require === gate) module_.prototype.require = protoRequire;
    try {
      if (deferred.length > 0) module_._preloadModules(deferred);
    } catch (err) {
      failure = { err };
    }
  };
  const hooks = require("./async-hooks.cjs").makeAsyncHooks(core);
  // This thread exists because the user registered an async hook, so, by the worker
  // tier's rule (`userAsyncHooks`), these hooks map no unbuilt workspace package: the
  // main thread's fallback answers that, after the user's hooks have seen the import.
  hooks.initialize({ ...data, userAsyncHooks: new Int32Array([1]) });
  const resolve = (specifier, context, nextResolve) => {
    if (failure !== null) throw failure.err;
    return hooks.resolve(specifier, context, nextResolve);
  };
  // CommonJS Nub compiled goes to this thread's loader as `commonjs-sync`, which runs
  // it with the CommonJS loader. A load the main thread's hooks asked for
  // (`core.MAIN_THREAD_LOAD`) runs there and is handed to that loader there, so the user's
  // hooks see it as `commonjs`, as a `registerHooks` hook does.
  const load = async (url, context, nextLoad) => {
    if (failure !== null) throw failure.err;
    let passed = false;
    const result = await hooks.load(url, context, (...args) => {
      passed = true;
      return ReflectApply(nextLoad, undefined, args);
    });
    if (passed || result?.format !== "commonjs" || context?.[core.MAIN_THREAD_LOAD] !== undefined) return result;
    return { ...result, format: "commonjs-sync" };
  };
  globalThis[HOOK_THREAD_HOOKS] = { resolve, load, ready };
  withoutRegisterDeprecation(() => ReflectApply(module_.register, module_, [HOOK_THREAD_MODULE]));
}

// The standalone runner's `--import` entries run only in the main thread, so no Nub
// hooks wait in the hook thread a user's `register()` starts. Registering Nub's there
// first, from the main thread, puts them beneath the user's, as the `--require` entry's
// `registerFirstInHookThread` does. Inside the user's call, the deprecation Nub's own
// registration used up is the user's to see now.
function registerBeneathUserHooks(register) {
  withoutRegisterDeprecation(() => ReflectApply(register, module_, [
    "./preload-async-hooks.mjs",
    pathToFileURL(__filename).href,
    { data: { standaloneLoader: true, userAsyncHooks: new Int32Array([1]) } },
  ]));
  if (owedRegisterDeprecation === null) return;
  const owed = owedRegisterDeprecation;
  owedRegisterDeprecation = null;
  process.emitWarning(owed, "DeprecationWarning", "DEP0205");
}

function withoutRegisterDeprecation(fn) {
  const realEmitWarning = process.emitWarning;
  let restored = false;
  let swallowed = null;
  const restore = () => {
    if (restored) return;
    restored = true;
    try { process.emitWarning = realEmitWarning; } catch {}
  };
  try {
    insideNubRegister = true;
    process.emitWarning = function (warning, ...rest) {
      // Node calls emitWarning(msg, 'DeprecationWarning', 'DEP0205', ...) for the
      // module.register() deprecation. Swallow only that exact code; pass everything
      // else (including any non-DEP0205 deprecation) straight through.
      const code = typeof rest[0] === "object" && rest[0] !== null ? rest[0].code : rest[1];
      if (code === "DEP0205") {
        swallowed = warning;
        return;
      }
      return ReflectApply(realEmitWarning, this, [warning, ...rest]);
    };
    return fn();
  } finally {
    insideNubRegister = false;
    restore();
    if (swallowed !== null) oweRegisterDeprecation(swallowed);
  }
}

// Node warns about `module.register()` once per thread, so the warning Nub swallowed
// above used that once up. The user's first call in the thread raises it instead, as
// Node would have without Nub's call; Nub's own later calls pass through silently.
// Node offers no call that leaves its warning unspent, so a reference to `register`
// taken before Nub's preload ran stays silent in that thread.
let insideNubRegister = false;
let owedRegisterDeprecation = null;
function oweRegisterDeprecation(message) {
  owedRegisterDeprecation = message;
  const register = module_.register;
  if (register.__nubOwesDeprecation) return;
  const wrapped = function (...args) {
    if (owedRegisterDeprecation !== null && !insideNubRegister) {
      const owed = owedRegisterDeprecation;
      owedRegisterDeprecation = null;
      process.emitWarning(owed, "DeprecationWarning", "DEP0205");
    }
    return ReflectApply(register, this, args);
  };
  wrapped.__nubOwesDeprecation = true;
  try { module_.register = wrapped; } catch {}
  try { module_.syncBuiltinESMExports(); } catch {}
}

// Is this error Node's "an async `module.register` loader cannot service a SYNCHRONOUS
// resolve/load" stub? On Node 22.15–~24.11 the async-hooks proxy's `resolveSync`/
// `loadSync` are stubs that unconditionally `throw new ERR_METHOD_NOT_IMPLEMENTED(...)`.
// nub's fast-tier SYNC `module.registerHooks` hooks force EVERY resolve/load onto the
// synchronous chain; when a USER async loader (e.g. @tailwindcss/node's
// esm-cache.loader.mjs under Turbopack) is ALSO registered, the chain's default step
// reaches that stub and throws — killing the build. We must detect this WITHOUT the
// `userAsyncLoaderActive()` flag: the very FIRST throwing resolution is the loader
// module's own specifier, resolved DURING `module.register` before the detector flag is
// observable, so the flag is false exactly when recovery is needed. The error code +
// message is the reliable signal. (Node 24.12+/25.2+/26 implement these methods, so the
// stub never throws there and this never fires.)
function isAsyncLoaderSyncStub(err) {
  if (!err || typeof err.message !== "string") return false;
  // Two shapes across the affected Node band: (a) the method exists but is a stub that
  // throws ERR_METHOD_NOT_IMPLEMENTED('resolveSync()'/'loadSync()') (e.g. 24.3); (b) the
  // method is ENTIRELY ABSENT, so Node's `this[#customizations].resolveSync/loadSync(...)`
  // throws a TypeError "... is not a function" (e.g. 22.16/24.11). Match both.
  if (err.code === "ERR_METHOD_NOT_IMPLEMENTED" &&
      (err.message.includes("resolveSync") || err.message.includes("loadSync"))) {
    return true;
  }
  return err instanceof TypeError &&
    (err.message.includes("resolveSync is not a function") ||
     err.message.includes("loadSync is not a function"));
}

// Resolve a specifier to a URL the registerHooks resolve chain can return, as the
// recovery path when Node's default resolve step throws the async-loader stub (see
// isAsyncLoaderSyncStub). Returns `{ url, shortCircuit }`, or null if it cannot resolve
// (caller re-throws the original error so behavior is unchanged).
//
// Uses the parent's CommonJS resolver (`createRequire().resolve`) — the only fully-sync,
// conditions-capable resolver available in this `--require` CJS preload. It honors
// `node_modules`, package `exports`, relative + absolute paths, and bare/scoped
// specifiers, but under the REQUIRE condition; a DUAL package whose `exports` differ by
// `import`/`require` gets its `require` build where Node's default ESM resolve would
// return the `import` build (latent — the in-the-wild trigger resolves non-dual internal
// modules). Builtins MUST be mapped back to `node:`: `require.resolve("fs")` returns the
// bare name `"fs"`, which must not become a bogus `file://<cwd>/fs` URL.
function resolveViaParentRequire(specifier, parentURL) {
  try {
    // An ALREADY-RESOLVED specifier needs no resolution — return it verbatim. This is the
    // common Turbopack/Tailwind trigger: Node resolves the loader module's OWN absolute
    // `file://` URL (`@tailwindcss/node/dist/esm-cache.loader.mjs`) synchronously during
    // `module.register`, with `parentURL` = `data:` (no useful base). `require.resolve`
    // cannot take a `file://` URL string, so pass these through directly. Builtins and
    // `data:` specifiers are likewise already-resolved.
    if (specifier.startsWith("file:") || specifier.startsWith("data:")) {
      return { url: specifier, shortCircuit: true };
    }
    if (specifier.startsWith("node:") || module_.isBuiltin(specifier)) {
      return { url: specifier.startsWith("node:") ? specifier : `node:${specifier}`, shortCircuit: true };
    }
    const base = parentURL && String(parentURL).startsWith("file:")
      ? String(parentURL)
      : pathToFileURL(join(process.cwd(), "noop.js")).href;
    const resolved = module_.createRequire(base).resolve(specifier);
    if (module_.isBuiltin(resolved)) {
      return { url: resolved.startsWith("node:") ? resolved : `node:${resolved}`, shortCircuit: true };
    }
    const url = resolved.startsWith("node:") || resolved.startsWith("data:")
      ? resolved
      : pathToFileURL(resolved).href;
    return { url, shortCircuit: true };
  } catch {
    return null;
  }
}

// Whether the `_resolveFilename` patch lets Node answer first when the caller chose
// the lookup (`cjsChosenLookup`). Only with `module.registerHooks` and no handler of
// Nub's in `Module._extensions`: Node's search reads that table and takes no list in
// its place, so with Nub's keys there Node's answer isn't plain Node's, and setting
// them aside for one lookup changes what the next one finds. Older Nodes keep Nub's
// own lookup, ahead of Node's and from the importer.
let nodeFirst = false;

// Whether Nub registered its loader hooks with `module.registerHooks` in this process.
// Elsewhere they run in a loader worker that only an import reaches.
let nubHooksRegistered = false;

// Whether `.ts` files under `"module": "commonjs"` compile to CommonJS (transform-core
// `setCommonJsEmit`). The emit's static imports are `require()` calls, which load what
// an import loaded only where a `require()` runs Nub's hooks, for an ES module's own
// imports too, and loads ES modules. That takes `registerHooks` hooks with no classic
// shim in front of them, or, beside a foreign loader on the broken-compose band, the
// classic shim behind a loader worker that keeps compiled CommonJS out of the ES module
// loader (`installCjsRequireHooks` `compileCommonJs`). Everywhere else, below Node 22.15
// included, such a file runs as an ES module, as it did before the emit.
let commonJsEmit = false;
// Whether this Node's `require()` loads an ES module (20.19+, 22.12+, or the flag).
const REQUIRE_ESM = process.features != null && process.features.require_module === true;
// What `Module.prototype._compile` makes of a third argument: a module format on
// 20.19+ and 22.1+, a `loadAsESM` boolean on 20.17, 20.18 and 22.0, nothing before
// 20.17 or on 21. A format string there is a truthy boolean, which loads the file as
// an ES module, and `"module"` trips an internal assertion.
const COMPILE_THIRD_ARGUMENT = RegExpPrototypeTest(/^v20\.1[78]\.|^v22\.0\./, process.version)
  ? "loadAsESM"
  : RegExpPrototypeTest(/^v(?:18|19|21)\.|^v20\.(?:\d|1[0-6])\./, process.version)
    ? "ignored"
    : "format";
// Whether `_compile(source, filename, "module")` runs the main entry through the ES
// module loader, as Node's own `.js` handler does for one it detects as an ES module,
// require(esm) on or off.
const MAIN_RUNS_AS_MODULE = COMPILE_THIRD_ARGUMENT === "format";

// The directories to search when the caller chose them, or null when Node's defaults
// stand: the roots of a `require.resolve` `paths` option, or a `module.paths` other
// than the one Node built for the file. A chosen lookup is Node's to answer first, and
// Nub adds to it only after Node finds nothing. Nub's own walk from the importer would
// answer from the wrong place, and running ahead of Node it would hide what Node finds
// in a later directory.
function cjsChosenLookup(core, request, parent, options) {
  const roots = options != null && ArrayIsArray(options.paths) ? options.paths : null;
  if (StringPrototypeStartsWith(request, "./") || StringPrototypeStartsWith(request, "../")) {
    if (roots === null) return null;
    const dirs = [];
    for (let i = 0; i < roots.length; i++) {
      if (typeof roots[i] === "string") ArrayPrototypePush(dirs, pathResolve(roots[i]));
    }
    return dirs;
  }
  if (!core.isBareSubpath(request)) return null;
  if (roots === null) {
    if (parent == null || !ArrayIsArray(parent.paths)) return null;
    if (typeof parent.filename === "string") {
      const built = module_._nodeModulePaths(dirname(parent.filename));
      let same = built.length === parent.paths.length;
      for (let i = 0; same && i < built.length; i++) same = built[i] === parent.paths[i];
      if (same) return null;
    }
  }
  return cjsLookupPaths(request, parent, options);
}

// The `node_modules` directories Node's CommonJS resolver searched for a bare
// request, built the way `Module._resolveFilename` builds them: each root of a
// `require.resolve` `paths` option expanded on its own, else the parent's.
function cjsLookupPaths(request, parent, options) {
  if (!options || !ArrayIsArray(options.paths)) {
    return module_._resolveLookupPaths(request, parent) || [];
  }
  const paths = [];
  for (let i = 0; i < options.paths.length; i++) {
    const root = { paths: module_._nodeModulePaths(options.paths[i]) };
    const dirs = module_._resolveLookupPaths(request, root) || [];
    for (let j = 0; j < dirs.length; j++) {
      if (!ArrayPrototypeIncludes(paths, dirs[j])) ArrayPrototypePush(paths, dirs[j]);
    }
  }
  return paths;
}

// Phantom-dependency remediation for nub's isolated layout. The isolated layout
// (the post-flip default for npm/yarn/bun incumbents, and the standing default
// for pnpm/fresh projects) exposes only DECLARED packages at the importer's
// node_modules, so an UNDECLARED transitive that resolved under a flat
// node_modules fails. When a BARE specifier hits (ERR_)MODULE_NOT_FOUND,
// `phantomDepHint` returns the one-line opt-out to append — but ONLY when the
// package is genuinely a phantom dep.
//
// Two conditions, both required, so the hint fires ONLY for a true phantom dep:
//   (1) the bare package is in the project's graph — nub names every graph
//       package `<name>@<version>` (scoped `/` → `+`) under `node_modules/.store`,
//       so a matching entry means it's installed (GVS: symlinks into the global
//       store; non-GVS: real dirs);
//   (2) the bare package is NOT reachable at any `node_modules/<pkg>` up the
//       tree — otherwise the package resolves and the MODULE_NOT_FOUND is a
//       missing SUBPATH/file inside it (`react-dom/client-typo`), not a phantom.
// A genuine typo / absent dep fails (1); a subpath miss of a declared dep fails
// (2); the hoisted opt-out leaves no `<name>@*` entries (only internal state),
// and node-suite / plain-Node trees have no `.store` at all — none get the hint.
// NOT COVERED: the compat-tier ESM loader (Node 18.19–22.14 `import`) resolves
// in preload-async-hooks.mjs and can't reach this CJS helper, so that band
// surfaces Node's standard error without the hint; the fast tier (22.15+) and
// CommonJS `require()` on every tier are covered.
function phantomDepHint(specifier, fromPath) {
  if (!specifier || !fromPath) return null;
  const c = specifier[0];
  if (c === "." || c === "/" || c === "#" || c === "\\") return null;
  if (specifier.startsWith("node:") || module_.isBuiltin(specifier)) return null;
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(specifier)) return null; // file:/data:/http:/C:\ …
  const parts = specifier.split("/");
  const pkg = c === "@" ? parts.slice(0, 2).join("/") : parts[0];
  if (!pkg) return null;
  let dir;
  try {
    dir = dirname(String(fromPath).startsWith("file:") ? fileURLToPath(fromPath) : fromPath);
  } catch {
    return null;
  }
  const prefix = pkg.replace(/\//g, "+") + "@";
  let inStore = false;
  for (let i = 0; i < 40 && dir; i++) {
    const nm = join(dir, "node_modules");
    // Reachable here ⇒ the bare package resolves, so this miss is a subpath/file
    // inside it, not a phantom dep — suppress. existsSync follows the isolated
    // layout's top-level symlink to the real package.
    if (existsSync(join(nm, pkg))) return null;
    if (!inStore) {
      try {
        inStore = readdirSync(join(nm, ".store")).some((e) => e.startsWith(prefix));
      } catch {
        /* no `.store` at this level */
      }
    }
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  // In the graph's virtual store yet never reachable up the tree → phantom dep.
  return inStore
    ? `\n\n"${pkg}" is installed but not reachable here — it's a phantom dependency (an ` +
        `undeclared transitive). nub's isolated node_modules exposes only the packages ` +
        `declared in package.json. Add "${pkg}" to your dependencies, or add ` +
        "`node-linker=hoisted` to .npmrc to use a flat node_modules."
    : null;
}

// Append `hint` to a thrown error's message AND its printed `.stack`. V8
// materializes `.stack` LAZILY from the current `.message`, so the original
// hint-free stack MUST be read before `.message` is mutated — reading it after
// would already contain the new message and the `.replace` would double the
// hint. The marker makes it idempotent if the same error passes two catch
// sites. Best-effort: a frozen/exotic error is left verbatim.
function annotateError(err, hint) {
  try {
    if (!err || typeof err !== "object" || err.__nubPhantomHinted) return;
    ObjectDefineProperty(err, "__nubPhantomHinted", { value: true, configurable: true });
    const oldStack = typeof err.stack === "string" ? err.stack : null;
    const oldMsg = err.message;
    err.message = oldMsg + hint;
    if (oldStack !== null) {
      // A function replacement: the message carries paths, and a `$` in one is text.
      err.stack = oldStack.includes(oldMsg) ? oldStack.replace(oldMsg, () => err.message) : oldStack + hint;
    }
  } catch {
    /* read-only error: leave verbatim */
  }
}

// Upstream Node bug: CJS `require()` of a SCHEME-ONLY builtin (`node:test`,
// `node:sqlite`, `node:sea`, `node:test/reporters`) throws
// ERR_INVALID_RETURN_PROPERTY_VALUE ("… but got null") whenever ANY sync resolve
// hook is registered. Measured per-release: broken on 22.15.0–22.17.1,
// 23.5.0–23.11.1 and 24.0.0–24.3.0; fixed in 22.18.0+, 24.4.0+ and 25+ by
// nodejs/node#58612 (bfc68c8ae8, for nodejs/node#58607). The 23.x
// line reached end-of-life without the backport, and below 22.15/23.5
// `module.registerHooks` does not exist at all, so the bug is unreachable there. A
// plain-Node pass-through hook reproduces it exactly — nub only makes it
// unconditional, by always hooking on the fast tier.
//
// Mechanism: with hooks present, `resolveForCJSWithHooks` leaves its fast path and
// recomputes the URL as `convertCJSFilenameToURL(<normalized id>)`. The old helper
// keyed on `BuiltinModule.normalizeRequirableId(id)`, which is FALSE for a bare
// scheme-only id — `require("test")` is not legal — so `test` matched neither the
// builtin branch nor `isAbsolute` and came back VERBATIM. That bare id then rides
// into the load chain, where `validateLoad` waives the string-source requirement
// only for a `node:`-prefixed url, so the default step's own correct
// `{ format: "builtin", source: null }` is rejected. Upstream's fix was to strip any
// `node:` prefix and test `canBeRequiredByUsers` instead. A REGULAR builtin was
// never affected: `normalizeRequirableId("fs")` is truthy, so it already round-
// tripped to `node:fs`.
//
// Re-prefixing reproduces the fixed helper's output at the one place nub can reach.
// It is a provable no-op on a fixed Node, where the url already starts with `node:`
// and the guard cannot fire, and `isBuiltin("node:" + url)` selects exactly the
// scheme-only set — a `file:`/`data:` url, a Windows path and a bare regular builtin
// all fail it.
//
// This hook is SHARED with ESM: a `registerHooks` resolve hook fires for `import`
// too, on every version (verified on 22.15.0, 24.3.0 and 26.7.0 — both
// `import("node:test")` and a relative `import` reach it). What keeps ESM safe is
// not unreachability but the colon guard: ESM resolution always yields a
// scheme-bearing URL (`node:test`, `file:///…`), so the rewrite short-circuits
// before it can apply. Only the CJS `require()` path ever produces a bare id.
function restoreSchemeOnlyBuiltinURL(result) {
  try {
    const url = result && result.url;
    if (typeof url !== "string" || url === "" || url.includes(":")) return result;
    if (!module_.isBuiltin(`node:${url}`)) return result;
    return { ...result, url: `node:${url}` };
  } catch {
    return result;
  }
}

// The filesystem path of a `file:` importer URL, or "" for any other parent.
function filePathOf(parentURL) {
  return typeof parentURL === "string" && parentURL.startsWith("file:") ? fileURLToPath(parentURL) : "";
}

// `hookThreadArmed`: this preload runs again in the hook thread a user's `register()`
// starts and puts Nub's hooks first there (`registerFirstInHookThread`), as `--require`
// preloads do. The standalone runner's `--import` entries do not.
function makeHooks(core, watchReporting, foreignLoaderFlagPresent = foreignAsyncLoaderFlagPresent(), hookThreadArmed = true) {
  // A user's `module.register` hooks run beneath these hooks from Node 24.12 and 25.2,
  // whose default step asks them synchronously; before then that step is a stub that
  // throws (`isAsyncLoaderSyncStub`). A `--loader` registers without the wrapped
  // `module.register`, so its flag counts too. Where this preload does not run in the
  // hook thread, Nub's hooks go in beneath the user's first `register()`, and a
  // `--loader`, registered before any preload runs, has none beneath it.
  const asyncHooksReachable = !nodeHookComposeBroken();
  let loaderFlag;
  let nubBeneath = false;
  function asyncHooksBelow() {
    if (!asyncHooksReachable) return false;
    loaderFlag ??= core.loaderFlagPresent();
    return loaderFlag || (hookThreadArmed ? __userAsyncLoaderRegistered : nubBeneath);
  }
  // Nothing of Nub's runs beneath a `--loader` here: none in the hook thread, and the
  // one `registerBeneathUserHooks` adds sits under a later `register()`, not the loader.
  const loaderOverNothing = () => !hookThreadArmed && loaderFlag === true && !nubBeneath;
  installUserHookDetector(core);
  installUserAsyncLoaderDetector(hookThreadArmed || !asyncHooksReachable ? null : (register) => {
    registerBeneathUserHooks(register);
    nubBeneath = true;
  });
  const { resolveUtilRateFacade } = require("./util/rate.cjs");
  const textOf = (source) => (typeof source === "string" ? source : new TextDecoder().decode(source));

  function resolve(specifier, context, nextResolve) {
    // The fetch-handler pass tells the entry's own load from a preload's import of
    // the same file by Node resolving it first as the main, with no parent.
    noteEntryResolve(specifier, context);
    if (isServeEntryImport(specifier, context.parentURL)) return { url: specifier, shortCircuit: true };
    const utilFacade = resolveUtilRateFacade(specifier, context, !!process.versions.nub);
    if (utilFacade) return utilFacade;
    // Unlike `module.register` hooks, these also run for `require()`. Node passes
    // `importAttributes` for every import (static, dynamic, `import.meta.resolve`)
    // and leaves it undefined for `require()` and `createRequire()`. The conditions
    // cannot tell the two apart: a user may add "require" as a custom condition.
    const fromRequire = context.importAttributes === undefined;
    // A `require()` gets Nub's additive answer from the `_resolveFilename` patch inside
    // Node's default step, with the parent module and any `require.resolve` options;
    // this hook sees only the parent's URL. The hook keeps it under PnP, and where no
    // such patch is installed (the runner's `/esm` entry).
    //
    // An import goes to the user's `module.register` hooks first where Node can run them
    // from here, as its load does (`transpiled`): Nub's own resolution runs beneath
    // theirs in the hook thread, so they see the specifier as written and can answer
    // it. What Nub owns outright, its runtime's own imports, the helpers compiled output
    // imports and a replaced package, is answered here.
    const beneathUserHooks = !fromRequire && asyncHooksBelow();
    const r = core.resolveSpec(specifier, context.parentURL, fromRequire,
      beneathUserHooks || (fromRequire && nodeFirst && !process.versions.pnp));
    if (r && !r.redirect) return r;
    const nextContext = core.nextResolveContext(context);
    // Yarn PnP (ESM): PnP doesn't patch the ESM loader, so `import` of a PnP dep must
    // be resolved explicitly — through `pnpapi.resolveRequest`, passing Node's
    // `context.conditions` (the import-side set) so a DUAL package resolves to its
    // `import` build, not its `require` build. Returns a virtual `.zip` path Node
    // reads via the zipfs patch. If the api is momentarily unavailable we fall through
    // to `nextResolve`, which reaches nub's `_resolveFilename` override (delegating to
    // PnP) — so a plain dep still resolves; only a dual package's condition is lost.
    const pnp = pnpApi();
    if (pnp && !r && !module_.isBuiltin(specifier) && !specifier.startsWith("node:")) {
      try {
        // An import of a path with a `?` or `#` reaches PnP only for a file in a zip.
        const suffixed = fromRequire ? null : core.suffixedImportPath(specifier, context.parentURL);
        const res = pnpResolveEsm(pnp, specifier, nextContext, suffixed);
        if (res) return res;
      } catch { /* fall through to Node's resolver */ }
    }
    try {
      // A `paths` redirect for `require()` is left to the `_resolveFilename` patch,
      // which Node's default step calls with the original specifier and the real
      // parent: Node's CommonJS resolver ignores a `parentURL` passed here.
      if (r && !fromRequire) {
        const hit = core.resolveRedirect(r.redirect, nextContext, nextResolve);
        if (hit) return hit;
      }
      // A tsconfig `paths` or `baseUrl` alias of a bare specifier Node also resolves,
      // to an installed package of that name, never reaches the fallback for a miss
      // below, and no Nub hook sits beneath a `--loader` here to apply it. The loader
      // is asked first, as it is where Nub's hooks do sit beneath it: an answer it
      // gives stands, and the package Node's own lookup finds means it passed the
      // specifier on, so the alias goes down the chain in its place, as it does when
      // Node finds no such package or the package withholds that path. A `#` import's
      // answer lies in the importer's own package either way, so its alias goes first.
      if (beneathUserHooks && loaderOverNothing() && isBareSpecifier(specifier)) {
        const own = core.resolveSpec(specifier, context.parentURL);
        if (own !== null) {
          if (specifier[0] !== "#") {
            let asked = null;
            try {
              asked = restoreSchemeOnlyBuiltinURL(core.nextResolveRequireSide(specifier, nextContext, nextResolve));
            } catch (err) {
              const code = errorCode(err);
              if (!isResolveMiss(code) && !isResolveRefusal(code)) throw err;
            }
            if (asked !== null && !isPackageAnswer(asked.url, specifier, context.parentURL)) return asked;
          }
          const hit = own.redirect ? core.resolveRedirect(own.redirect, nextContext, nextResolve)
            : nextResolve(own.url, nextContext);
          if (hit) return hit;
        }
      }
      if (!fromRequire) {
        return restoreSchemeOnlyBuiltinURL(core.nextResolveRequireSide(specifier, nextContext, nextResolve));
      }
      requireHookDepth += 1;
      try {
        return restoreSchemeOnlyBuiltinURL(core.nextResolveRequireSide(specifier, nextContext, nextResolve));
      } finally {
        requireHookDepth -= 1;
      }
    } catch (err) {
      if (isAsyncLoaderSyncStub(err)) {
        const fallback = resolveViaParentRequire(specifier, context.parentURL);
        if (fallback) return fallback;
      }
      // A hook thread that runs no Nub hooks of its own found nothing Nub would add:
      // no file, a directory (`./lib` for `lib/index.ts`), or a `#` alias that only
      // tsconfig `paths` names, a package's exports included.
      if (beneathUserHooks && isResolveMiss(errorCode(err))) {
        const own = core.resolveSpec(specifier, context.parentURL);
        const hit = own?.redirect ? core.resolveRedirect(own.redirect, nextContext, nextResolve) : own;
        if (hit) return hit;
      }
      // An unbuilt workspace package's source, answered only by the outermost layer
      // (see `outDirPending`). A `require()` recorded it in the `_resolveFilename`
      // patch inside Node's CommonJS step. For an import, Node resolves the source
      // itself, so its realpath step and symlink settings key the module exactly as
      // they would the built file.
      const source = fromRequire ? takeOutDirSource(err) : importOutDirSource(err, specifier, context, nextResolve, nextContext);
      if (source !== null) {
        if (outDirFallbackHooks === null) return source;
        WeakMapPrototypeSet(outDirPending, err, source);
      } else if (err && err.code === "ERR_MODULE_NOT_FOUND") {
        const hint = phantomDepHint(specifier, context.parentURL);
        if (hint) annotateError(err, hint);
      }
      throw err;
    }
  }

  function importOutDirSource(err, specifier, context, nextResolve, nextContext) {
    const url = core.outDirSourceURL(err, specifier, filePathOf(context.parentURL),
      context.parentURL === undefined);
    if (!url) return null;
    try {
      return { ...nextResolve(url, nextContext), shortCircuit: true };
    } catch {
      return null;
    }
  }

  // Recovery for the async-loader `loadSync` stub: load a `file:` module ourselves when
  // Node's default load step throws ERR_METHOD_NOT_IMPLEMENTED (see isAsyncLoaderSyncStub).
  // Reads source from disk and derives the format from extension + nearest package `type`
  // (nub's own moduleFormatFor — the same source-of-truth as the transpile path). For a
  // transpilable TS/JSX file outside node_modules, route through nub's transpiler; for a
  // data-extension, through loadData; otherwise hand back raw source with the derived
  // format. Returns null if it cannot (caller re-throws). A CJS result keeps source:null
  // and hands off to the native CommonJS loader, matching the default-load contract.
  function loadViaDisk(url, ext, context) {
    try {
      const path = fileURLToPath(url);
      if (SetPrototypeHas(core.TRANSPILE_EXTS, ext) && !core.isDependency(url)) {
        return transpiled(url, ext, context);
      }
      // Plain JS: transpile only when transformable; else fall through to the raw-
      // source path below (which hands CJS back as `source:null` → Node's native
      // CJS loader), byte-identical to a non-intercepted file.
      if (SetPrototypeHas(core.PLAIN_JS_EXTS, ext) && !core.isDependency(url)) {
        const r = core.maybeTranspilePlainJs(url, ext);
        if (r) return r;
      }
      if (ext in core.dataExtsFor(url)) return loadDataFor(url, ext, context);
      const { readFileSync } = getBuiltin("node:fs");
      const source = readFileSync(path);
      const pkgType = core.getPackageType(dirname(path));
      const format = core.moduleFormatFor(ext, pkgType, path, source.toString("utf8"));
      if (format === "commonjs") return { format: "commonjs", source: null, responseURL: url, shortCircuit: true };
      return { format, source, responseURL: url, shortCircuit: true };
    } catch {
      return null;
    }
  }

  // Every load result passes through the runtime-V8-flag scan BEFORE Node compiles
  // it, whichever branch of loadInner produced it — see transform-core
  // `noteRuntimeV8FlagSource`. A no-op (one null check) unless the spawn layer armed
  // a flag for this Node.
  function load(url, context, nextLoad) {
    // The fetch-handler pass may be waiting for Node to start loading the entry.
    noteEntryLoad(url);
    if (REQUIRE_ESM || context?.importAttributes !== undefined) {
      return core.noteRuntimeV8FlagSource(loadInner(url, context, nextLoad));
    }
    // A `require()`, or a CommonJS entry, with require(esm) off: Node's CommonJS loader
    // refuses a file labelled `module`, the entry included. An ES module answer Nub made
    // itself, never one `nextLoad` handed back, goes to it unlabelled, as plain Node
    // would have it, so an ES module entry is detected and handed to the ES module
    // loader and a `require()` of one fails as under plain Node.
    let downstream = false;
    const result = loadInner(url, context, (...args) => {
      const answer = ReflectApply(nextLoad, undefined, args);
      downstream = true;
      return answer;
    });
    if (downstream || result?.format !== "module") return core.noteRuntimeV8FlagSource(result);
    return core.noteRuntimeV8FlagSource({ ...result, format: context.format });
  }

  // A data document as an ES module, or as CommonJS for a `require()` (no
  // `importAttributes`) that can't load an ES module because require(esm) is off.
  function loadDataFor(url, ext, context) {
    if (REQUIRE_ESM || context?.importAttributes !== undefined) return core.loadData(url, ext);
    return { format: "commonjs", source: core.dataCommonJs(url, ext), responseURL: url, shortCircuit: true };
  }

  // A file compiled to CommonJS is Node's CommonJS loader's to run: a `require()`
  // (no `importAttributes`, which Node passes for every import) gets the CommonJS
  // source, and an import gets the facade that loads it there (transform-core
  // `commonJsFacade`), made above a user's hooks where there are any
  // (`armFacadeHooks`).
  //
  // An import goes through the user's `module.register` hooks first, as it would
  // without Nub, wherever Node can run them from here (`asyncHooksBelow`). Nub's
  // own hooks sit beneath theirs in the hook thread (`registerFirstInHookThread`) and
  // compile the file there, so their hooks see Nub's output, as a `registerHooks` hook
  // does, and what they return is what runs: the facade's `require()` of the file gets
  // it (`requireSources`). A `require()` stays in Node's CommonJS loader, which asks no
  // `module.register` hook, as with `tsc`'s output. Plain Node's own type stripping
  // sends a CommonJS file's `require()` calls through those hooks, and an
  // import-in-the-middle 1.x hook then hands `require("express")` back as a namespace.
  function transpiled(url, ext, context, nextLoad) {
    if (context && context.importAttributes === undefined) {
      const kept = MapPrototypeGet(requireSources, url);
      if (kept === undefined) return core.loadTranspile(url, ext);
      MapPrototypeDelete(requireSources, url);
      return { format: "commonjs", source: kept, responseURL: url, shortCircuit: true };
    }
    const viaHooks = asyncHooksBelow();
    const result = viaHooks ? fromAsyncLoadHooks(url, ext, context, nextLoad) : core.loadTranspile(url, ext);
    if (!result || result.format !== "commonjs" || typeof result.source !== "string") return result;
    if (facadeHooks !== null) {
      MapPrototypeSet(facadesPending, url, result.source);
      return result;
    }
    const facade = core.forImport(url, result);
    // With its source, Node runs a `commonjs` file in the ES module loader, whose
    // `require()` sends its loads through every `module.register` hook, has no
    // `.cache` on Node 22, 24.12 and earlier, and 25, and on 22.15 answers a file another
    // import already loaded with an empty `module.exports` (22.20 does not);
    // `commonjs-sync` hands it to the CommonJS loader, as Node runs `tsc`'s output.
    if (facade === result) return { ...result, format: "commonjs-sync" };
    if (viaHooks && !module_._cache[fileURLToPath(url)]?.loaded) MapPrototypeSet(requireSources, url, result.source);
    return facade;
  }

  // The file as the `module.register` hooks returned it. Nub's hooks in the hook thread
  // compile it beneath the user's; TypeScript coming back means they never saw it, so
  // it compiles here.
  function fromAsyncLoadHooks(url, ext, context, nextLoad) {
    let answer;
    try {
      answer = nextLoad(url, { ...context, [core.MAIN_THREAD_LOAD]: { commonJsEmit } });
    } catch (err) {
      // With no Nub hooks beneath theirs (a `--loader` beside the runner's `--import`
      // entry), what the user's hooks pass on reaches Node's own loader, which can't
      // read `.tsx`.
      if (err?.code !== "ERR_UNKNOWN_FILE_EXTENSION") throw err;
      return core.loadTranspile(url, ext);
    }
    const format = answer?.format;
    if (format === "commonjs" || format === "commonjs-sync") {
      // A hook that drops the source leaves Node to read the file, which for a file
      // Nub compiles means Nub's compile.
      if (answer.source == null) {
        const own = core.loadTranspile(url, ext);
        return own.format === "commonjs" ? own : answer;
      }
      return { format: "commonjs", source: textOf(answer.source), responseURL: url, shortCircuit: true };
    }
    if (answer == null || answer.source == null) return answer;
    if (format === "module-typescript" || format === "commonjs-typescript" || format === "typescript") {
      return core.loadTranspile(url, ext, textOf(answer.source));
    }
    return answer;
  }

  function loadInner(url, context, nextLoad) {
    const ext = core.extname(url);

    // Watch mode: surface this file's nearest config files (tsconfig.json,
    // package.json) + sibling `.env*` so edits to them restart the run. Done for
    // every user file (not just transpiled ones) — getTsconfigForDir/
    // getPackageType self-report via the injected watch hooks.
    if (watchReporting && url.startsWith("file:") && !core.isNodeModules(url)) {
      try {
        const dir = dirname(fileURLToPath(url));
        core.getTsconfigForDir(dir);
        core.getPackageType(dir);
      } catch {}
    }

    // Import Text (attribute-keyed): honor `with { type: "text" }` on ANY extension,
    // ahead of extension dispatch so `import s from "./c.yaml" with {type:"text"}`
    // returns raw text, not parsed YAML. Where Node knows the flag (`nativeImportText()`
    // — 24.19+ on the 24.x line, 26.5+ on 26.x) step aside and let Node's own
    // textStrategy own it — nub injects --experimental-import-text there, so the
    // additive "would plain Node + the flag do the same?" test holds and users get
    // Node's exact semantics. Elsewhere Node has no text-import support, so nub
    // polyfills via loadTextImport (placed after watch reporting so a text file gets
    // the same watch treatment, and before the extension/data dispatch so the attribute
    // wins over the `.txt`/`.yaml`/… data loaders and Node-native JSON; it shortCircuits
    // so Node's own unknown-'text'-attribute validation never runs). The compat-tier
    // hook in preload-async-hooks.mjs always polyfills — that tier tops out at Node
    // 22.14, below every flag-bearing release, so native import-text is never reachable
    // there.
    // (Node 18.20+ parses the `with` syntax; the 18.19.x floor cannot.)
    // The scheme gate applies only to the POLYFILL leg: this branch precedes
    // extension dispatch, so `extname`'s gate does not cover it, and the polyfill
    // reads the bytes off disk — only a `file:` URL has bytes there. The native
    // leg needs no scheme restriction: it hands the URL straight back to the
    // chain, and gating it would drop `data:text/plain` + `type: "text"` into
    // the unknown-data-URL-format trap below instead of Node's own text answer.
    // A non-`file:` URL on the polyfill tier falls through to `nextLoad` with
    // every other unclaimed URL.
    if (context?.importAttributes?.type === "text" && (nativeImportText() || core.isFileUrl(url))) {
      return nativeImportText() ? nextLoad(url, context) : core.loadTextImport(url);
    }

    // A USER resolve hook (a ts-node/tsx-style transpiler registered AFTER nub's
    // own preload hook) claimed this file with the bare 'typescript' format: defer
    // to the user's own load chain. The discriminator is `__userHooksRegistered`,
    // NOT the bare format alone — Node's NATIVE CJS loader ALSO emits the bare
    // string 'typescript' for a `.ts` entry/require whose nearest package.json has
    // no explicit `type` (cjs/loader.js getFormatOfExtensionlessFile, lines ~1986),
    // and in that native case nub MUST transpile (Node's strip-only mode can't
    // handle enums/namespaces). So we only step aside when a user hook is present:
    // nub registers exactly one hook set from the preload, the user registers theirs
    // later, and registering theirs OUTERMOST (LIFO) means their load hook wraps
    // nub's — it sets format='typescript', calls nextLoad into nub, and (without this
    // guard) nub would transpile with oxc — a type-stripper, not a module-format
    // transformer — leaving `export {}` verbatim and, for a `type:commonjs` package,
    // handing Node format='commonjs' + ESM source = invalid CJS. Stepping aside lets
    // nub fall through to Node's native load, returning raw TS source back up to the
    // user's outer hook, which does the real ESM->CJS conversion, matching Node.
    // Native 'module-typescript'/'commonjs-typescript' formats still fall through to
    // nub's transpile below, so normal augmentation is unchanged.
    //
    // tsx 4.2x writes the bare `commonjs`/`module` form instead of 'typescript'
    // (`outerHookOwnsFormat`), and the hook that wrote it must also be able to
    // transform what it gets back: a user registration WITH a load hook
    // (`__userLoadHookRegistered`), or a loader registered through
    // `module.register` (`userAsyncLoaderActive`), which the registerHooks counter
    // cannot see and which nub has no way to inspect. A resolve-only user hook
    // that labels a `.ts` file keeps nub as its transformer. The 'typescript'
    // branch keeps its own narrower gate: a non-transpiling async loader (a
    // telemetry `--import`) must not turn a bare 'typescript' from Node's own
    // CJS loader into a step-aside.
    //
    // Nor does a file whose tsconfig says `"module": "commonjs"` step aside on a bare
    // 'typescript': nub's output for it is already CommonJS, so the objection above
    // does not apply, and Node, handed the raw source, strips it, finds `export`, and
    // loads it again as an ES module, which nub then answers with CommonJS. On a Node
    // that strips types by default, that second answer ran nothing and exited 0.
    if (context && (
      (__userHooksRegistered && context.format === "typescript" && !core.emitsCommonJs(url)) ||
      ((__userLoadHookRegistered || userAsyncLoaderActive(foreignLoaderFlagPresent)) &&
        core.outerHookOwnsFormat(context.format, ext) && !core.isDependency(url))
    )) {
      return nextLoad(url, context);
    }

    // R12: never transpile `.ts`/`.tsx`/… inside node_modules. Node itself throws
    // ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING for TS under node_modules; if
    // nub transpiled it instead, that native error would never surface and nub
    // would be MORE permissive than Node. Fall through to `nextLoad` so Node's own
    // handling (and its error) applies. (The TS-parent extensionless resolution in
    // the resolve hook is intended and stays — only this load-time transpile is
    // gated.)
    if (SetPrototypeHas(core.TRANSPILE_EXTS, ext) && !core.isDependency(url)) {
      return transpiled(url, ext, context, nextLoad);
    }
    // Project-source plain JS (`.js`/`.mjs`/`.cjs`): transpile ONLY when it carries
    // transformable syntax. A no-op plain-JS file returns null here and falls through
    // to Node's native loader (the `nextLoad`/relabel path below) BYTE-FOR-BYTE — it
    // is never intercepted, so native CJS/ESM behavior (the relabel, require.cache,
    // the require-of-ESM-syntax-`.cjs` error) is preserved. node_modules excluded.
    if (SetPrototypeHas(core.PLAIN_JS_EXTS, ext) && !core.isDependency(url)) {
      const r = core.maybeTranspilePlainJs(url, ext);
      if (r) return r;
    }
    // Data-format imports. dataExtsFor pins node_modules to nub's BUILT-IN loaders, so
    // the project's `loader` config can't redefine how a dependency's imports load.
    if (ext in core.dataExtsFor(url)) return loadDataFor(url, ext, context);

    // Fidelity: a `data:` URL whose MIME maps to no module format (e.g.
    // `data:application/x-unknown,…`) must surface Node's ERR_UNKNOWN_MODULE_FORMAT.
    // Node's default load returns `format: null` for this, which its ASYNC loader path
    // later converts to ERR_UNKNOWN_MODULE_FORMAT in validateLoadResult. But nub's SYNC
    // `module.registerHooks` load hook routes the default step's result through
    // customization_hooks' validateLoadSloppy -> validateFormat, which accepts only a
    // string or `undefined` and throws ERR_INVALID_RETURN_PROPERTY_VALUE on `null` —
    // and it does so INSIDE the `nextLoad` call below (the validator wraps each step),
    // so nub never gets the result back to normalize it, and nub's own load-hook frame
    // leaks into the user-visible stack. Vanilla Node, having registered no hook on this
    // path, never hits that validator and throws the correct ERR_UNKNOWN_MODULE_FORMAT.
    // Return `format: undefined` (not the default step's `null`) WITHOUT calling the
    // default load: undefined passes validateFormat, then Node's own
    // #translate -> validateLoadResult sees format == null and throws the NATIVE
    // ERR_UNKNOWN_MODULE_FORMAT — byte-identical to plain Node (the `[code]` name
    // decoration, the exact message, and a stack with zero nub frames). Short-circuit
    // so the chain stops here; the empty source is never read (the throw precedes any
    // translation).
    if (typeof url === "string" && url.startsWith("data:") &&
        (!context || context.format == null) &&
        unknownDataUrlFormat(url)) {
      return { format: undefined, source: "", shortCircuit: true };
    }

    let r;
    try {
      r = nextLoad(url, context);
    } catch (err) {
      // Async-loader `loadSync` stub (the load-hook twin of the resolve recovery): with a
      // USER async `module.register` loader present, nub's sync load hook forces the default
      // step onto the synchronous chain, which calls the async-hooks `loadSync` stub →
      // ERR_METHOD_NOT_IMPLEMENTED. Recover by loading the module ourselves: read source
      // from disk and derive the format from the URL/extension (the same source-of-truth
      // nub's own transpile path uses), so the synchronous module-job gets real source
      // instead of crashing. node:/data:/non-file URLs and the no-format case fall through
      // to a re-throw (we can't synthesize those here). Re-throw anything that isn't the stub.
      if (isAsyncLoaderSyncStub(err) && typeof url === "string") {
        // Builtins: hand back the `builtin` format with no source — Node loads them
        // natively (a `node:`-scheme module the default load would have returned builtin for).
        if (url.startsWith("node:") || module_.isBuiltin(url)) {
          return { format: "builtin", source: null, shortCircuit: true };
        }
        if (url.startsWith("file:")) {
          const recovered = loadViaDisk(url, ext, context);
          if (recovered) return recovered;
        }
      }
      // A user `module.register` loader answers a CommonJS file with no source, and
      // where the sync validator is strict that answer throws on its way back to this
      // hook; plain Node, with no sync hook, loads the file through its CommonJS
      // loader. `commonjs-sync` is that loader: it reads the file itself and keeps a
      // real `require.cache`, and the source only names its exports. The rejected
      // result never reaches this hook, so the file's own format by Node's rules stands
      // in for the one it declared: a JSON or ES module file keeps the error plain Node
      // raises for its missing source, whatever `resolve` hinted.
      if (nodeLoadValidatorStrict() && err && err.code === "ERR_INVALID_RETURN_PROPERTY_VALUE" &&
          RegExpPrototypeTest(ASYNC_TIER_NO_SOURCE, err.message) &&
          core.nodeFileFormat(url) === "commonjs") {
        return {
          format: "commonjs-sync",
          source: getBuiltin("node:fs").readFileSync(fileURLToPath(url)),
          shortCircuit: true,
        };
      }
      core.explainMappedExtension(err, url);
      throw err;
    }

    // #18 — relabel a `commonjs` result as `commonjs-sync` for `file:` URLs ON THE
    // `import()`-OF-CJS PATH so the module (and its inner require()s) routes through
    // Node's SOUND synchronous CJS translator (loadCJSModuleWithModuleLoad), which
    // builds a real CJS `require` with `.cache`/`.extensions`. Without this, nub's
    // sync load hook makes Node pick loadCJSModuleWithSpecialRequire — a hand-rolled
    // `require` missing `.cache`/`.extensions` — so CJS that does `require.cache[...]`
    // (next's bundled `conf`) crashes with "Cannot convert undefined or null to
    // object". Version-banded in Node: broken 22.15–~25, fixed in 26 via the
    // special-require repair (#60380); the relabel is a no-op on 26.
    //
    // Two narrowing guards make this surgical — relabel ONLY the path that actually
    // hits the broken translator, so nothing else moves:
    //
    //  (1) IMPORT PATH ONLY. The bad special-require is chosen only when CJS is
    //      reached via dynamic `import()`. On the broken band Node passes that load
    //      step `context.conditions` as an ARRAY containing "import"; a plain
    //      `require()` of the same file passes an empty-object `conditions` (no
    //      "import"). Gating on the "import" condition leaves `require()` loads
    //      untouched — without this, relabeling a `require()`-loaded `.cjs` that
    //      contains ESM syntax makes Node's sync translator accept it instead of
    //      throwing "Unexpected token 'export'" (a real regression: it swallows the
    //      syntax error vanilla Node raises). On Node 26 the require path also carries
    //      an array but without "import", and the relabel is a no-op there regardless.
    //
    //  (2) NO USER LOADER/HOOK. Skip whenever a USER async ESM loader OR a USER sync
    //      `module.registerHooks` hook is active. Relabeling makes Node treat the
    //      module as ESM-translatable, re-routing inner resolution through the user's
    //      hook chain — which changes resolve-hook call shape/count (the
    //      module-hooks resolve-import-cjs contract) and breaks async-loader interop
    //      (the source-backfill EXCEPTION block below documents the same hazard). When
    //      nub is the SOLE loader (the next-build/dev common case) the path is nub's
    //      own, so the relabel is safe; otherwise leave the native-CJS handoff intact.
    //
    //  (3) A REAL SOURCE. Node's validateSourcePermissive exempts a null source for
    //      'commonjs' ONLY, so relabeling a null-source result to 'commonjs-sync'
    //      makes Node throw ERR_INVALID_RETURN_PROPERTY_VALUE out of nub's own hook.
    //      The default load step yields a Buffer here whenever nub is the sole loader,
    //      and null only on the async-loader defaultLoad quirk — i.e. exactly when (2)
    //      should already have declined. Keeping this as an independent precondition
    //      means a future gap in (2)'s detection degrades to "no optimization" rather
    //      than to a crash, which is how #669 reached users.
    if (
      r && r.format === "commonjs" && r.source != null &&
      typeof url === "string" && url.startsWith("file:") &&
      ArrayIsArray(context && context.conditions) &&
      ArrayPrototypeIncludes(context.conditions, "import") &&
      !__userHooksRegistered && !userAsyncLoaderActive(foreignLoaderFlagPresent)
    ) {
      return { ...r, format: "commonjs-sync" };
    }

    // nub's sync `module.registerHooks` load hook forces the synchronous
    // module-job (ModuleJobSync.syncLink -> loadAndTranslateForImportInRequiredESM),
    // which cannot async-fetch source. When a user `--experimental-loader` resolve
    // hook sets `format` without a `source` (a pattern vanilla Node tolerates on its
    // async load path by fetching the source itself), the default load returns
    // source:null and Node's assertBufferSource throws ERR_INVALID_RETURN_PROPERTY_VALUE.
    // Backfill the source from disk so the sync path matches Node — without touching
    // nub's own resolve/transpile hooks.
    //
    // EXCEPTION — format 'commonjs' (and 'builtin') MUST keep source:null. For those
    // formats Node's ESM loader deliberately returns no source and hands the module
    // off to the NATIVE CommonJS loader (Module._load), where `require()` uses CJS
    // resolution. A CJS `.js` ENTRY, when a user `--experimental-loader` is active, is
    // routed through the ESM loader for format detection but still loads as CJS this
    // way. If we backfilled its source, the ESM loader would instead translate it via
    // its CommonJS-to-ESM wrapper, routing every inner `require()` through the ESM
    // resolve hook — so `require('assert')` would hand the bare 'assert' specifier to
    // the user's resolve hook and crash with ERR_INVALID_RETURN_PROPERTY_VALUE (the
    // shadow-realm/custom-loaders corpus failure). Only ESM-shaped formats ('module',
    // 'json', 'wasm', …) genuinely need the source on the sync path.
    // ('commonjs-sync' is excluded for the same reason as 'commonjs' — it's the
    // sync CJS handoff the #18 relabel above produces; backfilling its source would
    // re-route inner require()s through the ESM wrapper. The relabel block early-
    // returns, so this is defense-in-depth against a future refactor.)
    if (
      r && r.source == null && r.format &&
      r.format !== "commonjs" && r.format !== "commonjs-sync" && r.format !== "builtin" &&
      typeof url === "string" && url.startsWith("file:")
    ) {
      try {
        const { readFileSync } = getBuiltin("node:fs");
        return { ...r, source: readFileSync(fileURLToPath(url)) };
      } catch { /* fall through with the original result */ }
    }
    return r;
  }

  return { resolve, load };
}

// Give a Node internal we are about to wrap the name its own frame used to print.
// V8 derives a CallSite's method name by finding the function as a property of its
// receiver, so once `Module._resolveFilename` points at our wrapper, delegating to
// the saved original through `.call()` prints `Module.<anonymous>` instead of
// `Module._resolveFilename`, and `CallSite.getFunctionName()` goes null (these
// internals carry no own name). The null is what breaks the REPL: node:repl cuts a
// trace at the LAST null-named frame — normally its own `REPL1:1` eval frame — and
// the frames nub adds to a CJS resolve push that one past the default
// `Error.stackTraceLimit` of 10, leaving the delegated original as the only
// null-named frame, so `require("./missing")` prints with no trace at all. Naming
// the original restores Node's exact frame text. The REPL's own frame is still past
// the capture limit, so no null-named frame remains and node:repl's `findLastIndex`
// returns -1 — `slice(0, -1)` then drops just the outermost frame instead of the
// whole trace.
function nameInternalFrame(fn, name) {
  try {
    ObjectDefineProperty(fn, "name", { value: name, configurable: true });
  } catch { /* frozen/exotic: leave verbatim */ }
  return fn;
}

// ── CommonJS require() augmentation (BOTH tiers) ────────────────────
// `module.registerHooks`' CJS-`require()` coverage is INCOMPLETE before ~Node 24:
// on Node 22.15 a `require()` from a `.cts` parent (which Node loads via the ESM
// translator's special-require) hits native Module._resolveFilename with no
// tsconfig/extensionless handling — a `require('@alias')` or `require('./x')` of a
// `.ts` target throws MODULE_NOT_FOUND, while the same code works on Node 26 (where
// registerHooks does cover it) and on the fast `import` path. On the compat tier
// (18.19–22.14) the only hook surface is `module.register`, which intercepts the
// ESM loader ONLY — so `require()` is entirely unaugmented there. Both gaps have
// the same closure: install this main-thread CJS shim, reusing the core's canonical
// resolveCjsPath / loadTranspile (no drift). It tries nub's resolution first and
// FALLS THROUGH to native on a miss, so it is a safe no-op on the versions where
// registerHooks already covers require (Node 24+/26). Mechanism stays within the
// augmenter rules: exactly what `--require`-installing the ts-node / tsx CJS shim
// has always done.
//
// This error is surfaced ONLY on Node versions without native require(esm)
// (< 20.19 / 22.0–22.11), where require() of an ES module genuinely cannot work.
// On every require(esm)-capable Node, Node loads the ES module itself and this is
// never reached. The message is user-facing: no internal mechanism names.
function requireEsmError(filename) {
  const err = new Error(
    `Cannot require() this file — it is an ES module.\n` +
    `  ${filename}\n` +
    `It uses \`import\`/\`export\`, so it loads as an ES module, and this version of ` +
    `Node can't require() an ES module. Load it with \`import(...)\` instead, rename ` +
    `it to .cts for a CommonJS module, or upgrade Node.`,
  );
  err.code = "ERR_REQUIRE_ESM";
  return err;
}

// `withClassicTranspile` — also install the `require.extensions` (classic CommonJS
// loader) transpile hook. Needed ONLY on Node WITHOUT native require(esm)
// (< 20.19 / 22.0–22.11): there, `module.register`'s ESM-loader hooks can't reach a
// `require()`, AND an ES module simply can't be require()d, so we transpile CJS
// content classically and surface a clean error for ESM content. On require(esm)-
// capable Node we DON'T install it — registering `require.extensions['.ts']` would
// shadow Node's own native require(esm) of ES-module `.ts` files (breaking
// `require("./esm.ts")`), and the resolve shim below plus the tier's load hook
// already cover resolution + transpile.
//
// `esmThroughRequire`, set where the classic path runs on a Node that has require(esm)
// (Node's hook thread, and the main thread beside a foreign loader on the
// broken-compose band): an ES-module file goes to that, with Nub's transpiled source,
// as sync hooks would have handed it.
//
// `compileCommonJs`, set beside a foreign loader on that band, where the loader worker
// hands every compiled CommonJS import to Node's CommonJS loader (async-hooks.cjs
// `classicRequire`), so this `require()` is the one that runs the emit.
const NODE_TYPE_STRIPPING = { __proto__: null, ".ts": "loadTS", ".cts": "loadCTS", ".mts": "loadMTS" };
function installCjsRequireHooks(core, withClassicTranspile, esmThroughRequire = false, compileCommonJs = false) {
  const origResolveFilename = nameInternalFrame(module_._resolveFilename, "_resolveFilename");
  nodeFirst = !withClassicTranspile && typeof module_.registerHooks === "function";
  const requireRunsLoaderHooks = !withClassicTranspile && nubHooksRegistered;
  commonJsEmit = (requireRunsLoaderHooks || compileCommonJs) && REQUIRE_ESM;
  core.setCommonJsEmit(commonJsEmit);
  if (commonJsEmit) installCommonJsLoader(core);

  // The classic transpile handlers registered below put `.ts`/`.cts`/`.mts`/`.tsx`/
  // `.jsx` into `Module._extensions`, and Node's `_findPath` runs `tryExtensions` over
  // EVERY key of that object during LOAD_AS_FILE — before it ever tries
  // LOAD_AS_DIRECTORY. Registering them therefore reorders Node's own resolution
  // INSIDE dependencies: `require("pkg/sub")` picks a dep's unshipped `sub.ts` over the
  // `sub/index.js` Node loads, and a dep's internal `require("./util")` picks `util.ts`
  // where Node reports it missing. Both hand back a silently different module.
  //
  // Deps are NEVER transpiled — the same invariant the `.js`/`.cjs` handler below
  // states — and the fast tier already resolves both shapes Node's way, so this keeps
  // the two tiers in agreement. The check is on Node's ANSWER rather than a guess about
  // the request, so nothing is re-resolved unless our own keys actually changed the
  // outcome; the retry then reports whatever Node itself would, error included.
  //
  // Every extension nub adds to `Module._extensions` that Node does not have of its
  // own. `.cjs` belongs here with the TypeScript family: Node registers only `.js`,
  // `.json` and `.node`, so nub's `.cjs` handler likewise widens LOAD_AS_FILE and
  // lets `require("dep/x/sub")` find a dependency's `sub.cjs` that plain Node reports
  // missing. An explicit `require("dep/x/sub.cjs")` is unaffected either way — an
  // exact path is found by stat, without consulting the extension list at all.
  const NUB_ADDED_EXTS = [".ts", ".cts", ".mts", ".tsx", ".jsx", ".cjs"];
  // A `require.extensions` handler that is ALREADY registered for one of these
  // when this runs belongs to a transpiler the user chose, and it stays in charge
  // of that extension: nub's classic shim neither replaces it nor pre-judges its
  // files as ES modules at resolve time. Every `--require` runs before any `--import`, so on
  // the compat tier — where nub's own preload is an `--import` — tsx's
  // `--require`d preflight installs its `.ts` handler FIRST; nub then overwrote
  // it, and a file tsx would have compiled to CJS (mixed `import` + `require`,
  // the shape its ESM hook hands to the CJS loader) died in nub's handler as
  // "Cannot require() this file — it is an ES module". Node itself registers only
  // `.js`/`.json`/`.node`, so nothing but a user transpiler holds one of these
  // keys here.
  //
  // The exception is Node's own type stripping on 23.6–23.11, the one line that
  // registers `.ts`/`.cts`/`.mts` handlers of its own (22.18+ and 24 strip inside the
  // `.js` handler). Only the hook thread runs this classic path on a Node that strips
  // types, and there those handlers would refuse an enum that Nub compiles.
  const nodeStripsTypes = (ext) =>
    withClassicTranspile && module_._extensions[ext]?.name === NODE_TYPE_STRIPPING[ext];
  // A dependency's file still gets Node's own handler, and its error.
  const nodeTypeHandlers = { __proto__: null };
  for (const ext in NODE_TYPE_STRIPPING) {
    if (nodeStripsTypes(ext)) nodeTypeHandlers[ext] = module_._extensions[ext];
  }
  const foreignExts = new Set(
    [...core.TRANSPILE_EXTS, ...core.allDataExts(), ...NUB_ADDED_EXTS].filter((ext) =>
      ext !== ".js" && ext !== ".json" && ext !== ".node" && ObjectHasOwn(module_._extensions, ext) &&
      !nodeStripsTypes(ext)),
  );
  // Ownership of a key is decided per lookup, never frozen at start-up: user code
  // may install or replace a handler after nub's preload (`--import tsx` runs
  // after every `--require`), and from then on that key is the user's own
  // widening of LOAD_AS_FILE, exactly as under plain Node plus their handler —
  // `require("dep/sub")` finding a dependency's `sub.ts` through it is the answer
  // to preserve. A key is nub's only while BOTH hold: nub introduced it (it was
  // not in `foreignExts` — a user's `.cjs` handler that nub merely wraps still
  // counts as theirs) and it still holds a function nub registered below
  // (`nubHandlers`). Anything else is not nub's to strip, nor to pre-judge.
  const nubHandlers = new Set();
  const nubOwnsExt = (ext) => !SetPrototypeHas(foreignExts, ext) && SetPrototypeHas(nubHandlers, module_._extensions[ext]);
  const withoutNubAddedExtensions = (fn) => {
    const saved = [];
    for (let i = 0; i < NUB_ADDED_EXTS.length; i++) {
      const ext = NUB_ADDED_EXTS[i];
      if (nubOwnsExt(ext)) {
        ArrayPrototypePush(saved, [ext, module_._extensions[ext]]);
        delete module_._extensions[ext];
      }
    }
    try {
      return fn();
    } finally {
      for (let i = 0; i < saved.length; i++) {
        const pair = saved[i];
        module_._extensions[pair[0]] = pair[1];
      }
    }
  };
  const isDepAddedExtHit = (filename) =>
    typeof filename === "string" &&
    nubOwnsExt(pathExtname(filename)) &&
    core.isDependency(pathToFileURL(filename).href);

  const checkedTsTarget = (resolved, isMain = false) => {
    // This pre-check stays at RESOLVE time even though `_resolveFilename` also
    // answers `require.resolve()`, for which a path lookup is not a load. Below the
    // Node #60380 fix, `require()` of a transpiled ES module dies inside the
    // loader-worker translator with an opaque `cjsCache.get(...)` TypeError, and
    // that happens before any load hook of ours can run — so a load-time refusal
    // never gets its turn and Node's own crash is what the user sees.
    //
    // The cost is that `require.resolve()` of an ESM-syntax TS target throws here
    // instead of returning the path. Telling the two callers apart is not reliable
    // across the band this is live on: Node passes 3 arguments from `Module._load`
    // and 4 from `require.resolve` up to 22.14, but 22.15 and 22.16 pass 4 for both
    // while still lacking native TS — and the translator crash is present on
    // exactly those versions. A clean error beats an opaque crash, so this stays,
    // except in the hook thread, whose CommonJS loads through the classic loader and
    // hands an ES module to require(esm) (`esmThroughRequire`), and for the main
    // entry, which `compileModule` runs as an ES module.
    if (withClassicTranspile && !esmThroughRequire && !(isMain && MAIN_RUNS_AS_MODULE) &&
        nubOwnsExt(pathExtname(resolved)) && core.requireTargetIsEsm(resolved, pathExtname(resolved))) {
      throw requireEsmError(resolved);
    }
    return resolved;
  };

  const nubResolveFilename = function (request, parent, isMain, options) {
    let resolved = null;
    // The directories the caller chose, or null. A tsconfig alias belongs to the real
    // importer and applies either way; the empty list leaves the rest until Node has
    // answered.
    let chosen = null;
    const parentPath = parent && typeof parent.filename === "string" ? parent.filename : null;
    try {
      if (nodeFirst) chosen = cjsChosenLookup(core, request, parent, options);
      resolved = core.resolveCjsPath(request, parentPath, chosen === null ? undefined : []);
    } catch { /* fall through to Node */ }
    if (resolved !== null && typeof resolved === "object") {
      // A `paths` redirect (see transform-core `resolveRedirect`). Node's CommonJS
      // resolver tries a self-reference from the parent's own package first, so a
      // parent whose filename is the target's `package.json` makes it answer from
      // that exact copy, with the require conditions and `options.conditions`.
      const redirect = resolved;
      resolved = redirect.otherwise ?? null;
      for (const p of redirect.packages) {
        if (core.namesABuiltin(p.specifier)) {
          if (p.file) {
            resolved = p.file;
            break;
          }
          continue;
        }
        const anchor = {
          __proto__: parent ?? null,
          filename: p.packageJson,
          paths: module_._nodeModulePaths(dirname(p.packageJson)),
        };
        // The parent is made up. Node caches a self-reference under the parent's
        // lookup, which a later `paths` root inside this package shares, so that entry
        // is kept out of Node's cache. Nor are the caller's `paths` this lookup.
        const memo = nodeFirst ? module_._pathCache : null;
        if (memo !== null) module_._pathCache = { __proto__: null };
        try {
          return ReflectApply(origResolveFilename, this,
            [p.specifier, anchor, false, nodeFirst && options ? { ...options, paths: undefined } : options]);
        } catch (err) {
          if (!core.isPackageRefusal(err)) throw err;
          if (p.file) {
            resolved = p.file;
            break;
          }
        } finally {
          if (memo !== null) module_._pathCache = memo;
        }
      }
    }
    // Keyed by the file's real path, as Node keys what it resolves itself, so a file
    // reached through a symlinked directory and directly is one module.
    if (resolved) return checkedTsTarget(core.cjsRealPath(resolved, !!isMain), isMain);
    // Yarn PnP (CJS): `.pnp.cjs` already patched THIS function (origResolveFilename)
    // to resolve from PnP's manifest, including zip-stored deps — so we just delegate
    // to it. The one snag is that a registered customization hook makes Node thread a
    // `conditions` option that PnP rejects ("aren't supported by PnP yet
    // (conditions)"), so strip it first. The require/default condition PnP then
    // applies is exactly right for `require()`. This replaces the former
    // `pnpapi.resolveRequest` reimplementation: simpler, and with no `findPnpApi` in
    // the hot path there is no lookup-miss to leak a `conditions` crash on Windows.
    //
    // GATED ON PnP (`process.versions.pnp`). Off PnP the strip is NOT a harmless
    // no-op: a user who passes custom `conditions` to require-side resolution via
    // `module.registerHooks` (Node's module-hooks custom-conditions tests) relies on
    // Node's own `_resolveFilename` honoring them, and unconditionally deleting the
    // key silently dropped their conditions — breaking module-hooks/test-module-hooks-
    // custom-conditions{,-cjs}. PnP is the only resolver that rejects `conditions`, so
    // only strip when PnP is actually active; everywhere else conditions pass through.
    if (process.versions.pnp && options && "conditions" in options) {
      options = { ...options };
      delete options.conditions;
    }
    try {
      const byNode = ReflectApply(origResolveFilename, this, [request, parent, isMain, options]);
      if (withClassicTranspile && isDepAddedExtHit(byNode)) {
        // `_findPath` memoizes into `Module._pathCache` and returns that entry before
        // it ever consults the extension list, so the retry would be handed the same
        // TS hit and the removal below would look like a no-op. Drop the memo first.
        // Purging by VALUE rather than rebuilding the cache key keeps this off Node's
        // internal key format, which differs across the supported range.
        const keys = ObjectKeys(module_._pathCache);
        for (let i = 0; i < keys.length; i++) {
          const key = keys[i];
          if (module_._pathCache[key] === byNode) delete module_._pathCache[key];
        }
        return withoutNubAddedExtensions(() =>
          ReflectApply(origResolveFilename, this, [request, parent, isMain, options]),
        );
      }
      return byNode;
    } catch (e) {
      // Node sets `requireStack` when its whole lookup found nothing. A package whose
      // `exports`, `imports` or `main` target is missing ends the lookup without it.
      if (chosen !== null && e && e.code === "MODULE_NOT_FOUND" && e.requireStack) {
        let hit = core.resolveCjsPath(request, parentPath, chosen);
        if (hit !== null && typeof hit === "object") hit = hit.otherwise;
        if (hit) return checkedTsTarget(core.cjsRealPath(hit));
      }
      // Under PnP, an in-tree issuer requiring a dep NOT in its manifest makes PnP
      // throw. That is nub's OWN transpile helpers (e.g. `@oxc-project/runtime`),
      // injected into transpiled user code and resolved via NODE_PATH globalPaths
      // (A30). Fall back to Node's native path resolver, which PnP does NOT patch.
      // Gated to PnP so off-PnP a genuine miss surfaces Node's own error unchanged.
      if (process.versions.pnp && e && e.code === "MODULE_NOT_FOUND") {
        const lookupPaths = module_._resolveLookupPaths(request, parent) || [];
        const found = module_._findPath(request, lookupPaths, isMain);
        if (found) return found;
      }
      if (e && e.code === "MODULE_NOT_FOUND") {
        const fromPath = parent && typeof parent.filename === "string" ? parent.filename : null;
        // The unbuilt workspace package's source comes last, after every resolver a
        // user put in front of Node's (see `outDirPending`). Inside the resolve hooks
        // a `require()` runs through, the outermost hook offers it once the error
        // reaches it unrecovered. Below a user's own wrapper of this function, with no
        // hook above, nothing can, so the wrapper's fallback and then Node's error
        // stand, as on 95138fdf4.
        const deferred = requireHookDepth > 0;
        const source = (deferred || module_._resolveFilename === nubResolveFilename) &&
          core.outDirSource(e, request, fromPath, !!isMain, () => cjsLookupPaths(request, parent, options));
        if (source) {
          let byNode;
          try { byNode = ReflectApply(origResolveFilename, this, [source, parent, isMain, options]); } catch { throw e; }
          // An ES module source is out of reach of the classic tier's `require()`, so
          // Node's MODULE_NOT_FOUND stands rather than turning into ERR_REQUIRE_ESM:
          // code that treats a missing optional package as absent keeps working.
          if (withClassicTranspile && nubOwnsExt(pathExtname(byNode)) &&
              core.requireTargetIsEsm(byNode, pathExtname(byNode))) {
            throw e;
          }
          if (!deferred) return byNode;
          WeakMapPrototypeSet(outDirPending, e, { url: pathToFileURL(byNode).href, shortCircuit: true });
          throw e;
        }
        const hint = phantomDepHint(request, fromPath);
        if (hint) annotateError(e, hint);
      }
      if (e && e.code === "ERR_PACKAGE_PATH_NOT_EXPORTED") {
        const esm = core.importOnlyExport(request, parent && typeof parent.filename === "string" ? parent.filename : null);
        if (esm) return esm;
      }
      throw e;
    }
  };
  module_._resolveFilename = nubResolveFilename;

  if (!withClassicTranspile) return;

  // require.extensions: transpile via the SAME loadTranspile the load hook uses —
  // target:'es2022' lowering (`using`), tsconfig, source maps, the Stage-3
  // decorator guard, and module-format detection are all identical to the fast
  // tier. The path is already a real TS file (Module._resolveFilename ran first).
  // A module-format source can't be _compile'd as CJS — same clean error as above —
  // unless it is the main entry, which runs through the ES module loader, whose hooks
  // transpile it, as Node runs a main `.js` file it detects as an ES module.
  //
  // A dependency's TypeScript is never transpiled — the same invariant the `.js`/
  // `.cjs` handler below states as its case (1). The resolution-side retry keeps
  // most dep TS from ever reaching here, but an explicit path (`require(
  // "./node_modules/pkg/inner.ts")`) names the file directly and skips resolution
  // entirely, so the bail has to live at the load step too. Delegating to the native
  // `.js` handler rather than throwing is what Node itself does: an extension it has
  // no handler for falls back to `.js` via `findLongestRegisteredExtension`, so this
  // reproduces plain Node's own error instead of inventing one nub would have to own.
  const nativeJs = module_._extensions[".js"];
  const COMPILE_AS_COMMONJS = COMPILE_THIRD_ARGUMENT === "loadAsESM" ? false : "commonjs";
  const compileModule = (mod, filename, source) => {
    if (!esmThroughRequire && !(mod.id === "." && MAIN_RUNS_AS_MODULE)) throw requireEsmError(filename);
    mod._compile(source, filename, "module");
  };
  const transpileExtension = (mod, filename) => {
    if (core.isDependency(pathToFileURL(filename).href)) {
      const handler = nodeTypeHandlers[pathExtname(filename)] ?? nativeJs;
      return ReflectApply(handler, module_._extensions, [mod, filename]);
    }
    const hooked = MapPrototypeGet(hookSources, filename);
    if (hooked !== undefined) {
      MapPrototypeDelete(hookSources, filename);
      return mod._compile(hooked, filename, COMPILE_AS_COMMONJS);
    }
    // Beside a user's sync load hooks (`installAsyncTierCjsSource`), a `require()` asks
    // them as Node's own handlers do, through Node's `.js` handler, with Nub's compile
    // beneath them.
    if (classicUserLoadHooks > 0) {
      SetPrototypeAdd(requiringThroughHooks, filename);
      try {
        return ReflectApply(nativeJs, module_._extensions, [mod, filename]);
      } finally {
        SetPrototypeDelete(requiringThroughHooks, filename);
      }
    }
    const { source, format } = core.loadTranspile(pathToFileURL(filename).href, pathExtname(filename));
    if (format === "module") return compileModule(mod, filename, source);
    // The format is passed, not left for Node to guess: without it, 20.19+ and
    // 22.12–22.14 run their own ES-module syntax detection on a `.ts` it has no rule
    // for, and load `export` in a `"type": "commonjs"` package as an ES module —
    // where every other tier, and Node's own type stripping, follows the package
    // type and throws.
    mod._compile(source, filename, COMPILE_AS_COMMONJS);
  };
  // Serve a data document the way the ESM load hook's `dataExtsFor` branch does.
  // Without any handler Node has none for `.yaml`/`.toml`/`.json5`/`.jsonc`/
  // `.txt`, so `findLongestRegisteredExtension` falls back to `.js` and compiles
  // the document AS JavaScript — `a: 1` is a valid labeled statement, so
  // `require("./x.yaml")` silently produced `{}` instead of the parsed document.
  const dataExtension = (mod, filename, url, ext) => {
    // Compiled from the same expression the ESM path exports, so a NaN, a
    // BigInt or a Date reaches `require()` exactly as it reaches `import`.
    mod._compile(core.dataCommonJs(url, ext), filename);
  };

  // ONE handler, dispatching PER URL rather than per extension — because the
  // right answer genuinely differs between two files sharing an extension. A
  // project that redirects `.yaml` to `ts` still has dependencies whose own
  // `.yaml` must parse as data, since `dataExtsFor` pins node_modules to the
  // built-in loaders so a project's `loader` cannot redefine how a dependency
  // reads its files. Two extension-keyed loops cannot express that: whichever
  // ran second simply won, which is how `{".yaml":"ts"}` came to compile
  // TypeScript as raw JavaScript here while the ESM path transpiled it.
  //
  // Data first, then transpile: `dataExtsFor` has already resolved the config
  // for this URL, so an extension it claims is data for this file, and anything
  // left that the config-aware transpile set claims is code.
  const nubExtension = (mod, filename) => {
    const url = pathToFileURL(filename).href;
    const ext = pathExtname(filename);
    if (ext in core.dataExtsFor(url)) return dataExtension(mod, filename, url, ext);
    if (SetPrototypeHas(core.TRANSPILE_EXTS, ext)) return transpileExtension(mod, filename);
    return ReflectApply(nativeJs, module_._extensions, [mod, filename]);
  };
  SetPrototypeAdd(nubHandlers, nubExtension);

  // Registered for every extension either path may claim, so the dispatcher is
  // reached at all; `nubExtension` then decides. Node's own `.js`/`.json`/`.node`
  // are never replaced — a project `loader` may redefine how nub reads a file,
  // not how Node reads `package.json`.
  //
  // ENUMERABILITY IS THE LOAD-BEARING PART. Node builds EXTENSIONLESS resolution
  // from `ObjectKeys(Module._extensions)` (cjs/loader.js `tryExtensions`), so a
  // plain assignment also enrolls the extension there. The TS family keeps the
  // enumerable registration it has always had, so extensionless `require("./m")`
  // still finds `m.ts`. Everything else is NON-ENUMERABLE: making `.yaml`
  // enumerable would let `require("./config")` resolve `config.yaml` on this tier
  // while the fast tier — which registers nothing and serves these through
  // require(esm) — still throws MODULE_NOT_FOUND, trading one tier divergence for
  // another. Dispatch reads the property directly
  // (`findLongestRegisteredExtension`, `Module.prototype.load`), so hiding it
  // from `ObjectKeys` serves an explicit `require("./x.yaml")` while leaving
  // resolution identical across tiers.
  const CODE_EXTS = new Set([".ts", ".cts", ".mts", ".tsx", ".jsx"]);
  for (const ext of new Set([...core.TRANSPILE_EXTS, ...core.allDataExts()])) {
    if (ext === ".js" || ext === ".json" || ext === ".node" || SetPrototypeHas(foreignExts, ext)) continue;
    ObjectDefineProperty(module_._extensions, ext, {
      value: nubExtension,
      enumerable: SetPrototypeHas(CODE_EXTS, ext),
      configurable: true,
      writable: true,
    });
  }

  // Project-source plain JS (`.js`/`.cjs`) routes through the SAME pipeline so
  // `using`/`v`-flag-RegExp/decorators lower uniformly on the classic require tier —
  // but ONLY when the file carries transformable syntax. THREE cases, each preserving
  // Node's native behavior where it must:
  //   (1) node_modules dep → native handler (deps are NEVER transpiled). Node has no
  //       own `_extensions['.cjs']` (only `.js`/`.json`/`.node`), and compiles `.cjs`
  //       through the same CJS path as `.js`, so the `.cjs` bail falls back to the
  //       `.js` handler (`|| nativeJs`) — without it a node_modules `.cjs` require
  //       would call `undefined` and crash.
  //   (2) project file with transformable syntax → transpile (lower it).
  //   (3) project file with NOTHING to lower → the ORIGINAL native handler, raw bytes
  //       compiled exactly as Node would. We never serve our own source for a no-op
  //       file, so require.cache / the require-of-ESM-syntax-`.cjs` SyntaxError / every
  //       native CJS behavior is byte-identical.
  // `.mjs` is ESM-only; Node registers no require.extensions handler for it, so a
  // `require()` of `.mjs` throws ERR_REQUIRE_ESM as before — we don't override it.
  // (`nativeJs` is captured above, before the TS handlers are registered.)
  //
  // `.cjs` gets a wrapper only over a user's own handler. Otherwise a `.cjs` file falls
  // through to the `.js` one, as under Node, whose CommonJS export pre-parse follows a
  // re-export (`module.exports = require("./x.cjs")`) only into a file served by the
  // `.js` handler, so `import { name }` of the re-exporting file finds the name.
  for (const ext of [".js", ".cjs"]) {
    if (ext === ".cjs" && !ObjectHasOwn(module_._extensions, ext)) continue;
    const origExtension = module_._extensions[ext] || nativeJs;
    const plainJsExtension = (mod, filename) => {
      // (0) The project pointed this extension at a data loader (`{".js":"text"}`),
      // which the ESM path honors. These two extensions are skipped by the
      // registration loop above because THIS wrapper owns them and runs after it,
      // so the check has to live here or the setting is silently dropped on this
      // tier alone. `dataExtsFor` is URL-keyed and pins node_modules to the
      // built-ins, so a dependency's own `.js` can never be captured this way.
      const url = pathToFileURL(filename).href;
      const fileExt = pathExtname(filename);
      if (fileExt in core.dataExtsFor(url)) {
        return dataExtension(mod, filename, url, fileExt);
      }
      if (core.isDependency(url)) {
        return ReflectApply(origExtension, module_._extensions, [mod, filename]); // (1)
      }
      const r = core.maybeTranspilePlainJs(pathToFileURL(filename).href, pathExtname(filename));
      if (r) {
        if (r.format === "module") return compileModule(mod, filename, r.source); // (2)
        mod._compile(r.source, filename);
        return;
      }
      return ReflectApply(origExtension, module_._extensions, [mod, filename]); // (3)
    };
    module_._extensions[ext] = plainJsExtension;
    SetPrototypeAdd(nubHandlers, plainJsExtension);
  }
}

// ── Clobbered-polyfill preloading + Temporal lazy global ────────────
// Packages in the core's CLOBBER_MAP can't be imported after hooks register
// because the resolve hook returns a synthetic module instead of the real package.
// Load them here via CJS require (not yet hooked) and return them so the polyfill
// installer can stash them. Temporal is the exception (A37): the polyfill is ~18ms
// to load and most scripts never touch it, so we only RESOLVE its path now (cheap)
// and defer the load to a lazy global getter. Requiring it later by absolute path
// bypasses the CLOBBER_MAP resolve-hook entry, which keys on the specifier.
function preloadPolyfillPackages(reqFromRuntime) {
  const preloaded = {};
  // Feature-detect before requiring (A39): URLPattern is native on Node 24+, so
  // skip loading the polyfill there. On 22.x it's absent → load it.
  if (typeof globalThis.URLPattern === "undefined") {
    try { preloaded.urlpattern = reqFromRuntime("urlpattern-polyfill"); } catch {}
  }
  // Float16Array: native on Node 24+, absent on the 22.x floor.
  if (typeof globalThis.Float16Array === "undefined") {
    try { preloaded.float16 = reqFromRuntime("@petamoriken/float16"); } catch {}
  }
  return preloaded;
}

// Install the lazy `globalThis.Temporal` getter. The polyfill is loaded — and even
// RESOLVED — only on first access. CRITICAL ordering note (regexp one-off): the
// `require.resolve("@js-temporal/polyfill")` is deferred INTO the getter, NOT run at
// preload top level. An unconditional resolve at startup mutates the legacy
// `RegExp.$_` static (the resolved node_modules path matches an internal regex), so
// a program inspecting `RegExp.$_` on its first line would otherwise see a leaked
// path (test-startup-empty-regexp-statics). Deferring the resolve keeps `RegExp.$_`
// empty at user-code start; the cost is paid only by a program that touches Temporal.
const defineTemporal = (value) =>
  ObjectDefineProperty(globalThis, "Temporal", {
    value,
    configurable: true,
    writable: true,
    enumerable: false,
  });

function installTemporalValue(polyfill) {
  // @js-temporal/polyfill exports `toTemporalInstant` as a function but does
  // NOT auto-install it on Date.prototype (you assign it yourself). Install it
  // here so that on the floor (no native Temporal) `date.toTemporalInstant()`
  // AND the package clobber's re-export of `Date.prototype.toTemporalInstant`
  // both work — matching native Node. Guarded so we never replace a native
  // implementation on a runtime that ships Temporal.
  if (
    typeof Date.prototype.toTemporalInstant !== "function" &&
    typeof polyfill.toTemporalInstant === "function"
  ) {
    ObjectDefineProperty(Date.prototype, "toTemporalInstant", {
      value: polyfill.toTemporalInstant,
      configurable: true,
      writable: true,
      enumerable: false,
    });
  }
  // The library exports a frozen module namespace; the global needs the
  // ordinary Temporal object's built-in property attributes and prototype.
  const T = {};
  for (const name of ObjectGetOwnPropertyNames(polyfill.Temporal)) {
    ObjectDefineProperty(T, name, {
      value: polyfill.Temporal[name],
      writable: true,
      enumerable: false,
      configurable: true,
    });
  }
  ObjectDefineProperty(T, SymbolToStringTag, {
    value: "Temporal",
    writable: false,
    enumerable: false,
    configurable: true,
  });
  defineTemporal(T);
  return T;
}

function installTemporalGlobal(polyfill) {
  if (typeof globalThis.Temporal !== "undefined") return globalThis.Temporal;
  return installTemporalValue(polyfill);
}

function installTemporalLazyGlobal(reqFromRuntime) {
  if (typeof globalThis.Temporal !== "undefined") return;
  ObjectDefineProperty(globalThis, "Temporal", {
    configurable: true,
    enumerable: false,
    get() {
      let temporalPath;
      try { temporalPath = reqFromRuntime.resolve("@js-temporal/polyfill"); } catch {}
      if (!temporalPath) return undefined;
      const polyfill = reqFromRuntime(temporalPath);
      return installTemporalValue(polyfill);
    },
    set: defineTemporal,
  });
}

// ── Compile-cache handling (R8) ─────────────────────────────────────
// nub injects its preload chain via `--require`, which Node loads at bootstrap.
// If the user set NODE_COMPILE_CACHE, Node would enable the V8 code cache BEFORE
// this preload runs and cache every module the chain pulls in (preload.cjs,
// transform-core.mjs, this file, polyfills.cjs, …) into the USER's dir — so a
// program reading `fs.readdirSync(NODE_COMPILE_CACHE)` would see ~9 nub entries,
// not its own 1 (program-observable; R8). spawn.rs prevents that by STRIPPING
// NODE_COMPILE_CACHE from the child env (bootstrap caches nothing) and stashing
// the original value in a sentinel file keyed on nub's PID — which is THIS child's
// `process.ppid` (nub is our direct parent). The dir travels via a sentinel file,
// never a NUB_* env var (brand boundary).
//
// Two preload steps consume it:
//   1. restoreCompileCacheEnv() runs EARLY, before transform-core.mjs is required,
//      to put the original value BACK into process.env.NODE_COMPILE_CACHE. That
//      matters because (a) transform-core reads `NODE_COMPILE_CACHE === "0"` as
//      nub's transpile-cache disable signal, and (b) user code may read the env.
//      Restoring it in JS does NOT re-trigger Node's V8 compile cache (Node
//      configures that once at bootstrap from the now-stripped env), so the
//      preload chain stays uncached. It also DELETES the sentinel (consume-once,
//      so a recycled PID can't read stale state and the file never leaks).
//   2. reenableUserCompileCache() runs LAST, after all nub modules are loaded
//      uncached and right before user code, and calls
//      `module.enableCompileCache(dir)` for a real dir so the user's OWN modules
//      cache as they always did. A value of "0" is nub's disable sentinel (Node
//      treats "0" as a literal dir named 0, but nub honors it as "no caching"),
//      so we skip enabling there.
// Best-effort throughout: a missing/unreadable sentinel or an enableCompileCache
// failure just means no user compile cache — strictly safer than the old pollution.
//
// Nub's own DEFAULT dir never sits in NODE_COMPILE_CACHE. It travels in the
// ownership marker the launcher and `nub run` stamp (nubsDefaultCompileCache),
// which every descendant inherits and Node ignores, so no process boots
// cache-warm — above all a coverage child the program spawns itself, whose spawn
// neither spawn.rs nor the child_process wrap below sees when the program is an ES
// module. Each preloaded process enables the default post-bootstrap, unless it is
// collecting coverage.

// `os.tmpdir()` without requiring `node:os`. Requiring os at preload pulls
// `Internal Binding os` + `NativeModule os` into process.moduleLoadList on EVERY
// startup (test-bootstrap-modules observes this) even though almost no run touches
// the compile-cache sentinel. This replica mirrors Node's libuv/os.tmpdir() env
// resolution (POSIX: TMPDIR→TMP→TEMP→/tmp; Win32: TEMP→TMP→SystemRoot/windir+\temp),
// trailing-separator-stripped, which is also what Rust's env::temp_dir() (the side
// that WRITES the sentinel in spawn.rs) resolves to — so both ends agree.
function tmpdirNoOs() {
  const env = process.env;
  if (process.platform === "win32") {
    let dir = env.TEMP || env.TMP || ((env.SystemRoot || env.windir || "") + "\\temp");
    if (dir.length > 1 && dir.endsWith("\\") && !dir.endsWith(":\\")) dir = dir.slice(0, -1);
    return dir;
  }
  let dir = env.TMPDIR || env.TMP || env.TEMP || "/tmp";
  if (dir.length > 1 && dir.endsWith("/")) dir = dir.slice(0, -1);
  return dir;
}

function compileCacheSentinelPath() {
  return join(tmpdirNoOs(), `nub-ccache-${process.ppid}`);
}

const CCACHE_MARKER = "__NUB_AUGMENTED_NODE_COMPILE_CACHE";
const CCACHE_PRESENT_MARKER = `${CCACHE_MARKER}_PRESENT`;
// NODE_COMPILE_CACHE's slot in `__NUB_COMPAT_PRESENT` (spawn.rs RESTORABLE_VARS).
const CCACHE_PRESENT_BIT = 1 << 3;

// Nub's default compile-cache dir: the one the launcher's ownership marker records
// with NODE_COMPILE_CACHE itself unset, where none was set before the outermost
// augmentation. A user's dir is recorded under the same marker, with its presence
// bit, and restored from the sentinel. Null for a user's dir or none.
let nubsCompileCacheDir = null;
function nubsDefaultCompileCache() {
  const env = process.env;
  if (env.NODE_COMPILE_CACHE !== undefined) return null;
  if ((Number(env[COMPAT_PRESENT_ENV]) || 0) & CCACHE_PRESENT_BIT) return null;
  if (env[CCACHE_PRESENT_MARKER] !== "1") return null;
  return env[CCACHE_MARKER] || null;
}

function restoreCompileCacheEnv() {
  try {
    const { readFileSync, rmSync } = getBuiltin("node:fs");
    const value = readFileSync(compileCacheSentinelPath(), "utf8");
    try { rmSync(compileCacheSentinelPath()); } catch {}
    if (value) process.env.NODE_COMPILE_CACHE = value;
  } catch { /* no sentinel: env was never set, or already consumed */ }
  nubsCompileCacheDir = nubsDefaultCompileCache();
  // Propagate the R8 strip to node grandchildren the user spawns directly (plain
  // node inheriting nub's --require preload + a live NODE_COMPILE_CACHE → it would
  // cache nub's preload chain into the user's dir). The wrap MUST preserve each
  // function's own symbols (esp. [util.promisify.custom]) — dropping them broke
  // util.promisify(child_process.*) + abort/sync-io behavior. See wrapSpawnLike.
  try { armChildProcessCompileCacheWrap(); } catch {}
}

// Arm the child_process compile-cache wrap WITHOUT eagerly requiring child_process.
//
// Eagerly `require("node:child_process")` at preload time pulls ~40 builtins into
// process.moduleLoadList on EVERY startup — net, dgram, the entire streams tree,
// spawn_sync/tty_wrap/pipe_wrap/tcp_wrap, os, vm, etc. (test-bootstrap-modules
// observes the exact list; child_process is the dominant extra-builtin source).
// A program that never spawns a child shouldn't pay that cost — and Node's own
// startup never loads child_process.
//
// So we intercept `Module._load` and apply the wrap to the child_process module the
// FIRST time USER code requires it (`require('child_process')` /
// `require('node:child_process')`), patching the returned singleton before handing
// it back. After patching once we restore the original `_load`, so steady-state
// require() has zero added overhead. If the user never requires child_process, the
// module is never loaded and the builtins stay out of the load list — matching Node.
let __cpWrapArmed = false;
// Compiled artifacts spawn children whose NODE_COMPILE_CACHE needs the same R8
// treatment as an ordinary Nub run. Their fork IDENTITY policy (real executable,
// bootstrap-first execArgv, private env channel) is NOT here: it has to be armed
// before the entry chunk's static builtin imports evaluate, so compile-bootstrap.cjs
// owns it. See the note there before adding fork behavior to this file.
let __compiledArtifact = false;

function installCompiledChildProcess() {
  __compiledArtifact = true;
  // ESM `import { spawn } from "node:child_process"` bypasses Module._load, so a
  // compiled artifact must eagerly load + patch the builtin and synchronize its
  // named ESM exports. This startup cost is compiled-only; normal Nub preloads
  // continue to defer child_process until CommonJS user code requires it.
  try {
    wrapChildProcessCompileCache(getBuiltin("node:child_process"));
    // The call below reads every name of an imported `node:http` again.
    compileBootstrap?.hideFetchNames?.();
    module_.syncBuiltinESMExports();
  } catch {}
}

function armChildProcessCompileCacheWrap() {
  if (__cpWrapArmed || __cpWrapped) return;
  __cpWrapArmed = true;
  if (typeof module_._load !== "function") return;
  const origLoad = nameInternalFrame(module_._load, "_load");
  // Assigned through the property so the wrapper stays anonymous: its frame keeps
  // printing as `Module._load`.
  const interceptor = (module_._load = function (request, parent, isMain) {
    const exports = ReflectApply(origLoad, this, [request, parent, isMain]);
    if (request === "child_process" || request === "node:child_process") {
      // One-shot, but only while this is still the installed `_load`. A hook the
      // program wrapped around it since (mock-require, a test double) delegates
      // through it, and putting the original back would silently drop that hook.
      // Left in place, it passes through: the wrap below runs once.
      if (module_._load === interceptor) module_._load = origLoad;
      try { wrapChildProcessCompileCache(exports); } catch {}
    }
    return exports;
  });
}

// Monkey-patch child_process so node-targeted children the USER spawns with an
// explicit live NODE_COMPILE_CACHE get the SAME R8 treatment spawn.rs gives nub's
// own children: strip NODE_COMPILE_CACHE from the child env (so Node's bootstrap
// caches nothing of nub's inherited preload chain) and stash the original dir in a
// PID-keyed sentinel file the grandchild's restoreCompileCacheEnv() reads back via
// `process.ppid` to re-enable caching for the USER's own modules post-bootstrap.
// Brand rule: the dir travels via a sentinel file, never a NUB_* env var.
// `cp` is the already-loaded child_process exports object, passed in by the lazy
// `_load` interceptor so we never require it ourselves (which would defeat the
// deferral).
let __cpWrapped = false;
function wrapChildProcessCompileCache(cp) {
  if (__cpWrapped || !cp) return;
  __cpWrapped = true;
  const { writeFileSync } = getBuiltin("node:fs");
  const { basename } = getBuiltin("node:path");

  const isNodeTarget = (command) => {
    if (typeof command !== "string" || command.length === 0) return false;
    if (command === process.execPath) return true;
    const base = basename(command).toLowerCase();
    return base === "node" || base === "node.exe";
  };

  // The fresh-invocation protocol attributes each rewritten environment value to
  // Nub. This preload is another Nub-owned writer: when it strips the live
  // compile-cache value for R8, move an existing current-protocol marker to the
  // exact absent state, so a later compat boundary restores the captured user
  // value instead of mistaking this removal for a user mutation. Legacy parents
  // carry neither marker and keep their legacy fallback.
  const markCompileCacheAbsent = (env) => {
    if (!ObjectHasOwn(env, CCACHE_MARKER) && !ObjectHasOwn(env, CCACHE_PRESENT_MARKER)) return;
    env[CCACHE_MARKER] = "";
    env[CCACHE_PRESENT_MARKER] = "0";
  };

  // Returns a possibly-rewritten options object with NODE_COMPILE_CACHE stripped
  // from the child's env, after writing the sentinel keyed on THIS process's pid
  // (= the grandchild's process.ppid). Two source cases, both stripped:
  //   • EXPLICIT env (options.env carries NODE_COMPILE_CACHE) — strip from it.
  //   • INHERITED env (no options.env, child inherits this process's env) — when
  //     OUR process.env carries a live NODE_COMPILE_CACHE, materialize an explicit
  //     env from process.env with it removed; the child's preload restores it from
  //     the sentinel. Only a user's dir is ever there: Nub's default never sits in
  //     process.env (nubsDefaultCompileCache).
  const stripFromOptions = (options) => {
    const inheritedDir = process.env.NODE_COMPILE_CACHE;
    const opts = options && typeof options === "object" ? options : {};
    const env = opts.env;
    if (env && typeof env === "object") {
      const dir = env.NODE_COMPILE_CACHE;
      if (!dir || dir === "0") return options;
      try {
        writeFileSync(join(tmpdirNoOs(), `nub-ccache-${process.pid}`), String(dir));
      } catch { return options; }
      const newEnv = { ...env };
      delete newEnv.NODE_COMPILE_CACHE;
      markCompileCacheAbsent(newEnv);
      return { ...opts, env: newEnv };
    }
    // Inherited env path: only act when this process actually carries a live cache
    // dir (otherwise there is nothing for the child to inherit and we leave the
    // spawn's env untouched — `undefined` keeps Node's default inheritance).
    if (!inheritedDir || inheritedDir === "0") return options;
    try {
      writeFileSync(join(tmpdirNoOs(), `nub-ccache-${process.pid}`), String(inheritedDir));
    } catch { return options; }
    const newEnv = { ...process.env };
    delete newEnv.NODE_COMPILE_CACHE;
    markCompileCacheAbsent(newEnv);
    return { ...opts, env: newEnv };
  };

  // For (command, args?, options?) signatures the options object is the last arg
  // that is a non-array object; args is an optional array in between. Rewrites the
  // call in place and dispatches to the original.
  // Copy `orig`'s OWN symbols onto `wrapped` — crucially [util.promisify.custom],
  // which Node sets on execFile/exec so `util.promisify(execFile)` returns a
  // {stdout,stderr} promise. A bare wrapper without it silently changes promisify's
  // result shape (broke test-child-process-promisified / -abortController /
  // util-promisify-custom-names / sync-io-option / test-output-abort).
  const preserveSymbols = (wrapped, orig) => {
    for (const s of ObjectGetOwnPropertySymbols(orig)) {
      try { wrapped[s] = orig[s]; } catch { /* read-only symbol: skip */ }
    }
    return wrapped;
  };
  const wrapSpawnLike = (orig) => preserveSymbols(function (command, ...rest) {
    if (isNodeTarget(command)) {
      let optIdx = -1;
      for (let i = rest.length - 1; i >= 0; i--) {
        const a = rest[i];
        if (a && typeof a === "object" && !ArrayIsArray(a)) { optIdx = i; break; }
        if (typeof a === "function") continue; // execFile callback
        if (ArrayIsArray(a)) break; // args array — no options object present
      }
      if (optIdx >= 0) rest[optIdx] = stripFromOptions(rest[optIdx]);
    }
    return ReflectApply(orig, this, [command, ...rest]);
  }, orig);

  cp.spawn = wrapSpawnLike(cp.spawn);
  cp.spawnSync = wrapSpawnLike(cp.spawnSync);
  cp.execFile = wrapSpawnLike(cp.execFile);
  cp.execFileSync = wrapSpawnLike(cp.execFileSync);

  // fork() always launches a node target, so the compile-cache rewrite applies to
  // every (modulePath, args?, options?) shape — but only where the caller passed an
  // options object, matching what the spawn-like wrappers do. Restricted to compiled
  // artifacts because an ordinary Nub run reaches fork through the same
  // `restoreCompileCacheEnv` path its children already use.
  const origFork = cp.fork;
  cp.fork = function (modulePath, ...rest) {
    let optIdx = -1;
    if (rest.length === 1) {
      const [arg] = rest;
      if (arg !== null && typeof arg === "object" && !ArrayIsArray(arg)) optIdx = 0;
    } else if (rest.length === 2) {
      const [args, options] = rest;
      if ((ArrayIsArray(args) || args == null) &&
          options !== null && typeof options === "object" && !ArrayIsArray(options)) {
        optIdx = 1;
      }
    }
    if (__compiledArtifact && optIdx >= 0) {
      rest[optIdx] = stripFromOptions(rest[optIdx]);
    }
    return ReflectApply(origFork, this, [modulePath, ...rest]);
  };
}

// True when V8 code coverage is active for THIS process — `--experimental-test-
// coverage` / a bare `--test-coverage*` flag in our own argv or execArgv, or a
// non-empty NODE_V8_COVERAGE env. A WARM compile cache makes V8 coverage imprecise
// (cached bytecode collapses/omits per-branch ranges, so a fixture's coverage
// JSON loses `functions[].ranges[1]` and the line/branch percentages drift from
// plain node). nub must therefore NOT (re)enable its compile cache for any process
// that is collecting coverage. This mirrors spawn.rs's coverage gate, but catches
// the case spawn.rs cannot see: a grandchild the USER's test code spawns directly
// (e.g. `spawnSync(execPath, [fixture], { env: { NODE_V8_COVERAGE } })`), which
// inherits nub's preload via NODE_OPTIONS but never goes through nub's Rust spawn
// path — so the gate has to live here too. (Observed against parallel/test-v8-
// coverage, test-runner-coverage-thresholds, and the test-runner coverage-width
// snapshot tests, all of which warm-cache then collect coverage in a child.)
function coverageActiveInProcess() {
  if (process.env.NODE_V8_COVERAGE) return true;
  // By name, so `--experimental_test_coverage` and `=1` count. Node refuses the
  // switch in NODE_OPTIONS.
  const hasCovFlag = (a) => {
    if (typeof a !== "string") return false;
    const name = optionName(a);
    return name === "--experimental-test-coverage" || StringPrototypeStartsWith(name, "--test-coverage");
  };
  return ArrayPrototypeSome(process.execArgv || [], hasCovFlag) || ArrayPrototypeSome(process.argv || [], hasCovFlag);
}

function reenableUserCompileCache() {
  // Coverage active: leave the compile cache OFF so V8 collects precise per-branch
  // ranges (a warm cache collapses them — see coverageActiveInProcess). Two things
  // matter, because Node's test runner spawns a SEPARATE isolated child to run the
  // covered fixture and that child enables its cache at BOOTSTRAP from an inherited
  // NODE_COMPILE_CACHE — too early for any preload gate to catch:
  //   (a) don't enableCompileCache in THIS process, and
  //   (b) set NODE_DISABLE_COMPILE_CACHE=1 in our env so EVERY descendant (incl. the
  //       test runner's isolated coverage child) boots with the cache off. Node
  //       honors NODE_DISABLE_COMPILE_CACHE at bootstrap and it travels via the env,
  //       reaching children nub never spawns itself. We do NOT clear NODE_COMPILE_CACHE
  //       (user code may read it); the disable var takes precedence at bootstrap.
  // This is the JS half of the compile-cache/coverage fix; spawn.rs is the Rust half
  // (it never sets the DEFAULT cache when it can see coverage in nub's own
  // argv/NODE_OPTIONS/NODE_V8_COVERAGE).
  //
  // INTENTIONAL COVERAGE JUDGMENT CALL (b): NODE_DISABLE_COMPILE_CACHE=1 is set in
  // process.env, so it propagates SUBTREE-WIDE for the rest of this coverage session —
  // it is inherited by EVERY descendant, including non-coverage grandchildren the
  // user's test code spawns mid-run (e.g. a build step a covered test shells out to).
  // Those grandchildren therefore ALSO lose compile caching for the duration, even
  // though they aren't themselves collecting coverage. We accept this: the disable var
  // is the only mechanism that reaches the test runner's isolated coverage child
  // (which boots its cache before any preload gate can fire), and scoping it more
  // tightly than "the whole coverage subtree" isn't possible via an inherited env var.
  // The cost is bounded (no caching during one coverage session) and self-healing (a
  // grandchild spawned outside a coverage run is unaffected); surprising only to a
  // user who expects an unrelated grandchild to keep caching while a parent collects
  // coverage. Documented here and at the spawn.rs coverage branch (judgment call (a)).
  if (coverageActiveInProcess()) {
    const dir = process.env.NODE_COMPILE_CACHE;
    if (!dir || dir === "0") {
      // No explicit cache: keep coverage precise by disabling nub's default
      // subtree-wide (the only mechanism that reaches the test runner's isolated
      // coverage child, which boots its cache before any preload gate can fire).
      process.env.NODE_DISABLE_COMPILE_CACHE = "1";
      return;
    }
    // Explicit NODE_COMPILE_CACHE present: the user's choice wins over coverage
    // precision (the maintainer, 2026-06-11) — same tradeoff they'd have on plain node.
    try { module_.enableCompileCache(dir); } catch {}
    return;
  }
  // "0" is nub's disable signal (see transform-core); anything else is the user's
  // real cache dir, which we re-point Node's compile cache at for THEIR modules.
  // Without one, Nub's default.
  const dir = process.env.NODE_COMPILE_CACHE || nubsCompileCacheDir;
  if (!dir || dir === "0") return;
  try { module_.enableCompileCache(dir); } catch {}
}

// Publish `process.versions.nub` = the running binary's version — the universal
// `process.versions.<runtime>` self-identification convention (cf. `.bun`,
// `.electron`). A read-only DETECTION marker, never an importable/callable API.
// The value comes from the Rust spawn layer's `__NUB_VERSION` (env!("CARGO_PKG_VERSION"),
// coupled to preload injection), so it always matches the running binary; under
// `--node`/`NODE_COMPAT` no preload runs and the var is unset, so the marker is
// absent (plain-Node fingerprint). Shape mirrors Node's own `process.versions`
// entries: enumerable + configurable + non-writable. Called once per main-thread
// preload entry (fast + compat), so a single mechanism covers both tiers.
function installVersionMarker() {
  const v = process.env[VERSION_ENV];
  if (!v) return;
  try {
    ObjectDefineProperty(process.versions, "nub", {
      value: v,
      writable: false,
      enumerable: true,
      configurable: true,
    });
  } catch {}
}

// ── libuv threadpool policy ──────────────────────────────────────────
// The launcher sized the pool (`UV_THREADPOOL_SIZE = max(4, cores)`, spawn.rs) by
// putting the variable in the environment, and libuv reads it LAZILY, at the first
// pool use. Three things remain:
//
//  1. The program may still choose its own size. Under plain Node an assignment
//     to `process.env.UV_THREADPOOL_SIZE` before the first pool use sizes the pool
//     (a `process.env` write reaches the C environment), so on the fast tier the
//     pool is NOT built here: the addon's `onFirstLoopTurn` settles it at the
//     event loop's first turn, after the entry's synchronous top level, and
//     whichever pool use comes first reads the environment as the program left
//     it. Until then nub's value is visible to the program, as an exported value
//     would be, so a program that only fills the variable in when it is unset
//     defers to it. A program that set or removed it owns the pool, and nub
//     leaves it be. Every way JS has to run later is itself visible to user code
//     (see the addon's threadpool.rs), hence the native hook. The compat tier's
//     `--import` preload is read through the pool, which therefore already
//     exists, so there it is settled at once. So is a Linux pool whose workers
//     libuv does not name (before 1.50): a pool the program built first could not
//     be told apart from its other threads, and nothing would be demoted.
//  2. Children keep Node's default. A `cluster` or PM2 fork, or any `child_process`
//     spawn, inherits `process.env`; N workers each carrying a cores-sized pool is
//     the oversubscription Node's own maintainers closed nodejs/node#61533 over.
//     So once the pool exists nub's OWN value is deleted from `process.env`. A
//     child spawned before then inherits it, so this process first marks the
//     value taken (THREADPOOL_TAKEN_ENV), and a preload that finds the mark
//     deletes the value before its own first pool use. The ownership markers
//     stay, which is how a nested `nub` knows to size its child again; it sheds
//     the taken mark with the rest of the parent's (spawn.rs). Ownership is
//     two markers the launcher stamps (spawn.rs `RestorableVar`): the value equals
//     the `__NUB_AUGMENTED_*` record of what the launcher handed Node, AND the
//     compat presence mask says the variable was ABSENT before the outermost nub
//     ran (bit 1 << 5 is this variable's slot). A shell value, an env-file value,
//     or a value the launcher merely passed through fails one of the two and
//     inherits as it would under plain Node. A pool of four is Node's default, so
//     the variable goes at once and nothing is demoted.
//  3. The threads beyond Node's four run at a lower priority on Linux, so they only
//     take cycles nothing else on the box wants (Chromium's best-effort tier, nice
//     10). Measured on 16 vCPU beside twelve busy processes: the neighbours keep
//     98.6% of their CPU instead of 92.5%, the server still gains 20% over four
//     threads, and an idle box loses nothing. libuv creates every worker
//     synchronously inside the first pool submit, so one submit makes them all
//     exist; the new thread ids (or the `libuv-worker` name, for a pool the
//     program built first) name them, and `os.setPriority(tid)` targets one thread
//     on Linux. On the compat tier the launcher `--require`s
//     threadpool-snapshot.cjs ahead of the `--import` preload to build the pool
//     and record its threads there.
//
// The submit is the addon's `warmThreadpool`: one no-op task on a private libuv
// loop, run to completion inside the call, so nothing is left on Node's loop for
// user code to see. A JS submit (`fs.access`) completes AFTER user code has
// started: its callback is a `before` for an id `async_hooks` never saw born,
// `process.getActiveResourcesInfo()` lists it, and the loop stays alive one turn
// longer than plain Node's, which fires an unref'd `setImmediate`. Node's own
// suite asserts on all three (49 files). `fs.access` remains the fallback when
// the addon is absent, because it never takes libuv's io_uring path, which stat,
// read and open do where io_uring is on (Node 20.3–20.11.0 by default, opt-in
// since), building no pool at all.
const THREADPOOL_ENV = "UV_THREADPOOL_SIZE";
const THREADPOOL_MARK_ENV = "__NUB_AUGMENTED_UV_THREADPOOL_SIZE";
const THREADPOOL_TAKEN_ENV = "__NUB_UV_THREADPOOL_SIZE_TAKEN";
const COMPAT_PRESENT_ENV = "__NUB_COMPAT_PRESENT";
const THREADPOOL_PRESENT_BIT = 1 << 5;
const THREADPOOL_NODE_DEFAULT = 4;
const THREADPOOL_EXTRA_NICE = 10;
const THREADPOOL_WORKERS = SymbolFor("nub.threadpool.workers");

// The addon that owns the submit, or null where it cannot be loaded. It is the
// sibling transform-core loads moments later, through the same filename, so Node's
// module cache hands out one instance. Loaded BEFORE the thread-id snapshot around
// the submit: loading it starts threads of its own (a native runtime's pool), and a
// snapshot that spans the load counts those among the pool's workers — measured on
// an 8-core Linux box as every worker demoted, and its first four spared instead.
function loadNativeAddon() {
  try {
    const addon = require(require("node:path").join(__dirname, "addons", "nub-native.node"));
    return typeof addon.warmThreadpool === "function" ? addon : null;
  } catch {
    return null;
  }
}

// One pool submit, and nothing else: the addon's private-loop task, or `fs.access`
// when the addon is missing.
function buildThreadpool(addon) {
  if (addon !== null && addon.warmThreadpool()) return;
  require("node:fs").access("/", () => {});
}

// libuv names its workers `libuv-worker` from 1.50.
function libuvNamesWorkers() {
  const [major, minor] = process.versions.uv.split(".").map(Number);
  return major > 1 || (major === 1 && minor >= 50);
}

// `deferred`: the caller is the fast tier's `--require` preload, which runs before
// anything has used the pool.
function installThreadpoolPolicy(deferred) {
  const size = process.env[THREADPOOL_ENV];
  if (size === undefined || size !== process.env[THREADPOOL_MARK_ENV]) return;
  if ((Number(process.env[COMPAT_PRESENT_ENV]) || 0) & THREADPOOL_PRESENT_BIT) return;
  if (!(Number(size) > THREADPOOL_NODE_DEFAULT)) {
    // Node's own size: nothing to demote, and libuv builds the same four whether
    // it still finds the variable or not, so it goes at once.
    delete process.env[THREADPOOL_ENV];
    return;
  }
  try {
    // The `--require` preload re-runs inside every loader worker; the pool is
    // process-wide, so only the main thread touches it.
    if (!require("node:worker_threads").isMainThread) return;
    if (process.env[THREADPOOL_TAKEN_ENV] !== undefined) {
      // Inherited from a process that had not yet settled its own pool.
      delete process.env[THREADPOOL_ENV];
      delete process.env[THREADPOOL_TAKEN_ENV];
      return;
    }
    const linux = process.platform === "linux";
    const workers = linux ? process[THREADPOOL_WORKERS] : undefined;
    const addon = workers === undefined ? loadNativeAddon() : null;
    if (
      deferred &&
      typeof addon?.onFirstLoopTurn === "function" &&
      (!linux || libuvNamesWorkers())
    ) {
      process.env[THREADPOOL_TAKEN_ENV] = "1";
      if (addon.onFirstLoopTurn(() => settleThreadpool(addon, size))) return;
      delete process.env[THREADPOOL_TAKEN_ENV];
    }
    releaseThreadpool(addon, workers);
  } catch {}
}

// The deferred half: the first loop turn has come, so the entry's top level has run.
function settleThreadpool(addon, size) {
  try {
    delete process.env[THREADPOOL_TAKEN_ENV];
    if (process.env[THREADPOOL_ENV] !== size) return;
    releaseThreadpool(addon, undefined);
  } catch {}
}

// Build the pool unless something already has, THEN take nub's value out of
// `process.env`: libuv reads the variable at the first submit, and a delete reaches
// the C environment, so a pool built after it would be Node's four. On Linux, demote
// the workers beyond four.
function releaseThreadpool(addon, workers) {
  const fs = require("node:fs");
  const linux = process.platform === "linux";
  const tids = () => fs.readdirSync("/proc/self/task").map(Number).filter(Boolean);
  if (workers === undefined) {
    const before = linux ? new Set(tids()) : null;
    buildThreadpool(addon);
    const isWorker = (t) => {
      if (!SetPrototypeHas(before, t)) return true;
      try {
        return fs.readFileSync(`/proc/self/task/${t}/comm`, "latin1").trim() === "libuv-worker";
      } catch {
        return false;
      }
    };
    if (linux) workers = tids().filter(isWorker);
  }
  delete process.env[THREADPOOL_ENV];
  if (!linux) return;
  const os = require("node:os");
  for (const t of workers.sort((a, b) => a - b).slice(THREADPOOL_NODE_DEFAULT)) {
    try {
      os.setPriority(t, THREADPOOL_EXTRA_NICE);
    } catch {}
  }
}

// ── Default-export `fetch` handler (the auto-listener) ───────────────
// An entry whose default export is an object with a `fetch` method is served over
// HTTP rather than merely evaluated — the handler shape Cloudflare Workers, Bun,
// Deno (`deno serve`) and Vercel converge on, so the same file runs on all of them
// and under `nub <file>`. The shape of the user's own module is the whole gate: a
// file without it runs and exits byte-for-byte as it does on plain Node, which is
// what keeps this additive.
//
// The launcher sets SERVE_ENTRY_ENV for a top-level `nub <file>` and `nub watch`
// only (never `--node`, never a bin launch, never the `node` hijack), and the
// application's preload DELETES it before any user code runs. That delete is the
// whole containment: a `child_process` spawn or a Worker copies `process.env` after
// it is gone, so a server entry that forks a worker pool does not hand every worker
// its own listener — no `worker_threads` probe needed here to tell the realms apart.
// A launched process that never runs nub's preload cannot delete it. A test runner on
// the compat tier is one, and `nodeRunsArgvAsProgram` answers for its children.
//
// Its value is the launcher's argv as a JSON array, and that is what makes "the
// application's preload" a process this code can identify: see `markedLaunchFlags`.
const SERVE_ENTRY_ENV = "__NUB_SERVE_ENTRY";

// The entry this process was marked to serve, from `claimServeEntry` on: the file as
// Node resolved it, the URLs a load hook may see it under, whether a preload may
// still follow nub's own, and the state the late pass waits on — whether a hook has
// seen Node resolve the entry as its main and then start loading it, the URL it saw
// it loaded under, and what to run when one does. Null in every process that is not
// the marked application.
let serveEntry = null;

// This file's URL, which Node reports as the parent of an `import()` made here.
// Computed when first asked, never at load: `nub compile` bundles this file into an
// ES module chunk, where `__filename` does not exist.
let ownUrl = null;
function ownURL() {
  if (ownUrl === null) ownUrl = pathToFileURL(__filename).href;
  return ownUrl;
}

// FIRST in each preload entry, before any user code — the configured preload chain
// included: consume the marker, so nothing the user wrote ever sees it, and resolve
// the entry, so the hooks know which URL announces it — unless Node is in a mode that
// never runs it (`nodeRunsArgvAsProgram`). Arming the pass itself waits for
// `installServeEntry`, at the very end of the preload.
function claimServeEntry() {
  const marker = process.env[SERVE_ENTRY_ENV];
  if (marker === undefined) return;
  const launchFlags = markedLaunchFlags(marker);
  if (launchFlags === null) return;
  delete process.env[SERVE_ENTRY_ENV];
  if (!nodeRunsArgvAsProgram(launchFlags)) return;
  const entry = mainEntry();
  if (entry === null) return;
  const urls = entryUrls(entry.file);
  // An entry that runs from source is still the path Node was given when Node
  // resolves it as its main.
  if (entry.missing !== null) SetPrototypeAdd(urls, pathToFileURL(entry.missing).href);
  serveEntry = {
    file: entry.file,
    urls,
    importUrl: null,
    mayFollow: anotherPreloadMayFollow(),
    loadWatched: false,
    taken: false,
    mainResolved: false,
    loadSeen: false,
    loadUrl: null,
    started: false,
    startUrl: null,
    // The format the loader worker reported the entry in, and whether a preload had
    // loaded it already (`noteEntryStart`, `noteEntryLoad`).
    format: undefined,
    cached: false,
    onLoad: null,
    channel: null,
  };
}

// NEVER START THE ENTRY OURSELVES BEFORE NODE WOULD HAVE. The inspection below can
// reach the entry through `import()`, and an `import()` that lands while a preload is
// still pending EVALUATES THE ENTRY EARLY — ahead of the very preloads that exist to
// set its realm up. That is not theoretical: a single `setImmediate` here put the
// entry between two chained preload entries on Node 18.19 and 20.11, which is exactly
// the additivity guarantee this feature is supposed to preserve. So the pass runs on
// three triggers, none of which can get there first:
//
//   1. The first pass, which reads a CommonJS entry straight off `process.mainModule`
//      and imports NOTHING. It may only `import()` when no preload can still follow
//      nub's own (`anotherPreloadMayFollow`), or when a hook has already seen Node
//      start loading the entry. Where nub's hooks run in a loader worker it always
//      waits for the worker's word (trigger 2): Node's own import of the entry is a
//      request the worker answers later, through every hook there, and one
//      registered from a `--require` preload can hold it past the pass. The pass's
//      `import()` then made the entry's job, and `require.main` was not the entry
//      (measured on 20.20 and 22.13). WHEN it runs differs by tier, and the
//      difference is what user code can see of it. A `--require` preload runs before
//      Node calls `Module.runMain`, which loads a CommonJS entry synchronously, so the
//      fast tier wraps that call once and runs the pass as it returns: a CommonJS entry is
//      inspected in the same tick, with no timer, request or promise left for the
//      program to observe — `async_hooks` sees no `before` it never saw an `init` for,
//      `process.getActiveResourcesInfo()` is empty as under plain Node, and the loop
//      does not turn an extra time (which ran an unref'd `setImmediate` plain Node
//      never would; Node's own suite asserts on each). An ES module entry has only
//      been started by then, so its pass is a microtask, which Node's own loader
//      already leaves such an entry a dozen of. The compat tier's `--import` preload
//      runs inside `runMain`, after it, so a `setImmediate` still carries its pass:
//      a microtask queued there would run ahead of Node's own import of the entry.
//      Neither is `.unref()`d or skippable: a synchronous script must still reach
//      the pass, or a server whose module body does nothing asynchronous would exit
//      before binding.
//   2. The load hook seeing the entry (`noteEntryLoad`): Node imports the entry only
//      after awaiting the last `--import`, so by then every preload has run. Where
//      no preload can follow nub's, the loader worker also reports Node's own
//      resolve of the entry coming back (`noteEntryStart`), which is all a run shows
//      when a hook registered after nub's answers the entry's load, or a preload
//      imported the entry first. Either way the worker says what format the entry
//      runs in, where it can tell. A CommonJS entry is never `import()`ed
//      (`serveCommonJsEntry`): the pass waits for Node to run it and reads its
//      exports. Anything else is, and that `import()` joins the job Node made for the
//      entry, or, for one reported at its resolve, may make it. For an ES module these
//      Nodes cannot show that (`import.meta.main` arrived in 22.18 and 24.2). A
//      hook registered after nub's can run the entry in a format the worker did not
//      report, or one it could not tell. Then an entry imported here may still run
//      as CommonJS without `require.main`, and one reported as CommonJS that runs as
//      an ES module is left to trigger 3. This fires whatever the loop is doing,
//      which is what serves a handler whose preload or module body holds a timer, a
//      socket or a Worker for good.
//   3. `beforeExit`, for the hook configuration in which nub's hooks never see the
//      entry at all — a foreign resolve hook that rewrites the entry's URL, say. It
//      fires only once the loop drains, so it is the last resort and never the only
//      one.
//
// Nothing here holds the loop open to wait for trigger 2. The loader worker's channel
// stays unreferenced: a loop the entry or a preload keeps alive delivers its message
// regardless, and a loop that drains reaches trigger 3, which reads what is left on the
// channel (`readEntryChannel`) and inspects the entry with or without it. Referencing
// the port instead held EVERY process whose hooks never saw the entry's URL open for
// good, a finished plain script included.
//
// Declining to serve remains the right side to fail on where none of the three can
// fire: reordering a user's preloads is a correctness break, and not binding a port
// is not.
function installServeEntry(beforeMain) {
  const entry = serveEntry;
  if (entry === null) return;
  // Whichever late trigger fires, the other is withdrawn with it, so the process
  // carries neither once the entry has been inspected.
  const late = () => {
    process.removeListener("beforeExit", drained);
    return serveEntryIfHandler(entry, true).then(() => closeEntryChannel(entry)).catch(reportServeFault);
  };
  const drained = () => {
    entry.onLoad = null;
    readEntryChannel(entry);
    return late();
  };
  const pass = () =>
    serveEntryIfHandler(entry, entry.loadSeen || entry.started || !(entry.mayFollow || entry.loadWatched))
      .then((deferred) => {
        if (!deferred) {
          closeEntryChannel(entry);
          return;
        }
        // Registered ONLY when the pass above declined for want of permission to
        // import, and withdrawn once a hook sees the entry load. A `beforeExit`
        // listener added up front is observable to the user's own code
        // (`process.listenerCount("beforeExit")` reads 1 where plain Node reads 0),
        // and an unconditional one made every `nub <file>` run carry it.
        entry.onLoad = late;
        if (entry.loadSeen || entry.started) fireEntryLoad(entry);
        process.once("beforeExit", drained);
      })
      .catch(reportServeFault);
  if (!beforeMain) {
    setImmediate(pass);
    return;
  }
  const runMain = module_.runMain;
  if (typeof runMain !== "function") return;
  // Node reads `Module.runMain` at the call, for exactly this kind of wrap. Restored
  // as it runs: one entry, one pass. An entry that throws propagates out of the call
  // as it would have, uninspected. A later preload that REPLACES the property rather
  // than wrapping it withdraws the pass with it, and the entry goes unserved: the
  // declining side, by the rule above, and the only alternative would be a resource
  // every ordinary run carried.
  module_.runMain = function (...args) {
    module_.runMain = runMain;
    const result = ReflectApply(runMain, this, args);
    let served;
    try {
      served = serveMainModuleIfHandler(entry);
    } catch (err) {
      reportServeFault(err);
      return result;
    }
    if (served) closeEntryChannel(entry);
    else PromisePrototypeThen(ReflectApply(PromiseResolve, Promise, []), pass);
    return result;
  };
}

// The URLs a load hook may see the entry under, matched without query or fragment.
// Node's ESM resolver hands the hook the realpath unless symlinks are preserved, and
// `_findPath` has usually resolved it already — so both spellings are watched rather
// than guessing which one applies. A foreign resolve hook may add a query — the
// cache-busting `?v=…` a hot-reload loader appends — and that is still the entry;
// one that points the entry at another file has made it a different module, and
// no URL of ours will ever name it.
function entryUrls(file) {
  const urls = new Set();
  SetPrototypeAdd(urls, pathToFileURL(file).href);
  try {
    SetPrototypeAdd(urls, pathToFileURL(getBuiltin("node:fs").realpathSync(file)).href);
  } catch { /* unreadable — the unresolved spelling still matches Node's own */ }
  return urls;
}

// A resolve hook saw Node resolve `specifier` with no parent, which is how Node
// imports its main entry and nothing else — a preload's `import()` of the same file
// carries the preload as its parent. Only a load AFTER this can be the entry's own:
// a preload that imports `./entry.mjs?warm` ahead of the program would otherwise
// be taken for it, and the pass would serve that module's handler while Node went
// on to evaluate the real entry as a second one. Called from the fast tier's
// synchronous hook; the compat tier's loader worker keeps the same note itself.
function noteEntryResolve(specifier, context) {
  const entry = serveEntry;
  if (entry === null || entry.mainResolved || context.parentURL !== undefined) return;
  if (SetPrototypeHas(entry.urls, withoutQuery(String(specifier)))) entry.mainResolved = true;
}

// The pass's own `import()` of the entry, which must join the job Node made for it
// rather than resolve afresh: a symlinked entry under `--preserve-symlinks-main` is
// that job's URL as written, and any import with a parent resolves past it to the
// file it points at, evaluating the entry a second time.
function isServeEntryImport(specifier, parentURL) {
  const entry = serveEntry;
  return entry !== null && entry.importUrl !== null && specifier === entry.importUrl &&
    parentURL === ownURL();
}

// A load hook saw Node start loading `url`. Called from the fast tier's synchronous
// hook for every load, and from the compat tier's loader worker over the channel
// `loaderWorkerOptions` hands it, which also says what format the entry loaded in.
// Free in every process but the marked application.
function noteEntryLoad(url, format) {
  const entry = serveEntry;
  if (entry === null || !entry.mainResolved || entry.loadSeen) return;
  if (!SetPrototypeHas(entry.urls, withoutQuery(url))) return;
  entry.loadSeen = true;
  entry.loadUrl = url;
  if (format !== undefined) entry.format = format;
  fireEntryLoad(entry);
}

function withoutQuery(url) {
  const cut = url.search(/[?#]/);
  return cut < 0 ? url : url.slice(0, cut);
}

function fireEntryLoad(entry) {
  const onLoad = entry.onLoad;
  if (onLoad === null) return;
  entry.onLoad = null;
  // Out of the hook's own stack: the sync hook runs INSIDE Node's load of the entry,
  // and an `import()` issued from there would re-enter the loader. A microtask, not
  // an immediate: Node has the entry's job by the time the stack unwinds, so the
  // `import()` joins it, and this is only ever reached after the first pass declined
  // to import — an entry on the ES-module loader's path, which Node's own loader
  // already leaves promise reactions of its own behind on.
  PromisePrototypeThen(ReflectApply(PromiseResolve, Promise, []), onLoad);
}

// For `registerLoaderWorker`, on the tiers whose hooks run in a loader worker: the
// port that worker announces the entry's load on, in every process marked to serve.
// The first pass waits for that announcement there (trigger 1 above), and the port,
// a handle the process carries until the entry loads, is closed once it is inspected.
function loaderWorkerOptions() {
  const entry = serveEntry;
  if (entry === null) return undefined;
  // What the pass imports the entry as, unless a load is announced first, so the
  // worker can hand that import the job Node made for the entry (`isServeEntryImport`).
  const serveImport = { parentURL: ownURL(), url: pathToFileURL(entry.file).href };
  const { MessageChannel } = getBuiltin("node:worker_threads");
  const channel = new MessageChannel();
  // The worker keeps the main-resolve note itself and announces only a load after
  // it (preload-async-hooks.mjs), so its word stands in for `noteEntryResolve` here.
  channel.port1.on("message", (message) => hearLoaderWorker(entry, message));
  // Never referenced, so an announcement that never comes cannot hold the process
  // open — see the triggers above `installServeEntry`.
  channel.port1.unref();
  entry.channel = channel;
  entry.loadWatched = true;
  return {
    data: {
      serveImport,
      entryLoad: { port: channel.port2, urls: [...entry.urls], onResolve: !entry.mayFollow },
    },
    transferList: [channel.port2],
  };
}

function hearLoaderWorker(entry, message) {
  entry.mainResolved = true;
  if (message.resolved === undefined) noteEntryLoad(message.loaded, message.format);
  else noteEntryStart(entry, message);
}

// A short entry can end before Node delivers the worker's announcement of its load,
// since the port doesn't keep the loop alive. The worker posts it ahead of the load's
// own answer, so by then it is on the port. Without it the pass would import the
// entry's plain URL, a second module where a hook had changed that URL.
function readEntryChannel(entry) {
  const channel = entry.channel;
  if (channel === null) return;
  const { receiveMessageOnPort } = getBuiltin("node:worker_threads");
  for (;;) {
    const received = receiveMessageOnPort(channel.port1);
    if (received === undefined) return;
    hearLoaderWorker(entry, received.message);
  }
}

// The loader worker saw Node's own resolve of the entry come back, in a run no preload
// can follow nub's (`onResolve`), with the format the entry will run in where the
// worker can tell (async-hooks.cjs `resolve`). It is what a run whose entry Nub's load
// hook never sees has to go on: a hook registered after Nub's that supplies the
// entry's source, or a preload that imported the entry first, so Node's import of it
// reuses that job.
function noteEntryStart(entry, { resolved, format, cached }) {
  if (entry.loadSeen || entry.started) return;
  entry.started = true;
  entry.startUrl = resolved;
  entry.format = format;
  entry.cached = cached === true;
  fireEntryLoad(entry);
}

// A throwing entry is handled inside, so nothing the pass does is expected to throw
// and anything that does is nub's own defect, named as such. Leaving a promise
// unhandled instead would change the process's exit path.
function reportServeFault(err) {
  process.stderr.write(`nub: could not inspect the entry for a fetch handler: ${err}\n`);
}

// A CommonJS entry is read off the module Node runs, never `import()`ed: whichever
// import makes the entry's job decides whether Node runs it as the main module, so
// one of ours that got there first left `require.main` wrong. Node's CommonJS
// translator files the entry in `require.cache` as it compiles it, a few promise
// reactions before it runs it, all within one drain of the microtask queue, so a
// setter on that key hears it and a tick queued there runs after the entry has. The
// trap stands in for whatever the key held: it reads through the user's own accessor
// if there is one, and as it fires it puts that back, or deletes the key, and repeats
// Node's assignment on it. So the user's setter sees the entry once, and the key ends
// as plain Node leaves it. Where a getter of the user's hides the filed module, Node
// 18's loader files and runs another as the main module, which is read instead. A
// key it cannot redefine leaves the entry to `import()`, as before (false).
// A query on the entry's URL is no second module here: the cache is keyed by file.
function serveCommonJsEntry(entry) {
  const cache = module_._cache;
  const files = new Set();
  for (const url of entry.urls) SetPrototypeAdd(files, fileURLToPath(url));
  const inspect = (filed) => {
    const main = process.mainModule;
    let mod = null;
    if (filed?.loaded) mod = filed;
    else if (main?.loaded && SetPrototypeHas(files, main.filename)) mod = main;
    if (mod === null) return;
    try {
      serveIfHandler(mod.exports);
    } catch (err) {
      reportServeFault(err);
    }
  };
  for (const file of files) {
    const mod = cache[file];
    if (mod === undefined) continue;
    entry.taken = true;
    // Node ran it already, or a preload `require()`d it, which Node's import reuses.
    if (mod.loaded) inspect(mod);
    return true;
  }
  for (const file of files) {
    if (ObjectGetOwnPropertyDescriptor(cache, file)?.configurable === false) return false;
  }
  entry.taken = true;
  const traps = [];
  const untrap = () => {
    for (const { file, get, own } of traps) {
      if (ObjectGetOwnPropertyDescriptor(cache, file)?.get !== get) continue;
      if (own === undefined) delete cache[file];
      else ObjectDefineProperty(cache, file, own);
    }
  };
  for (const file of files) {
    const held = ObjectGetOwnPropertyDescriptor(cache, file);
    const own = held === undefined ? undefined : { __proto__: null, ...held };
    const get = own === undefined
      ? () => undefined
      : () => (own.get === undefined ? own.value : ReflectApply(own.get, cache, []));
    ArrayPrototypePush(traps, { file, get, own });
    ObjectDefineProperty(cache, file, {
      __proto__: null,
      configurable: true,
      enumerable: own !== undefined && own.enumerable,
      get,
      set(mod) {
        untrap();
        process.nextTick(inspect, mod);
        assignStrict(cache, file, mod);
      },
    });
  }
  return true;
}

// Node's own assignment to a `require.cache` key, made from strict code as Node's is.
function assignStrict(object, key, value) {
  "use strict";
  object[key] = value;
}

function closeEntryChannel(entry) {
  const channel = entry.channel;
  if (channel === null) return;
  entry.channel = null;
  channel.port1.close();
}

// Is this process the application the launcher marked, or a wrapper it put in
// front of that application? An env-owner loader or a configured `prefix` runs
// BEFORE Node in the spawn chain, and a Node-based one (`varlock` is a
// `#!/usr/bin/env node` script) inherits nub's NODE_OPTIONS and so runs this very
// preload; a bare flag was consumed there and never reached the application.
//
// The marker carries the launcher's argv instead — Node flags, the entry, then the
// application's arguments — and the application is the process whose own argv IS
// that list from the entry on: `argv[1]` resolves to one token, and everything after
// it is `argv.slice(2)` verbatim, since Node stops parsing at the entry and passes
// the rest through untouched. Which token is the entry is not something Rust can
// name (`nub --require x server.mjs` puts `x` first), but the tail length pins it
// to exactly one position, so no other token is ever a candidate. That is what
// keeps an argument from impersonating the entry: `nub server.mjs
// node_modules/.bin/varlock` would otherwise let the wrapper — whose `argv[1]` IS
// that bin — claim the marker and starve the application of it. A wrapper is
// always handed the command it runs, so its argv tail is longer than the marker's
// and the equality can never hold there.
//
// Node has already `path.resolve`d `argv[1]` by the time a preload runs, so the same
// call is an exact test — no second resolver, and no path spelling Rust and Node
// could disagree on. The raw comparison covers `-` (stdin), which Node does not
// expand. No `argv[1]` at all — `-e`, the REPL — is nothing to serve and nothing to
// forward, so it counts as this process and the caller deletes the marker.
//
// A match hands back the launch's Node flags, the tokens ahead of the entry, for
// `nodeRunsArgvAsProgram`; no match is null.
function markedLaunchFlags(marker) {
  const main = process.argv[1];
  if (typeof main !== "string") return [];
  const tokens = markerTokens(marker);
  if (tokens === null) return null;
  const rest = process.argv.slice(2);
  const at = tokens.length - rest.length - 1;
  if (at < 0) return null;
  const entry = tokens[at];
  if (entry === "" || (entry !== main && pathResolve(entry) !== main)) return null;
  return rest.every((arg, i) => arg === tokens[at + 1 + i]) ? tokens.slice(0, at) : null;
}

// The launcher's argv out of the marker, or null for a value nub did not write. A
// JSON array rather than a joined string because an argument may hold any byte but
// NUL: ASCII unit separator was the join once, and one inside an argument split it
// in two and moved the entry off its position. A value that does not parse is left
// alone and claims nothing.
function markerTokens(marker) {
  let tokens;
  try {
    tokens = JSONParse(marker);
  } catch {
    return null;
  }
  return ArrayIsArray(tokens) && tokens.every((token) => typeof token === "string")
    ? tokens
    : null;
}

// Could a preload still run after nub's own? True whenever an `--import`/`--loader`
// token names anything but nub's own preload, or the launch file standing in for it — a
// user entry on its own token, or the preload chainer when the spawn path gave it one
// instead of loading it from inside nub's preload. Deliberately conservative, and
// deliberately not `foreignAsyncLoaderFlagPresent`, whose question is a different one:
// it treats the chainer as nub's own (correct for tier selection, wrong here, since the
// chainer is precisely what must not be front-run) and reads nub's compat-tier
// `--import` as foreign.
function anotherPreloadMayFollow() {
  const ourDir = dirname(__filename);
  for (const value of optionValues(startupArgs(), LOADER_OPTIONS)) {
    if (value === "" || RegExpPrototypeTest(NUB_LAUNCH_MARKER, value)) continue;
    let path = value;
    if (path.startsWith("file:")) {
      try { path = fileURLToPath(path); } catch { return true; }
    }
    if (dirname(path) !== ourDir) return true;
  }
  return false;
}

// Serve the entry if its default export is a handler. Resolves TRUE when it declined
// only because it may not import yet, which is the caller's signal to arm the late
// triggers. `entry.taken` is shared by every trigger: whichever gets a usable
// namespace takes it SYNCHRONOUSLY, before any await, so no two can bind a listener.
//
// A CommonJS entry is already on `process.mainModule`, fully evaluated, so its
// exports need no module-loader round trip. One the ESM loader owns on the `--import`
// compat tier is read once Node has run it (`serveCommonJsEntry`), unless a preload
// loaded it first. Anything else is reached through `import()`, which returns the
// job Node already created for that URL. So the entry
// evaluates exactly once whichever of us gets there first, and the promise settles
// only after the entry's own top-level await does. The URL imported is the one a
// load hook saw the entry under, when one did: a foreign resolve hook that rewrote
// the entry for Node's own import — a cache-busting query keyed on the entry having
// no parent, say — would not rewrite nub's, and importing the file's plain URL then
// evaluates the entry a second time as a different module.
//
// Getting there first would cost the entry its `isEntryPoint` flag, and with it
// `import.meta.main`; on the fast tier the
// `--require` preload is synchronous, so Node's own import runs in the same macrotask
// that scheduled the pass, and the compat tier is Node ≤ 22.14, which has no
// `import.meta.main` to lose. Measured `true` on the fast tier and `undefined` on
// 20.19 and 22.14, which is what plain Node reports on each.
async function serveEntryIfHandler(entry, mayImport) {
  if (entry.taken) return false;
  if (serveMainModuleIfHandler(entry)) return false;
  if (!mayImport) return true;
  const commonJs = entry.format === "commonjs" || entry.format === "commonjs-sync";
  if (commonJs && !entry.cached && serveCommonJsEntry(entry)) return false;
  entry.taken = true;
  entry.importUrl = entry.loadUrl ?? entry.startUrl ?? pathToFileURL(entry.file).href;
  let ns;
  try {
    ns = await import(entry.importUrl);
  } catch {
    // The entry threw. Node has already reported that as an uncaught error, and this
    // is the same failure observed a second time, so it is dropped rather than
    // doubling the report.
    return false;
  }
  serveIfHandler(ns.default);
  return false;
}

// The synchronous half: a CommonJS entry Node has already run is inspected off
// `process.mainModule`, with nothing imported and nothing deferred. True once the
// entry has been taken this way.
function serveMainModuleIfHandler(entry) {
  const main = process.mainModule;
  if (!(main && main.loaded && main.filename === entry.file)) return false;
  entry.taken = true;
  serveIfHandler(main.exports);
  return true;
}

function serveIfHandler(exported) {
  const handler = fetchHandler(exported);
  if (!handler) return;
  // Required only now, so an ordinary file run never loads node:http at all.
  require("./fetch-serve.cjs").serve(handler);
}

// Node runs `argv[1]` as the program in its script mode only. Three other modes still
// load the preloads with a file in `argv[1]`: the test runner, which runs it in a
// child of its own (`--test`); a syntax check, which only parses it (`--check`); and
// `-e`/`-p` code, after which it is a plain argument. The pass's `import()` joins the
// evaluation Node already started, and in these modes there is none to join, so the
// import WAS the evaluation: every `nub --test` file ran twice, a checked file
// executed, and an argument ran as a script. Node refuses all of these flags in
// NODE_OPTIONS, so they arrive on argv alone, read here twice over: this process's
// own `execArgv`, and the LAUNCH's flags as the marker recorded them. The second is
// for a test runner's children. On the compat tier the runner never consumes the
// marker (measured on 22.13), so every child inherits it and the one whose file sits
// at the entry's position matches it — and that child, running its file as the
// program, carries no `--test` of its own, so a test file that default-exports a
// handler was served there and the run never ended. Either way the marker is
// consumed before this is asked, so nothing the claimant spawns inherits it.
function nodeRunsArgvAsProgram(launchFlags) {
  const own = ArrayIsArray(process.execArgv) ? process.execArgv : [];
  return modeRunsArgvAsProgram(own) && modeRunsArgvAsProgram(launchFlags);
}

// One flag list read the way Node's option parser reads it, not by which tokens are
// present. Node names an option without its `=value` and reads `_` as `-`, so
// `--no_test=1` is `--no-test`. `--check`, `--test` and `--interactive` are booleans:
// no value turns one off (`--check=false` is a syntax check), the `--no-` spelling
// does, and the last spelling wins, so `--test --no-test file` runs the file. An eval
// string cannot be negated: Node refuses `--no-eval`, and `--no-print` still evaluates.
// `-i` outranks it unless `--no-interactive` follows, so `-e 0 -i file` runs the file
// as the program. Measured on 18.19 through 26.5.
const EVAL_FLAGS = new Set(["--eval", "-e", "--print", "--no-print", "-p", "-pe"]);

function modeRunsArgvAsProgram(flags) {
  let evaluates = false;
  let interactive = false;
  let checks = false;
  let tests = false;
  for (const token of flags) {
    const flag = optionName(token);
    if (SetPrototypeHas(EVAL_FLAGS, flag)) evaluates = true;
    else if (flag === "-i" || flag === "--interactive") interactive = true;
    else if (flag === "--no-interactive") interactive = false;
    else if (flag === "-c" || flag === "--check") checks = true;
    else if (flag === "--no-check") checks = false;
    else if (flag === "--test") tests = true;
    else if (flag === "--no-test") tests = false;
  }
  return !(evaluates && !interactive) && !checks && !tests;
}

// The function the facade of a file compiled to CommonJS calls to run it
// (transform-core `commonJsFacade`): Node's CommonJS loader, as `tsc`'s output runs
// under plain Node. The file is the program's main module when it is the entry Node
// is running and nothing has become the main module yet, so `require.main ===
// module` holds for an entry Node started through its ES module loader.
function installCommonJsLoader(core) {
  const key = SymbolFor(core.COMMONJS_LOADER);
  if (ObjectHasOwn(globalThis, key)) return;
  // What the CommonJS emit calls for an import with a `type` attribute other than
  // `json` (cjs.rs `require_text`): the file as that type, shaped like the ES
  // module the import would load, `{ default }`.
  ObjectDefineProperty(globalThis, SymbolFor("nub.requireTyped"), {
    value: function requireTyped(require, specifier, type) {
      const filename = require.resolve(specifier);
      if (type !== "text") {
        const err = new TypeError(`Import attribute "type" with value "${type}" is not supported`);
        err.code = "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED";
        throw err;
      }
      if (process.env.WATCH_REPORT_DEPENDENCIES && process.send) {
        process.send({ "watch:require": [filename] });
      }
      return { __esModule: true, default: core.readTextImport(filename) };
    },
    configurable: true,
  });
  let main;
  ObjectDefineProperty(globalThis, key, {
    value: function loadCommonJs(filename) {
      let isMain = false;
      if (process.mainModule === undefined && main !== null) {
        if (main === undefined) main = mainEntry()?.file ?? null;
        isMain = filename === main;
        if (isMain) {
          main = null;
          // Node 24.8 files every module its ES module loader runs under the file's
          // path in the CommonJS cache, the facade included, and `Module._load` loads
          // a file into that entry without making it the main module.
          const cached = module_._cache[filename];
          if (cached !== undefined && !cached.loaded && cachedByEsmLoader(cached)) delete module_._cache[filename];
        }
      }
      const outer = facadeRequire;
      facadeRequire = filename;
      try {
        return module_._load(filename, null, isMain);
      } finally {
        facadeRequire = outer;
      }
    },
    configurable: true,
  });
  // What the CommonJS emit's `import()` (cjs.rs `__importDynamic`) imports, decided
  // before anything loads. Null, the common case, means `require()` loads it, as in
  // `tsc`'s output, an ES module included, whose graph's imports go through Nub's
  // `registerHooks` hooks: an async import racing a sync `require()` of the same
  // module is what Node refuses with ERR_REQUIRE_ESM_RACE_CONDITION. An ES module that
  // uses top-level `await` or `import.meta` itself gets its URL, for a real import of
  // the module `require()` resolved. A top-level `await` deeper in its graph throws
  // ERR_REQUIRE_ASYNC_MODULE before anything runs, as under `tsc`.
  // A URL, a path with a query or a hash (a cache-busting `./x.mjs?t=1`, whose suffix
  // an import reads as a URL query or hash and `require()` as part of the path), and a
  // specifier whose `require()` resolution Node refuses (an `imports` or `exports`
  // entry with no `require` side) get the specifier itself, which Node resolves as an
  // import.
  //
  // A `require` with no `cache` is the one Node gives CommonJS that its ES module
  // loader runs from source (a CommonJS script an ES module imports, before Node 26).
  // It loads through that loader, which has its own formats (a data file, a linked
  // package's TypeScript and the compiled file's facade are ES modules there), and
  // before 22.23 it throws reading `exports` once it has run an ES module, there or
  // deeper in a CommonJS file's graph. An import goes through the same loader to the
  // same modules and hooks, so there every file it can import is imported; JSON and
  // addons, which that `require` loads without it, stay `require()` calls. A file the
  // loader runs as CommonJS comes back as `{ url }`, and the emit hands its
  // namespace's `default`, which is `module.exports`, to `__importStar`, so its exports
  // read as under `tsc` rather than as Node's export scanner names them.
  ObjectDefineProperty(globalThis, SymbolFor(core.IMPORT_TARGET), {
    value: function importTarget(require, specifier) {
      if (RegExpPrototypeTest(URL_SPECIFIER, specifier) && !StringPrototypeStartsWith(specifier, "node:")) {
        return specifier;
      }
      if (RegExpPrototypeTest(core.PATH_WITH_SUFFIX, specifier)) return specifier;
      let file;
      try {
        file = require.resolve(specifier);
      } catch (error) {
        return isResolveRefusal(errorCode(error)) ? specifier : null;
      }
      if (!pathIsAbsolute(file)) return null;
      // A YAML, TOML, JSON5 or JSONC file's module has the parsed value as `default`,
      // which the emit hands to `__importStar` as it does JSON's `require()` result.
      // It is the `require()`'s module, the one the file's static imports share, but
      // where `require` has no `cache`, which loads none.
      if (core.parsesAsData(file)) {
        return require.cache === undefined ? { data: true, url: pathToFileURL(file).href } : { data: true };
      }
      if (require.cache === undefined) {
        const ext = pathExtname(file);
        if (ext === ".json" || ext === ".node") return null;
        const url = pathToFileURL(file).href;
        return core.importLoadsCommonJs(file) ? { url } : url;
      }
      if (!core.requireLoadsEsModule(file)) return null;
      return core.usesModuleOnlySyntax(file) ? pathToFileURL(file).href : null;
    },
    configurable: true,
  });
}

// A specifier with a scheme of two or more characters, which `require()` can't load.
const URL_SPECIFIER = /^[a-zA-Z][a-zA-Z\d+.-]+:/;

function errorCode(error) {
  return error !== null && typeof error === "object" ? error.code : undefined;
}

// A specifier Node looks up in `node_modules` or a package's `imports`: neither a
// relative or absolute path nor a URL.
function isBareSpecifier(specifier) {
  const c = specifier[0];
  return c !== "." && c !== "/" && c !== "\\" && !StringPrototypeIncludes(specifier, ":");
}

// Whether `url`, the hook chain's answer for a bare specifier, is a file of the package
// Node's own lookup of that name finds. `findPackageJSON` walks `node_modules` for it
// without running any hook, and ignores the package's `exports`.
function isPackageAnswer(url, specifier, parentURL) {
  if (typeof module_.findPackageJSON !== "function" || typeof url !== "string" ||
      !StringPrototypeStartsWith(url, "file:")) {
    return false;
  }
  try {
    const manifest = module_.findPackageJSON(specifier, parentURL);
    if (typeof manifest !== "string") return false;
    const { realpathSync } = getBuiltin("node:fs");
    const root = realpathSync(dirname(manifest)) + getBuiltin("node:path").sep;
    return StringPrototypeStartsWith(realpathSync(fileURLToPath(url)), root);
  } catch {
    return false;
  }
}

// What Node's resolver throws for a specifier Nub's own resolution can still answer.
function isResolveMiss(code) {
  return code === "ERR_MODULE_NOT_FOUND" || code === "ERR_UNSUPPORTED_DIR_IMPORT" ||
    code === "ERR_PACKAGE_IMPORT_NOT_DEFINED";
}

function isResolveRefusal(code) {
  return code === "ERR_PACKAGE_IMPORT_NOT_DEFINED" || code === "ERR_PACKAGE_PATH_NOT_EXPORTED";
}

// Node's marker on a CommonJS cache entry its ES module loader made for a module it
// runs (24.8 only), which `Module._load` treats as not yet loaded.
function cachedByEsmLoader(mod) {
  const symbols = ObjectGetOwnPropertySymbols(mod);
  for (let i = 0; i < symbols.length; i++) {
    if (symbols[i].description === "kIsCachedByESMLoader") return mod[symbols[i]] === true;
  }
  return false;
}

// The entry as Node itself resolved it: `resolveMainPath` is `Module._findPath` over
// the absolute `argv[1]` with `isMain` true, so deferring to the same call inherits
// every main-specific behavior — extension and index probing, a directory's
// package `main`, and `--preserve-symlinks-main` — instead of reimplementing a
// second resolver that could name a different file than the one Node loaded.
//
// Where nothing is there, the entry is the source the outDir fallback runs in its
// place (`nub dist/server.js` before the build, transform-core `outDirSource`), found
// the same way, with the path Node was given kept as `missing`.
function mainEntry() {
  const main = process.argv[1];
  // Absent for the REPL and for `--eval`/`--print` with no arguments (with arguments
  // it is the first of them, which `nodeRunsArgvAsProgram` has already declined);
  // `-` is stdin, which has no module identity to inspect.
  if (typeof main !== "string" || main === "" || main === "-") return null;
  try {
    const path = pathResolve(main);
    const found = module_._findPath(path, null, true);
    if (typeof found === "string" && found !== "") return { file: found, missing: null };
    const source = outDirEntrySource(path);
    const file = source === null ? false : module_._findPath(source, null, true);
    return typeof file === "string" && file !== "" ? { file, missing: path } : null;
  } catch {
    return null;
  }
}

// transform-core `outDirSource` for the entry, which this runs ahead of: the claim
// comes before nub's core loads.
function outDirEntrySource(path) {
  let addon;
  try {
    addon = require(join(__dirname, "addons", "nub-native.node"));
  } catch {
    return null;
  }
  if (typeof addon.resolveOutDirSource !== "function") return null;
  let tsconfig;
  try { tsconfig = JSONParse(process.env.__NUB_RUNTIME_CONFIG || "{}").tsconfig || undefined; } catch {}
  try {
    return addon.resolveOutDirSource(path, path, "", true, tsconfig, null) || null;
  } catch {
    return null;
  }
}

// The handler object, or null when the default export is not one. A `.ts` or `.js`
// entry compiled to CommonJS carries its ES exports on `module.exports` marked
// `__esModule`, so only its `default` can be the handler, as for an ES module entry:
// `export function fetch` is a named export, not a handler. A CommonJS entry written
// as `module.exports = { fetch }` needs no unwrapping and is accepted as it stands.
function fetchHandler(value) {
  let handler = value;
  if (isPlainish(handler) && handler.__esModule === true) handler = handler.default;
  return isPlainish(handler) && typeof handler.fetch === "function" ? handler : null;
}

function isPlainish(value) {
  return typeof value === "object" && value !== null;
}

// ── User preloads (`nub.jsonc` `preload`) ───────────────────────────
// nub loads the user's preload entries HERE rather than emitting one NODE_OPTIONS
// token per entry. Two reasons, and the first is a correctness bug in the wild:
//
//  1. Consumers that re-parse NODE_OPTIONS destroy repeated same-name flags. Next.js
//     parses it into a `Record` keyed by option name and reformats it for every
//     forked worker, so `--require=a --require=b` becomes `--require=b`, silently
//     dropping whichever came first — which is nub's OWN preload. Filed upstream as
//     vercel/next.js#96582. Emitting at most one `--require` and one `--import`
//     survives that round-trip intact.
//  2. Loading them here means nub stops GUESSING each entry's module format from its
//     file extension; Node's own resolver decides at load time.
//
// The chainer nub's OWN preload loads arrives on `globalThis`, from the launch file that
// loaded that preload (`write_launch_file` in cli.rs): NODE_OPTIONS reaches a child whose
// environment a task runner filtered, where a `__NUB_*` variable does not. Taken off it
// here, before any user code. Null when no launch file ran, or when the chainer has its
// own `--import`, and loading it from here too would run the user's entries twice.
const PRELOAD_CHAIN = (() => {
  const chain = globalThis.__nubPreloadChain;
  delete globalThis.__nubPreloadChain;
  return typeof chain === "string" ? chain : null;
})();
function userPreloadChain() {
  return PRELOAD_CHAIN;
}

// Fast tier, `.cjs`-only entries: load the chainer SYNCHRONOUSLY, so `--require`'s
// synchronous-entry semantics (R1) survive.
function requireUserPreloadChain() {
  const chain = userPreloadChain();
  if (chain) module.require(chain);
}

// Compat tier: nub's own preload is an `--import`, so it can await. The chainer is
// ESM here, and awaiting it lets a user entry with top-level await settle before the
// program starts — which `require()` could not do (ERR_REQUIRE_ASYNC_MODULE).
async function importUserPreloadChain() {
  const chain = userPreloadChain();
  if (!chain) return;
  const { pathToFileURL } = require("node:url");
  await import(pathToFileURL(chain).href);
}

// `--no-experimental-require-module` (`--no-require-module` from Node 25) turns off
// require(esm), which is how a CommonJS preload loads the transform core, an ES
// module, and Nodes before 20.19 and 22.12 have none. The core has no static imports,
// and only `export function`, `export async function` and `export const`
// declarations, so it runs as CommonJS once those and `import.meta.url` are rewritten
// in place, line for line, keeping its stack lines. It runs in a function of its own,
// as a module has its own scope, so its top-level names never meet the CommonJS
// wrapper's (it declares a `module`). Anything else it grows is a SyntaxError here,
// which the corpus's runs under the flag catch. No format is passed to `_compile`:
// 20.17 and 20.18 read that argument as `loadAsESM`.
function loadCoreAsCommonJs(file) {
  const names = [];
  let source = StringPrototypeReplace(
    getBuiltin("node:fs").readFileSync(file, "utf8"),
    /^export (async function|function|const) ([\w$]+)/gm,
    (_, kind, name) => {
      ArrayPrototypePush(names, name);
      return `${kind} ${name}`;
    },
  );
  source = StringPrototypeReplaceAll(source, "import.meta.url", JSONStringify(pathToFileURL(file).href));
  const mod = new module_(file, module);
  mod.filename = file;
  mod.paths = module_._nodeModulePaths(dirname(file));
  mod._compile(
    `module.exports = (function () { "use strict";${source}\nreturn { ${ArrayPrototypeJoin(names, ", ")} };\n})();\n`,
    file,
  );
  // floor-builtin.mjs's job on the ES module side: where `process.getBuiltinModule` is
  // missing (18.19, 20.11–20.15, 22.0–22.2), the core reaches builtins through this.
  mod.exports.setBootstrapCreateRequire(module_.createRequire);
  return mod.exports;
}

module.exports = {
  installVersionMarker,
  installThreadpoolPolicy,
  installWatchReporting,
  installAsyncTierCjsSource,
  registerLoaderWorker,
  registerFirstInHookThread,
  inNodeHookThread,
  makeHooks,
  shouldAutoAsyncTierAtPreload,
  // Consumed by the standalone loader entry (loader-entry.mjs), whose foreign-
  // loader scan must be value-aware (its own delivery IS an `--import`) and so
  // cannot reuse shouldAutoAsyncTierAtPreload directly.
  nodeHookComposeBroken,
  installCjsRequireHooks,
  installCommonJsLoader,
  preloadPolyfillPackages,
  installTemporalGlobal,
  installTemporalLazyGlobal,
  // The compiled preamble's lazy Temporal getter (compile-lazy-temporal.cjs)
  // installs the value on first access without reading the global back.
  installTemporalValue,
  restoreCompileCacheEnv,
  installCompiledChildProcess,
  reenableUserCompileCache,
  claimServeEntry,
  loaderWorkerOptions,
  installServeEntry,
  // For compiled artifacts, whose program root hands the entry over itself.
  serveIfHandler,
  requireUserPreloadChain,
  importUserPreloadChain,
  loadCoreAsCommonJs,
};
//# sourceURL=nub-runtime/preload-common.cjs
