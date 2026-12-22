// Standalone Nub loader — the ES module entry behind `node --import <pkg>` /
// `node --require <pkg>`, consumed the way tsx/ts-node are. It loads the transform
// core and hands it to loader-arm.cjs, which holds the arming logic. Slim by design: it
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

const loaderArm = createRequire(import.meta.url)("./loader-arm.cjs");

export function arm(options) {
  loaderArm.arm(core, options);
}
//# sourceURL=nub-runtime/loader-entry.mjs
