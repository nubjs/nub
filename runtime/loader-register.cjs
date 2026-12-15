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
try {
  require("./loader-entry.mjs").arm({ esm: true, cjs: true });
} catch (err) {
  // Node re-runs a `--require` preload in the hook worker that `module.register` spawns.
  // On 22.15-24.11 and 25.0-25.1 a require(esm) with imports reaches that thread's own unimplemented
  // `resolveSync`. The thread only hosts hooks, so it has nothing to arm.
  if (err && err.code === "ERR_METHOD_NOT_IMPLEMENTED" &&
      !require("node:worker_threads").isMainThread) return;
  if (!err || err.code !== "ERR_REQUIRE_ESM") throw err;
  if (process.versions.electron) return;
  // Sets the addon path loader-entry.mjs would have, before the core probes for it.
  require("./loader-platform.cjs").ensureAddonEnv(require);
  const common = require("./preload-common.cjs");
  // The same hook thread without require(esm): as above, it arms nothing.
  if (require("node:worker_threads").isInternalThread && common.nodeHookComposeBroken()) return;
  const core = common.loadCoreAsCommonJs(require("node:path").join(__dirname, "transform-core.mjs"));
  require("./loader-arm.cjs").arm(core, { esm: true, cjs: true });
}
