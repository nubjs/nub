// Compiles a few programs with two builds of nub, checks that both artifacts print the
// same thing, and records first-run and repeat-run times as JSON.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";

const [, , builtNub, outDir] = process.argv;
const RELEASE = process.env.NUB_RELEASE ?? "0.11.5";
const WIN = process.platform === "win32";
const EXE = WIN ? ".exe" : "";
const NODE_VERSION = "26.15.1";
// Inside the user profile: a compiled program refuses a cache other accounts can replace.
const work = fs.mkdtempSync(path.join(os.homedir(), "compile-cells-"));
fs.mkdirSync(outDir, { recursive: true });
const dir = (name) => {
  const at = path.join(work, name);
  fs.mkdirSync(at, { recursive: true, mode: 0o700 });
  return at;
};
const env = {
  ...process.env,
  HOME: dir("home"),
  USERPROFILE: dir("home"),
  LOCALAPPDATA: dir("localappdata"),
  APPDATA: dir("appdata"),
  XDG_CACHE_HOME: dir("cache"),
  XDG_DATA_HOME: dir("data"),
  XDG_CONFIG_HOME: dir("config"),
  TMPDIR: dir("tmp"),
  TEMP: dir("tmp"),
  TMP: dir("tmp"),
};
delete env.__NUB_LAUNCHER_TEMPLATE;
const sh = (file, args, options = {}) => {
  const ran = spawnSync(file, args, { encoding: "utf8", env, maxBuffer: 1 << 28, ...options });
  return { status: ran.status, out: `${ran.stdout ?? ""}${ran.stderr ?? ""}${ran.error ?? ""}` };
};
const must = (label, ran) => {
  if (ran.status !== 0) throw new Error(`${label}: exit ${ran.status}\n${ran.out.slice(-3000)}`);
  return ran;
};

const app = dir("app");
fs.writeFileSync(path.join(app, ".node-version"), NODE_VERSION);
fs.writeFileSync(
  path.join(app, "package.json"),
  JSON.stringify({
    type: "module",
    dependencies: { chalk: "5.6.2", commander: "15.1.0", express: "5.2.1", fastify: "5.6.2", prettier: "3.7.4", typescript: "6.0.3", zod: "4.1.13" },
  }),
);
must("npm install", sh(WIN ? "npm.cmd" : "npm", ["install", "--no-audit", "--no-fund", "--ignore-scripts"], { cwd: app, shell: WIN }));
const tools = dir("tools");
fs.writeFileSync(path.join(tools, "package.json"), "{}");
must("nub install", sh(WIN ? "npm.cmd" : "npm", ["install", `@nubjs/nub@${RELEASE}`, "--no-audit", "--no-fund"], { cwd: tools, shell: WIN }));
const releasePackage = fs.readdirSync(path.join(tools, "node_modules", "@nubjs")).find((name) => name.startsWith("nub-"));
const released = path.join(tools, "node_modules", "@nubjs", releasePackage, "bin", `nub${EXE}`);

const request = (listen) => `
${listen}
get({ host: "127.0.0.1", port, path: "/items/7", agent: false }, (r) => {
  let body = ""; r.on("data", (c) => (body += c));
  r.on("end", () => { console.log(body); process.exit(0); });
});`;
const programs = {
  hello: { code: `const word: string = "hello"; console.log(word, process.argv.length);` },
  cli: {
    code: `import { Command } from "commander"; import chalk from "chalk"; import { z } from "zod";
const program = new Command("greeter");
program.command("greet").argument("<name>").option("--times <n>", "how many", "1").action((name: string, raw: unknown) => {
  const { times } = z.object({ times: z.coerce.number().int() }).parse(raw); console.log(chalk.green("hello, " + name), times); });
program.parse();`,
    args: ["greet", "Ada", "--times", "3"],
  },
  express: {
    code: request(`import express from "express"; import { get } from "node:http"; import { once } from "node:events";
const app = express(); app.get("/items/:id", (q: any, r: any) => r.json({ id: q.params.id }));
const s = app.listen(0, "127.0.0.1"); await once(s, "listening"); const port = (s.address() as any).port;`),
  },
  server: {
    code: request(`import fastify from "fastify"; import { get } from "node:http";
const app = fastify(); app.get("/items/:id", async (q: any) => ({ id: q.params.id }));
await app.listen({ port: 0, host: "127.0.0.1" }); const port = (app.server.address() as any).port;`),
  },
  prettier: {
    code: `import * as prettier from "prettier/standalone"; import * as babel from "prettier/plugins/babel"; import * as estree from "prettier/plugins/estree";
console.log(await prettier.format("const a={b:1,c:[1,2,3]}", { parser: "babel", plugins: [babel, estree as any] }));`,
  },
  typescript: { code: `import ts from "typescript"; console.log(ts.version, ts.transpile("const a:number=1"));` },
  fork: {
    code: `import { fork } from "node:child_process"; import cluster from "node:cluster"; import { once } from "node:events"; import path from "node:path";
if (cluster.isPrimary && process.argv[2] !== "again") {
  for (const [what, ...rest] of [[path.join(import.meta.dirname, "x"), ["again"]], [process.argv[1], ["again"]], [process.env.DISK, ["a b"]]] as any[]) {
    if (what.endsWith("x")) continue;
    const child = fork(what, rest[0]); const [message] = await once(child, "message"); console.log(JSON.stringify(message)); await once(child, "exit");
  }
  const worker = cluster.fork({ TAG: "w" }); const [said] = await once(worker, "message"); console.log(JSON.stringify(said)); await once(worker, "exit");
} else process.send!({ again: process.argv[2] ?? null, worker: process.env.TAG ?? null }, () => process.disconnect());`,
  },
};
const disk = path.join(work, "disk.cjs");
fs.writeFileSync(disk, `process.send({ disk: process.argv.slice(2), main: require.main === module }, () => process.disconnect());`);
env.DISK = disk;

