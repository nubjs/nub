// Host-safety helpers for Node test harnesses. Same contract as
// tests/lib/host-guard.sh, which documents it; keep the two in step.
//
//   requireDisposableHost(what)  exits 2 unless on GitHub Actions or the cloud
//                                builder (__NUB_DISPOSABLE_HOST=1, never on macOS)
//   sandboxUserEnv(root)         returns an env whose per-user dirs live in root
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export function isDisposableHost(env = process.env) {
  if (env.GITHUB_ACTIONS === "true") return true;
  return env.__NUB_DISPOSABLE_HOST === "1" && process.platform !== "darwin";
}

export function requireDisposableHost(what = "this harness fetches or runs third-party code") {
  if (isDisposableHost()) return;
  process.stderr.write(
    `host-guard: refusing to run: ${what}\n` +
      "host-guard: this harness runs only on CI or the disposable builder, never on a developer machine.\n" +
      "host-guard: run it on the disposable builder:\n" +
      "  nub scripts/remote-build.ts --job adhoc --script <file> --detach\n" +
      "host-guard: or in a branch-scoped CI probe (the ci-adhoc-test skill).\n",
  );
  process.exit(2);
}

const UNSET = new Set([
  "pnpm_home",
  "nub_install_dir",
  "npm_config_prefix",
  "npm_config_global_bin_dir",
  "npm_config_globalconfig",
  "npm_config_global_dir",
  "npm_config_userconfig",
]);

// `native`, because only that also expands a Windows short name, and the temp directory on
// GitHub's runners is one (`RUNNER~1`).
function physical(dir) {
  try {
    return fs.realpathSync.native(dir);
  } catch {
    return "";
  }
}

/** The physical path `p` names, which need not exist yet: its longest existing
 * ancestor with symlinks resolved, then the rest. */
function resolvedPath(p) {
  let dir = p;
  const rest = [];
  while (!fs.existsSync(dir) && path.dirname(dir) !== dir) {
    rest.unshift(path.basename(dir));
    dir = path.dirname(dir);
  }
  return path.join(physical(dir) || dir, ...rest);
}

function insideTemp(root, base) {
  const fold = (p) => (process.platform === "win32" ? p.toLowerCase() : p);
  const temps = [os.tmpdir(), "/tmp", base.RUNNER_TEMP, base.TMPDIR, base.TEMP, base.TMP].filter(Boolean);
  const resolved = fold(resolvedPath(root));
  for (const t of temps) {
    const tp = physical(t) && fold(physical(t));
    // A temp dir of `/` (or a bare drive) would admit every path.
    if (!tp || path.dirname(tp) === tp) continue;
    const prefix = tp.endsWith(path.sep) ? tp : tp + path.sep;
    if (resolved.startsWith(prefix) && resolved.length > prefix.length) return true;
  }
  return false;
}

/**
 * `base` with HOME, the XDG dirs and their Windows counterparts moved under
 * `root`, an absolute path inside the temp dir: the env to start tools with.
 * @param {string} root
 * @param {Record<string, string | undefined>} [base]
 * @returns {Record<string, string>}
 */
export function sandboxUserEnv(root, base = process.env) {
  if (!path.isAbsolute(root)) throw new Error(`host-guard: sandboxUserEnv needs an absolute path, got '${root}'`);
  if (root.split(/[\\/]/).some((part) => part === "." || part === "..")) {
    throw new Error(`host-guard: sandboxUserEnv needs a path without . or .. segments, got '${root}'`);
  }
  // Decided on where the root resolves, before anything is created: a root that
  // only reads as temp (a symlink out of it) is refused.
  if (!insideTemp(root, base)) {
    throw new Error(`host-guard: sandbox root must be inside the temp dir, got '${root}'`);
  }
  fs.mkdirSync(path.join(root, "home"), { recursive: true });
  // The env names the physical root: tools compare paths after resolving symlinks
  // (Node realpaths a script before Yarn PnP looks up its owner), and macOS's temp
  // dir sits behind /var -> /private/var.
  const real = physical(root) || root;
  const home = path.join(real, "home");
  const env = {};
  for (const [k, v] of Object.entries(base)) if (!UNSET.has(k.toLowerCase()) && v !== undefined) env[k] = v;
  // cargo and rustup locate themselves from HOME; pin them before it moves.
  const realHome = os.homedir();
  for (const [key, dir] of [["RUSTUP_HOME", ".rustup"], ["CARGO_HOME", ".cargo"]]) {
    if (!env[key] && fs.existsSync(path.join(realHome, dir))) env[key] = path.join(realHome, dir);
  }
  const dirs = {
    HOME: home,
    USERPROFILE: home,
    ZDOTDIR: home,
    XDG_CONFIG_HOME: path.join(home, ".config"),
    XDG_DATA_HOME: path.join(home, ".local", "share"),
    XDG_CACHE_HOME: path.join(home, ".cache"),
    XDG_STATE_HOME: path.join(home, ".local", "state"),
    XDG_BIN_HOME: path.join(home, ".local", "bin"),
  };
  if (process.platform === "win32") {
    dirs.APPDATA = path.join(home, "AppData", "Roaming");
    dirs.LOCALAPPDATA = path.join(home, "AppData", "Local");
  }
  for (const [k, dir] of Object.entries(dirs)) {
    fs.mkdirSync(dir, { recursive: true });
    // Windows env names are case-insensitive; drop any other spelling first.
    for (const existing of Object.keys(env)) if (existing.toUpperCase() === k) delete env[existing];
    env[k] = dir;
  }
  env.npm_config_userconfig = path.join(home, ".npmrc");
  env.__NUB_HOST_GUARD = "1";
  // Lets a shell harness this one drives see it is already sandboxed.
  env.__NUB_SANDBOX_ROOT = real;
  // Off a disposable host, nub's shim dirs leave PATH: `node` or `npm` looked up by
  // name there is the installed nub, which downloads a runtime into the empty HOME.
  if (!isDisposableHost(base)) {
    const shimDir = /[\\/]\.?nub[\\/](shims|node-shim)[\\/]?$/i;
    for (const key of Object.keys(env)) {
      if (key.toUpperCase() !== "PATH") continue;
      env[key] = env[key].split(path.delimiter).filter((entry) => !shimDir.test(entry)).join(path.delimiter);
    }
  }
  return env;
}
