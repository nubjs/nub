"use strict";
// The standalone loader's arming logic, given the transform core to arm with. The ES
// module entry (loader-entry.mjs) hands it the core it imports; `--require` without
// require(esm) (loader-register.cjs) hands it the core loaded as CommonJS. CommonJS
// itself, so that second route needs no require(esm).
const module_ = require("node:module");
const { fileURLToPath, pathToFileURL } = require("node:url");
const { dirname, isAbsolute, join, resolve: resolvePath, sep } = require("node:path");
const common = require("./preload-common.cjs");
const { LOADER_OPTIONS, optionEnabled, optionValues, startupArgs } = require("./node-options.cjs");

// One arming record per realm: the main thread and each user worker thread load this
// module separately via inherited execArgv. `esmMode` records which hook surface the
// ESM side took, because the CJS side's classic-transpile decision depends on it.
const armed = { esm: false, cjs: false, esmMode: null };

const OWN_DIR = __dirname + sep;

// The loader package's own published name, for recognizing our own `--import`
// token in the foreign-loader scan. In the published package this file sits next
// to package.json; in the dev tree (runtime/) there is none, and path-prefix
// matching covers that case.
const OWN_PKG_NAME = (() => {
  try {
    const name = JSON.parse(require("node:fs").readFileSync(join(__dirname, "package.json"), "utf8")).name;
    return typeof name === "string" && name.length > 0 ? name : null;
  } catch {
    return null;
  }
})();

// nub's own preload chainer rides `--import` too; same marker preload-common uses.
const NUB_CHAIN_MARKER = /[\\/]\.nub[\\/]preload-chain\.(?!runtime-)/;

// Is this `--import`/`--loader` value one of OUR OWN entrypoints (or nub's
// chainer), as opposed to a genuinely foreign async loader (tsx, ts-node, an OTel
// attach)? The distinction preload-common's own scan does not need to make — the
// CLI's fast tier is delivered by `--require`, so for it ANY `--import` is
// foreign — but the standalone loader IS an `--import`, so a value-blind scan
// would classify the loader itself as foreign and force the async tier on every
// run in the broken-compose band.
function isOwnLoaderToken(value) {
  if (!value) return false;
  if (NUB_CHAIN_MARKER.test(value)) return true;
  if (OWN_PKG_NAME && (value === OWN_PKG_NAME || value.startsWith(`${OWN_PKG_NAME}/`))) {
    return true;
  }
  try {
    const p = value.startsWith("file:") ? fileURLToPath(value) : value;
    if (isAbsolute(p) && (resolvePath(p) + sep).startsWith(OWN_DIR)) return true;
    // A relative dev-tree form (`--import ./runtime/loader-register.mjs`)
    // resolves from the CWD, matching how Node resolved it.
    if (p.startsWith(".") && (resolvePath(process.cwd(), p) + sep).startsWith(OWN_DIR)) {
      return true;
    }
  } catch {
    // Unparseable value — treat as foreign; over-selection of the async tier is
    // safe (it is always correct, just slower to start).
  }
  return false;
}

const LOADER_OR_REQUIRE_OPTIONS = new Set([...LOADER_OPTIONS, "--require", "-r"]);

// A foreign async ESM loader riding THIS process's startup flags, via either
// delivery channel (execArgv or NODE_OPTIONS). Same two-channel scan as
// preload-common's computeForeignAsyncLoaderFlagPresent, but value-aware so our
// own token is excluded.
function foreignAsyncLoaderPresent(includeRequire = false) {
  const names = includeRequire ? LOADER_OR_REQUIRE_OPTIONS : LOADER_OPTIONS;
  return optionValues(startupArgs(), names).some((t) => t && !isOwnLoaderToken(t));
}

// A tsconfig that cannot be read in full stops the run it governs, as it does under
// the `nub` CLI (`TsconfigGate`, whose rule this is): carrying on would transpile and
// resolve under options its author never wrote. That is the file entry's config, or
// the working directory's for a test runner given no file. A run that starts no project
// file has none, so `npm ci` under `NODE_OPTIONS=--import=<pkg>` is not stopped over an
// `extends` target it is about to install; a project file loaded under that config
// later still gets it named on stderr. A config path a parent `nub` already settled
// (`__NUB_TSCONFIG_REPORTED`, the lifecycle path that lets a script generate its
// `extends` target) is not this process's call. Main thread only: a worker inherits
// the preload after the main thread already passed.
function refuseUnreadableTsconfig(core) {
  if (!require("node:worker_threads").isMainThread) return;
  const dir = governedDir(core);
  if (dir === null) return;
  const { path, diagnostics, reportedByParent } = core.getTsconfigForDir(dir);
  if (!path || !diagnostics || diagnostics.length === 0 || reportedByParent) return;
  process.stderr.write(
    "Error: the project's tsconfig.json could not be read in full (see above).\n" +
      "Fix the config, or run without the @nubjs/runner preload.\n",
  );
  process.exit(1);
}

