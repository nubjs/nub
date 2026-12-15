// Nub fast-tier preload — Node 22.15+ excluding 23.0–23.4 (which have no sync
// `module.registerHooks`), injected via `--require` (CommonJS).
//
// WHY CJS / `--require` (not the `.mjs` `--import` the compat tier uses): the mere
// presence of `--import` forces Node to eagerly initialize the ESM loader, which
// then routes EVEN A CJS ENTRY POINT through the async ESM module-job
// (`ModuleJob.run`) instead of the synchronous `Module.runMain` CJS path. That one
// change is the root cause of a whole regression cluster (R1): top-level
// `executionAsyncId()===0` (Node: 1), extra PROMISE async-hook events, a top-level
// sync `throw` surfacing as `unhandledRejection` instead of `uncaughtException`,
// `require.main.id` `'.'`→abspath, `module.parent` `null`→`undefined`, and a
// missing-entry `ERR_MODULE_NOT_FOUND` instead of `MODULE_NOT_FOUND`. Loading this
// preload via `--require` (CJS) keeps Node on the synchronous CJS entry path and
// restores all of them, while STILL supporting `module.registerHooks` + TS
// transpile (both work from a `--require` CJS module on Node 22.15+).
//
// HARD CONSTRAINT: this file and everything it pulls in synchronously must be
// TLA-free. `require(esm)` (which loads transform-core.mjs / the polyfill ESM
// modules) rejects any module with top-level await (ERR_REQUIRE_ASYNC_MODULE), so
// transform-core.mjs, polyfills.cjs, worker-polyfill.mjs and navigator-locks.mjs
// are all TLA-free by construction. The compat tier (< 22.15), where require(esm)
// is unreliable, keeps its async `--import` preload.mjs path UNCHANGED.
//
// ROBUSTNESS TO `--no-experimental-require-module` (the require-module cluster):
// a user may set `--no-experimental-require-module` (e.g. to assert the legacy
// require(esm)→ERR_REQUIRE_ESM contract for THEIR code). That flag globally
// disables require(esm) — including for THIS `--require` CJS preload's own
// `require("./transform-core.mjs")`, which would otherwise crash the process at
// startup (ERR_REQUIRE_ESM) before any user code runs. nub's preload must survive
// that. The fix: detect when sync require(esm) is unavailable and fall back to the
// compat tier's async loader-worker hooks (`module.register("./preload-async-
// hooks.mjs")`), which loads transform-core.mjs as a STATIC ESM import inside the
// worker — a path the flag does not gate. User code still gets Node's own
// ERR_REQUIRE_ESM for ITS require(esm), exactly as the flag promises; only nub's
// preload is made robust. (See the require-module corpus cluster:
// test-cjs-esm-warn, test-disable-require-module-with-detection,
// test-esm-type-field-errors-2, parallel/test-require-mjs.)

// The launcher only arms this on measured releases without user Node options,
// snapshots, PnP, or environment-owner preloads. Main's heap is already configured;
// clear the process-global override before any application can create a Worker.
// V8's ConfigureHeap gives this flag precedence over Worker resourceLimits, even
// with execArgv: []. Resetting it leaves main's stored heap limits unchanged.
if (process.env.__NUB_GC_STARTUP) {
  require("./gc-startup.cjs");
}

// Electron self-disable (issue #246). Bail before any augmentation when this
// preload runs inside an Electron process: the fast-tier `module.registerHooks`
// load hook below DEADLOCKS Electron's main-process module bootstrap (the call
// returns, then Electron's own synchronous internal module loads hang through the
// installed hook), and Electron's app JS is pre-bundled (the bundler owns TS) so
// nub's transpile/polyfills add nothing. `process.versions.electron` is set in
// EVERY Electron process (main / renderer / utility / an ELECTRON_RUN_AS_NODE
// child) and absent in plain Node, so this never fires for a normal script. This
// is the JS half of the #246 fix; the dominant half is NOT injecting the
// snapshot-crashing `--experimental-shadow-realm` flag (the harmony-flag policy in
// feature_matrix), which crashes Electron BEFORE this point. Top-level `return` is
// legal in a CommonJS module wrapper.
if (process.versions.electron) {
  return;
}

