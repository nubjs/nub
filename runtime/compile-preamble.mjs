// Runtime globals compiled artifacts need without Nub's loader or installed runtime.
// First import, and it stays first: it publishes the record when the launcher skipped
// the bootstrap preload, and the modules below read that record as they evaluate.
import { bootstrap } from "./compile-record.mjs";
const COMPILED_WORKER_STATE = "nub.compile.worker-state";
// Loading node:worker_threads costs ~1.4 ms on every run of the artifact, so it is
// skipped when the payload's sealed graph never reaches Worker or worker_threads.
// The bootstrap made that call at build time — see its `nub:compile:worker` region
// — and a null here means no Worker can exist in this process, so there is no
// state to carry and nothing to publish.
const workerThreads = bootstrap.needsWorker
  ? bootstrap.getBuiltin("node:worker_threads")
  : null;

function readCompiledWorkerState() {
  if (workerThreads === null) return null;
  let state;
  try {
    state = workerThreads.getEnvironmentData(COMPILED_WORKER_STATE);
    if (state === null || typeof state !== "object" || Array.isArray(state)) return null;
    const fields = Reflect.ownKeys(state);
    if (
      fields.length !== 2 ||
      !Object.hasOwn(state, "compiledExecPath") ||
      !Object.hasOwn(state, "neutralizeLocalStorage") ||
      typeof state.compiledExecPath !== "string" ||
      state.compiledExecPath.length === 0 ||
      typeof state.neutralizeLocalStorage !== "boolean"
    ) {
      return null;
    }
  } catch {
    return null;
  }
  return state;
}

const carriedWorkerState = readCompiledWorkerState();
const compiledExecPathFromEnv = process.env.__NUB_COMPILED_EXEC_PATH;
const compiledExecPath =
  typeof compiledExecPathFromEnv === "string" && compiledExecPathFromEnv.length !== 0
    ? compiledExecPathFromEnv
    : compiledExecPathFromEnv === undefined
      ? carriedWorkerState?.compiledExecPath
      : undefined;
const neutralizeLocalStorage =
  process.env.__NUB_NEUTRALIZE_LOCALSTORAGE !== undefined ||
  carriedWorkerState?.neutralizeLocalStorage === true;

// options.env can omit the launcher's private env, but Worker environment data
// is cloned independently. Restore the polyfill signal before it is consumed and
// republish validated state for native, global, and nested Workers.
if (
  neutralizeLocalStorage &&
  process.env.__NUB_NEUTRALIZE_LOCALSTORAGE === undefined
) {
  process.env.__NUB_NEUTRALIZE_LOCALSTORAGE = "1";
}
if (
  workerThreads !== null &&
  typeof compiledExecPath === "string" &&
  compiledExecPath.length !== 0
) {
  workerThreads.setEnvironmentData(COMPILED_WORKER_STATE, {
    compiledExecPath,
    neutralizeLocalStorage,
  });
}

// Each polyfill below sits in a `nub:polyfill:<name>` region. When `nub compile`
// probes the Node it is embedding and finds the global already native, it strips
// the matching regions from this source before bundling — so the polyfill is never
// pulled into the graph at all. Measured on Node 26, where Temporal, URLPattern,
// Float16Array and navigator are all native: ~195 KB of the 206 KB bundle was dead
// weight, and constructing it cost ~18 ms on every launch. A region that SURVIVES
// — an older target, or an unknown one under `--smol` — installs a lazy global
// instead: the package is bundled, but evaluated on the first read of the global
// rather than at start (compile-lazy-*.cjs), as the run-time preload has always
// done for Temporal.
//
// Keep an import and its use in regions of the SAME name, and keep every region
// independently removable — stripping one must leave valid syntax behind.
// #region nub:polyfill:urlpattern
import { installCompiledUrlPatternLazyGlobal } from "./compile-lazy-urlpattern.cjs";
// #endregion
// #region nub:polyfill:float16
import { installCompiledFloat16LazyGlobals } from "./compile-lazy-float16.cjs";
// #endregion
// #region nub:polyfill:temporal
import { installCompiledTemporalLazyGlobal } from "./compile-lazy-temporal.cjs";
// #endregion
import { installSyncPolyfills } from "./polyfills.cjs";
import { installCompiledChildProcess, serveIfHandler } from "./preload-common.cjs";
// #region nub:polyfill:navigator
import {
  installNavigatorShim,
  setBootstrapCreateRequire as setNavigatorCreateRequire,
} from "./navigator-shim.mjs";
// #endregion
// #region nub:polyfill:navigatorlocks
import { installNavigatorLocks } from "./navigator-locks.mjs";
// #endregion
import {
  installWorkerPolyfill,
  setBootstrapCreateRequire as setWorkerCreateRequire,
  setBlobUrlModule,
  setCompiledBootstrapRequireArg,
} from "./worker-polyfill.mjs";
// Statically imported so it is BUNDLED rather than resolved beside the emitted
// chunk. worker-polyfill reaches this module through
// `createRequire(import.meta.url)("./worker-blob-url.cjs")` — correct for an
// ordinary nub run, where the eager CommonJS preload must share the one registry
// instance, but in a compiled artifact it is the only reason the payload has to
// ship a sibling file at all. Importing it here keeps the whole preamble inside
// the bundle, which is what lets a pure-JavaScript payload run straight from the
// executable with nothing on disk.
import { blobUrlSource, installBlobUrlSupport } from "./worker-blob-url.cjs";

