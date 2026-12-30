// Whether a compiled program prints what it prints under Node, for programs that start or load
// their own files by a path, and for packages that look for the program's `package.json`.
import { execFileSync, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { compile, envWith, exe, fresh, node, out, windows } from "./lib.mjs";

const files = {
  "package.json": JSON.stringify({ name: "shapes", version: "4.5.6", description: "Shapes to run", private: true, type: "module", dependencies: { args: "5.0.3", express: "5.2.1", meow: "14.0.0", ms: "2.1.3", piscina: "5.1.4" } }),
  "meow.js": 'import meow from "meow";\nconst cli = meow("Usage: shapes", { importMeta: import.meta });\nconsole.log(cli.pkg.version, cli.pkg.name);\n',
  "args.cjs": 'const args = require("args");\nargs.option("port", "The port", 1);\nconsole.log(args.parse(process.argv).port);\n',
  "pool.js": `import { fork } from "node:child_process";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";
import { Piscina } from "piscina";
const pool = new Piscina({ filename: new URL("./jobs/double.js", import.meta.url).href, maxThreads: 1 });
console.log(await pool.run(4));
await pool.destroy();
const start = (by, file) => new Promise((done) => by(file).once("message", done));
const url = new URL("./jobs/worker.js", import.meta.url);
console.log(await start((file) => new Worker(file), url));
console.log(await start((file) => new Worker(file), fileURLToPath(url)));
console.log(await start((file) => fork(file), join(import.meta.dirname, "jobs", "child.js")));
`,
  "jobs/double.js": 'import { twice } from "../lib/twice.js";\nexport default (n) => twice(n);\n',
  "jobs/worker.js": 'import { parentPort } from "node:worker_threads";\nimport { twice } from "../lib/twice.js";\nparentPort.postMessage(twice(5));\n',
  "jobs/child.js": 'import { twice } from "../lib/twice.js";\nprocess.send(twice(6));\nprocess.disconnect();\n',
  "lib/twice.js": "export const twice = (n) => n * 2;\n",
  "routes.cjs": `const fs = require("node:fs"), path = require("node:path");
require("./cjs/state.cjs").count = 5;
const folder = path.join(__dirname, "cjs", "routes");
const load = (name) => require(path.join(folder, name));
console.log(fs.readdirSync(folder).sort().map(load).join(), load("admin/users.cjs"));
let state;
try { state = require(path.join(__dirname, "cjs", "state.cjs")); } catch { state = require("./cjs/state.cjs"); }
console.log(state.count);
`,
  "cjs/state.cjs": "module.exports = { count: 0 };\n",
  "cjs/routes/home.cjs": 'module.exports = "home " + require("../state.cjs").count;\n',
  "cjs/routes/admin/index.js": 'module.exports = "admin " + require("../../state.cjs").count;\n',
  "cjs/routes/admin/package.json": '{"type":"commonjs"}\n',
  "cjs/routes/admin/users.cjs": 'module.exports = "users " + require("../../state.cjs").count;\n',
  "check.js": `import { spawnSync } from "node:child_process";
import { join } from "node:path";
const check = (option, file) => {
  const ran = spawnSync(process.execPath, [option, join(process.env.CHECKED, file)], { encoding: "utf8", timeout: 60_000 });
  console.log(option, file, ran.status, /SyntaxError/.test(ran.stderr));
};
check("--check", "good.mjs");
check("--check", "bad.js");
check("--check", "missing.js");
console.log(spawnSync(process.execPath, ["-e", "console.log(process.argv[1])", join(process.env.CHECKED, "good.mjs")], { encoding: "utf8" }).stdout.trim().endsWith("good.mjs"));
`,
  "public.mjs": `globalThis.__main__ = import.meta.url;
const { readFileSync } = await import("node:fs");
const { dirname, resolve } = await import("node:path");
const { fileURLToPath } = await import("node:url");
const files = { "/a.txt": { path: "./public/a.txt" }, "/b.txt": { path: "./public/b.txt" } };
const read = (id) => readFileSync(resolve(dirname(fileURLToPath(globalThis.__main__)), files[id].path), "utf8");
console.log(read("/a.txt").trim(), read("/b.txt").trim());
`,
  "public/a.txt": "a\n",
  "public/b.txt": "b\n",
};
const source = fresh("shapes/source");
const checked = fresh("shapes/checked");
fs.writeFileSync(path.join(checked, "good.mjs"), "export const a = 1;\nawait a;\n");
fs.writeFileSync(path.join(checked, "bad.js"), "let a = ;\n");
for (const [name, text] of Object.entries(files)) {
  fs.mkdirSync(path.dirname(path.join(source, name)), { recursive: true });
  fs.writeFileSync(path.join(source, name), text);
}
const npm = path.join(path.dirname(node), windows ? "" : "../lib", "node_modules/npm/bin/npm-cli.js");
execFileSync(node, [npm, "install", "--no-audit", "--no-fund", "--ignore-scripts", "--loglevel=error", "--no-update-notifier"], {
  cwd: source,
  env: envWith(path.join(out, "npm-cache")),
  stdio: "inherit",
});

let bad = 0;
const elsewhere = fresh("shapes/elsewhere");
const said = (file, args, cwd) => {
  const ran = spawnSync(file, args, { cwd, env: envWith(path.join(out, "shapes/cache"), { CHECKED: checked }), encoding: "utf8", timeout: 180_000 });
  const lines = (text) => text.trim().replaceAll("\r\n", "\n").replaceAll("\n", " | ");
  return `${ran.status} ${lines(ran.stdout)} [${lines(ran.stderr).slice(0, 600)}]`;
};
for (const version of ["26.15.1", "24.24.0"]) {
  const plain = path.join(process.env.PROBE_NODES, version, windows ? "" : "bin", `node${exe}`);
  const runs = [["meow.js"], ["args.cjs", "--port", "7"], ["args.cjs", "--version"], ["pool.js"], ["routes.cjs"], ["check.js"], ["public.mjs"]];
  for (const [entry, ...args] of runs) {
    const expected = said(plain, [entry, ...args], source);
    for (const flags of [[], ["--smol"]]) {
      const name = `${entry} ${args.join(" ")} ${flags} on ${version}`;
      let got;
      try {
        const file = compile("after", source, entry, `shape-${entry.split(".")[0]}`, ["--target", version, ...flags]);
        got = said(file, args, elsewhere);
      } catch (error) {
        got = String(error);
      }
      if (got !== expected) bad++;
      console.log(`${got === expected ? "ok     " : "NOT OK "} ${name}: ${got}${got === expected ? "" : `\n        Node: ${expected}`}`);
    }
  }
}
console.log(`\n${bad === 0 ? "all as expected" : `${bad} not as expected`}`);
process.exitCode = bad === 0 ? 0 : 1;