const bin = dir("bin");
const result = { platform: `${process.platform}-${process.arch}`, cpu: os.cpus()[0].model, cpus: os.cpus().length, programs: {} };
let failed = 0;
const quantile = (values, p) => values.toSorted((a, b) => a - b)[Math.floor((values.length - 1) * p)];
const summary = (values) => ({ n: values.length, median: quantile(values, 0.5), q1: quantile(values, 0.25), q3: quantile(values, 0.75) });
const clearCaches = () => {
  for (const at of [env.XDG_CACHE_HOME, env.LOCALAPPDATA, env.TMPDIR]) {
    for (const entry of fs.readdirSync(at)) {
      try { fs.rmSync(path.join(at, entry), { recursive: true, force: true, maxRetries: 5, retryDelay: 50 }); } catch {}
    }
  }
};

const names = (process.env.PROGRAMS ?? Object.keys(programs).join(",")).split(",");
for (const name of names) {
  const { code, args = [] } = programs[name];
  fs.writeFileSync(path.join(app, `${name}.ts`), code);
  const entry = (result.programs[name] = { builds: {}, first: {}, warm: {} });
  const artifacts = {};
  for (const [label, nub] of [["release", released], ["branch", builtNub]]) {
    const out = path.join(bin, `${name}-${label}${EXE}`);
    const template = label === "branch" ? { __NUB_LAUNCHER_TEMPLATE: process.env.__NUB_LAUNCHER_TEMPLATE } : {};
    const began = performance.now();
    const built = sh(nub, ["compile", `${name}.ts`, "--out", out], { cwd: app, env: { ...env, ...template } });
    entry.builds[label] = { ok: built.status === 0, ms: performance.now() - began, bytes: fs.existsSync(out) ? fs.statSync(out).size : null, extracted: /extracted on first run/.test(built.out) };
    if (built.status !== 0) { failed++; console.log(`${name} ${label}: build failed\n${built.out.slice(-2000)}`); continue; }
    artifacts[label] = out;
  }
  const printed = {};
  for (const [label, file] of Object.entries(artifacts)) {
    const seen = new Set();
    for (let i = 0; i < 3; i++) { const ran = sh(file, args, { cwd: work }); seen.add(`exit ${ran.status}\n${ran.out.replaceAll(`${name}-${label}`, name)}`); }
    printed[label] = [...seen];
  }
  const same = JSON.stringify(printed.release) === JSON.stringify(printed.branch) && printed.branch?.length === 1 && printed.branch[0].startsWith("exit 0");
  entry.same = same;
  if (!same) { failed++; console.log(`${name}: output differs\n${JSON.stringify(printed, null, 1).slice(0, 4000)}`); }
  const time = (file) => {
    const began = performance.now();
    const ran = spawnSync(file, args, { env, cwd: work, stdio: "ignore" });
    if (ran.status !== 0) { failed++; console.log(`${name}: a timed run exited ${ran.status}`); }
    return performance.now() - began;
  };
  const warm = { release: [], branch: [] };
  for (let round = 0; round < 25; round++) {
    const order = round % 2 ? ["release", "branch"] : ["branch", "release"];
    for (const label of order) if (artifacts[label]) warm[label].push(time(artifacts[label]));
  }
  const first = { release: [], branch: [] };
  for (let round = 0; round < 6; round++) {
    const order = round % 2 ? ["release", "branch"] : ["branch", "release"];
    for (const label of order) {
      if (!artifacts[label]) continue;
      clearCaches();
      const fresh = path.join(bin, `fresh-${round}-${label}${EXE}`);
      fs.copyFileSync(artifacts[label], fresh);
      first[label].push(time(fresh));
      fs.rmSync(fresh, { force: true, maxRetries: 10, retryDelay: 50 });
    }
  }
  for (const label of ["release", "branch"]) { if (!artifacts[label]) continue; entry.warm[label] = summary(warm[label]); entry.first[label] = summary(first[label]); }
  console.log(`${name}: ${same ? "same output" : "DIFFERENT OUTPUT"}`);
  fs.writeFileSync(path.join(outDir, "cells.json"), JSON.stringify(result, null, 1));
}
process.exit(failed ? 1 : 0);
