// No "type" field, and an `import type` beside a top-level `await`: the import is
// erased, so only the `await` says that this is an ES module.
import type { Stuff } from "./types.ts";
const value: Stuff = await Promise.resolve(7);
console.log("notype-await: value=" + value + " typeof require=" + typeof require);