// The scripts a package manager runs while it installs, before the config can be
// expected to read. `INSTALL_STAGES` in crates/nub-cli/src/cli.rs is the same list.
const INSTALL_STAGES = new Set([
  "pnpm:devPreinstall",
  "preinstall",
  "install",
  "postinstall",
  "prepublish",
  "preprepare",
  "prepare",
  "postprepare",
]);

// The directory whose tsconfig this run depends on, or null.
function governedDir(core) {
  if (INSTALL_STAGES.has(process.env.npm_lifecycle_event)) return null;
  const entry = entryPath();
  if (entry === null) return optionEnabled(startupArgs(), "--test", false) ? process.cwd() : null;
  if (core.isDependency(pathToFileURL(entry).href)) return null;
  // Still a directory when its index is what runs.
  const isDirectory = require("node:fs").statSync(entry, { throwIfNoEntry: false })?.isDirectory();
  return isDirectory ? entry : dirname(entry);
}

// The file entry as the transform will see it: Node follows a symlink to it unless
// `--preserve-symlinks-main` is set, and runs a directory's package.json `main`, which
// may sit under a config of its own. Resolved here because the test runner's own
// process leaves `argv[1]` the way it was typed. Null when Node runs no file:
// stdin, and an eval string without `-i`, where `argv[1]` is an argument handed to the
// code. That is Node's own dispatch (`has_eval_string && !force_repl`), which it mirrors
// onto `process._eval` and `process._forceRepl` before any preload runs; `-p -- file`
// sets no eval string and `-i -e code file` forces the REPL, and both run the file. Were
// those properties ever gone, the check would run and refuse rather than skip.
function entryPath() {
  if (typeof process._eval === "string" && !process._forceRepl) return null;
  const main = process.argv[1];
  if (!main || main === "-") return null;
  const fs = require("node:fs");
  const preserve = optionEnabled(startupArgs(), "--preserve-symlinks-main", false);
  const real = (path) => {
    try {
      return preserve ? path : fs.realpathSync(path);
    } catch {
      return path;
    }
  };
  const entry = real(resolvePath(main));
  try {
    const pkg = JSON.parse(fs.readFileSync(join(entry, "package.json"), "utf8").replace(/^\uFEFF/, ""));
    return real(resolvePath(entry, pkg.main));
  } catch {
    return entry;
  }
}