const { createRequire } = require("node:module");
const module_ = require("node:module");

const __require = createRequire(__filename);

// Load preload-common FIRST so we can restore NODE_COMPILE_CACHE (R8) BEFORE
// transform-core.mjs is required: spawn.rs stripped that env var to keep nub's
// preload chain out of the user's V8 compile cache, and transform-core reads
// `NODE_COMPILE_CACHE === "0"` as its transpile-cache disable signal — so the
// value must be back in process.env before transform-core's module body runs.
// Restoring it in JS does NOT re-enable Node's bootstrap compile cache (already
// configured from the stripped env), so the chain below stays uncached.
const common = __require("./preload-common.cjs");
common.restoreCompileCacheEnv();
// Publish process.versions.nub (self-identification marker) before user code runs.
// Tier-independent — same call in the compat entry (preload.mjs).
common.installVersionMarker();
// Settle nub's own UV_THREADPOOL_SIZE at the first loop turn, so a program can still
// set its own before it first uses the pool; then strip it so children get Node's
// default, and demote the workers beyond Node's four on Linux. `true`: nothing has
// used the pool yet on this tier (preload.mjs settles at once).
common.installThreadpoolPolicy(true);
// Consume the launcher's fetch-handler marker BEFORE any user code — the configured
// preload chain below included — and note which entry it names. Arming the pass
// itself waits for the end of this file (`installServeEntry`).
common.claimServeEntry();

// `--no-experimental-require-module` disables require(esm) globally, so the
// transform-core require below (and the worker/locks ESM side-effect modules)
// would throw ERR_REQUIRE_ESM and abort the process before user code. Detect that
// and load via the async-register fallback instead. We probe by attempting the
// require and catching ERR_REQUIRE_ESM — robust regardless of how the flag arrived
// (CLI, NODE_OPTIONS, or a config file), and a no-op cost on the common path where
// require(esm) works.
let core = null;
let requireEsmDisabled = false;
try {
  // The transform core is the single source of truth for resolution + transpile,
  // shared verbatim with the compat tier. It's an ES module with no top-level
  // await, so `require(esm)` loads it synchronously here on Node 22.15+.
  core = __require("./transform-core.mjs");
} catch (err) {
  if (err && err.code === "ERR_REQUIRE_ESM") {
    requireEsmDisabled = true;
  } else {
    throw err;
  }
}

const { installSyncPolyfills } = __require("./polyfills.cjs");

// Force the async loader-worker tier when this process will host a FOREIGN async
// `module.register` loader (tsx/ts-node) on a Node whose sync/async hook composition
// is broken (22.15.0–24.11.1 and 25.0–25.1, fixed in Node 24.12.0 and 25.2.0;
// nodejs/node#59666). There, nub's
// sync `module.registerHooks` forces resolution synchronous and reaches the foreign
// loader's unimplemented `resolveSync` stub → ERR_METHOD_NOT_IMPLEMENTED. Registering
// nub's hooks via the async path instead keeps BOTH loaders async, so Node's all-async
// resolve composes cleanly. TWO signals, either sufficient:
//   • __NUB_FORCE_ASYNC_TIER — the launcher's PREDICTIVE argv scan (spawn.rs), set when
//     nub itself spawns a tsx/ts-node child. Blind to nested `nub run`, a `child_process`
//     spawn, or a shell wrapper (nub#460), where nub never sees the tsx argv.
//   • shouldAutoAsyncTierAtPreload() — the INTRINSIC runtime signal: reads THIS process's
//     own startup flags (execArgv AND NODE_OPTIONS) for a foreign `--import`/`--loader` on
//     the broken band, so it fires for every spawn shape the scan misses. This is the
//     load-bearing half of the nub#460 fix.
const forceAsyncTier = !!process.env.__NUB_FORCE_ASYNC_TIER || common.shouldAutoAsyncTierAtPreload();

