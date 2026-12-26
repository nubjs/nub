"use strict";
// Install-time fixups, run as the INSTALLER by npm's postinstall hook, all best-effort
// and silent on any failure.

const { spawnSync } = require("child_process");
const fs = require("fs");
const path = require("path");

// "@nubjs/nub-<platform>" or undefined (unsupported platform, or platform.js
// absent — shouldn't happen; the launcher handles both at runtime).
function platformPkg() {
  try {
    return require("./platform.js").platformPackage().pkg;
  } catch {
    return undefined;
  }
}

// Set the execute bit on the platform binary at INSTALL time.
//
// npm normalizes file modes on extract: a file referenced by a package's `bin`
// field lands 0o755, everything else 0o644. The platform packages
// (`@nubjs/nub-<platform>`) deliberately declare NO `bin` field — they're carriers
// selected by npm's os/cpu filters — so their `bin/nub` extracts 0o644 (no +x).
// Something must add it back.
//
// `bin/launch.js` also chmods at runtime, but that runs as the END user and chmod
// only succeeds for the file's OWNER. The canonical container/CI pattern installs
// as root (`RUN npm i -g`) then drops to a non-root user (`USER app`); that user's
// first `nub` can't chmod a root-owned 0o644 binary and dies EACCES. THIS script
// runs as the INSTALLER (root, during the image build), so it sets the bit for
// everyone before any privilege drop. The launcher chmod stays as the fallback for
// PMs that skip postinstall — it just can't cover the non-owner case, which is why
// this exists. (Same shape as esbuild / @swc / @biomejs install-time chmod.)
//
// Best-effort and silent: a missing/already-executable binary, an unsupported
// platform, or a PM that ran us in a sandbox are all non-fatal — the launcher's
// runtime chmod is the second line of defense.
function chmodExecutable(pkg) {
  const ext = process.platform === "win32" ? ".exe" : "";
  for (const verb of ["nub", "nubx", "nubr"]) {
    let binPath;
    try {
      binPath = require.resolve(`${pkg}/bin/${verb}${ext}`);
    } catch {
      // `nubx` / `nubr` are expected to miss: current platform packages ship only
      // `bin/nub` and the verb rides in `__NUB_ARGV0`. Still probed so a newer launcher
      // paired with an older platform package chmods that package's `bin/nubx` too.
      continue;
    }
    try {
      // Preserve read/write bits, add execute for user/group/other (umask-free —
      // an install-time binary should be runnable by whoever the image runs as).
      const mode = fs.statSync(binPath).mode;
      fs.chmodSync(binPath, mode | 0o111);
    } catch {
      // Not the owner, read-only store, etc. — the launcher chmod is the fallback.
    }
  }
}

// The shims of `nub pm shim` and `nub node shim` are hard links to the binary, which still
// is the version before. Only a global install takes them over: a project's own Nub must
// not decide what `pnpm` and `node` are everywhere else. Where no install script runs,
// the first `nub` does this (bin/launch.js).
function renewShims(pkg) {
  if (process.env.npm_config_global !== "true") return;
  const exe = process.platform === "win32" ? "nub.exe" : "nub";
  try {
    // Must match VERB in crates/nub-cli/src/shim_renewal.rs.
    spawnSync(require.resolve(`${pkg}/bin/${exe}`), ["__renew-shims"], { stdio: "inherit", windowsHide: true });
  } catch {}
}

// Drop any `<binDir>\<verb>.exe` that the launcher put beside npm's shims.
//
// Up to 0.11 that was a hardlink to the binary, so after an upgrade it still is the
// PREVIOUS version, and cmd.exe takes it ahead of npm's `.cmd`. Without it, the next `nub`
// goes through npm's shim into launch.js, which puts the alias program there. That one
// starts whatever binary the package has, so it needs no refresh, and dropping it as well
// costs one start through Node.
//
// This runs only when install scripts do, which npm 12 doesn't by default. There, cmd.exe
// keeps an old hardlink until the first `nub` from PowerShell or Git Bash, which reach
// launch.js by themselves.
function dropStaleWindowsExe() {
  if (process.platform !== "win32") return;
  for (const dir of (process.env.PATH || "").split(path.delimiter)) {
    if (!dir) continue;
    for (const verb of ["nub", "nubx", "nubr"]) {
      // Only where npm's own shim for that verb still sits: that pairing is what marks the
      // directory as ours. A bare `<verb>.exe` in some unrelated PATH dir is not ours to
      // delete — there is a real unrelated `nub@1.0.0` on npm.
      if (!fs.existsSync(path.join(dir, `${verb}.cmd`))) continue;
      try { fs.rmSync(path.join(dir, `${verb}.exe`), { force: true }); } catch {}
      // The script shell that went with the hardlink.
      try { fs.rmSync(path.join(dir, "nub-sh"), { recursive: true, force: true }); } catch {}
    }
  }
}

const pkg = platformPkg();
if (pkg) {
  chmodExecutable(pkg);
  renewShims(pkg); // after chmod, as it starts the binary
  dropStaleWindowsExe(); // the next launch.js run puts the alias program there
}
