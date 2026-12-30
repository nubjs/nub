// A child that starts children of its own, in each way there is.
const cp = require("node:child_process"), path = require("node:path"), { Worker, isMainThread } = require("node:worker_threads"); const c = path.join(__dirname, "child.cjs"), N = process.execPath, o = { encoding: "utf8" };
const p = (s) => { try { return JSON.parse(s); } catch { return s; } }; const cut = (r) => (r && r.argv ? [r.argv, r.execArgv, r.options, r.main] : r);
(async () => {
  const out = {};
  out.fork = cut(await new Promise((ok, no) => { const k = cp.fork(c, ["x"], { execArgv: ["--no-warnings"] }); k.on("message", ok).on("exit", (code) => no(new Error("exit " + code))); }).catch(String));
  out.spawn = cut(p(cp.spawnSync(N, [c, "y"], o).stdout)); out.rel = cut(p(cp.spawnSync(N, ["child.cjs", "y"], { ...o, cwd: __dirname }).stdout)); out.noext = cut(p(cp.spawnSync(N, ["child", "y"], { ...o, cwd: __dirname }).stdout));
  out.e = cp.spawnSync(N, ["-e", "console.log(process.argv.slice(1), typeof require, 1+1)", "q", "--r"], o).stdout;
  out.p = cp.execFileSync(N, ["-p", "process.argv.length"], o); out.shell = cut(p(cp.execSync(`"${N}" "${c}" via shell`, o))); out.shellE = cp.execSync(`"${N}" -p "[1,2].join()"`, o);
  out.shellFlag = cut(p(cp.execSync(`"${N}" --max-old-space-size=88 "${c}" via`, o)));
  out.ts = cp.spawnSync(N, ["--no-warnings", "typed.ts"], { ...o, cwd: __dirname }).stdout; out.version = cp.execFileSync(N, ["--version"], o); out.simple = cp.execFileSync(N, ["-p", "1"], o); out.flag = cp.spawnSync(N, ["--max-old-space-size=90", "-p", "6 * 7"], o).stdout;
  out.worker = cut(p(await new Promise((ok) => { new Worker(`const cp=require("node:child_process");require("node:worker_threads").parentPort.postMessage(cp.spawnSync(process.execPath,[${JSON.stringify(c)},"w"],{encoding:"utf8"}).stdout)`, { eval: true }).on("message", ok).on("error", (e) => ok(String(e))); })));
  out.wfile = cut(p(await new Promise((ok) => { new Worker(path.join(__dirname, "wk.cjs")).on("message", ok).on("error", (e) => ok(String(e))); })));
  console.log(JSON.stringify(out));
})();