// Sync `module.registerHooks` shipped on the 23.x line at 23.5.0 and on the 22.x LTS
// line only later, at 22.15.0 — so 23.0–23.4 sorts ABOVE the 22.x fast floor while
// carrying no sync hook API. The spawn path keeps that band on preload.mjs, but
// NODE_OPTIONS is inherited by the WHOLE subtree: a grandchild `node` nub never saw
// spawn can resolve to a 23.0–23.4 binary and pick this `--require` token up anyway.
// Without this probe the registration below throws `registerHooks is not a function`
// before any user code runs. The async branch is the correct home for it — that is
// the same loader-worker registration the compat tier uses on exactly this band.
const hasRegisterHooks = typeof module_.registerHooks === "function";

if (hasRegisterHooks && !requireEsmDisabled && !forceAsyncTier) {
  // ── Fast tier (sync require(esm) available) ───────────────────────

  // ── Watch-mode dependency reporting + hooks ───────────────────────
  const watchReporting = common.installWatchReporting(core);

  // ── Pre-load clobbered polyfill packages BEFORE hooks register ────
  // Packages in the core's CLOBBER_MAP can't be imported after hooks register (the
  // resolve hook returns a synthetic module instead of the real package), so
  // require them now via the not-yet-hooked CJS require and stash them for the
  // polyfill installer. Temporal is deferred entirely to a lazy global (below).
  const __preloadedPolyfills = common.preloadPolyfillPackages(__require);

  // ── Hook registration (fast tier: sync, in-thread) ────────────────
  // Same realm as user code; covers `import` and (Node 24+) `require`.
  // registerHooks' require RESOLUTION is incomplete on 22.15–24, so also install
  // the main-thread CJS resolve shim (its _resolveFilename half, always on). We do
  // NOT install the classic require.extensions transpile shim on the fast tier: the
  // sync registerHooks LOAD hook already transpiles require()'d `.ts` (CJS content,
  // tsconfig paths, .tsx, extensionless — all verified), and native require(esm)
  // (>= 22.12, always present at the 22.15+ fast floor) loads ES-module `.ts`. The
  // classic require.extensions['.ts'] hook would SHADOW that native require(esm) and
  // throw a bogus ERR_REQUIRE_ESM on every ESM `.ts` entry on 22.15–22.17 (where
  // process.features.typescript is still false) — so it must stay off here. On
  // 22.18+/24+ this was already the behavior (native-TS → false); now it's uniform.
  // A user's `module.register` starts Node's hook thread, and Node runs the `--require`
  // preloads there too, so Nub's hooks also serve the user's hook modules and their
  // imports. Through 22.23, 24.11 and 25.1 (`nodeHookComposeBroken`), sync hooks in
  // that thread find no default step to call, so there Nub's async hooks go first in
  // the thread's own chain, and `require()` takes the classic CommonJS path, as on
  // 22.14 and below. The user's preload entries load once those hooks are in.
  const hookThread = require("node:worker_threads").isInternalThread && common.nodeHookComposeBroken();
  if (hookThread) {
    common.registerFirstInHookThread(core);
  } else {
    const { resolve, load } = common.makeHooks(core, watchReporting);
    module_.registerHooks({ resolve, load });
  }
  common.installCjsRequireHooks(core, hookThread, hookThread);
  // NOTE: no Yarn `.pnp.loader.mjs` registration. nub's own `resolve` hook already
  // routes PnP specifiers through `pnpapi.resolveRequest` (see makeHooks /
  // installCjsRequireHooks), covering both `import` and `require` of PnP deps.
  // Registering Yarn's ESM loader ON TOP of the sync `module.registerHooks` hooks
  // deadlocks ESM entry loading (silent exit) — both hook systems intercept ESM
  // resolution. The compat tier (preload-async-hooks.mjs) resolves PnP the same way.

  // ── Sync polyfills + lazy ESM-side-effect polyfills ───────────────
  installSyncPolyfills(__preloadedPolyfills);
  installLazyEsmPolyfills();

  // ── Temporal: lazy global (A37) ───────────────────────────────────
  common.installTemporalLazyGlobal(__require);

  // ── Compile-cache: re-enable for the USER's modules (R8) ──────────
  common.reenableUserCompileCache();

  // ── User preloads (`nub.jsonc` `preload`) ─────────────────────────
  // LAST, so the user's entries observe a fully-augmented realm — hooks installed,
  // polyfills in place. Measured: a `.ts` entry transpiles and its tsconfig `paths`
  // alias resolves, matching what the old per-entry `--require` token gave by
  // sitting after nub's own. A no-op unless the spawn path put the chainer on nub's
  // preload rather than its own `--import`. See requireUserPreloadChain.
  if (!hookThread) common.requireUserPreloadChain();
} else {
  // ── Async loader-worker tier ──────────────────────────────────────
  // THREE independent entry conditions, and they do NOT share a rationale — the
  // main-thread CJS require() shim below is installed on two of them, each its own
  // way, so each is named separately:
  //
  //   1. `requireEsmDisabled` — `--no-experimental-require-module`. `core` is null
  //      (the require(esm) of transform-core.mjs threw), so the in-thread shim has
  //      no transform core to call and genuinely cannot be installed. An honest,
  //      additive degradation: the user opted out of require(esm), and nub's
  //      `.ts`-via-require() transpile rides on exactly that mechanism. User
  //      require(esm) of THEIR own ES modules still gets Node's native
  //      ERR_REQUIRE_ESM, exactly as the flag promises.
  //   2. `forceAsyncTier` — nub composes with a foreign async loader on a
  //      broken-compose Node (see above). `require()` runs none of Nub's hooks here,
  //      as in Node's hook thread, so it takes the classic CommonJS path with the
  //      CommonJS compile, and the loader worker hands every compiled CommonJS import
  //      to it. Without that path a CommonJS `.ts` lost extensionless and
  //      tsconfig-`paths` requires, and `"module": "commonjs"` files ran as ES modules.
  //   3. No sync `registerHooks` — an inherited-NODE_OPTIONS 23.0–23.4 grandchild.
  //      `core` IS loaded here and require(esm) works, so the shim's prerequisite is
  //      present and it MUST be installed; see the call below.
  //
  // All three register the SAME hooks the compat tier uses, run in a dedicated loader
  // worker via `module.register`; that worker imports transform-core.mjs as a static
  // ESM import (not gated by the flag). `import`-side TS transpiles through those
  // loader-worker hooks on every one of the three.
  const { pathToFileURL } = require("node:url");
  // Via the shared helper so Node 26+'s DEP0205 (steering to module.registerHooks) is
  // not leaked onto the user's stderr — on every entry above nub is forced onto
  // module.register (require(esm) off, foreign-loader composition, or registerHooks
  // absent outright), so the user has no action to take. See registerLoaderWorker.
  // Entry 1 on Node 28+ has no `module.register` either; see loaderWorkerAvailable.
  // Entry 2 only: entry 1 has no `core`, and entry 3 no `registerHooks`.
  const classicRequire = forceAsyncTier && hasRegisterHooks && core !== null;
  if (classicRequire) common.installCjsRequireHooks(core, true, true, true);
  if (common.loaderWorkerAvailable()) {
    common.installAsyncTierCjsSource(classicRequire ? core : null);
    const workerOptions = common.loaderWorkerOptions() ?? {};
    if (classicRequire) workerOptions.data = { ...workerOptions.data, classicRequire: true };
    common.registerLoaderWorker(
      "./preload-async-hooks.mjs",
      pathToFileURL(__filename).href,
      workerOptions,
    );
  }

  // Entry 3 only. `module.register` is ESM-loader-only, so without this a
  // `require('./x.ts')` on 23.0–23.4 reaches Node raw and dies on the first type
  // annotation: that band has neither sync `registerHooks` (23.5) nor native type
  // stripping (unflagged at 23.6). This is the same call preload.mjs makes on the
  // same band, with the same classic-transpile argument, so a grandchild reached
  // through inherited NODE_OPTIONS behaves like the compat tier rather than losing
  // require()'d TS outright. Gated on `core` because entry 1 has none.
  if (!hasRegisterHooks && core) {
    common.installCjsRequireHooks(core, !process.features?.typescript);
  }

  // Sync, non-require(esm) polyfills still install (none of them require(esm)).
  // Clobbered-polyfill packages are CJS requires, unaffected by the flag.
  const __preloadedPolyfills = common.preloadPolyfillPackages(__require);
  installSyncPolyfills(__preloadedPolyfills);
  installLazyEsmPolyfills();

  // Temporal lazy global needs only `__require` (it loads a CJS package), and the
  // user's compile-cache re-enable is independent of require(esm).
  common.installTemporalLazyGlobal(__require);
  common.reenableUserCompileCache();

  // ── User preloads (`nub.jsonc` `preload` + folded NODE_OPTIONS entries) ──
  // Also loaded on THIS tier. The chainer is carried by nub's own preload on both
  // tiers, so skipping it here silently dropped every entry whenever the async tier
  // was selected — which an inherited `--import` triggers on the broken-compose band
  // (22.15–24.11, 25.0–25.1) via shouldAutoAsyncTierAtPreload.
  common.requireUserPreloadChain();
}

