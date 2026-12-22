// Nub's async `module.register` hooks, as a factory over the transform core. Two
// places run them. The compat tier (Node 18.19–22.14, and a forced-async run) loads
// them through `preload-async-hooks.mjs` into the loader worker. On 22.15 and later,
// the `--require` preloads (`preload.cjs`, `loader-register.cjs`) put them first in
// the chain of the hook thread a user's `module.register` starts
// (`registerFirstInHookThread`): from Node 24.12 and 25.2 that thread loads a hook
// module and its imports past any `registerHooks` hooks, and before then sync hooks
// there find no default step to call. This file is CommonJS because `require()` there
// can't load an ES module with relative imports before those releases: it asks the
// same missing synchronous step.
//
// There is NO logic of its own here: resolution + transpilation come verbatim from
// runtime/transform-core.mjs, the single source of truth shared with the fast path.
// The only difference is the async function signatures Node's loader-worker protocol
// requires (it awaits the returned values, so returning the core's synchronous
// results is fine). The worker injects no watch hooks (watch IPC is main-thread
// only), so the core's dependency reporters stay no-ops here.
const { isBuiltin } = require("node:module");
const { existsSync, readFileSync } = require("node:fs");
const { join, dirname } = require("node:path");
const { fileURLToPath } = require("node:url");
const { pnpResolveEsm } = require("./pnp-util.cjs");
const { resolveUtilRateFacade } = require("./util/rate.cjs");

