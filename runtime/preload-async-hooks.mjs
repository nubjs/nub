// Nub compat-tier hooks module — Node 18.19 through 22.14.
//
// On Node 22.15+, runtime/preload.cjs registers its hooks synchronously via
// `module.registerHooks({ resolve, load })`. That API didn't exist before 22.15,
// so on 18.19..22.14 the main-thread bootstrap calls
// `module.register('./preload-async-hooks.mjs', parentURL)` instead, which loads
// THIS file into a dedicated loader worker thread and uses its async
// `resolve` / `load` exports. (CommonJS `require()` is augmented separately, on
// the main thread, by preload.mjs's installCjsRequireHooks — `module.register`
// hooks the ESM loader only.)
//
// The hooks themselves are `async-hooks.cjs`'s, built over this realm's transform
// core; the hook thread on 22.15–25.1 runs the same ones (see that file).

// Floor bootstrap (Node < 22.3/20.16/18.20.4): threads node:module's createRequire
// into transform-core via a MODULE-SCOPE SETTER — never globalThis (brand boundary) —
// because transform-core has no process.getBuiltinModule on the floor. floor-builtin
// calls transform-core's setter during its own evaluation, so importing it FIRST
// (ESM evaluates imports in source order) means the value is threaded before any hook
// in this loader worker fires. No-op where getBuiltinModule exists. This worker runs
// OFF any user loader chain, so floor-builtin's static node:module import never leaks
// — see floor-builtin.mjs. (worker-polyfill is NOT loaded here: this is the dedicated
// loader worker, not a user realm, so it installs no browser globals.)
import { createRequire } from "./floor-builtin.mjs";
import * as core from "./transform-core.mjs";

// Through `createRequire`, not `import`: with `--experimental-default-type=module`,
// Node gives an imported CommonJS file a `require()` that asks this thread's ES module
// loader, whose synchronous resolve is a stub in the hook thread.
const { makeAsyncHooks } = createRequire(import.meta.url)("./async-hooks.cjs");

export const { initialize, resolve, load } = makeAsyncHooks(core);
//# sourceURL=nub-runtime/preload-async-hooks.mjs
