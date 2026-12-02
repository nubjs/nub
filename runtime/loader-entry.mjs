// Standalone Nub loader — the arming logic behind `node --import <pkg>` /
// `node --require <pkg>`, consumed the way tsx/ts-node are. Slim by design: it
// arms ONLY the resolve + transpile surface (TS/JSX/`using`-lowering, tsconfig
// `paths`, extension probing, data-format imports) from the shared
// transform-core / preload-common machinery, and none of the CLI runtime's
// process augmentation — no polyfills, no Temporal/Worker/navigator globals, no
// watch IPC, no user preload chain, no version marker. A file that runs under
// `node --import <pkg>` must behave identically minus TS-just-works.
//
// Import order is load-bearing (ESM evaluates imports in source order):
//   1. loader-addon-env.mjs — resolves the per-platform addon package and sets
//      the internal `__NUB_ADDON_PATH` plumbing var BEFORE transform-core's
//      module body probes for the addon.
//   2. floor-builtin.mjs — threads `createRequire` into transform-core on the
//      narrow pre-`process.getBuiltinModule` floor (18.19.x, 20.11–20.15,
//      22.0–22.2); a no-op elsewhere.
//   3. transform-core.mjs — the tier-agnostic resolve+transpile core, shared
//      verbatim with the nub CLI. It has ZERO static imports by construction, so
//      routing it through a user's loader chain leaks nothing (R11).
import "./loader-addon-env.mjs";
import { createRequire } from "./floor-builtin.mjs";
import * as core from "./transform-core.mjs";

const __require = createRequire(import.meta.url);
const module_ = __require("node:module");
const { fileURLToPath, pathToFileURL } = __require("node:url");
const { dirname, isAbsolute, resolve: resolvePath, sep } = __require("node:path");
const common = __require("./preload-common.cjs");

// One arming record per module instance (= per realm: the main thread and each
// user worker thread evaluate this module separately via inherited execArgv).
// `esmMode` records which hook surface the ESM side took, because the CJS side's
// classic-transpile decision depends on it.
const armed = { esm: false, cjs: false, esmMode: null };

const OWN_DIR = dirname(fileURLToPath(import.meta.url)) + sep;

// The loader package's own published name, for recognizing our own `--import`
// token in the foreign-loader scan. In the published package this file sits next
// to package.json; in the dev tree (runtime/) there is none, and path-prefix
// matching covers that case.
const OWN_PKG_NAME = (() => {
  try {
    const raw = __require("node:fs").readFileSync(
      fileURLToPath(new URL("./package.json", import.meta.url)),
      "utf8",
    );
    const name = JSON.parse(raw).name;
    return typeof name === "string" && name.length > 0 ? name : null;
  } catch {
    return null;
  }
})();

// nub's own preload chainer rides `--import` too; same marker preload-common uses.
const NUB_CHAIN_MARKER = /[\\/]\.nub[\\/]preload-chain\./;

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

// A foreign async ESM loader riding THIS process's startup flags, via either
// delivery channel (execArgv or NODE_OPTIONS). Same two-channel scan as
// preload-common's computeForeignAsyncLoaderFlagPresent, but value-aware so our
// own token is excluded.
function foreignAsyncLoaderPresent(includeRequire = false) {
  const tokens = [];
  const flags = ["--import", "--loader", "--experimental-loader", "--experimental_loader"];
  if (includeRequire) flags.push("--require", "-r");
  const argv = Array.isArray(process.execArgv) ? process.execArgv : [];
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (typeof a !== "string") continue;
    if (includeRequire && a.startsWith("-r") && a.length > 2) tokens.push(a.slice(2));
    for (const flag of flags) {
      if (a === flag) {
        if (typeof argv[i + 1] === "string") tokens.push(argv[i + 1]);
      } else if (a.startsWith(`${flag}=`)) {
        tokens.push(a.slice(flag.length + 1));
      }
    }
  }
  const opts = process.env.NODE_OPTIONS;
  if (typeof opts === "string" && opts !== "") {
    const re = includeRequire
      ? /(?:^|\s)(?:--(?:(?:experimental[-_])?(?:import|loader)|require)(?:=|\s)|-r(?:\s|=)?)("[^"]*"|\S*)/g
      : /(?:^|\s)--(?:experimental[-_])?(?:import|loader)(?:=|\s)("[^"]*"|\S*)/g;
    for (const match of opts.matchAll(re)) {
      tokens.push((match[1] || "").replace(/^"|"$/g, ""));
    }
  }
  return tokens.some((t) => t && !isOwnLoaderToken(t));
}

