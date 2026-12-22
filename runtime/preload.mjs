// Nub compat-tier preload — Node 18.19–22.14 and 23.0–23.4, injected via
// `--import` (ESM).
//
// The FAST tier (Node 22.15+, minus 23.0–23.4) is loaded separately, as a
// `--require` CommonJS preload (runtime/preload.cjs), so Node keeps its synchronous
// `Module.runMain` CJS entry path (top-level `executionAsyncId()===1`, sync exception origin,
// `require.main.id` `'.'`, `module.parent` `null`). The mere presence of an
// `--import` ESM preload forces eager ESM-loader init that routes even a CJS entry
// through the async ESM module-job (R1) — so the fast tier must NOT use `--import`.
//
// THIS file stays the compat path: on 18.19–22.14 and on 23.0–23.4 (the 23.x line
// got `module.registerHooks` only at 23.5.0), the sync hook API does not exist and
// `require(esm)` is unreliable, so hooks run async in a dedicated loader
// worker via `module.register`. That async machinery is why the compat tier keeps
// `--import` — its top-level `await` is accepted here (an `--import` ESM module may
// be async), and the compat tier has no equivalent sync surface. (Module-format
// + decorator detection no longer needs a preloaded JS parser: it is a synchronous
// native addon call, so there is nothing to `await`-warm-up before hooks run.)
//
// Resolution + transpile primitives come from runtime/transform-core.mjs; the
// non-tier-specific wiring (watch IPC, the CJS require() shim, clobbered-polyfill
// preloading, the Temporal lazy global) is shared verbatim with the fast tier via
// runtime/preload-common.cjs, so the two tiers can never drift.

// MUST be first: restores NODE_COMPILE_CACHE into process.env (R8) before
// transform-core.mjs's body evaluates, since transform-core reads it as the
// transpile-cache disable signal. ESM imports evaluate in source order, so this
// side-effecting import has to precede the transform-core import. See
// compile-cache-restore.mjs.
import "./compile-cache-restore.mjs";
// Floor bootstrap (Node < 22.3/20.16/18.20.4): threads node:module's createRequire
// into transform-core (and, below, worker-polyfill) via MODULE-SCOPE SETTERS — never
// globalThis (brand boundary) — so those fast-tier `require(esm)` modules can fetch
// node: builtins on the floor, where process.getBuiltinModule is absent. floor-builtin
// holds the lone static node:module import and calls transform-core's setter during
// ITS evaluation; importing it FIRST (ESM evaluates imports in source order) means
// that setter has fired before transform-core's hooks are used. No-op on Node with
// getBuiltinModule. See floor-builtin.mjs for why this is leak-safe. We capture its
// re-exported `createRequire` (the floor's, off any user chain) to thread into
// worker-polyfill below — that module is loaded later (dynamic import) so its setter
// can't be called from floor-builtin's own evaluation.
import { createRequire as floorCreateRequire } from "./floor-builtin.mjs";
import module from "node:module";
import { createRequire } from "node:module";
import * as core from "./transform-core.mjs";

const __require = createRequire(import.meta.url);
const common = __require("./preload-common.cjs");
const { installSyncPolyfills } = __require("./polyfills.cjs");

// Publish process.versions.nub (self-identification marker) before user code runs.
// Tier-independent — same call in the fast entry (preload.cjs).
common.installVersionMarker();
common.installThreadpoolPolicy();
// Consume the launcher's fetch-handler marker BEFORE any user code — the configured
// preload chain below included — and note which entry it names, so the loader
// worker registered below can announce that entry's load. Arming the pass itself
// waits for the end of this file (`installServeEntry`).
common.claimServeEntry();

// ── Tier detection ──────────────────────────────────────────────────
// This `.mjs` preload should only ever be `--import`ed for the compat tier (the
// Rust spawn path chooses `--require preload.cjs` for the fast tier). But guard
// anyway: if someone `--import`s it directly on an unsupported Node, emit a clear
// message and skip hook registration rather than throw (throwing breaks
// user-invoked --import flows).
//
// The fast-tier test is the CAPABILITY, not a version band. `module.registerHooks`
// shipped on the 23.x line at 23.5.0 and only later on 22.x at 22.15.0, so the old
// `major > 22 || (major === 22 && minor >= 15)` band claimed the API on 23.0–23.4,
// where it does not exist — the same off-by-one-line defect that crashed the Rust
// spawn path's tier choice. A `typeof` probe cannot drift from Node's release
// history the way a hand-maintained band can. The compat test is a probe for the
// same reason: `module.register` arrived in 20.6.0 and was backported to 18.19.0,
// so 19.x and 20.0–20.5 sort above the 18.19 floor without the API.
const __isCompatTier = typeof module.register === "function";
const __isFastTier = typeof module.registerHooks === "function";

