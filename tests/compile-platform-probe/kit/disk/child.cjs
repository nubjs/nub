const v8 = require("node:v8"), path = require("node:path");
const say = (x) => (process.send ? process.send(x) : console.log(JSON.stringify(x)));
const names = Object.keys(process.env).filter((k) => /NUB_(COMPILED_NODE|NEUTRALIZE)/.test(k));
const report = { argv: process.argv, execArgv: process.execArgv, options: process.env.NODE_OPTIONS ?? null, a: process.env.A ?? null, main: require.main === module, file: __filename, paths: module.paths.length, mainModule: process.mainModule === module, heap: Math.round(v8.getHeapStatistics().heap_size_limit / 1048576), gc: typeof gc, temporal: typeof Temporal, req: typeof globalThis.require, disconnected: process.connected ?? null, extra: globalThis.PRE ?? null, title: process.argv0 === process.execPath || path.basename(process.argv0) !== "", listeners: process.eventNames().filter((x) => typeof x === "string").sort() };
if (process.argv[2] === "throw") { setTimeout(() => { throw new TypeError("later"); }, 1); }
else if (process.argv[2] === "code") process.exitCode = 7;
else if (process.argv[2] === "stdin") { let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => console.log("read", s)); }
else if (process.argv[2] === "wait") { process.on("SIGTERM", () => { console.log("terminated"); process.exit(3); }); console.log("ready"); setInterval(() => {}, 1000); }
else if (process.argv[2] === "ipc") { process.on("message", (m) => { process.send({ twice: m.n * 2 }); process.disconnect(); }); process.send("up"); }
else say(report);
