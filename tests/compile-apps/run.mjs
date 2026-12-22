// Builds each app under apps/ with `nub compile`, runs the executable twice with the
// sources and dependencies moved away, and compares its output with the same app on Node.
//
//   node tests/compile-apps/run.mjs <out-dir>
//   APPS=sharp,jsdom NUB_NEXT_BIN=<nub> NUB_NEXT_TEMPLATE=<launcher> node tests/compile-apps/run.mjs <out-dir>
//
// Runs on CI or the disposable builder only.
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { requireDisposableHost, sandboxUserEnv } from "../lib/host-guard.mjs";

requireDisposableHost("the harness for compiled apps installs npm packages and downloads build tools");
process.umask(0o022);

const HERE = path.dirname(fileURLToPath(import.meta.url));
const WIN = process.platform === "win32";
const MAC = process.platform === "darwin";
const EXE = WIN ? ".exe" : "";
const V = {
  node: "26.15.1",
  nub: "0.11.6",
  typescript: "7.1.2",
  tsx: "4.23.16",
};
const BUILD_TIMEOUT = 180_000;
const RUN_TIMEOUT = 30_000;

const OUT = path.resolve(process.argv[2] ?? "compile-apps-out");
fs.mkdirSync(path.join(OUT, "logs"), { recursive: true });

// On Windows the user's own temp directory: the root of the runner's data drive is writable by other accounts.
const TEMP = WIN ? fs.realpathSync.native(os.tmpdir()) : fs.realpathSync(process.env.RUNNER_TEMP || os.tmpdir());
const WORK = process.env.COMPILE_APPS_WORK ?? fs.mkdtempSync(path.join(TEMP, "app-pack-"));
const NODE_DIR = path.join(WORK, "node");
const NODE = path.join(NODE_DIR, WIN ? "node.exe" : "bin/node");

// ---------------------------------------------------------------- processes

function killTree(child) {
  if (WIN) spawnSync("taskkill", ["/pid", String(child.pid), "/T", "/F"], { stdio: "ignore" });
  else {
    try {
      process.kill(-child.pid, "SIGKILL");
    } catch {}
  }
}

function start(cmd, args, { cwd, env, input }) {
  const child = spawn(cmd, args, { cwd, env, detached: !WIN, windowsHide: true, stdio: ["pipe", "pipe", "pipe"] });
  child.stdin.on("error", () => {});
  child.stdin.end(input ?? "");
  const got = { stdout: "", stderr: "" };
  for (const s of ["stdout", "stderr"]) {
    child[s].setEncoding("utf8");
    child[s].on("data", (d) => {
      if (got[s].length < 4e6) got[s] += d;
    });
  }
  const done = new Promise((resolve) => {
    child.on("error", (e) => resolve({ code: null, signal: null, spawnError: String(e.message) }));
    child.on("close", (code, signal) => resolve({ code, signal }));
  });
  return { child, got, done };
}

async function exec(cmd, args, opts, timeout) {
  const t0 = performance.now();
  const p = start(cmd, args, opts);
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    killTree(p.child);
  }, timeout);
  const end = await p.done;
  clearTimeout(timer);
  if (!WIN) killTree(p.child); // anything the program left behind
  if (end.spawnError) p.got.stderr += end.spawnError;
  return { ...end, ...p.got, timedOut, seconds: +((performance.now() - t0) / 1000).toFixed(2) };
}

