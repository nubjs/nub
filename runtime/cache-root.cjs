"use strict";
// Nub's cache root, decided as the launcher decides it (`cache_dir` in
// crates/nub-core/src/node/discovery.rs): `$XDG_CACHE_HOME/nub`, else
// `<home>/.cache/nub`, and on Windows `%LOCALAPPDATA%\nub` when the home directory is
// the system root's, as a service or SYSTEM account's is. A relative path counts from
// the current directory. The launcher creates the V8 compile cache there and the runtime
// keeps the transpile cache beside it and sweeps both, so the two must name the same
// directory: reading `HOME` alone found nothing on Windows, which sets no `HOME`.
// crates/nub-core/src/node/cache_root_vectors.json holds the cases both are checked
// against. A process the launcher spawned takes the launcher's answer from its runtime
// config (`cacheRoot`), since on Windows it can come from the known-folder API, which
// JavaScript cannot call; the rule serves the standalone runner.

const { JSONParse, StringPrototypeStartsWith, StringPrototypeToLowerCase } = require("./primordials.cjs");
const { posix, win32 } = require("node:path");
const { homedir: osHomedir } = require("node:os");

function homedirOrNull() {
  try {
    return osHomedir() || null;
  } catch {
    return null;
  }
}

function cwdOrNull() {
  try {
    return process.cwd();
  } catch {
    return null;
  }
}

function isWindowsSystemHome(home, systemRoot) {
  const root = StringPrototypeToLowerCase(systemRoot || "C:\\Windows");
  const lower = StringPrototypeToLowerCase(home);
  return lower === root || StringPrototypeStartsWith(lower, `${root}\\`) || StringPrototypeStartsWith(lower, `${root}/`);
}

function launcherRoot(env) {
  try {
    const root = JSONParse(env.__NUB_RUNTIME_CONFIG || "{}").cacheRoot;
    return typeof root === "string" && root !== "" ? root : null;
  } catch {
    return null;
  }
}

function nubCacheRoot({ env = process.env, platform = process.platform, homedir = homedirOrNull, cwd = cwdOrNull } = {}) {
  const launched = launcherRoot(env);
  if (launched !== null) return launched;
  const { isAbsolute, join, resolve } = platform === "win32" ? win32 : posix;
  const root = chosenRoot(env, platform, homedir, join);
  if (root === null || isAbsolute(root)) return root;
  const from = cwd();
  return from === null ? null : resolve(from, root);
}

function chosenRoot(env, platform, homedir, join) {
  if (env.XDG_CACHE_HOME) return join(env.XDG_CACHE_HOME, "nub");
  const home = homedir();
  if (platform === "win32") {
    if (home && !isWindowsSystemHome(home, env.SystemRoot || env.windir)) return join(home, ".cache", "nub");
    return env.LOCALAPPDATA ? join(env.LOCALAPPDATA, "nub") : null;
  }
  return home ? join(home, ".cache", "nub") : null;
}

module.exports = { nubCacheRoot };
//# sourceURL=nub-runtime/cache-root.cjs
