// node run.mjs <nub> <Node's executable> <its version> <work directory>
//
// Each program in `src` runs under Node and compiled, in every shape, and prints one line
// for each thing it does with a child process. The lines have to agree. What names the
// executable or a flag that Nub adds is replaced first.
import { spawn } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import { requireDisposableHost, sandboxUserEnv } from "../../lib/host-guard.mjs";

requireDisposableHost("the child process checks run compiled programs and download a Node");
const [NUB, REAL, version, work] = process.argv.slice(2).map((arg) => (arg.includes("/") ? path.normalize(arg) : arg));
const here = path.dirname(fileURLToPath(import.meta.url));
const windows = process.platform === "win32";
const src = path.join(work, "src");
const disk = path.join(work, "disk");

fs.cpSync(path.join(here, "src"), src, { recursive: true });
fs.cpSync(path.join(here, "disk"), disk, { recursive: true });
fs.mkdirSync(path.join(disk, "node_modules"));
fs.renameSync(path.join(disk, "dep"), path.join(disk, "node_modules", "dep"));
fs.renameSync(path.join(src, "packages"), path.join(src, "node_modules"));
fs.writeFileSync(path.join(src, ".node-version"), `${version}\n`);
fs.writeFileSync(path.join(src, "package.json"), '{"private":true}');
fs.writeFileSync(path.join(src, "note.txt"), "x");

const shapes = { plain: [], unpacked: ["--include", "note.txt"], smol: ["--smol"] };
const programs = {
  "kids.mjs": ["plain", "unpacked", "smol"],
  "cjs.cjs": ["plain", "unpacked", "smol"],
  "late.mjs": ["plain", "smol"],
  "server.mjs": ["plain", "unpacked", "smol"],
  "asks.mjs": ["plain", "unpacked", "smol"],
  "shared.mjs": ["smol"],
};
const flags = { "shared.mjs": ["one", "two", "both"].flatMap((name) => ["--unbundled", name]) };

function envFor(name) {
  const env = sandboxUserEnv(path.join(work, "env", name.replace(/\W+/g, "_")));
  const key = Object.keys(env).find((name) => name.toUpperCase() === "PATH");
  env[key] = path.dirname(REAL) + path.delimiter + env[key];
  for (const name of Object.keys(env)) if (/^(NODE_|GITHUB_|ACTIONS_|RUNNER_)/.test(name)) delete env[name];
  return Object.assign(env, { DISK: disk, REAL, GITHUB_ACTIONS: "true" });
}

function run(command, args, env, ms) {
  return new Promise((resolve) => {
    const child = spawn(command, args, { env, cwd: src, stdio: ["ignore", "pipe", "pipe"], detached: !windows });
    let out = "";
    let err = "";
    const timer = setTimeout(() => {
      err += `\nstopped after ${ms} ms`;
      if (windows) spawn("taskkill", ["/pid", String(child.pid), "/t", "/f"]);
      else process.kill(-child.pid, "SIGKILL");
    }, ms);
    child.stdout.on("data", (data) => (out += data));
    child.stderr.on("data", (data) => (err += data));
    child.on("error", (error) => resolve({ out, err: String(error), code: -1 }));
    child.on("close", (code) => {
      clearTimeout(timer);
      resolve({ out, err, code });
    });
  });
}

// Flags that `nub` gives every program.
const added = /^--(disable-warning|experimental-|js-|require=.*nub|no-experimental|harmony|enable-source-maps)/;

function cleaned(value, program, key) {
  if (typeof value === "string") {
    if (key === "options") {
      value = value.split(" ").filter((flag) => !added.test(flag.replace(/^"/, ""))).join(" ");
      if (value === "") return null;
    }
    for (const name of [program, REAL]) value = value.split(name).join("NODE");
    return value
      .replace(/(?:\/|[A-Za-z]:\\)\S*nub\S*[\\/]bin[\\/]node/g, "NODE")
      .replace(/(?:\/|[A-Za-z]:\\)\S*[\\/]compile-node[\\/][^\\/\s]+[\\/]node(?:\.exe)?/g, "NODE")
      .replace(/(?:\/|[A-Za-z]:\\)\S*nub[\\/]node[\\/][^\\/\s]+[\\/]node\.exe/g, "NODE")
      .split(src)
      .join("SRC");
  }
  if (Array.isArray(value)) {
    return value
      .filter((item) => typeof item !== "string" || !added.test(item))
      .map((item) => cleaned(item, program));
  }
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, cleaned(item, program, key)]));
  }
  return value;
}

function answers({ out }, program) {
  const lines = out.split("\n").filter((line) => line.includes("\t"));
  return new Map(
    lines.map((line) => {
      const [name, json] = line.split("\t");
      return [name, JSON.stringify(cleaned(JSON.parse(json), program))];
    }),
  );
}

// Where two answers part, one line for each place.
function apart(wanted, got, at = "") {
  if (wanted === null || got === null || typeof wanted !== "object" || typeof got !== "object") {
    const short = (value) => String(JSON.stringify(value)).slice(0, 500);
    return short(wanted) === short(got) ? [] : [`${at || "it"}: node ${short(wanted)}\n${" ".repeat(9)}here ${short(got)}`];
  }
  const keys = new Set([...Object.keys(wanted), ...Object.keys(got)]);
  return [...keys].flatMap((key) => apart(wanted[key], got[key], `${at}.${key}`));
}

let same = 0;
let different = 0;
const only = process.env.KIT_ONLY?.split(",");
for (const [file, list] of Object.entries(programs)) {
  if (only && !only.includes(file)) continue;
  const reference = await run(REAL, [file], envFor(`node-${file}`), 180_000);
  const wanted = answers(reference, REAL);
  if (reference.code !== 0 || wanted.size === 0) {
    console.log(`${file} under Node: exit ${reference.code} ${reference.err.slice(0, 600)}`);
  }
  for (const shape of list) {
    const binary = path.join(work, `${file}-${shape}${windows ? ".exe" : ""}`);
    const build = await run(NUB, ["compile", file, "--out", binary, ...shapes[shape], ...(flags[file] ?? [])], envFor(`build-${shape}`), 400_000);
    if (build.code !== 0) {
      different++;
      console.log(`${version} ${shape} ${file}: the build failed, ${build.err.slice(-900)}`);
      continue;
    }
    const megabytes = (fs.statSync(binary).size / 1e6).toFixed(0);
    const ran = await run(binary, [], envFor(`run-${shape}-${file}`), 240_000);
    const got = answers(ran, binary);
    let agreed = 0;
    const others = [];
    for (const [name, answer] of wanted) {
      if (got.get(name) === answer) agreed++;
      else others.push(`   ${name}\n      ${apart(JSON.parse(answer), JSON.parse(got.get(name) ?? "null")).join("\n      ")}`);
    }
    same += agreed;
    different += wanted.size - agreed;
    console.log(`${version} ${shape} (${megabytes} MB) ${file}: ${agreed} of ${wanted.size} as under Node`);
    if (ran.code !== reference.code) console.log(`   exit ${ran.code}, under Node ${reference.code}`);
    for (const other of others) console.log(other);
    if (ran.err.trim() !== "" && ran.err !== reference.err) console.log(`   stderr: ${ran.err.trim().slice(0, 700)}`);
  }
}
console.log(`${version}: ${same} answers as under Node, ${different} others`);
