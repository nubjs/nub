const cp = require("child_process"), path = require("path"); const D = process.env.DISK;
const k = cp.fork(path.join(D, "child.cjs"), ["c"]); let got; k.on("message", (x) => (got = x)).on("exit", (code) => { const holder = { r: require }; const other = holder.r("node:" + "child_process");
  const viaLoad = require("module")._load("child_process"); console.log("cjs\t" + JSON.stringify([got, code, other.fork === cp.fork, viaLoad.fork === cp.fork, process.getBuiltinModule("node:child_process").fork === cp.fork])); });