function makeAsyncHooks(core) {
  const {
    TRANSPILE_EXTS, PLAIN_JS_EXTS, CLOBBER_MAP, dataExtsFor,
    extname, isFileUrl, resolveSpec, nextResolveContext, resolveRedirectAsync, outDirSourceURL, loadTranspile, maybeTranspilePlainJs, loadData, loadTextImport, isDependency,
    noteRuntimeV8FlagSource, outerHookOwnsFormat, explainMappedExtension, loaderFlagPresent, getPackageType, moduleFormatFor,
  } = core;

  // Yarn PnP handle for this loader worker. The worker runs in its own thread where
  // `.pnp.cjs` was never --require'd, so neither the `pnpapi` builtin nor
  // `module.findPnpApi` is installed here (the main-thread preload uses findPnpApi; it
  // can't reach across to this realm). So bootstrap PnP for this thread directly: walk
  // up from cwd to the `.pnp.cjs` Rust located and require it by absolute path — that
  // returns the pnpapi object. nub then resolves PnP specifiers via
  // `pnpapi.resolveRequest` (its public, conditions-free resolver), mirroring the main
  // thread, so there is no need to register Yarn's `.pnp.loader.mjs` (which deadlocks
  // against the fast tier's `module.registerHooks`). `null` when not a PnP run.
  const __pnp = (() => {
    if (!process.versions.pnp) return null;
    const req = require;
    try {
      let dir = process.cwd();
      for (;;) {
        const candidate = join(dir, ".pnp.cjs");
        if (existsSync(candidate)) return req(candidate);
        const parent = dirname(dir);
        if (parent === dir) return null;
        dir = parent;
      }
    } catch { return null; }
  })();

  // Node calls this once per worker when the main thread invokes
  // `module.register(url, parentURL, { data })`, and register() blocks until it
  // resolves — so anything done here lands before the first resolve/load fires.
  // The STANDALONE LOADER (loader-entry.mjs / loader-register.cjs) sends
  // `{ standaloneLoader: true }`: this worker imports its OWN transform-core
  // instance (a separate module registry from the main thread), so the entry's
  // main-thread CLOBBER_MAP.clear() cannot reach the map THIS realm's resolveSpec
  // reads — without the clear here, `import "@js-temporal/polyfill"` on the
  // compat tier resolved to a synthetic re-export of a global the loader never
  // installs, silently binding `undefined` (verified on Node 20.19). The nub CLI
  // registers this worker with no data, keeping its clobbers intact — except for the
  // fetch-handler case below, which carries no clobber flag.
  //
  // `{ entryLoad: { port, urls } }` is the main thread waiting to learn that Node has
  // started loading the program entry, and in what format (preload-common.cjs
  // `noteEntryLoad`): its fetch-handler pass may not `import()` the entry while a
  // preload could still be pending, nor `import()` a CommonJS entry at all, and this
  // worker is the only place that tier can see the entry go by. Sent in every process
  // marked to serve. With `onResolve`, also told when Node's own resolve of the entry
  // comes back (see `resolve`): a hook that answers the entry's load itself, or a
  // preload that imported the entry first, leaves no load of it to see.
  let entryLoad = null;
  // `{ serveImport: { parentURL, url } }`: the fetch-handler pass's own import of the
  // entry, which gets the URL Node loads the entry under rather than a fresh resolve
  // (preload-common.cjs `isServeEntryImport`). `loadUrl` is the one announced below.
  let serveImport = null;
  let utilRateShimsEnabled = true;

  // An unbuilt workspace package's source maps only while the user has no async hook of
  // their own: no `--loader`, and no `module.register` call, which the main thread
  // reports through `userAsyncHooks` (preload-common.cjs).
  let userAsyncHooks = null;
  const userLoader = loaderFlagPresent();
  const AtomicsLoad = Atomics.load;

  // Whether the main thread's `require()` is Node's CommonJS loader with Nub's classic
  // hooks, which compiles `"module": "commonjs"` TypeScript (preload.cjs and the
  // standalone loader, beside a foreign loader on the broken-compose band). See the
  // transpile branch of loadInner.
  let classicRequire = false;

  // Whether the main thread has Nub's classic `require()` and the loader a facade calls
  // where Node lacks `commonjs-sync` (below 22.15). See the transpile branch of loadInner.
  let commonJsFacade = false;

  async function initialize(data) {
    if (data && data.classicRequire) {
      classicRequire = true;
      core.setCommonJsEmit(true);
    }
    if (data && data.commonJsFacade) {
      commonJsFacade = true;
      core.setCommonJsFacade(true);
    }
    if (data && data.standaloneLoader) CLOBBER_MAP.clear();
    if (data && data.standaloneLoader) utilRateShimsEnabled = false;
    if (data && data.serveImport) serveImport = { ...data.serveImport, loadUrl: null };
    if (data && data.userAsyncHooks) userAsyncHooks = data.userAsyncHooks;
    if (data && data.entryLoad) {
      entryLoad = {
        port: data.entryLoad.port,
        urls: new Set(data.entryLoad.urls),
        onResolve: data.entryLoad.onResolve === true,
        mainResolved: false,
        // The entry's URLs loaded before Node resolved it as its main.
        loaded: new Set(),
      };
      // Its liveness is the main thread's concern; the worker must not stay up for it.
      entryLoad.port.unref();
    }
  }

  // The tracked URLs carry no query or fragment; a foreign resolve hook ahead of this
  // one may have added either to the entry's (preload-common.cjs `entryUrls`).
  function withoutQuery(url) {
    const cut = url.search(/[?#]/);
    return cut < 0 ? url : url.slice(0, cut);
  }

  // ── Resolve hook ────────────────────────────────────────────────────
  async function resolve(specifier, context, nextResolve) {
    // Node resolves its main entry with no parent and nothing else that way, so only
    // a load after this can be the entry's own — not a preload's import of the same
    // file under another query (preload-common.cjs `noteEntryResolve`).
    const main =
      entryLoad !== null &&
      !entryLoad.mainResolved &&
      context.parentURL === undefined &&
      entryLoad.urls.has(withoutQuery(String(specifier)));
    if (!main) return resolveInner(specifier, context, nextResolve);
    entryLoad.mainResolved = true;
    const { port, onResolve, loaded } = entryLoad;
    const result = await resolveInner(specifier, context, nextResolve);
    const url = result?.url;
    // Node makes the entry's job only once this answer reaches it, and the main
    // thread's `import()` of the entry can still get there first (measured on 22.13).
    // So the main thread imports from here only an entry loaded already, whose job
    // Node reuses, or an ES module, whose job's maker these Nodes show nothing of
    // (`import.meta.main` arrived in 22.18 and 24.2). A CommonJS entry it waits for
    // Node to run. The rest is left to the load below, which says what format the
    // entry loaded in, unless a hook registered after Nub's may answer that load
    // itself. Then the format Nub would load it in stands in, and an entry whose
    // format Nub can't tell, a `.coffee` file a hook compiles say, is reported
    // without one and imported, as it was before Nub waited for Node's job.
    if (onResolve && typeof url === "string") {
      const cached = loaded.has(url);
      const above = userHooksAbove();
      let format = result.format ?? undefined;
      if (!cached && format !== "module") format = above ? loadFormat(url, format) : undefined;
      if (cached || format !== undefined || above) {
        if (serveImport !== null && serveImport.loadUrl === null) serveImport.loadUrl = url;
        setImmediate(() => port.postMessage({ resolved: url, format, cached }));
      }
    }
    return result;
  }

  function userHooksAbove() {
    return userAsyncHooks !== null && AtomicsLoad(userAsyncHooks, 0) !== 0;
  }

  // The format `load` would give `url`, read and parsed only for the one entry that
  // needs it: Node's resolve leaves an ambiguous file (`.ts`, or `.js` with no
  // `"type"` where Node detects syntax) for the load to decide.
  function loadFormat(url, format) {
    const ext = extname(url);
    if (!isFileUrl(url) || isDependency(url) || !(TRANSPILE_EXTS.has(ext) || PLAIN_JS_EXTS.has(ext))) return format;
    try {
      const file = fileURLToPath(url);
      const pkgType = ext === ".mts" || ext === ".cts" ? undefined : getPackageType(dirname(file));
      return moduleFormatFor(ext, pkgType, file, readFileSync(file, "utf8"));
    } catch {
      return format;
    }
  }

  async function resolveInner(specifier, context, nextResolve) {
    if (
      serveImport !== null &&
      context.parentURL === serveImport.parentURL &&
      (specifier === serveImport.url || specifier === serveImport.loadUrl)
    ) {
      return { url: specifier, shortCircuit: true };
    }
    const utilFacade = resolveUtilRateFacade(specifier, context, utilRateShimsEnabled);
    if (utilFacade) return utilFacade;
    const r = resolveSpec(specifier, context.parentURL);
    if (r && !r.redirect) return r;
    const nextContext = nextResolveContext(context);
    // Yarn PnP: resolve deps through PnP's own resolver — identical to the fast tier,
    // via the shared helper (resolveRequest with the import conditions + format
    // detection), so dual packages resolve to their `import` build.
    if (__pnp && !r && !isBuiltin(specifier) && !specifier.startsWith("node:")) {
      try {
        const res = pnpResolveEsm(__pnp, specifier, nextContext);
        if (res) return res;
      } catch { /* fall through to Node's resolver */ }
    }
    try {
      if (r) {
        const hit = await resolveRedirectAsync(r.redirect, nextContext, nextResolve);
        if (hit) return hit;
      }
      return await nextResolve(specifier, nextContext);
    } catch (err) {
      if (userLoader || (userAsyncHooks !== null && AtomicsLoad(userAsyncHooks, 0) !== 0)) throw err;
      const parent = context.parentURL;
      const parentPath = typeof parent === "string" && parent.startsWith("file:") ? fileURLToPath(parent) : "";
      const url = outDirSourceURL(err, specifier, parentPath, parent === undefined);
      if (!url) throw err;
      try { return await nextResolve(url, nextContext); } catch { throw err; }
    }
  }

  // ── Load hook ───────────────────────────────────────────────────────
  // Every result passes through the runtime-V8-flag scan before Node compiles it —
  // see transform-core `noteRuntimeV8FlagSource`. Awaited here because the
  // `nextLoad` branch of loadInner hands back a promise on this tier.
  async function load(url, context, nextLoad) {
    let announce = null;
    if (entryLoad !== null && entryLoad.urls.has(withoutQuery(url))) {
      if (entryLoad.mainResolved) {
        announce = entryLoad.port;
        entryLoad = null;
        if (serveImport !== null) serveImport.loadUrl = url;
      } else {
        entryLoad.loaded.add(url);
      }
    }
    const result = noteRuntimeV8FlagSource(await loadInner(url, context, nextLoad));
    if (announce !== null) announce.postMessage({ loaded: url, format: result?.format });
    return result;
  }

  async function loadInner(url, context, nextLoad) {
    // Import Text (attribute-keyed): honor `with { type: "text" }` on ANY extension,
    // checked BEFORE extension dispatch so `import s from "./c.yaml" with {type:"text"}`
    // returns the raw text, not parsed YAML. shortCircuits, so Node never runs its own
    // unknown-'text'-attribute validation. (Node 18.20+ parses the `with` syntax; the
    // 18.19.x floor cannot parse it at all — see the import-text thread.) Unlike the
    // fast-tier hook (preload-common.cjs) this ALWAYS polyfills, with no native
    // fall-through gate: native import-text is Node 26.5+, but the compat tier tops out
    // at Node 22.14, so a native-capable Node never reaches this loader worker.
    // `isFileUrl` because this branch precedes extension dispatch and so is not covered
    // by `extname`'s scheme gate; the polyfill reads the bytes off disk. Mirrors the
    // fast-tier hook.
    if (context?.importAttributes?.type === "text" && isFileUrl(url)) return loadTextImport(url);
    const ext = extname(url);
    // A user loader above nub's assigned this TypeScript file a bare module format
    // and will transform it itself from the raw source (tsx's pattern; see
    // `outerHookOwnsFormat`). This tier has no registration counter like the fast
    // tier's and needs none: nothing but such a hook produces the bare form here.
    if (outerHookOwnsFormat(context?.format, ext) && !isDependency(url)) return nextLoad(url, context);
    // node_modules deps are NEVER transpiled (the byte-parity boundary): a dependency's
    // `.ts` falls through to Node, and its error. Mirrors the fast-tier sync hook's
    // `!isDependency` gate.
    if (TRANSPILE_EXTS.has(ext) && !isDependency(url)) {
      // Module-format + decorator detection inside loadTranspile is a synchronous
      // native call (nub's addon), available on every supported Node — no parser
      // warm-up needed (the old `await ensureParser()` for the ESM-only oxc-parser
      // is gone with the package).
      const result = loadTranspile(url, ext, undefined, context?.[core.MAIN_THREAD_LOAD]?.commonJsEmit);
      if (result?.format !== "commonjs") return result;
      // Below 22.15 the facade is the one way into the main thread's CommonJS loader.
      // A user's hook above this one would see the facade in place of the CommonJS it
      // may rewrite, so beside one the source goes to Node's wrapper as before.
      if (commonJsFacade) return userLoader || userHooksAbove() ? result : core.forImport(url, result);
      if (!classicRequire) return result;
      // A CommonJS file runs in Node's CommonJS loader, never from source in the ES
      // module loader, whose `require()` sends every load back through this worker with
      // an import's context, and on 22 releases before 22.23 throws once it has run an
      // ES module. One compiled from `import`s gets the facade that loads it there, and
      // any other goes back as `commonjs-sync`, which Node loads there itself. Its source
      // is only read for export names, but it is never missing: a sync load hook
      // registered before Nub's sits on this answer, and on a strict release a missing
      // source throws inside that hook's `next()`.
      const facade = core.forImport(url, result);
      return facade !== result ? facade : { ...result, format: "commonjs-sync", shortCircuit: true };
    }
    // Project-source plain JS: transpile ONLY when it carries transformable syntax. A
    // no-op plain-JS file returns null and falls through to `nextLoad` — Node's own
    // loader handles it byte-identically, preserving every native CJS/ESM behavior.
    // node_modules excluded (the byte-parity boundary).
    if (PLAIN_JS_EXTS.has(ext) && !isDependency(url)) {
      const r = maybeTranspilePlainJs(url, ext);
      if (r) return r;
    }
    // Data-format imports. dataExtsFor pins node_modules to nub's BUILT-IN loaders, so
    // the project's `loader` config can't redefine how a dependency's imports load.
    if (ext in dataExtsFor(url)) return loadData(url, ext);
    try {
      return await nextLoad(url, context);
    } catch (err) {
      explainMappedExtension(err, url);
      throw err;
    }
  }

  return { initialize, resolve, load };
}

module.exports = { makeAsyncHooks };
//# sourceURL=nub-runtime/async-hooks.cjs
