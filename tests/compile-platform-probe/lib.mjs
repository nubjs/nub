// What `time.mjs` and `unpacked.mjs` share.
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import { requireDisposableHost, sandboxUserEnv } from "../lib/host-guard.mjs";

requireDisposableHost("the probe installs packages and runs compiled programs");

export const windows = process.platform === "win32";
export const mac = process.platform === "darwin";
export const here = path.dirname(fileURLToPath(import.meta.url));
export const out = process.env.PROBE_OUT;
export const exe = windows ? ".exe" : "";
export const node = process.execPath;
const env = sandboxUserEnv(path.join(out, "user"));
for (const name of Object.keys(env)) if (/^(NODE_|npm_)/.test(name)) delete env[name];
const pathName = Object.keys(env).find((name) => name.toUpperCase() === "PATH");
env[pathName] = path.dirname(node) + path.delimiter + env[pathName];

/** The environment of a program with its own cache at `cache`. */
export function envWith(cache, more) {
  return { ...env, XDG_CACHE_HOME: cache, ...more };
}

/** An empty directory called `name`. */
export function fresh(name) {
  const directory = path.join(out, name);
  fs.rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 });
  return directory;
}

/** Compile `entry` in `cwd` with the build of Nub called `build`, and return the executable. */
export function compile(build, cwd, entry, name, flags = []) {
  const file = path.join(out, "programs", name + exe);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const started = performance.now();
  const ran = spawnSync(path.join(out, build, `nub${exe}`), ["compile", entry, "--out", file, ...flags], {
    cwd,
    env: envWith(path.join(out, "build-cache", build), {
      __NUB_LAUNCHER_TEMPLATE: path.join(out, build, `launcher${exe}`),
    }),
    encoding: "utf8",
  });
  if (ran.status !== 0) throw new Error(`${name} was not built: ${ran.error ?? ""}${ran.stderr.slice(-3000)}`);
  const megabytes = (fs.statSync(file).size / 1e6).toFixed(1);
  console.log(`built ${name}: ${megabytes} MB in ${((performance.now() - started) / 1000).toFixed(1)} s`);
  return file;
}

/** A copy of `file` at a path where no file has been before. */
let copies = 0;
export function copyOf(file) {
  const directory = path.join(out, "copies", String(++copies));
  fs.mkdirSync(directory, { recursive: true });
  const copy = path.join(directory, path.basename(file));
  fs.copyFileSync(file, copy);
  // Written out now, so that it isn't while the start is timed.
  const handle = fs.openSync(copy, "r+");
  fs.fsyncSync(handle);
  fs.closeSync(handle);
  return copy;
}

export function dropCopy(copy) {
  fs.rmSync(path.dirname(copy), { recursive: true, force: true, maxRetries: 50, retryDelay: 100 });
}

export function quantile(values, part) {
  const sorted = [...values].sort((a, b) => a - b);
  const at = (sorted.length - 1) * part;
  const below = Math.floor(at);
  return sorted[below] + ((sorted[below + 1] ?? sorted[below]) - sorted[below]) * (at - below);
}
export const median = (values) => quantile(values, 0.5);