// Native TypeScript support (`process.features.typescript`). Where absent (the
// whole compat tier ≤ 22.17), Node can't load a required `.ts` on its own, so the
// classic require.extensions transpile shim is installed; where present it's
// skipped so Node's native require() of `.ts` isn't shadowed.
const __hasNativeTs = !!process.features?.typescript;

// Watch reporting + the Temporal lazy global are tier-independent.
common.installWatchReporting(core);

if (__isFastTier) {
  // Defensive only — the Rust path uses preload.cjs for the fast tier. If reached,
  // the sync registerHooks API is available; register synchronously to stay correct.
  // Match preload.cjs: NO classic require.extensions shim on the fast tier — the
  // sync registerHooks load hook + native require(esm) cover require()'d `.ts`
  // (incl. ES modules); the classic shim would shadow require(esm) and throw a
  // bogus ERR_REQUIRE_ESM on 22.15–22.17.
  const { resolve, load } = common.makeHooks(core, process.env.WATCH_REPORT_DEPENDENCIES === "1");
  module.registerHooks({ resolve, load });
  common.installCjsRequireHooks(core, false);
} else if (__isCompatTier) {
  // Compat path: ESM `import` hooks run in a dedicated loader worker thread. That
  // worker resolves PnP deps via pnpapi.resolveRequest itself (preload-async-
  // hooks.mjs), so no Yarn `.pnp.loader.mjs` registration is needed here either.
  // Via the shared helper so any DEP0205 from nub's own register() call (Node 26+,
  // if this compat path is ever reached there) is not leaked onto the user's stderr.
  // On the compat tier proper (18.19–22.14, and 23.0–23.4) registerHooks doesn't
  // exist, so the loader-worker is the only hook surface; the user has no action
  // to take.
  const classicTranspile = !__hasNativeTs || process.features?.require_module !== true;
  const workerOptions = common.loaderWorkerOptions();
  // Beside the classic `require()` below, an import of a file compiled to CommonJS
  // gets the facade that hands it to that `require()` (transform-core
  // `setCommonJsFacade`).
  common.registerLoaderWorker("./preload-async-hooks.mjs", import.meta.url, {
    ...workerOptions,
    data: { ...workerOptions?.data, commonJsFacade: classicTranspile },
  });
  // (The main-thread require() shim's module-format + decorator detection is a
  // synchronous native addon call now — no parser warm-up; the old
  // `await core.ensureParser()` for the ESM-only oxc-parser is gone.)
  // module.register() is ESM-loader-only; augment CommonJS require() on the main
  // thread too. The compat tier has no sync registerHooks, so require()'d `.ts`
  // MUST be transpiled by the classic require.extensions shim — hence it installs
  // unless Node strips types itself and can require(esm), the one thing the shim
  // would take away (below). KNOWN LIMITATION: on the require(esm)-capable slice of the
  // compat tier (22.12–22.14) an explicit `require('./esm-module.ts')` still
  // surfaces ERR_REQUIRE_ESM, because the classic shim shadows native require(esm)
  // and can't delegate to it from inside `_compile`. ESM `.ts` ENTRIES and `import`
  // of ESM `.ts` both work (they ride the ESM loader); only require()-of-ESM-`.ts`
  // is affected — an uncommon pattern. Below 22.12 the error is fully correct
  // (no require(esm) at all). Fast tier (22.15+) has none of this — see preload.cjs.
  common.installCjsRequireHooks(core, classicTranspile);
  if (classicTranspile) common.installCommonJsLoader(core);
} else {
  process.stderr.write(
    `Nub requires Node 18.19+ on the 18.x line, or 20.6 or newer, for runtime augmentation; got ${process.versions.node}. Preload is inactive.\n`,
  );
}