// Arm the loader. `esm` = the ESM hook surface (module.registerHooks on the fast
// tier, the module.register loader worker on the compat tier); `cjs` = the
// CommonJS require() surface (Module._resolveFilename + the classic transpile
// shim where the tier needs it). Idempotent per surface, so `--import <pkg>` plus
// `--require <pkg>/cjs` in one invocation arms each exactly once. `hookThread` = the
// entry is a `--require` preload, which Node runs again in the hook thread a user's
// `register()` starts (`armHookThread`).
function arm(core, { esm = true, cjs = true, hookThread = false } = {}) {
  // Electron: the sync load hook deadlocks Electron's main-process module
  // bootstrap, and its app JS is pre-bundled (the bundler owns TS) — same bail,
  // same reason as the CLI preload (issue #246).
  if (process.versions.electron) return;

  const wantEsm = esm && !armed.esm;
  const wantCjs = cjs && !armed.cjs;
  if (!wantEsm && !wantCjs) return;

  // A probe, not a version band: 19.x and 20.0–20.5 sort above 18.19 but predate
  // `module.register` (20.6.0, backported to 18.19.0).
  if (typeof module_.register !== "function" && typeof module_.registerHooks !== "function") {
    process.stderr.write(
      `The Nub loader requires Node 18.19+ on the 18.x line, or 20.6 or newer; got ${process.versions.node}. Hooks are inactive.\n`,
    );
    return;
  }

  refuseUnreadableTsconfig(core);

  // The loader ships no polyfill packages, so the clobber map's synthetic
  // modules (re-exports of globals the CLI runtime installs) would hand users
  // `undefined`. A user who installed @js-temporal/polyfill or urlpattern-polyfill
  // themselves must get the real package — clear the map before any hook runs.
  core.CLOBBER_MAP.clear();

  // No-op unless the nub CLI's watch mode spawned this process (it sets
  // WATCH_REPORT_DEPENDENCIES); wiring it keeps `nub watch` restarts correct when
  // the loader runs under it.
  const watchReporting = common.installWatchReporting(core);

  const hasSyncHooks = typeof module_.registerHooks === "function";
  const requireEsm = process.features?.require_module === true;
  // On 22.15.0–24.11.1 and 25.0–25.1 an async `module.register` loader's resolveSync/loadSync
  // are unimplemented stubs, so nub's sync hooks composing with a foreign async
  // loader (tsx, ts-node, an OTel ESM attach) would crash resolution. Register
  // via the async path there instead so both loaders compose all-async — the same
  // tier decision the CLI preload makes, minus counting ourselves as foreign.
  const foreignLoaderFlagPresent = foreignAsyncLoaderPresent();
  const forceAsync = common.nodeHookComposeBroken() && foreignLoaderFlagPresent;
  // Composing there, `require()` runs none of Nub's hooks, so it takes the classic path
  // with the CommonJS compile and the worker hands it every compiled CommonJS import,
  // as preload.cjs does beside a foreign loader. The compile needs require(esm).
  const classicRequire = hasSyncHooks && forceAsync && wantEsm && wantCjs && requireEsm;
  // Where Node has no sync hooks, `require()` compiles TypeScript classically unless
  // Node strips types itself and can require(esm), and beside it the worker hands an
  // import of a file compiled to CommonJS the facade that `require()` runs it through.
  const classicTranspile = !process.features?.typescript || !requireEsm;
  const commonJsFacade = !hasSyncHooks && wantEsm && wantCjs && classicTranspile;

  if (wantEsm) {
    if (hasSyncHooks && !forceAsync) {
      // The standalone --import is our own loader, not a foreign async hook.
      // Earlier --require preloads may have registered hooks before our detectors
      // were installed. Decline the cache repair for them too, without assuming
      // their hooks are async when choosing the composition tier above.
      const { resolve, load } = common.makeHooks(core, watchReporting, foreignAsyncLoaderPresent(true), hookThread);
      module_.registerHooks({ resolve, load });
      armed.esmMode = "sync";
    } else {
      // Compat tier (18.19–22.14, 23.0–23.4) or forced-async composition: hooks
      // run in a dedicated loader worker. It imports transform-core statically in
      // its own thread and finds the addon via the inherited __NUB_ADDON_PATH.
      // The data payload carries the clobber-map clear into that thread's OWN
      // transform-core instance — the clear() above only reaches this realm's.
      common.installAsyncTierCjsSource(classicRequire ? core : null);
      common.registerLoaderWorker("./preload-async-hooks.mjs", pathToFileURL(__filename).href, {
        data: { standaloneLoader: true, classicRequire, commonJsFacade },
      });
      armed.esmMode = "worker";
    }
    armed.esm = true;
  }

  if (wantCjs) {
    // Classic require.extensions transpile is needed only where the sync
    // registerHooks load hook does not already transpile require()'d TS: on the
    // sync tier it does (and the classic shim would shadow native require(esm),
    // throwing bogus ERR_REQUIRE_ESM on ESM `.ts` — see preload.cjs); elsewhere
    // install it unless Node has native TypeScript and require(esm) (as preload.cjs).
    if (classicRequire) {
      common.installCjsRequireHooks(core, true, true, true);
    } else {
      common.installCjsRequireHooks(core, armed.esmMode === "sync" ? false : classicTranspile);
      if (commonJsFacade) common.installCommonJsLoader(core);
    }
    armed.cjs = true;
  }

  // Bounded transpile-cache eviction, same cheap-probe shape as the CLI entries:
  // schedule the deferred sweep only on the once-a-day run where one is due.
  if (core.sweepDue()) {
    setImmediate(() => {
      try {
        core.maybeSweepCache();
      } catch {}
    });
  }
}

// Node runs a `--require` preload again in the hook thread a user's `module.register`
// starts. On 22.15 and later, as in preload.cjs, Nub's async hooks go first in that
// thread's chain, so they serve the user's hook modules and their imports, which sync
// hooks there never do, and `require()` there takes the classic path.
function armHookThread(core) {
  if (armed.esm || armed.cjs) return;
  common.registerFirstInHookThread(core, { standaloneLoader: true });
  common.installCjsRequireHooks(core, true, process.features?.require_module === true);
  armed.esm = armed.cjs = true;
}

module.exports = { arm, armHookThread };
//# sourceURL=nub-runtime/loader-arm.cjs
