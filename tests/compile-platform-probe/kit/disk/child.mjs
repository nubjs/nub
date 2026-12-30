import { readFileSync } from "node:fs"; import { value } from "./lib.mjs"; import pkg from "dep"; import { createRequire } from "node:module";
const r = { argv: process.argv, execArgv: process.execArgv, url: import.meta.url, main: import.meta.main ?? null, dir: import.meta.dirname, value, pkg, cond: createRequire(import.meta.url)("dep"), self: readFileSync(new URL(import.meta.url)).length, extra: globalThis.PRE ?? null, resolved: import.meta.resolve("dep") };
if (process.argv[2] === "tla") { console.log("before"); await new Promise(() => {}); }
if (process.argv[2] === "throw") throw new RangeError("top");
if (process.send) process.send(r); else console.log(JSON.stringify(r));