// ── Clobbered-polyfill preloading + polyfills ───────────────────────
// Require the clobbered polyfill packages before the resolve hook would intercept
// them, then install the sync globals (shared with the fast tier) and the two ESM
// side-effect modules. On the compat tier `require(esm)` of the worker/navigator
// modules is unreliable, so they load via dynamic `import()` here.
const __preloadedPolyfills = common.preloadPolyfillPackages(__require);
installSyncPolyfills(__preloadedPolyfills);
// navigator backfill (Node < 21: the `navigator` global is wholly absent). MUST run
// BEFORE navigator-locks so Web Locks has a host on the 18.19–20.x floor. On Node >= 21
// it is a no-op (navigator is native). Thread the floor's createRequire so the shim can
// fetch node:os where process.getBuiltinModule is absent (the narrow floor). See
// navigator-shim.mjs.
const __navShim = await import("./navigator-shim.mjs");
__navShim.setBootstrapCreateRequire(floorCreateRequire);
__navShim.installNavigatorShim();
if (typeof globalThis.navigator?.locks === "undefined") {
  await import("./navigator-locks.mjs");
}
// worker-polyfill fetches its node: builtins via process.getBuiltinModule; on the
// floor (where that's absent) it needs the threaded createRequire BEFORE its install
// runs. The module no longer auto-installs on the floor, so thread the value in and
// install explicitly. On the fast/modern-compat tier the module already auto-installed
// at eval (getBuiltinModule present) and installWorkerPolyfill() is an idempotent
// no-op (its globalThis.Worker / worker-scope guards already fired). See
// floor-builtin.mjs + worker-polyfill.mjs for the brand-safe (globalThis-free)
// threading contract; this same path re-runs per worker realm (preload re-runs via
// NODE_OPTIONS), so each user worker thread gets the value threaded too.
const __workerPolyfill = await import("./worker-polyfill.mjs");
__workerPolyfill.setBootstrapCreateRequire(floorCreateRequire);
__workerPolyfill.installWorkerPolyfill();

// ── Temporal: lazy global (A37) ─────────────────────────────────────
common.installTemporalLazyGlobal(__require);

// ── Compile-cache: re-enable for the USER's modules (R8) ────────────
// spawn.rs strips NODE_COMPILE_CACHE for every augmented spawn (both tiers), so
// nub's preload chain is never cached into the user's dir. Re-point the cache at
// the user's original dir (via the PID-keyed sentinel), or at Nub's default from
// the ownership marker, so their own modules still cache. `module.enableCompileCache`
// only exists on Node 22.8+, so on most of the compat tier (< 22.8) this is a safe
// no-op and those runs go uncached. See reenableUserCompileCache for the full
// rationale.
common.reenableUserCompileCache();

// ── Bounded-cache eviction ──────────────────────────────────────────
// This tier never swept at all, so a user pinned below Node 22.15 grew both the
// transpile cache and nub's own V8 compile-cache dir forever. Same shape as the
// fast tier (preload.cjs): probe cheaply, and schedule the deferred sweep only
// on the once-a-day run where one is actually due. Main thread only — the core
// guards on that itself.
if (core.sweepDue()) {
  setImmediate(() => {
    try { core.maybeSweepCache(); } catch {}
  });
}

// ── User preloads (`nub.jsonc` `preload`) ───────────────────────────
// LAST, so the user's entries observe a fully-augmented realm — hooks installed,
// polyfills in place. Awaited, so a top-level `await` inside an entry settles before
// the program starts; `require()` could not offer that (ERR_REQUIRE_ASYNC_MODULE).
// A no-op unless the spawn path put the chainer on nub's own preload rather than its
// own `--import`. See importUserPreloadChain.
await common.importUserPreloadChain();

// ── Default-export `fetch` handler ──────────────────────────────────
// Arms the deferred pass that serves an entry whose default export is a `fetch`
// handler. Tier-independent — the same call sits in preload.cjs.
//
// LAST, AFTER the awaited preload chain above, and that order is load-bearing. The
// pass arms a `setImmediate`, and the chainer's own `await import()` per entry yields
// to the event loop — so arming before it put the check phase BETWEEN two of the
// user's preload entries, where the pass imported the entry and ran it ahead of them.
// Arming here means every preload nub carries has already run. (A preload on its own
// `--import` token can still follow; `claimServeEntry` detected that case up front,
// and the pass then waits for the loader worker to announce the entry's load.)
common.installServeEntry();
//# sourceURL=nub-runtime/preload.mjs
