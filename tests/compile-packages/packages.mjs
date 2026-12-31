// Imports and requires npm packages, compiled and under Node, and prints what differs.
//   node tests/compile-packages/packages.mjs <folder in the temp dir> <from> <to> <nub>
// `from` and `to` count in the list of the most downloaded packages. PACKAGES=a,b names them instead.
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { requireDisposableHost, sandboxUserEnv } from "../lib/host-guard.mjs";

requireDisposableHost("package installs and compiled programs");
const [folder, from, to, nub] = process.argv.slice(2);
fs.mkdirSync(folder, { recursive: true });
const root = fs.realpathSync.native(folder);
const win = process.platform === "win32";
const exe = win ? ".exe" : "";
const node = process.execPath;
const nodeDir = path.dirname(node);
const target = process.versions.node;
const deadline = Date.now() + 60_000 * Number(process.env.MINUTES ?? 40);
const parallel = Number(process.env.PARALLEL ?? os.availableParallelism());
const describe = fs.readFileSync(path.join(import.meta.dirname, "describe.txt"), "utf8");
const npmCli = [
  path.join(nodeDir, "node_modules/npm/bin/npm-cli.js"),
  path.join(nodeDir, "../lib/node_modules/npm/bin/npm-cli.js"),
].find((at) => fs.existsSync(at));
const began = Date.now();
const say = (text) => fs.writeSync(1, `[${Math.round((Date.now() - began) / 1000)}s] ${text}\n`);
const make = (dir) => (fs.mkdirSync(dir, { recursive: true }), dir);

const app = make(path.join(root, "app"));
const away = path.join(root, "away");
const programs = make(path.join(root, "programs"));
const runs = make(path.join(root, "runs"));