// ── Bounded-cache eviction (BOTH branches above) ────────────────────
// Main thread only; the core guards on that too. Deferred one turn so the
// dynamic import of cache-evict.mjs and maybeSweepCache's `worker_threads`
// probe stay out of the BOOTSTRAP module-load list, which test-bootstrap-modules
// snapshots at user code's first line.
//
// SCHEDULED ONLY WHEN A SWEEP IS DUE, and then ref'd. It used to be armed
// unconditionally and `.unref()`'d, so a purely SYNCHRONOUS program — the common
// `nub script.ts` — exited before the callback could run: for a user whose runs
// are all synchronous the cache was never swept at all and grew without bound.
// `sweepDue()` is one statSync with no mkdir and no worker_threads, so the
// overwhelmingly common not-due path now schedules NOTHING (strictly cheaper
// than before), and on the once-a-day run that IS due the process waits for the
// eviction it asked for. Placed after the tier branches so the async-loader tier
// sweeps too — it never did; `core` is null there only when require(esm) is off,
// which is exactly when there is no core to ask.
if (core && core.sweepDue()) {
  setImmediate(() => {
    try { core.maybeSweepCache(); } catch {}
  });
}

// ── Default-export `fetch` handler (BOTH branches above) ────────────
// Arms the deferred pass that serves an entry whose default export is a `fetch`
// handler. Tier-independent — the same call sits in preload.mjs — and a no-op
// unless `claimServeEntry` above found this process marked as a top-level file
// run. Placed after the tier branches so the shape check runs on either, and after
// the eviction block for the same reason it is: nothing here may touch the
// bootstrap module list. `true`: this `--require` preload runs before Node calls
// `Module.runMain`, so the pass can ride that call (see the triggers above
// `installServeEntry`); the `--import` entry cannot, and passes nothing.
common.installServeEntry(true);

