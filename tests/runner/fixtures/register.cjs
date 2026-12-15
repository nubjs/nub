// A hook module written in TypeScript, registered at run time. Node loads it in its
// hook thread, where only a `--require` preload runs.
// Node 26 warns on this call (DEP0205), which is beside the point here.
process.noDeprecation = true;
const { register } = require("node:module");
const { pathToFileURL } = require("node:url");
register("./register-hooks.mts", pathToFileURL(__filename));
import("virtual:greeting").then((m) => console.log(m.default));