// What a program finds on somebody's machine: a home, a temp folder, and Node on PATH.
const system = Object.fromEntries(
  ["SystemRoot", "SystemDrive", "windir", "ComSpec", "PATHEXT", "ProgramData", "ProgramFiles", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE"]
    .filter((name) => win && process.env[name])
    .map((name) => [name, process.env[name]]),
);
const systemPath = win
  ? [`${process.env.SystemRoot}\\System32`, process.env.SystemRoot, `${process.env.SystemRoot}\\System32\\WindowsPowerShell\\v1.0`]
  : ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
function envIn(at, more = {}) {
  const home = make(path.join(at, "home"));
  const temp = make(path.join(at, "tmp"));
  const own = win
    ? { USERPROFILE: home, APPDATA: make(path.join(home, "AppData/Roaming")), LOCALAPPDATA: make(path.join(home, "AppData/Local")), TEMP: temp, TMP: temp }
    : { HOME: home, TMPDIR: temp, LANG: "en_US.UTF-8" };
  return { ...system, ...own, PATH: [nodeDir, ...systemPath].join(path.delimiter), NO_COLOR: "1", NODE_ENV: "production", ...more };
}
const buildEnv = {
  ...sandboxUserEnv(path.join(root, "build-user")),
  NO_COLOR: "1",
  NODE_ENV: "production",
  npm_config_fund: "false",
  npm_config_audit: "false",
  npm_config_update_notifier: "false",
};

function kill(child) {
  try {
    if (win) spawn("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore", windowsHide: true });
    else process.kill(-child.pid, "SIGKILL");
  } catch {}
}
function start(program, args, { cwd, env, ms }) {
  return new Promise((resolve) => {
    let out = "";
    let err = "";
    let late = false;
    let ended = false;
    const since = Date.now();
    const child = spawn(program, args, { cwd, env, detached: !win, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
    const end = (code, signal) => {
      if (ended) return;
      ended = true;
      clearTimeout(timer);
      if (!win) kill(child);
      child.stdout?.destroy();
      child.stderr?.destroy();
      resolve({ code: late ? "TIMEOUT" : (signal ?? code), out, err, ms: Date.now() - since });
    };
    const timer = setTimeout(() => {
      late = true;
      kill(child);
      setTimeout(() => end(null), 3000);
    }, ms);
    child.stdout?.setEncoding("utf8").on("data", (data) => (out += out.length < 1e6 ? data : ""));
    child.stderr?.setEncoding("utf8").on("data", (data) => (err += err.length < 1e6 ? data : ""));
    child.on("error", (error) => ((err += error.message), end("SPAWN")));
    child.on("exit", (code, signal) => setTimeout(() => end(code, signal), 2500));
    child.on("close", end);
  });
}
async function remove(at) {
  await fs.promises.rm(at, { recursive: true, force: true, maxRetries: 20, retryDelay: 200 }).catch((error) => say(`left ${at}: ${error.code}`));
}
async function move(a, b) {
  for (let i = 0; ; i++) {
    try {
      return fs.renameSync(a, b);
    } catch (error) {
      if (i === 60) throw error;
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
  }
}
async function each(items, work) {
  const left = [...items];
  await Promise.all(Array.from({ length: parallel }, async () => {
    while (left.length) await work(left.shift());
  }));
}

// The packages.
const list = make(path.join(root, "list"));
fs.writeFileSync(path.join(list, "package.json"), "{}");
const released = path.join(list, `node_modules/@nubjs/nub-${process.platform}-${process.arch}/bin/nub${exe}`);
{
  const got = await start(node, [npmCli, "install", "--ignore-scripts", "npm-high-impact", "@nubjs/nub@0.11.9"], { cwd: list, env: buildEnv, ms: 300_000 });
  if (got.code !== 0) throw new Error(got.err);
  if (!win) fs.chmodSync(released, 0o755);
}
const { npmTopDownloads } = await import(pathToFileURL(path.join(list, "node_modules/npm-high-impact/index.js")).href);
const skipped =
  /^@types\/|^(npm|corepack|puppeteer|playwright|playwright-core|cypress|electron|nx|fsevents|deasync)$|^@(esbuild|rollup|swc|img|next|oxc-parser|parcel|napi-rs|nx|rspack|unrs|tailwindcss|biomejs|turbo|rolldown|sentry)\/.*(linux|darwin|win32|freebsd|android|openbsd|netbsd|sunos|aix|wasm)/;
const wanted = process.env.PACKAGES?.split(",") ?? [...new Set(npmTopDownloads.slice(Number(from), Number(to)))].filter((name) => !skipped.test(name));
fs.writeFileSync(
  path.join(app, "package.json"),
  // Optional, so that a package for another system is left out and doesn't stop the install.
  JSON.stringify({ name: "packages", version: "3.4.5", private: true, optionalDependencies: Object.fromEntries(wanted.map((name) => [name, "latest"])) }),
);
{
  const got = await start(node, [npmCli, "install", "--no-package-lock", "--legacy-peer-deps", "--loglevel=error"], { cwd: app, env: buildEnv, ms: 900_000 });
  say(`install: ${got.code} ${got.code ? got.err.slice(0, 1500) : ""}`);
}
const have = wanted.filter((name) => fs.existsSync(path.join(app, "node_modules", name, "package.json")));
say(`${have.length} of ${wanted.length} packages; not there: ${wanted.filter((name) => !have.includes(name)).join(" ").slice(0, 1500)}`);

/** Every way a folder can be spelled in what a program prints. */
const spellings = (at) => {
  const url = pathToFileURL(at).href;
  const plain = [url, at, at.replaceAll("\\", "/")];
  return [...new Set([...plain.map((one) => JSON.stringify(one).slice(1, -1)), ...plain])];
};
function plainly(text, places) {
  for (const [at, name] of places) for (const one of spellings(at)) text = text.replaceAll(one, name);
  return text
    .replace(/(file:\/\/)?\/?N:(\/|\\\\|\\)\$nub/g, "<APP>")
    .replace(/[^\s"',=(]*nub(\/|\\\\|\\)compile-app(\/|\\\\|\\)[0-9a-f]+/g, "<APP>");
}
const said = (out) =>
  Object.fromEntries(
    out
      .split("\n")
      .filter((line) => line.startsWith("@@"))
      .map((line) => [line.slice(2, line.indexOf(" ")), line.slice(line.indexOf(" ") + 1)]),
  );
async function run(program, args, values, tag) {
  const at = make(path.join(runs, tag));
  // A pipe can lose what is still in it when the program exits, except on Linux.
  const told = path.join(at, "told.txt");
  const got = await start(program, args, { cwd: make(path.join(at, "cwd")), env: envIn(at, { SWEEP_VALUES: values ? "1" : "0", SWEEP_TOLD: told }), ms: 40_000 });
  got.out = fs.existsSync(told) ? fs.readFileSync(told, "utf8") : "";
  const places = [[at, "<ROOT>"], [program, "<EXE>"], [app, "<APP>"], [away, "<APP>"], [os.hostname(), "<HOST>"]];
  const lines = Object.fromEntries(Object.entries(said(got.out)).map(([name, value]) => [name, plainly(value, places)]));
  await remove(at);
  return { code: got.code, lines, err: plainly(got.err, places).split("\n").filter((line) => line.trim()).slice(0, 8), ms: got.ms };
}
const same = (a, b) => a.code === b.code && JSON.stringify(a.lines) === JSON.stringify(b.lines);

const results = {};
const shapes = { plain: [], smol: ["--smol"] };
async function compile(which, entry, out, flags) {
  const env = { ...buildEnv };
  if (which === released) delete env.__NUB_LAUNCHER_TEMPLATE;
  const got = await start(which, ["compile", entry, "--target", target, "--out", out, ...flags], { cwd: app, env, ms: 240_000 });
  if (got.code === 0 && fs.existsSync(out)) return { ms: got.ms, mb: fs.statSync(out).size / 1e6 };
  const text = (got.out + got.err).replace(/\x1b\[[0-9;]*m/g, "");
  return { v: got.code === "TIMEOUT" ? "build timeout" : "refused", why: text.split("\n").filter((line) => line.trim() && !/^nub \d|Using Node/.test(line)).slice(0, 9).join("\n") };
}
function judge(node, got, built) {
  const more = { mb: built.mb, t: built.ms, start: got.ms };
  if (same(node, got)) return { v: "right", ...more };
  const bad = [...new Set([...Object.keys(node.lines), ...Object.keys(got.lines)])].filter((name) => node.lines[name] !== got.lines[name]);
  const cut = (a, b) => {
    if (a === undefined) return "<nothing>";
    let i = 0;
    while (b !== undefined && i < a.length && a[i] === b[i]) i++;
    return (i > 40 ? "…" : "") + a.slice(Math.max(0, i - 40), i + 160);
  };
  return {
    v: got.code !== node.code || bad.some((name) => name !== "ns" && name !== "esModule") ? "wrong" : bad.includes("ns") ? "names" : "flag",
    ...more,
    code: got.code,
    bad,
    diff: bad.slice(0, 3).map((name) => `${name}\n      node ${cut(node.lines[name], got.lines[name])}\n      exe  ${cut(got.lines[name], node.lines[name])}`),
    err: got.code !== 0 ? got.err : [],
  };
}

// One program for `import` and one for `require`, with what Node says of it.
const words = new Set(
  "await break case catch class const continue debugger default delete do else enum export extends false finally for function if implements import in instanceof interface let new null package private protected public return static super switch this throw true try typeof var void while with yield eval arguments".split(" "),
);
fs.writeFileSync(
  path.join(app, "names.mjs"),
  'import fs from "node:fs"; const m = await import(process.argv[2]); fs.writeFileSync(process.argv[3], JSON.stringify(Object.keys(m))); process.exit(0);',
);
async function prepare(name) {
  const tag = name.replace(/[@/]/g, "_");
  const quoted = JSON.stringify(name);
  const probe = make(path.join(runs, `names-${tag}`));
  const names = path.join(probe, "names.json");
  await start(node, [path.join(app, "names.mjs"), name, names], { cwd: app, env: envIn(probe), ms: 40_000 });
  const keys = fs.existsSync(names) ? JSON.parse(fs.readFileSync(names, "utf8")) : null;
  await remove(probe);
  const sources = [
    ["req", ".cjs", `${describe}const m = require(${quoted});\n__say("module", () => m);\n__say("esModule", () => m && m.__esModule);\nprocess.exit(0);\n`],
  ];
  if (keys) {
    const named = keys.filter((key) => key !== "default" && /^[A-Za-z_$][\w$]*$/.test(key) && !words.has(key)).slice(0, 60);
    const own = keys.includes("default");
    const taken = [...(own ? ["default as __def"] : []), ...named.map((key, i) => `${key} as __n${i}`)];
    sources.push([
      "imp",
      ".mjs",
      `import * as ns from ${quoted};\n${taken.length ? `import { ${taken.join(", ")} } from ${quoted};\n` : ""}${describe}` +
        (own ? '__say("default", () => __def);\n' : "") +
        (named.length ? `__say("named", () => ({ ${named.map((key, i) => `${JSON.stringify(key)}: __n${i}`).join(", ")} }));\n` : "") +
        '__say("ns", () => Object.fromEntries(Object.keys(ns).sort().map((k) => [k, typeof ns[k]])));\nprocess.exit(0);\n',
    ]);
  }
  const ready = [];
  for (const [form, ending, source] of sources) {
    const id = `${form}-${tag}`;
    const file = path.join(app, id + ending);
    fs.writeFileSync(file, source);
    const result = (results[`${form} ${name}`] = { pkg: name, form, v: "done" });
    let values = true;
    let reference = await run(node, [file], true, `${id}-a`);
    if (!same(reference, await run(node, [file], true, `${id}-b`))) {
      values = false;
      reference = await run(node, [file], false, `${id}-c`);
      if (!same(reference, await run(node, [file], false, `${id}-d`))) {
        result.v = "unstable on Node";
        continue;
      }
    }
    if (reference.code !== 0) {
      result.v = "fails on Node";
      result.why = reference.err.find((line) => /Error/.test(line))?.slice(0, 200);
      continue;
    }
    ready.push({ id, file, values, reference, result });
  }
  return ready;
}

// A program must not find the project it was built from, so the programs of a batch are built, the
// project is moved away, and then they run.
async function check(which, asked) {
  const built = [];
  await each(asked, async ({ one, shape }) => {
    const out = path.join(programs, `${one.id}-${shape}${exe}`);
    built.push({ one, shape, out, build: await compile(which, one.file, out, shapes[shape]) });
  });
  await move(app, away);
  await each(built, async ({ one, shape, out, build }) => {
    const verdict = build.v ? build : judge(one.reference, await run(out, [], one.values, `${one.id}-${shape}`), build);
    if (which === released) one.result[shape].old = verdict;
    else one.result[shape] = verdict;
    await remove(out);
  });
  await move(away, app);
}

{
  // The first build for each Node keeps a packed copy of it, which takes a while.
  fs.writeFileSync(path.join(app, "first.mjs"), 'import fs from "node:fs"; console.log(fs.existsSync(import.meta.dirname));');
  const got = await compile(nub, "first.mjs", path.join(programs, `first${exe}`), ["--include", "package.json"]);
  say(`first build: ${JSON.stringify(got)}`);
}
const left = [...have];
const save = () => fs.writeFileSync(path.join(root, "results.json"), JSON.stringify(results));
while (left.length && Date.now() < deadline) {
  const batch = left.splice(0, parallel * 4);
  const ready = [];
  await each(batch, async (name) => ready.push(...(await prepare(name))));
  await check(nub, ready.flatMap((one) => Object.keys(shapes).map((shape) => ({ one, shape }))));
  const wrong = ready.flatMap((one) => Object.keys(shapes).filter((shape) => one.result[shape].v !== "right").map((shape) => ({ one, shape })));
  if (wrong.length) await check(released, wrong);
  save();
  say(`${have.length - left.length} of ${have.length}`);
}
save();
if (left.length) say(`out of time before ${left.length} packages`);

const count = {};
const add = (what) => (count[what] = (count[what] ?? 0) + 1);
const rank = { right: 4, flag: 3, names: 2, refused: 1, "build timeout": 1, wrong: 0 };
const worse = [];
const other = [];
for (const [id, result] of Object.entries(results)) {
  if (result.v !== "done") {
    add(result.v);
    continue;
  }
  for (const shape of Object.keys(shapes)) {
    const now = result[shape];
    if (!now) continue;
    add(`${shape} ${now.v}`);
    if (now.v === "right") continue;
    const text = (now.why ?? [...(now.diff ?? []), ...(now.err ?? [])].join("\n    ")).slice(0, 900).replace(/\n/g, "\n    ");
    (rank[now.old?.v] > rank[now.v] ? worse : other).push(`${id} [${shape}] ${now.v}${now.code ? ` exit ${now.code}` : ""} | 0.11.9: ${now.old?.v}\n    ${text}`);
  }
}
console.log(count);
console.log(`\n#### worse than 0.11.9: ${worse.length}\n${worse.join("\n")}`);
console.log(`\n#### unlike Node in both: ${other.length}\n${other.join("\n")}`);
process.exit(worse.some((line) => /\] (wrong|refused|build)/.test(line)) ? 1 : 0);