// Whether this process was marked to serve a default-exported `fetch` handler
// (`flags::COMPILED_SERVE_ENTRY_ENV`) — by the launcher, or by a single executable's
// own main (compile-sea-loader.cjs). Read and DELETED here, ahead of the program, for
// the same containment `nub <file>` has: a child the program spawns copies its
// environment after the marker is gone. Only a top-level launch is marked — a
// re-exec of the executable by its own program (`fork`, `cluster`,
// `spawn(process.execPath)`) is not, as under `nub <file>` such a child is plain
// `node` and never serves.
let serveEntry = false;

export function installCompilePreamble() {
  if (process.env.__NUB_COMPILED_SERVE_ENTRY !== undefined) {
    serveEntry = true;
    delete process.env.__NUB_COMPILED_SERVE_ENTRY;
  }
  // Node 18/20 lack process.getBuiltinModule, so keep builtin lookup tied to the
  // early fixed-root bootstrap rather than the bundle or an installed runtime path.
  // #region nub:polyfill:navigator
  setNavigatorCreateRequire(bootstrap.createRequire);
  // #endregion
  setWorkerCreateRequire(bootstrap.createRequire);
  setBlobUrlModule({ blobUrlSource, installBlobUrlSupport });
  setCompiledBootstrapRequireArg(bootstrap.requireArg);

  // Eagerly loads and patches node:child_process — the one place that cost is
  // unavoidable when the payload uses it, because an ESM `import { spawn }`
  // bypasses Module._load and so cannot be intercepted lazily. A payload whose
  // sealed graph never names child_process or cluster skips it and the fork
  // identity fix-up in the bootstrap together; neither has anything to correct.
  if (bootstrap.needsChildProcess) installCompiledChildProcess();
  if (compiledExecPath !== undefined) {
    process.execPath = compiledExecPath;
    process.argv[0] = compiledExecPath;
  }

  // Handed no packages: the bundled polyfills become LAZY globals below, each
  // evaluated on its first read and never at start (compile-lazy-*.cjs).
  installSyncPolyfills({});
  // #region nub:polyfill:urlpattern
  installCompiledUrlPatternLazyGlobal();
  // #endregion
  // #region nub:polyfill:float16
  installCompiledFloat16LazyGlobals();
  // #endregion
  // #region nub:polyfill:navigator
  installNavigatorShim();
  // #endregion
  // #region nub:polyfill:navigatorlocks
  installNavigatorLocks();
  // #endregion
  if (bootstrap.needsWorker) {
    installWorkerPolyfill();
  } else if (typeof globalThis.Worker === "undefined") {
    // `globalThis.Worker` belongs to every compiled artifact's global surface, not
    // only to artifacts whose source happens to spell it — computed access such as
    // `globalThis["Work" + "er"]` must still find it. So the NAME goes on globalThis
    // either way, and only the ~1.4 ms worker_threads load behind it is deferred.
    // Global-surface parity is compared by own-property NAMES, which an accessor
    // satisfies exactly.
    //
    // The getter removes itself BEFORE installing: `installWorkerPolyfill` opens by
    // reading `typeof globalThis.Worker`, which would otherwise re-enter this getter
    // forever. It then redefines the property as a data descriptor, so the accessor
    // is replaced rather than shadowed.
    Object.defineProperty(globalThis, "Worker", {
      enumerable: false,
      configurable: true,
      get() {
        delete globalThis.Worker;
        installWorkerPolyfill();
        return globalThis.Worker;
      },
      set(value) {
        Object.defineProperty(globalThis, "Worker", {
          value,
          writable: true,
          enumerable: false,
          configurable: true,
        });
      },
    });
  }
  // #region nub:polyfill:temporal
  installCompiledTemporalLazyGlobal();
  // #endregion

  // Node writes its compile cache when a program ends by itself, and a server is usually
  // stopped by a signal. The first timer runs when the program has nothing left to do at
  // once, so its start doesn't wait for the writing. A program may replace the global
  // `setTimeout`, with a DOM's for example, which has no `unref`.
  const { flushCompileCache } = bootstrap.getBuiltin("node:module");
  const { setTimeout } = bootstrap.getBuiltin("node:timers");
  if (flushCompileCache) setTimeout(() => setTimeout(flushCompileCache, 100).unref()).unref();
}

// The program root wrapper calls this with the entry's namespace once the entry
// has evaluated, top-level await included. An artifact has to reproduce `nub <file>`,
// not merely `node <file>`, and a server is the program most worth compiling.
export function serveCompiledEntry(namespace) {
  if (!serveEntry) return;
  serveEntry = false;
  serveIfHandler(namespace.default);
}

installCompilePreamble();
