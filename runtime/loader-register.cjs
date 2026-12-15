"use strict";
// `node --require <pkg>` — the CommonJS delivery of the full loader (ESM hooks +
// CommonJS require() augmentation). On Node 22.15+ this is strictly the better
// consumption shape: a `--require` CJS preload keeps Node's synchronous CJS entry
// path (the mere presence of `--import` forces eager async ESM-loader init that
// routes even a CJS entry through the async module-job — see preload.cjs, R1),
// which is exactly why the nub CLI injects its own fast-tier preload this way.
//
// require(esm) loads the shared ES-module entry synchronously (TLA-free by
// construction). Where require(esm) is unavailable — `--no-experimental-require-
// module`, or a Node below 22.12/20.19 — the transform core loads as CommonJS
// instead and arms the same hooks, as the CLI preload does under that flag.
const { isInternalThread, isMainThread } = require("node:worker_threads");
if (isInternalThread && typeof require("node:module").registerHooks === "function") {
  armHookThread();
} else {
  try {
    require("./loader-entry.mjs").arm({ esm: true, cjs: true });
  } catch (err) {
    // Node 23.5 and 23.6 have `registerHooks` but no `isInternalThread`. Their hook
    // thread shows itself here instead: require(esm) of an ES module with imports
    // reaches the thread's own `resolveSync`, a stub.
    if (err && err.code === "ERR_METHOD_NOT_IMPLEMENTED" && !isMainThread) {
      armHookThread();
    } else {
      if (!err || err.code !== "ERR_REQUIRE_ESM") throw err;
      if (process.versions.electron) return;
      // Sets the addon path loader-entry.mjs would have, before the core probes for it.
      require("./loader-platform.cjs").ensureAddonEnv(require);
      require("./loader-arm.cjs").arm(loadCore(), { esm: true, cjs: true });
    }
  }
}

// Node runs a `--require` preload again in the hook thread a user's `module.register`
// starts. The core has no imports, so require(esm) loads it there even where the
// thread's own `resolveSync` is a stub (22.15-24.11 and 25.0-25.1).
function armHookThread() {
  require("./loader-platform.cjs").ensureAddonEnv(require);
  require("./loader-arm.cjs").armHookThread(loadCore());
}

function loadCore() {
  const file = require("node:path").join(__dirname, "transform-core.mjs");
  try {
    return require(file);
  } catch (err) {
    if (!err || err.code !== "ERR_REQUIRE_ESM") throw err;
    return require("./preload-common.cjs").loadCoreAsCommonJs(file);
  }
}