// ── Lazy ESM-side-effect polyfills (R7) ─────────────────────────────
// The two ESM side-effect polyfills — the browser-shape Worker global
// (worker-polyfill.mjs) and Web Locks (navigator-locks.mjs) — were previously
// installed EAGERLY at preload. That drags
// ~50 builtins into bootstrap on EVERY startup: worker-polyfill.mjs imports
// node:worker_threads, which pulls internal/streams/* (readable/writable/duplex/
// transform/pipeline/…), internal/worker, internal/worker/io,
// internal/worker/messaging, vm, net, child_process, os, etc.; navigator-locks.mjs
// pulls internal/locks + internal/navigator. None of that is needed by the common
// "run a plain file, never touch Worker or navigator.locks" case, and the eager
// load is a cold-start regression that contradicts the fast-runner premise
// (test-bootstrap-modules: moduleLoadList must match Node's bootstrap set).
//
// Replace the eager install with lazy globals:
//   • `globalThis.Worker` — a non-enumerable getter that, on first access (the
//     first `new Worker(...)`), deletes itself, requires worker-polyfill.mjs (which
//     then defines the real `globalThis.Worker`), and returns it.
//   • `navigator.locks` — a non-enumerable getter that loads navigator-locks.mjs on
//     first access (only when not native — Node 24.5+ ships it).
// In a WORKER thread, the worker-side bootstrap inside worker-polyfill.mjs (self/
// postMessage/message wiring) MUST run at startup, so we load it eagerly there.
// That costs nothing for bootstrap accounting: a worker already loaded
// worker_threads to exist, and test-bootstrap-modules measures the main thread.
function installLazyEsmPolyfills() {
  // Cheap main-thread detection that does NOT pull node:worker_threads into the
  // main-thread bootstrap (requiring it eagerly is exactly the regression this lazy
  // path exists to fix). `process.moduleLoadList` alone is NOT an oracle — it says
  // only that the module is RESIDENT, which anything running earlier in the same
  // process can make true on the main thread. That false positive shipped: touching
  // the lazy `MessageEvent` global in installSyncPolyfills loaded worker_threads, so
  // the main thread took the worker branch below and eagerly loaded the very ESM
  // polyfills this code defers. So use residency only as a GATE, then ask the
  // authoritative `isMainThread` — free precisely because we only ask once the
  // module is already loaded, and unpoisonable because a worker's bootstrap always
  // loads worker_threads before any preload runs.
  const workerThreadsResident = process.moduleLoadList.some(
    (m) => m === "NativeModule worker_threads",
  );
  const inWorkerThread =
    workerThreadsResident &&
    !(process.getBuiltinModule
      ? process.getBuiltinModule("node:worker_threads")
      : __require("node:worker_threads")
    ).isMainThread;

  const loadEsmSideEffect = (specifier) => {
    try {
      __require(specifier);
    } catch (err) {
      if (err && err.code === "ERR_REQUIRE_ESM") {
        // require(esm) disabled — load via dynamic import (not flag-gated). Async,
        // but side-effect-only; the Worker/locks polyfills are needed lazily, and
        // for a worker thread the worker-side wiring lands a tick later, which is
        // still before any user message round-trip can complete.
        import(specifier).catch(() => {});
      } else {
        throw err;
      }
    }
  };

  // navigator backfill, ordered BEFORE the navigator.locks installs below so locks
  // always has a host. The fast tier floor is 22.15 (navigator is always native, >= 21),
  // so installNavigatorShim() version-checks and returns WITHOUT reading globalThis
  // .navigator — never triggering the 24.5+ lazy-navigator realization. It does real
  // work only if this preload is ever reached on Node < 21; on the fast floor it is a
  // cheap no-op, wired for symmetry with the compat tier. See navigator-shim.mjs.
  try {
    __require("./navigator-shim.mjs").installNavigatorShim();
  } catch (err) {
    // require(esm) disabled (--no-experimental-require-module): navigator is native at
    // the fast floor, so skipping the no-op shim is harmless. Any OTHER error is a real
    // fault in the module — surface it rather than swallow it.
    if (!err || err.code !== "ERR_REQUIRE_ESM") throw err;
  }

  if (inWorkerThread) {
    // Worker-side scope bootstrap must be present synchronously where possible.
    loadEsmSideEffect("./worker-polyfill.mjs");
    if (typeof globalThis.navigator?.locks === "undefined") {
      loadEsmSideEffect("./navigator-locks.mjs");
    }
    return;
  }

  // Main thread: install blob: worker support EAGERLY. It only wraps
  // URL.createObjectURL + subclasses Blob (touches no node:worker_threads, so it's
  // cold-start-cheap) and MUST be live before user code calls createObjectURL —
  // which happens before the first `new Worker`, so it cannot wait for the lazy
  // Worker load below. See runtime/worker-blob-url.cjs.
  try {
    // Native Web Workers read Blob contents themselves; capture only for our shim.
    if (typeof globalThis.Worker === "undefined") {
      __require("./worker-blob-url.cjs").installBlobUrlSupport();
    }
  } catch {
    // blob: worker support is best-effort; never block startup on it.
  }

  // Laziness below depends on being able to load an ES module SYNCHRONOUSLY on
  // first access — a getter cannot await. Under `--no-experimental-require-module`
  // loadEsmSideEffect can only fall back to a dynamic `import()`, which resolves a
  // tick too late: the getter would hand user code `undefined` instead of the
  // constructor. Load eagerly there and accept the startup cost; the user opted out
  // of require(esm), which is the mechanism the lazy path is built on.
  if (requireEsmDisabled) {
    loadEsmSideEffect("./worker-polyfill.mjs");
    if (typeof globalThis.navigator?.locks === "undefined") {
      loadEsmSideEffect("./navigator-locks.mjs");
    }
    return;
  }

  // Main thread: lazy Worker global. Defined NON-ENUMERABLE so it stays invisible
  // to `Object.keys(globalThis)` / for-in — the additive contract — matching how
  // worker-polyfill.mjs defines the real one.
  if (typeof globalThis.Worker === "undefined") {
    let installing = false;
    Object.defineProperty(globalThis, "Worker", {
      configurable: true,
      enumerable: false,
      get() {
        if (installing) return undefined;
        installing = true;
        // Drop this lazy accessor so worker-polyfill.mjs's own
        // `if (typeof globalThis.Worker === "undefined")` guard fires and defines
        // the real Worker.
        delete globalThis.Worker;
        loadEsmSideEffect("./worker-polyfill.mjs");
        return globalThis.Worker;
      },
      set(value) {
        // A user assigning their own Worker wins — replace the lazy accessor.
        Object.defineProperty(globalThis, "Worker", {
          value,
          configurable: true,
          enumerable: false,
          writable: true,
        });
      },
    });
  }

  // Main thread: lazy navigator.locks (native on Node 24.5+, absent on the 22.x
  // floor). VERSION-GATE so we never even READ `globalThis.navigator` where locks
  // is native: on Node 24.5+ the native `navigator` global is a lazy getter that,
  // on first access, eagerly realizes internal/navigator + internal/locks AND the
  // whole stream/worker-io transitive set (~30 builtins) — touching it at preload
  // would be exactly the cold-start regression test-bootstrap-modules guards
  // against, for zero benefit (locks is already there). Below 24.5 navigator is
  // present but lacks `locks`, and accessing it is cheap (one internal module), so
  // installing the lazy polyfill there is fine.
  const [navMaj, navMin] = process.versions.node.split(".").map((n) => parseInt(n, 10));
  const locksNative = navMaj > 24 || (navMaj === 24 && navMin >= 5);
  if (locksNative) return;

  const nav = globalThis.navigator;
  if (nav && typeof nav.locks === "undefined") {
    let installing = false;
    Object.defineProperty(nav, "locks", {
      configurable: true,
      enumerable: true,
      get() {
        if (installing) return undefined;
        installing = true;
        delete nav.locks;
        loadEsmSideEffect("./navigator-locks.mjs");
        return nav.locks;
      },
      set(value) {
        Object.defineProperty(nav, "locks", {
          value,
          configurable: true,
          enumerable: true,
          writable: true,
        });
      },
    });
  }
}