async function pool(items, n, fn) {
  const queue = [...items];
  await Promise.all(
    Array.from({ length: Math.min(n, queue.length) }, async () => {
      while (queue.length) await fn(queue.shift());
    }),
  );
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function move(from, to) {
  for (let i = 0; ; i++) {
    try {
      fs.mkdirSync(path.dirname(to), { recursive: true });
      return fs.renameSync(from, to);
    } catch (e) {
      if (i >= 40) throw e;
      await sleep(500);
    }
  }
}

// -------------------------------------------------------------- bootstrap

async function download(url, file) {
  for (let i = 0; ; i++) {
    try {
      const res = await fetch(url);
      if (!res.ok) throw new Error(`${res.status} ${url}`);
      fs.writeFileSync(file, Buffer.from(await res.arrayBuffer()));
      return;
    } catch (e) {
      if (i >= 4) throw e;
      await sleep(3000);
    }
  }
}

function extract(archive, dir) {
  fs.mkdirSync(dir, { recursive: true });
  const [cmd, args] = WIN
    ? [path.join(process.env.SystemRoot, "System32", "tar.exe"), ["-xf", archive, "-C", dir]]
    : archive.endsWith(".zip")
      ? ["unzip", ["-q", "-o", archive, "-d", dir]]
      : ["tar", ["-xf", archive, "-C", dir]];
  const r = spawnSync(cmd, args, { encoding: "utf8" });
  if (r.status !== 0) throw new Error(`extracting ${archive}: ${r.stderr || r.error}`);
}

if (!fs.existsSync(NODE)) {
  const plat = WIN ? "win" : process.platform;
  const name = `node-v${V.node}-${plat}-${process.arch}`;
  const archive = path.join(WORK, `node.${WIN ? "zip" : "tar.gz"}`);
  await download(`https://nodejs.org/dist/v${V.node}/${name}.${WIN ? "zip" : "tar.gz"}`, archive);
  extract(archive, path.join(WORK, "node-x"));
  fs.renameSync(path.join(WORK, "node-x", name), NODE_DIR);
}
if (process.version !== `v${V.node}`) {
  const r = spawnSync(NODE, [fileURLToPath(import.meta.url), OUT], {
    stdio: "inherit",
    env: { ...process.env, COMPILE_APPS_WORK: WORK },
  });
  process.exit(r.status ?? 1);
}

const LIVE = path.join(WORK, "live"); // moved away for every run
const APPS_DIR = path.join(LIVE, "apps");
const TOOLS_DIR = path.join(LIVE, "tools");
const ARTIFACTS = path.join(WORK, "artifacts");
const RUNS = path.join(WORK, "runs");
for (const d of [APPS_DIR, TOOLS_DIR, ARTIFACTS, RUNS]) fs.mkdirSync(d, { recursive: true });

const NPM = path.join(NODE_DIR, WIN ? "node_modules" : "lib/node_modules", "npm", "bin", "npm-cli.js");
const buildEnv = sandboxUserEnv(path.join(LIVE, "user"), process.env);
{
  const key = Object.keys(buildEnv).find((k) => k.toUpperCase() === "PATH");
  const systemPath = buildEnv[key];
  delete buildEnv[key];
  buildEnv.PATH = [path.dirname(NODE), systemPath].join(path.delimiter);
  for (const k of ["NODE_OPTIONS", "NODE_PATH", "npm_config_registry"]) delete buildEnv[k];
  const tmp = path.join(LIVE, "user", "tmp");
  fs.mkdirSync(tmp, { recursive: true });
  Object.assign(buildEnv, { TMPDIR: tmp, TEMP: tmp, TMP: tmp, NO_COLOR: "1", DO_NOT_TRACK: "1" });
}

// The environment an executable runs in: none of the build's paths, no Node on PATH.
function runEnv(root) {
  const tmp = path.join(root, "tmp");
  fs.mkdirSync(tmp, { recursive: true });
  const base = WIN
    ? {
        PATH: [path.join(process.env.SystemRoot, "System32"), process.env.SystemRoot].join(";"),
        SystemRoot: process.env.SystemRoot,
        SystemDrive: process.env.SystemDrive,
        windir: process.env.SystemRoot,
        COMSPEC: process.env.ComSpec ?? process.env.COMSPEC,
        PATHEXT: ".COM;.EXE;.BAT;.CMD",
        NUMBER_OF_PROCESSORS: process.env.NUMBER_OF_PROCESSORS,
        PROCESSOR_ARCHITECTURE: process.env.PROCESSOR_ARCHITECTURE,
        ProgramData: process.env.ProgramData,
      }
    : { PATH: "/usr/bin:/bin", LANG: "en_US.UTF-8" };
  const env = sandboxUserEnv(path.join(root, "user"), { ...base, RUNNER_TEMP: process.env.RUNNER_TEMP, TMPDIR: tmp, TEMP: tmp, TMP: tmp });
  for (const k of ["RUNNER_TEMP", "__NUB_HOST_GUARD", "__NUB_SANDBOX_ROOT", "npm_config_userconfig", "RUSTUP_HOME", "CARGO_HOME"]) delete env[k];
  return env;
}

// -------------------------------------------------------------------- apps

const PLAT = `${process.platform}-${process.arch}`;
const SAMPLE_TS = `const xs: Array<number> = [1, 2, 3];
const total: string = xs.reduce((a, b) => a + b, 0);
export const doubled = new Map(xs.map((x) => [x, x * 2]));
console.log(total);
`;
const UGLY = {
  "a.ts": `const   a = {b:1,
  c : [1,2,3].map( x=>x*2 )} as   const
export  type  T = typeof a`,
  "b.css": "a{color:red;background:blue}\n@media print{a{color:black}}",
  "c.md": "*  one\n*  two\n\n```js\nlet  x=1\n```\n",
};

// reference: how the expected output is produced.
//   node  the source as it is     tsc  Node on tsc's output     tsx  the tsx loader
const APPS = {
  "commander-cli": {
    entry: "main.ts",
    env: { FORCE_COLOR: "1" },
    exits: [0, 0, 2, 0],
    runs: [["greet", "Ada", "--times", "2"], ["greet", "Ada", "--shout"], ["greet", "Ada", "-t", "nine"], ["--help"]],
  },
  "fastify-server": {
    entry: "main.ts",
    requests: [["GET", "/hello?name=ada&excited=true"], ["GET", "/hello?name=a"], ["GET", "/missing"]],
  },
  "hono-server": {
    entry: "main.ts",
    requests: [["GET", "/"], ["GET", "/users/42?q=x%20y"], ["POST", "/echo", { a: [1, 2] }], ["GET", "/missing"]],
  },
  "express-ejs": {
    entry: "main.js",
    requests: [["GET", "/"], ["GET", "/static/site.css"], ["GET", "/static/missing.css"]],
  },
  "nest-server": {
    entry: "src/main.ts",
    reference: "tsc",
    requests: [["POST", "/cats", { name: "Tom", age: 3, extra: true }], ["GET", "/cats/1"], ["POST", "/cats", { name: "T", age: "old" }], ["GET", "/cats/9"]],
  },
  "better-sqlite3": { entry: "main.js" },
  sharp: { entry: "main.js" },
  "sql-js": { entry: "main.js" },
  "worker-threads": { entry: "main.ts" },
  piscina: { entry: "main.mjs" },
  "dynamic-import": { entry: "main.js", runs: [["fr"], ["de"], []] },
  "path-aliases": { entry: "src/main.ts", reference: "tsx" },
  "sibling-files": { entry: "main.mjs" },
  "pino-transport": { entry: "main.js" },
  "prettier-api": { entry: "main.js", inputs: UGLY, runs: [Object.keys(UGLY)] },
  "prettier-cli": { entry: "node_modules/prettier/bin/prettier.cjs", inputs: UGLY, runs: [Object.keys(UGLY)] },
  "typescript-cli": {
    entry: "node_modules/typescript/lib/tsc.js",
    inputs: { "sample.ts": SAMPLE_TS },
    exits: [2],
    runs: [["--noEmit", "--strict", "--target", "es2022", "--lib", "es2022,dom", "sample.ts"]],
  },
  "typescript-native-cli": {
    entry: "node_modules/typescript/lib/tsc.js",
    inputs: { "sample.ts": SAMPLE_TS },
    exits: [2],
    runs: [["--noEmit", "--strict", "--target", "es2022", "--lib", "es2022,dom", "sample.ts"]],
  },
  jsdom: { entry: "main.js" },
  ink: { entry: "main.tsx", reference: "tsc" },
  "fork-sibling": { entry: "main.js" },
  opentelemetry: { entry: "main.js", requests: [["GET", "/hello"], ["GET", "/spans"]] },
  "node-sqlite": { entry: "main.ts" },
  bcrypt: { entry: "main.js" },
  re2: { entry: "main.js" },
  "node-pty": { entry: "main.js" },
  argon2: { entry: "main.js" },
  // Published command-line tools that load a configuration file and a plugin from the directory they run in.
  "eslint-cli": {
    entry: "node_modules/eslint/bin/eslint.js",
    inputs: {
      "eslint.config.mjs": `import local from "./plugin.mjs";
export default [{ plugins: { local }, rules: { "local/no-foo": "error", "no-unused-vars": "error", eqeqeq: "warn" } }];
`,
      "plugin.mjs": `const rule = { create: (context) => ({ Identifier: (node) => node.name === "foo" && context.report({ node, message: "no foo" }) }) };
export default { rules: { "no-foo": rule } };
`,
      "sample.js": "const foo = 1;\nif (1 == '1') console.log(2);\n",
    },
    exits: [1],
    runs: [["sample.js"]],
  },
  "rollup-cli": {
    entry: "node_modules/rollup/dist/bin/rollup",
    inputs: {
      "rollup.config.mjs": `import version from "./plugin.mjs";
export default { input: "src.js", plugins: [version()], output: { format: "cjs" } };
`,
      "plugin.mjs": `export default () => ({ name: "version", resolveId: (id) => (id === "version" ? id : null), load: (id) => (id === "version" ? "export default '1.2.3'" : null) });
`,
      "src.js": 'import version from "version";\nimport { used } from "./lib.js";\nconsole.log(used, version);\n',
      "lib.js": "export const used = 1;\nexport const unused = 2;\n",
    },
    runs: [["-c", "rollup.config.mjs", "--silent"]],
  },
  "mocha-cli": {
    entry: "node_modules/mocha/bin/mocha.js",
    inputs: {
      "sum.spec.mjs": `import assert from "node:assert";
describe("sum", () => {
  it("adds", () => assert.equal(1 + 1, 2));
  it("adds later", async () => assert.equal(await Promise.resolve(3), 3));
  it("is pending");
});
`,
      "legacy.spec.cjs": `const assert = require("node:assert");
describe("legacy", () => it("runs", () => assert.ok(true)));
`,
    },
    runs: [["--reporter", "tap", "sum.spec.mjs", "legacy.spec.cjs"]],
  },
  "svgo-cli": {
    entry: "node_modules/svgo/bin/svgo.js",
    inputs: {
      "svgo.config.mjs": `import title from "./plugin.mjs";
export default { multipass: true, plugins: ["preset-default", title] };
`,
      "plugin.mjs": `export default { name: "markRoot", fn: () => ({ element: { enter: (node) => { if (node.name === "svg") node.attributes.class = "marked"; } } }) };
`,
      "a.svg": `<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><!-- c --><style>.a{fill:#ff0000}</style><g><rect class="a" x="0" y="0" width="10.000" height="10"/></g></svg>`,
    },
    runs: [["a.svg", "-o", "-"]],
  },
  banner: { entry: "main.js", env: { FORCE_COLOR: "3" }, runs: [[], ["Tide", "Slant"]] },
  "notes-site": {
    entry: "main.js",
    inputs: {
      "first.md": "---\ntitle: First\ntags: [a, b]\n---\nSome *text* & a [link](https://example.com).\n\n| x | y |\n|---|---|\n| 1 | 2 |\n",
      "second.md": "---\ntitle: Second <one>\ntags: []\n---\n- [x] done\n- [ ] open\n",
    },
    runs: [["first.md", "second.md"]],
  },
  "csv-report": { entry: "main.js", inputs: { "sales.csv": "region,amount\nnorth,10\nsouth,4.5\nnorth,20\nsouth,8\nnorth,60\n" }, runs: [["sales.csv", "report.pdf"]] },
  "i18n-greeter": { entry: "main.js", runs: [["greet", "Ada"], ["greet", "Ada", "--lang", "de", "--messages", "1"], ["greet", "Ada", "--lang", "pt", "--messages", "3"], ["--help"]] },
  "db-migrate": { entry: "main.js" },
  "contract-docx": {
    entry: "main.js",
    inputs: { "deal.json": JSON.stringify({ client: "Acme & Co", supplier: "Example Ltd", items: [{ name: "Desk", price: 200 }, { name: "Lamp", price: 35 }], total: 235 }) },
    runs: [["deal.json"]],
  },
  "autoload-api": { entry: "main.js", requests: [["GET", "/api/health"], ["GET", "/api/books/1"], ["GET", "/api/books/9"]] },
  "handlebars-site": { entry: "main.js", requests: [["GET", "/"], ["GET", "/about"], ["GET", "/site.css"]] },
  "openapi-api": { entry: "main.js", requests: [["GET", "/pets/1"], ["GET", "/pets/x"], ["POST", "/pets", { name: "Tom", kind: "cat" }], ["POST", "/pets", { name: "T", kind: "cow" }], ["GET", "/pets/9"]] },
  "hapi-api": { entry: "main.js", requests: [["GET", "/"], ["GET", "/robots.txt"], ["GET", "/rooms/blue"], ["GET", "/rooms/red"], ["POST", "/rooms", { name: "red", seats: 2 }], ["POST", "/rooms", { name: "red", seats: 0 }]] },
  "graphql-files": { entry: "main.js", requests: [["POST", "/", { query: "{ books { title author { name } } }" }], ["POST", "/", { query: '{ author(id: "1") { name books { id } } }' }], ["POST", "/", { query: "{ nope }" }]] },
  "repo-digest": { entry: "main.ts" },
  "og-image": { entry: "main.js", runs: [["Ship one file", "by the harbor team"]] },
  "pglite-ledger": { entry: "main.ts" },
  "libsql-bookmarks": { entry: "main.js" },
  "hash-pool": { entry: "main.js" },
  "job-runner": { entry: "main.js" },
  "access-check": { entry: "main.js" },
  "di-service": { entry: "src/main.ts", reference: "tsc" },
  "alias-monitor": { entry: "src/main.ts", reference: "tsx" },
};
const ROLLUP_NATIVE = `@rollup/rollup-${{ linux: "linux-x64-gnu", darwin: "darwin-arm64", win32: "win32-x64-msvc" }[process.platform]}`;

// Flags and configuration each tool documents for what the app does, used when the
// bare command's executable does not match.
const NEST_OPTIONAL = ["@nestjs/websockets", "@nestjs/microservices"];
const RECIPES = {
  "express-ejs": {
    nub: ["--include=views", "--include=public", "--unbundled", "ejs"],
  },
  "nest-server": {
    nub: [...NEST_OPTIONAL.flatMap((p) => ["--external", p]), "--allow-dynamic-import"],
  },
  "better-sqlite3": {
    nub: ["--unbundled", "better-sqlite3"],
  },
  sharp: {
    nub: ["--unbundled", "sharp"],
  },
  "sql-js": {
    nub: ["--unbundled", "sql.js"],
  },
  "worker-threads": {
    nub: ["--include=worker.ts"],
  },
  piscina: {
    nub: ["--unbundled", "piscina", "--include=worker.mjs"],
  },
  "dynamic-import": {
    nub: ["--include=locales", "--allow-dynamic-import"],
  },
  "sibling-files": {
    nub: ["--include=templates"],
  },
  "pino-transport": {
    nub: ["--unbundled", "pino-pretty"],
  },
  "prettier-api": { nub: ["--unbundled", "prettier"] },
  "prettier-cli": {
    nub: ["--include=node_modules/prettier"],
  },
  "typescript-cli": {
    nub: ["--include=node_modules/typescript/lib/*.d.ts"],
  },
  "typescript-native-cli": {
    nub: ["--include=package.json", "--include=node_modules/typescript/package.json", `--include=node_modules/@typescript/typescript-${PLAT}`],
  },
  jsdom: { nub: ["--unbundled", "jsdom"] },
  ink: {
    nub: ["--external", "react-devtools-core"],
  },
  "fork-sibling": {
    nub: ["--include=child.js", "--include=sum.js"],
  },
  opentelemetry: {
    nub: ["--no-minify"],
  },
  re2: {
    nub: ["--unbundled", "re2"],
  },
  "node-pty": {
    nub: ["--unbundled", "node-pty"],
  },
  argon2: {
    nub: ["--unbundled", "@node-rs/argon2"],
  },
  "eslint-cli": {
    nub: ["--external", "jiti", "--allow-dynamic-import", "--include=node_modules/eslint"],
  },
  "rollup-cli": {
    nub: ["--allow-dynamic-import", "--unbundled", ROLLUP_NATIVE],
  },
  "mocha-cli": {
    nub: ["--allow-dynamic-import", "--include=node_modules/mocha"],
  },
  "svgo-cli": {
    nub: ["--unbundled", "css-tree", "--unbundled", "csso", "--allow-dynamic-import", "--include=node_modules/svgo/package.json"],
  },
  bcrypt: {
    nub: ["--unbundled", "bcrypt"],
  },
};

const wanted = (name, all) => (process.env[name] ? process.env[name].split(",").filter((x) => all.includes(x)) : all);

// ------------------------------------------------------------------- tools

const tool = (name, ...rest) => path.join(TOOLS_DIR, name, ...rest);
const bin = {
  nub: tool("nub", "bin", `nub${EXE}`),
};
const npmBin = (pkg, file) => tool("npm", "node_modules", pkg, file);

async function mustExec(cmd, args, opts, timeout = 600_000) {
  const r = await exec(cmd, args, opts, timeout);
  if (r.code !== 0) throw new Error(`${path.basename(cmd)} ${args.join(" ")}: exit ${r.code}\n${r.stdout.slice(-2000)}\n${r.stderr.slice(-4000)}`);
  return r;
}

function findFile(dir, name) {
  return fs.readdirSync(dir, { recursive: true }).map(String).filter((f) => path.basename(f) === name).sort((a, b) => a.length - b.length)[0];
}

async function installTools() {
  const dl = path.join(WORK, "dl");
  fs.mkdirSync(dl, { recursive: true });
  const nubArchive = path.join(dl, `nub.${WIN ? "zip" : "tar.gz"}`);
  await download(`https://github.com/nubjs/nub/releases/download/v${V.nub}/nub-${PLAT}.${WIN ? "zip" : "tar.gz"}`, nubArchive);
  extract(nubArchive, tool("nub"));
  bin.nub = tool("nub", findFile(tool("nub"), `nub${EXE}`));

  fs.mkdirSync(tool("npm"), { recursive: true });
  fs.writeFileSync(tool("npm", "package.json"), '{"private":true}');
  await mustExec(
    NODE,
    [NPM, "install", "--no-audit", "--no-fund", "--save-exact", `typescript@${V.typescript}`, `tsx@${V.tsx}`],
    { cwd: tool("npm"), env: buildEnv },
  );
}

async function versions() {
  const first = async (cmd, args) => (await exec(cmd, args, { cwd: WORK, env: buildEnv }, 60_000)).stdout.trim().split("\n")[0];
  const pkgVersion = (p) => JSON.parse(fs.readFileSync(npmBin(p, "package.json"), "utf8")).version;
  return {
    node: await first(NODE, ["--version"]),
    nub: await first(bin.nub, ["--version"]),
    ...Object.fromEntries(["typescript", "tsx"].map((p) => [p, pkgVersion(p)])),
  };
}

// A build runs its steps in the app directory and leaves one file at `out`.
class BuildError extends Error {
  constructor(kind, result) {
    super(kind);
    this.kind = kind;
    this.result = result;
  }
}

function builder(app, log) {
  const commands = [];
  let seconds = 0;
  const show = (s) => s.replaceAll(LIVE, "$WORK").replaceAll(ARTIFACTS, "$OUT").replaceAll(NODE, "node");
  return {
    dir: app.dir,
    app,
    commands,
    get seconds() {
      return +seconds.toFixed(2);
    },
    note(text) {
      commands.push(show(text));
      log(`# ${show(text)}\n`);
    },
    async run(cmd, args, extra = {}) {
      commands.push(show([cmd, ...args].map((a) => (/[\s"*]/.test(a) ? JSON.stringify(a) : a)).join(" ")));
      log(`$ ${commands.at(-1)}\n`);
      const r = await exec(cmd, args, { cwd: extra.cwd ?? app.dir, env: { ...buildEnv, ...extra.env } }, Math.max(1000, BUILD_TIMEOUT - seconds * 1000));
      seconds += r.seconds;
      log(`${r.stdout}${r.stderr}\n[exit ${r.code ?? r.signal} after ${r.seconds}s]\n`);
      if (r.timedOut) throw new BuildError("build-timeout", r);
      if (r.code !== 0 && !extra.allowFailure) throw new BuildError("build-failed", r);
      return r;
    },
  };
}

const nub = (extra, program = () => bin.nub, env = {}) => async (b, out, recipe) => {
  await b.run(program(), ["compile", b.app.entry, "--out", out, ...extra, ...(recipe ?? [])], { env });
};
const TOOLS = {
  nub: { family: "nub", build: nub([]) },
  "nub-smol": { family: "nub", build: nub(["--smol"]) },
  // A second nub binary, when one is given.
  ...(process.env.NUB_NEXT_BIN && {
    "nub-next": {
      family: "nub",
      build: nub([], () => process.env.NUB_NEXT_BIN, process.env.NUB_NEXT_TEMPLATE ? { __NUB_LAUNCHER_TEMPLATE: process.env.NUB_NEXT_TEMPLATE } : {}),
    },
  }),
  // Local nub builds, as JSON: { id: { bin, template, env } }.
  ...Object.fromEntries(
    Object.entries(JSON.parse(process.env.NUB_BUILDS ?? "{}")).map(([id, t]) => [
      id,
      { family: "nub", build: nub(t.flags ?? [], () => t.bin, { __NUB_LAUNCHER_TEMPLATE: t.template, ...t.env }) },
    ]),
  ),
};

const recipeFor = (app) => RECIPES[app.id]?.nub ?? null;

// --------------------------------------------------------------- outcomes

const ANSI = /\x1b\[[0-9;?]*[A-Za-z]/g;
function errorLine(text) {
  const lines = text
    .replace(ANSI, "")
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && l.length < 1500);
  const hit =
    lines.find((l) => /Check failed|^panic: /.test(l)) ??
    lines.find((l) => /^(uncaught )?[\w.]*(error|exception)\b.*[:\[]/i.test(l) && !/^at /.test(l)) ??
    lines.find((l) => /\b(error|cannot|could not|couldn't|unable|failed|not found|ENOENT|panic|unsupported)\b|✘|TS\d+/i.test(l) && !/^(at |\^|throw )/.test(l)) ??
    lines[0];
  return hit?.slice(0, 400) ?? null;
}

function normalize(text, port) {
  let t = text.replaceAll("\r\n", "\n");
  if (port) t = t.replaceAll(`:${port}`, ":PORT");
  return t
    .replace(/"(time|pid|responseTime|remotePort)":[\d.]+/g, '"$1":0')
    .replace(/"hostname":"[^"]*"/g, '"hostname":""')
    .replace(/"time":"[^"]*"/g, '"time":""')
    .replace(/"stack":"(?:[^"\\]|\\.)*"/g, '"stack":""');
}

const request = (port, [method, url, body]) =>
  new Promise((resolve) => {
    const data = body === undefined ? undefined : JSON.stringify(body);
    const req = http.request(
      { host: "127.0.0.1", port, method, path: url, agent: false, timeout: 10_000, headers: data ? { "content-type": "application/json", "content-length": Buffer.byteLength(data) } : {} },
      (res) => {
        let text = "";
        res.setEncoding("utf8");
        res.on("data", (d) => (text += d));
        res.on("end", () => resolve(`${method} ${url} -> ${res.statusCode} ${res.headers["content-type"] ?? ""}\n${text}\n`));
        res.on("error", (e) => resolve(`${method} ${url} -> ${e.message}\n`));
      },
    );
    req.on("timeout", () => req.destroy(new Error("timeout")));
    req.on("error", (e) => resolve(`${method} ${url} -> ${e.code ?? e.message}\n`));
    req.end(data);
  });

async function serve(app, cmd, args, opts) {
  const t0 = performance.now();
  const p = start(cmd, args, opts);
  let ended = false;
  p.done.then(() => (ended = true));
  let port;
  while (!ended && !port && performance.now() - t0 < RUN_TIMEOUT) {
    port = p.got.stdout.match(/http:\/\/127\.0\.0\.1:(\d+)/)?.[1];
    if (!port) await sleep(20);
  }
  const ready = +((performance.now() - t0) / 1000).toFixed(2);
  let bodies = "";
  if (port) for (const r of app.requests) bodies += await request(port, r);
  let timedOut = !port && !ended;
  await sleep(200); // the last request's log lines
  let stopped = true;
  if (!ended) {
    if (WIN || !port) killTree(p.child);
    else p.child.kill("SIGTERM");
    stopped = await Promise.race([p.done.then(() => true), sleep(10_000).then(() => false)]);
  }
  killTree(p.child);
  const end = await p.done;
  if (!stopped) p.got.stderr += "\n[still running 10 s after SIGTERM]";
  return { ...end, code: stopped ? (WIN && port ? 0 : end.code) : "no-exit", stdout: normalize(p.got.stdout, port) + bodies, stderr: p.got.stderr, timedOut, seconds: ready };
}

// Every invocation of the app once, in a fresh working directory holding only its inputs.
async function runApp(app, cmd, prefix, root, env) {
  env = { ...env, ...app.env };
  const results = [];
  for (const args of app.runs ?? [[]]) {
    const cwd = fs.mkdtempSync(path.join(root, "cwd-"));
    for (const [f, text] of Object.entries(app.inputs ?? {})) fs.writeFileSync(path.join(cwd, f), text);
    const r = app.requests
      ? await serve(app, cmd, prefix, { cwd, env })
      : await exec(cmd, [...prefix, ...args], { cwd, env }, RUN_TIMEOUT);
    const real = fs.realpathSync(cwd);
    results.push({ ...r, stdout: (app.requests ? r.stdout : normalize(r.stdout)).replaceAll(real, "CWD").replaceAll(cwd, "CWD") });
    if (r.timedOut) break;
  }
  return results;
}

function judge(got, want) {
  for (const [i, w] of want.entries()) {
    const g = got[i];
    if (!g) return { status: "crashed", error: "no result" };
    if (g.timedOut) return { status: "run-timeout", error: errorLine(g.stderr || g.stdout) };
    if (g.code === w.code && g.stdout === w.stdout) continue;
    const detail = { invocation: i, exit: g.code ?? g.signal ?? "none", expectedExit: w.code };
    if (g.code !== w.code) return { status: "crashed", ...detail, error: errorLine(g.stderr) ?? errorLine(g.stdout) };
    const a = w.stdout.split("\n");
    const b = g.stdout.split("\n");
    const at = a.findIndex((l, n) => l !== b[n]);
    return { status: "wrong-output", ...detail, error: errorLine(g.stderr), diff: { line: at + 1, expected: a[at]?.slice(0, 300), got: b[at]?.slice(0, 300) } };
  }
  return { status: "ok" };
}

// ------------------------------------------------------------------ matrix

const results = [];
const meta = { platform: PLAT, os: `${os.type()} ${os.release()}`, cpus: os.cpus().length, startedAt: new Date().toISOString(), requested: V };
const save = () => fs.writeFileSync(path.join(OUT, "results.json"), JSON.stringify({ ...meta, results }, null, 1));
const say = (s) => console.log(`${new Date().toISOString().slice(11, 19)} ${s}`);
const detail = process.env.COMPILE_APPS_DETAIL ? say : () => {};

const appIds = wanted("APPS", Object.keys(APPS));
const toolIds = wanted("TOOLS", Object.keys(TOOLS));
const cpus = Math.max(2, Math.min(6, os.cpus().length));

say(`installing tools`);
await installTools();
meta.versions = await versions();
save();

say(`installing ${appIds.length} apps`);
const apps = appIds.map((id) => ({ id, dir: path.join(APPS_DIR, id), ...APPS[id] }));
await pool(apps, 4, async (app) => {
  fs.cpSync(path.join(HERE, "apps", app.id), app.dir, { recursive: true });
  fs.writeFileSync(path.join(app.dir, ".node-version"), `${V.node}\n`);
  await mustExec(NODE, [NPM, "install", "--no-audit", "--no-fund", "--install-strategy=hoisted"], { cwd: app.dir, env: buildEnv });
  const lock = JSON.parse(fs.readFileSync(path.join(app.dir, "package-lock.json"), "utf8"));
  app.packages = Object.keys(lock.packages).length - 1;
});

say(`recording reference output`);
await pool(apps, cpus, async (app) => {
  const root = path.join(RUNS, `reference-${app.id}`);
  fs.mkdirSync(root, { recursive: true });
  let prefix = [path.join(app.dir, app.entry)];
  if (app.reference === "tsc") {
    await mustExec(NODE, [npmBin("typescript", "lib/tsc.js"), "-p", "."], { cwd: app.dir, env: buildEnv });
    prefix = [path.join(app.dir, "dist/main.js")];
  } else if (app.reference === "tsx") {
    prefix = [npmBin("tsx", "dist/cli.mjs"), "--tsconfig", path.join(app.dir, "tsconfig.json"), ...prefix];
  }
  const env = runEnv(root);
  app.expected = await runApp(app, NODE, prefix, root, env);
  for (const [i, r] of app.expected.entries()) {
    const want = app.exits?.[i] ?? 0;
    if (process.env.REFERENCE_ONLY) say(`${app.id} #${i} exit ${r.code}\n${r.stdout}\n${r.stderr}`);
    else if (r.code !== want) throw new Error(`${app.id} on Node: exit ${r.code}, expected ${want}\n${r.stdout}\n${r.stderr}`);
  }
  const again = await runApp(app, NODE, prefix, root, env);
  const stable = judge(again, app.expected).status === "ok";
  results.push({
    app: app.id,
    tool: `reference-${app.reference ?? "node"}`,
    pass: "reference",
    stable,
    packages: app.packages,
    runs: app.expected.map(({ code, stdout, stderr }) => ({ code, stdout: stdout.slice(0, 4000), stderr: stderr.slice(0, 1000) })),
  });
  if (!stable) say(`reference output of ${app.id} is not stable: ${JSON.stringify(judge(again, app.expected))}`);
});
save();
if (process.env.REFERENCE_ONLY) process.exit(0);

async function hide(fn) {
  const away = path.join(WORK, `away-${process.pid}`);
  await move(LIVE, away);
  try {
    return await fn();
  } finally {
    await move(away, LIVE);
  }
}

const trials = new Map();
async function build(app, toolId, pass) {
  const id = `${app.id}.${toolId}.${pass}`;
  const row = { app: app.id, tool: toolId, pass, status: null };
  const logFile = path.join(OUT, "logs", `${id}.log`);
  const log = (s) => fs.appendFileSync(logFile, s);
  const outDir = path.join(ARTIFACTS, id);
  fs.mkdirSync(outDir, { recursive: true });
  const out = path.join(outDir, `app${EXE}`);
  fs.rmSync(path.join(app.dir, ".stage"), { recursive: true, force: true });
  fs.mkdirSync(path.join(app.dir, ".stage"), { recursive: true });
  for (const d of ["dist", "build"]) fs.rmSync(path.join(app.dir, d), { recursive: true, force: true });
  const b = builder(app, log);
  try {
    await TOOLS[toolId].build(b, out, pass === "documented" ? recipeFor(app) : (trials.get(`${app.id}.${pass}`) ?? trials.get(pass)));
    if (!fs.existsSync(out)) throw new BuildError("build-failed", { stderr: "no executable was written", stdout: "" });
    row.bytes = fs.statSync(out).size;
    const others = fs.readdirSync(outDir).filter((f) => f !== path.basename(out));
    if (others.length) row.besides = others;
  } catch (e) {
    if (!(e instanceof BuildError)) {
      log(`${e.stack}\n`);
      e = new BuildError("build-failed", { stderr: String(e.message), stdout: "" });
    }
    row.status = e.kind;
    row.error = errorLine(e.result.stderr) ?? errorLine(e.result.stdout);
    if (e.result.stdout && !/error|cannot|could not|fail/i.test(row.error ?? "")) row.error = errorLine(`${e.result.stderr}\n${e.result.stdout}`);
  }
  row.commands = b.commands;
  row.buildSeconds = b.seconds;
  results.push(row);
  return { row, app, toolId, pass, out, outDir, id, log };
}

const clip = (s) =>
  s
    .split("\n")
    .map((l) => (l.length > 1000 ? `${l.slice(0, 300)} … ${l.slice(-700)}` : l))
    .join("\n")
    .slice(0, 30000);

// What the executable unpacked, and which of those files a run opens.
async function traceFiles({ row }, app, out, root, env) {
  const extracted = fs.readdirSync(root, { recursive: true, withFileTypes: true }).filter((f) => f.isFile() && f.parentPath.includes("/compile-app/"));
  if (!extracted.length) return;
  const rel = (p) => p.replace(/^.*\/compile-app\/[^/]+\//, "");
  row.extracted = extracted.map((f) => [rel(path.join(f.parentPath, f.name)), fs.statSync(path.join(f.parentPath, f.name)).size]);
  const file = path.join(root, "trace");
  await runApp(app, "/usr/bin/strace", ["-f", "-qq", "-s", "4096", "-e", "trace=openat,open,readlink,execve", "-o", file, out], root, env);
  await sleep(300);
  const seen = new Set();
  if (fs.existsSync(file)) for (const m of fs.readFileSync(file, "utf8").matchAll(/"([^"]*\/compile-app\/[^"]*)"[^\n]*\) = [0-9]/g)) seen.add(rel(m[1]));
  row.opened = [...seen];
}

async function runCell(cell) {
  const { row, app, toolId, out, id, log } = cell;
  const root = path.join(RUNS, id);
  fs.mkdirSync(root, { recursive: true });
  // The small shape looks for Node on the machine, so its runs share one user directory.
  const env = runEnv(toolId.endsWith("-smol") ? path.join(RUNS, `${toolId}-user`) : root);
  row.runs = [];
  for (const nth of ["first", "second"]) {
    const got = await runApp(app, out, [], root, env);
    const verdict = judge(got, app.expected);
    row.runs.push({ nth, seconds: got.map((g) => g.seconds), ...verdict });
    for (const [i, g] of got.entries()) log(`\n== ${nth} run, invocation ${i}: exit ${g.code ?? g.signal}, ${g.seconds}s ==\n-- stdout\n${clip(g.stdout)}\n-- stderr\n${clip(g.stderr)}\n`);
  }
  const bad = row.runs.find((r) => r.status !== "ok");
  row.status = bad?.status ?? "ok";
  if (process.env.TRACE_FILES && app.id !== "hello") await traceFiles(cell, app, out, root, env);
  if (bad) {
    row.error = bad.error;
    row.diff = bad.diff;
    row.failedRun = bad.nth;
  }
  cell.env = env;
  cell.root = root;
}

// A failing executable once more with the sources back in place, to tell a missing file
// from anything else.
async function runWithSources({ row, app, out, env, root, log }) {
  const got = await runApp(app, out, [], root, env);
  const verdict = judge(got, app.expected);
  row.withSources = verdict.status;
  log(`\n== with the sources in place: ${verdict.status} ==\n${verdict.status === "ok" ? "" : `${verdict.error}\n`}`);
}

async function pass(batch, name, cells) {
  const byApp = Map.groupBy(cells, (c) => c.app);
  const built = [];
  await pool([...byApp], cpus, async ([app, list]) => {
    for (const { toolId } of list) {
      const cell = await build(app, toolId, name);
      detail(`${cell.id} build ${cell.row.status ?? "ok"} ${cell.row.buildSeconds}s ${cell.row.error ?? ""}`);
      if (cell.row.status) fs.rmSync(cell.outDir, { recursive: true, force: true });
      else built.push(cell);
    }
  });
  say(`batch ${batch}, ${name}: ${built.length} executables to run`);
  await hide(() => pool(built, Math.min(cpus, 4), runCell));
  await pool(built.filter((c) => c.row.status !== "ok"), 4, runWithSources);
  for (const c of built) {
    detail(`${c.id} run ${c.row.status} ${c.row.error ?? ""} ${c.row.withSources ? `(with sources: ${c.row.withSources})` : ""}`);
    if (process.env.KEEP_ARTIFACTS) continue;
    for (const d of [c.outDir, c.root]) fs.rmSync(d, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
  }
  save();
}

// Every tool once on a one-line program, so shared downloads happen before the parallel builds.
{
  say("priming tools");
  const app = { id: "hello", dir: path.join(APPS_DIR, "hello"), entry: "main.js", expected: [{ code: 0, stdout: "hello\n" }] };
  fs.mkdirSync(app.dir, { recursive: true });
  fs.writeFileSync(path.join(app.dir, "main.js"), 'console.log("hello");\n');
  fs.writeFileSync(path.join(app.dir, "package.json"), '{ "name": "app-hello", "version": "1.0.0", "type": "commonjs", "bin": "main.js" }\n');
  fs.writeFileSync(path.join(app.dir, ".node-version"), `${V.node}\n`);
  const built = [];
  for (const toolId of toolIds) built.push(await build(app, toolId, "plain"));
  await hide(async () => {
    for (const c of built) if (!c.row.status) await runCell(c);
  });
  for (const c of built) detail(`${c.id} ${c.row.status} ${c.row.buildSeconds}s ${c.row.error ?? ""}`);
  for (const c of built) for (const d of [c.outDir, c.root]) if (d) fs.rmSync(d, { recursive: true, force: true });
  save();
}

const BATCH = Number(process.env.BATCH ?? 4);
for (let i = 0; i < apps.length; i += BATCH) {
  const batch = apps.slice(i, i + BATCH);
  const label = `${i / BATCH + 1}/${Math.ceil(apps.length / BATCH)}`;
  say(`batch ${label}: ${batch.map((a) => a.id).join(", ")}`);
  await pass(label, "plain", batch.flatMap((app) => toolIds.map((toolId) => ({ app, toolId }))));
  const again = results.filter((r) => r.pass === "plain" && r.status !== "ok" && batch.some((a) => a.id === r.app));
  const cells = [];
  for (const r of again) {
    const app = batch.find((a) => a.id === r.app);
    if (!process.env.PLAIN_ONLY && recipeFor(app)) cells.push({ app, toolId: r.tool });
    else r.documented = "none";
  }
  await pass(label, "documented", cells);
  // Flag sets to try, as JSON: { app: [recipe, ...] }. The next is tried while the program is not right.
  const tries = JSON.parse(process.env.TRY_FLAGS ?? "{}");
  for (let n = 1; n <= Math.max(0, ...Object.values(tries).map((t) => t.length)); n++) {
    const name = `try-${n}`;
    const open = batch.filter((app) => tries[app.id]?.[n - 1] && !results.some((r) => r.app === app.id && r.pass.startsWith("try-") && r.status === "ok"));
    for (const app of open) trials.set(`${app.id}.${name}`, tries[app.id][n - 1]);
    await pass(label, name, open.map((app) => ({ app, toolId: toolIds[0] })));
    for (const r of results) if (r.pass === name) r.flags = tries[r.app][n - 1];
  }
  // Drops one flag at a time while the program stays right, which leaves the flags it needs.
  for (const toolId of toolIds.filter((t) => t === process.env.MINIMIZE)) {
    for (const app of batch) {
      const documented = results.find((r) => r.pass === "documented" && r.app === app.id && r.tool === toolId);
      if (documented?.status !== "ok") continue;
      let groups = [];
      for (const f of recipeFor(app)) {
        if (!f.startsWith("--") && /^--(unbundled|external)$/.test(groups.at(-1)?.[0] ?? "")) groups.at(-1).push(f);
        else groups.push([f]);
      }
      for (const group of [...groups]) {
        const rest = groups.filter((g) => g !== group);
        if (!rest.length) break;
        const name = `without-${results.length}`;
        trials.set(name, rest.flat());
        await pass(label, name, [{ app, toolId }]);
        const row = results.find((r) => r.pass === name);
        row.dropped = group.join(" ");
        if (row.status === "ok") groups = rest;
      }
      documented.needs = groups.map((g) => g.join(" "));
      say(`${app.id} needs ${documented.needs.join(" ")}`);
      save();
    }
  }
}
meta.finishedAt = new Date().toISOString();
save();
say(`done: ${results.length} rows`);
if (!process.env.KEEP_ARTIFACTS) fs.rmSync(WORK, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
process.exit(0);