// A tsconfig that cannot be read in full stops the run, as it does under the `nub`
// CLI (`ensure_tsconfig_parses`): carrying on would transpile and resolve under
// options its author never wrote. The same two configs the CLI checks: the working
// directory's, and the file entry's (`node --import <pkg> app/main.ts` from the
// root). A config path a parent `nub` already settled (`__NUB_TSCONFIG_REPORTED`,
// the lifecycle path that lets a script generate its `extends` target) is not this
// process's call. Main thread only: a worker inherits the preload after the main
// thread already passed.
function refuseUnreadableTsconfig() {
  if (!__require("node:worker_threads").isMainThread) return;
  const dirs = [process.cwd()];
  const entry = entryPath();
  if (entry && !core.isDependency(pathToFileURL(entry).href)) dirs.push(dirname(entry));
  const unreadable = dirs.some((dir) => {
    const { path, diagnostics, reportedByParent } = core.getTsconfigForDir(dir);
    return path && diagnostics && diagnostics.length > 0 && !reportedByParent;
  });
  if (!unreadable) return;
  process.stderr.write(
    "Error: the project's tsconfig.json could not be read in full (see above).\n" +
      "Fix the config, or run without the @nubjs/runner preload.\n",
  );
  process.exit(1);
}

// The file entry as the transform will see it: Node has already resolved
// `argv[1]`, and follows a symlink to it unless `--preserve-symlinks-main` is set.
// Null when Node runs no file: stdin, and an eval string without `-i`, where
// `argv[1]` is an argument handed to the code. That is Node's own dispatch
// (`has_eval_string && !force_repl`), which it mirrors onto `process._eval` and
// `process._forceRepl` before any preload runs; `-p -- file` sets no eval string
// and `-i -e code file` forces the REPL, and both run the file. Were those
// properties ever gone, the check would run and refuse rather than skip.
function entryPath() {
  if (typeof process._eval === "string" && !process._forceRepl) return null;
  const main = process.argv[1];
  if (typeof main !== "string" || main === "-" || !isAbsolute(main)) return null;
  const flags = [...process.execArgv, ...(process.env.NODE_OPTIONS || "").split(/\s+/)];
  if (flags.some((f) => f.replace(/_/g, "-") === "--preserve-symlinks-main")) return main;
  try {
    return __require("node:fs").realpathSync(main);
  } catch {
    return main;
  }
}

// Arm the loader. `esm` = the ESM hook surface (module.registerHooks on the fast
// tier, the module.register loader worker on the compat tier); `cjs` = the
// CommonJS require() surface (Module._resolveFilename + the classic transpile
// shim where the tier needs it). Idempotent per surface, so `--import <pkg>` plus
// `--require <pkg>/cjs` in one invocation arms each exactly once.
export function arm({ esm = true, cjs = true } = {}) {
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

  refuseUnreadableTsconfig();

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
  // The CommonJS emit needs the `require()` side, and on a Node with `registerHooks`
  // a `require()` that loads ES modules, which `--no-experimental-require-module` turns
  // off. Without either, files run as ES modules (transform-core `setCommonJsEmit`), as
  // under the CLI (preload.cjs `requireEsmDisabled`).
  const commonJsEmit = (cjs || armed.cjs) && !(hasSyncHooks && process.features?.require_module !== true);
  core.setCommonJsEmit(commonJsEmit);
  // On 22.15.0–24.11.1 and 25.0–25.1 an async `module.register` loader's resolveSync/loadSync
  // are unimplemented stubs, so nub's sync hooks composing with a foreign async
  // loader (tsx, ts-node, an OTel ESM attach) would crash resolution. Register
  // via the async path there instead so both loaders compose all-async — the same
  // tier decision the CLI preload makes, minus counting ourselves as foreign.
  const foreignLoaderFlagPresent = foreignAsyncLoaderPresent();
  const forceAsync = common.nodeHookComposeBroken() && foreignLoaderFlagPresent;

  if (wantEsm) {
    if (hasSyncHooks && !forceAsync) {
      // The standalone --import is our own loader, not a foreign async hook.
      // Earlier --require preloads may have registered hooks before our detectors
      // were installed. Decline the cache repair for them too, without assuming
      // their hooks are async when choosing the composition tier above.
      const { resolve, load } = common.makeHooks(core, watchReporting, foreignAsyncLoaderPresent(true));
      module_.registerHooks({ resolve, load });
      armed.esmMode = "sync";
    } else {
      // Compat tier (18.19–22.14, 23.0–23.4) or forced-async composition: hooks
      // run in a dedicated loader worker. It imports transform-core statically in
      // its own thread and finds the addon via the inherited __NUB_ADDON_PATH.
      // The data payload carries the clobber-map clear into that thread's OWN
      // transform-core instance — the clear() above only reaches this realm's.
      common.installAsyncTierCjsSource();
      common.registerLoaderWorker("./preload-async-hooks.mjs", import.meta.url, {
        // The entry hand-off needs the shim `wantCjs` installs below, and no loader
        // of the user's that reads the entry's source.
        data: {
          standaloneLoader: true,
          entryHandoff: wantCjs && !foreignLoaderFlagPresent,
          commonJs: commonJsEmit,
        },
      });
      armed.esmMode = "worker";
    }
    armed.esm = true;
  }

  if (wantCjs) {
    // Classic require.extensions transpile is needed only where the sync
    // registerHooks load hook does not already transpile require()'d TS: on the
    // sync tier it does; elsewhere it installs (mirrors preload.cjs), handing an ES
    // module `.ts` to Node's own require(esm).
    const classic = armed.esmMode !== "sync";
    common.installCjsRequireHooks(core, classic);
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
