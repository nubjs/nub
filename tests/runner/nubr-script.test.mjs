// What `nubr <name>` does with a package script: which target the name resolves
// to, what the script receives as arguments, and what it receives in its
// environment. All three are npm-compatibility contracts, and each had a real
// defect that only a run could find.
//
// The argument cases carry the extra weight, because they run against the shell
// this platform actually uses. The escape algorithm is pinned to npm's by unit
// test in scripts/nubr-escape.test.mts; what a unit test cannot answer is
// whether the escaped string then SURVIVES the shell. On Windows that is
// cmd.exe's own second parse of the caret pass, and no macOS or Linux run
// reaches it — so this file is the only place that code executes at all, which
// is why it carries a three-OS CI leg of its own.
//
// It needs no install and no native addon: with the platform package absent the
// preload warns on stderr and passes source through unchanged, and these
// fixtures are plain CommonJS. That keeps the leg to a checkout plus Node.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const nubr = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..", "runtime", "nubr.mjs");

const fixture = mkdtempSync(join(tmpdir(), "nubr-script-"));
writeFileSync(
  join(fixture, "package.json"),
  `${JSON.stringify(
    {
      name: "nubr-script-fixture",
      private: true,
      version: "1.0.0",
      config: { port: 8080 },
      scripts: {
        args: "node argv-echo.cjs",
        env: "node env-echo.cjs",
        // Shadowed by a directory of the same name, created below.
        build: "node -e \"console.log('script')\"",
        // Shadowed by an installed bin of the same name, created below.
        shadowed: "node -e \"console.log('script')\"",
      },
    },
    null,
    2,
  )}\n`,
);
writeFileSync(join(fixture, "argv-echo.cjs"), "console.log(JSON.stringify(process.argv.slice(2)));\n");
writeFileSync(
  join(fixture, "env-echo.cjs"),
  `console.log(JSON.stringify({
  name: process.env.npm_package_name,
  version: process.env.npm_package_version,
  json: process.env.npm_package_json ? "set" : "unset",
  port: process.env.npm_package_config_port,
  event: process.env.npm_lifecycle_event,
}));\n`,
);
mkdirSync(join(fixture, "build"), { recursive: true });

// A stand-in for an installed dependency's bin, written in the one form the
// default shell here can execute: the `.cmd` under cmd.exe, the extensionless
// script elsewhere. npm writes both on Windows and neither shell can run the
// other's, which is what `whichshim` below exists to pin.
const binDir = join(fixture, "node_modules", ".bin");
mkdirSync(binDir, { recursive: true });
function installBin(name, body) {
  if (process.platform === "win32") {
    // The shim runs a real script FILE, the way npm's does — never `node -e`.
    // With `-e` there is no script-path slot in `process.argv`, so `slice(2)`
    // silently drops the FIRST forwarded argument. That read exactly like
    // cmd.exe eating it, and it cost a Windows probe run to tell the two apart:
    // all six candidate command-line assemblies delivered identically, which is
    // what proves the harness was at fault and not the code under test.
    const impl = join(binDir, `${name}-impl.cjs`);
    writeFileSync(impl, `${body}\n`);
    writeFileSync(join(binDir, `${name}.cmd`), `@echo off\r\nnode "%~dp0${name}-impl.cjs" %*\r\n`);
  } else {
    writeFileSync(join(binDir, name), `#!/usr/bin/env node\n${body}\n`, { mode: 0o755 });
  }
}
installBin("faketool", "console.log(JSON.stringify(process.argv.slice(2)))");
installBin("shadowed", "console.log('bin')");
// `test` is a shell builtin on POSIX and a real package-bin name in the wild.
installBin("test", "console.log('the installed bin')");

// Both Windows shims for one bin, saying which one ran. npm writes all three
// forms unconditionally — an extensionless `#!/bin/sh` script, a `.cmd` and a
// `.ps1` — and only the shell decides which is runnable, so a fixture that
// carries just one cannot tell a correct choice from a lucky one.
if (process.platform === "win32") {
  writeFileSync(join(binDir, "whichshim.cmd"), "@echo off\r\necho cmd shim\r\n");
  writeFileSync(join(binDir, "whichshim"), "#!/bin/sh\necho 'sh shim'\n");
  // Present so the PowerShell case is a real choice and not an absence: the one
  // shim PowerShell could run exists, and nubr still declines to pick it.
  writeFileSync(join(binDir, "whichshim.ps1"), "Write-Output 'ps1 shim'\r\n");
}

// Git Bash, not the System32 `bash.exe` that launches WSL — that one would
// resolve the fixture path inside a different filesystem namespace.
function findPosixShellOnWindows() {
  const git = join(process.env.ProgramFiles ?? "C:\\Program Files", "Git", "bin", "bash.exe");
  if (existsSync(git)) return git;
  try {
    const found = execFileSync("where.exe", ["bash"], { encoding: "utf8" })
      .trim()
      .split(/\r?\n/)
      .find((p) => p && !/\\System32\\/i.test(p));
    return found ?? null;
  } catch {
    return null;
  }
}

// stdout only, last non-empty line: the preload writes an addon warning to
// stderr whenever no platform package is installed, which is the normal state
// here.
function runWith(env, ...argv) {
  const out = execFileSync(process.execPath, [nubr, ...argv], {
    cwd: fixture,
    encoding: "utf8",
    env: { ...process.env, ...env },
  });
  return out.trim().split(/\r?\n/).filter(Boolean).at(-1);
}

function run(...argv) {
  return runWith({}, ...argv);
}

// The output of a run that is EXPECTED to fail. `execFileSync` throws on a
// non-zero exit and the thrown error carries the captured streams — but
// `assert.throws` returns undefined rather than the error, so reading them off
// its return value is a TypeError. That mistake was here, in a Windows-only
// case, where no run on this machine could ever raise it. Hence a helper, used
// by the platform-neutral miss test below as well, so the idiom is exercised
// everywhere and cannot rot in a branch only CI reaches.
function runExpectingFailure(env, ...argv) {
  try {
    runWith(env, ...argv);
  } catch (err) {
    return `${err.stdout ?? ""}${err.stderr ?? ""}`;
  }
  return assert.fail(`nubr ${argv.join(" ")} unexpectedly succeeded`);
}

// One case per class of thing a shell would otherwise act on. `%VAR%` is
// deliberately absent: cmd.exe expands it before the caret pass can matter, and
// npm does not defend against that either — asserting it would pin a divergence
// from npm rather than a contract.
const CASES = [
  ["a b", "x;y", "$HOME"],
  ['he said "hi"', "a\\b", "c&d"],
  ["(e)", "f|g", "100%"],
  ["", "after-empty"],
];

for (const args of CASES) {
  test(`forwards ${JSON.stringify(args)} to the script as literals`, () => {
    assert.deepEqual(JSON.parse(run("args", "--", ...args)), args);
  });
}

test("a script wins over a directory of the same name", () => {
  // Keying the file check on mere existence ran the `build` DIRECTORY and died
  // in Node's resolver with ERR_UNSUPPORTED_DIR_IMPORT, while npm ran the
  // script. `build`, `dist`, `test` and `docs` are ordinary directory names and
  // ordinary script names at once, so this is the common case, not a corner.
  assert.equal(run("build"), "script");
});

test("an installed bin runs, and forwarded arguments reach it as literals", () => {
  // The ad-hoc bin run is the thing a standalone install cannot otherwise do
  // without editing package.json first. It executes through the shell with
  // node_modules/.bin on PATH, so this also covers the Windows shim lookup.
  assert.deepEqual(JSON.parse(run("faketool", "--", "a b", "x;y")), ["a b", "x;y"]);
});

test("a bin whose name is a shell builtin still runs the bin", () => {
  // Passing the bare name to the shell ran `sh`'s `test` builtin instead: no
  // output, exit 1, and nothing to tell the user their bin never ran. The fix
  // is to hand the shell the resolved path, so its own lookup never applies.
  assert.equal(run("test"), "the installed bin");
});

test("a name that matches nothing fails, naming the scripts that exist", () => {
  const out = runExpectingFailure({}, "definitely-not-a-target");
  assert.match(out, /is not a file, a package.json script, or an installed bin/);
  assert.match(out, /scripts: .*\bbuild\b/);
});

test(
  "a Windows ComSpec that is not cmd runs the shim that shell can execute",
  { skip: process.platform === "win32" ? false : "Windows only" },
  () => {
    const bash = findPosixShellOnWindows();
    // A precondition that quietly fails to hold turns this into a test that
    // cannot fail. Every GitHub Windows runner ships Git Bash, so a miss there
    // is a defect in this harness rather than a reason to skip.
    if (!bash) {
      assert.ok(!process.env.CI, "no POSIX shell found on a CI runner: the differential never ran");
      return;
    }
    // Both shims exist; only the ComSpec differs. Picking the extension from
    // process.platform selected the batch file for BOTH runs, and a POSIX-like
    // shell cannot execute one — so every ordinary dependency bin failed.
    assert.equal(runWith({ ComSpec: bash }, "whichshim"), "sh shim");
    assert.equal(runWith({ ComSpec: "cmd.exe" }, "whichshim"), "cmd shim");
  },
);

test(
  "a PowerShell ComSpec refuses the bin instead of picking a shim it cannot run",
  { skip: process.platform === "win32" ? false : "Windows only" },
  () => {
    // All three shims exist here, `.ps1` included. PowerShell could execute that
    // one — but only under quoting nubr deliberately does not produce, because
    // its escaping is a pinned port of npm's and npm has no PowerShell branch.
    // Selecting it anyway would fail AFTER appearing to resolve, so the contract
    // is a clean refusal that names the reason.
    const out = runExpectingFailure({ ComSpec: "powershell.exe" }, "whichshim");
    assert.match(out, /cannot run an installed bin through PowerShell/);
    // Nothing ran: no shim's output reached the caller.
    assert.doesNotMatch(out, /ps1 shim|cmd shim|sh shim/);
  },
);

test("a script wins over an installed bin of the same name", () => {
  // npm's precedence: a script usually wraps the bin it is named after, so
  // resolving to the bin would silently skip whatever the script adds.
  assert.equal(run("shadowed"), "script");
});

test("a script receives the manifest-derived npm environment", () => {
  assert.deepEqual(JSON.parse(run("env")), {
    name: "nubr-script-fixture",
    version: "1.0.0",
    json: "set",
    port: "8080",
    event: "env",
  });
});

test("a flag-led file run hands Node the test runner flag bare", async () => {
  // `--test=true` starts the runner as `--test` does, but Node keeps only the bare
  // token out of the child that runs each file. With the valued one that child is
  // a runner too, and on Node 18 and 20.0–20.12 it starts another, without end.
  // The `--require` probe runs in the runner and in each child, and reports the
  // mode flags that process received; it sits after the flag, so the scan also
  // has to step over a separate value to reach the entry.
  writeFileSync(
    join(fixture, "modes.cjs"),
    "console.log(`MODES ${process.env.NODE_TEST_CONTEXT ?? 'runner'} ${JSON.stringify(process.execArgv.filter((a) => /^--(test|watch)(=|$)/.test(a)))}`);\n",
  );
  writeFileSync(join(fixture, "noop.test.cjs"), 'require("node:test")("noop", () => {});\n');
  // This file runs as a test child itself; the run must not inherit that.
  const env = { ...process.env };
  delete env.NODE_TEST_CONTEXT;
  // Its own process group, so a regression that recurses dies whole at the deadline.
  const group = process.platform !== "win32";
  const child = spawn(process.execPath, [nubr, "--test=true", "--require", "./modes.cjs", "noop.test.cjs"], {
    cwd: fixture,
    env,
    detached: group,
    stdio: ["ignore", "pipe", "pipe"],
  });
  let out = "";
  child.stdout.on("data", (chunk) => (out += chunk));
  child.stderr.on("data", (chunk) => (out += chunk));
  const kill = () => (group ? process.kill(-child.pid, "SIGKILL") : child.kill("SIGKILL"));
  const deadline = setTimeout(kill, 30_000);
  const code = await new Promise((resolve) => child.on("exit", resolve));
  clearTimeout(deadline);
  assert.equal(code, 0, out);
  assert.deepEqual(out.match(/MODES runner .*/g), ['MODES runner ["--test"]'], out);
  const children = out.match(/MODES child\S* .*/g) ?? [];
  assert.ok(children.length > 0, `the probe never ran in a test child:\n${out}`);
  for (const line of children) assert.match(line, / \[\]$/, out);
});

test(
  "a flag-led file run hands Node the watch-path flag in the spelling its filter knows",
  { skip: process.platform === "win32" }, // Killing the run's whole tree needs a group.
  async () => {
    // Watch mode only removes `--watch-path` from the child it starts, so with
    // `--watch_path` the child is a supervisor too, without end, and the program never
    // runs. A regression reaches the deadline without the line.
    writeFileSync(join(fixture, "watched.cjs"), 'console.log("BODY-RAN");\n');
    const child = spawn(process.execPath, [nubr, "--watch_path=.", "watched.cjs"], {
      cwd: fixture,
      detached: true,
      stdio: ["ignore", "pipe", "inherit"],
    });
    const kill = () => {
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {
        // The deadline already took the group down.
      }
    };
    const deadline = setTimeout(kill, 30_000);
    const out = await new Promise((resolve) => {
      let seen = "";
      child.stdout.on("data", (chunk) => {
        seen += chunk;
        if (seen.includes("BODY-RAN")) resolve(seen);
      });
      child.on("exit", () => resolve(seen));
    });
    clearTimeout(deadline);
    kill();
    child.stdout.destroy();
    assert.match(out, /BODY-RAN/);
  },
);

test("a file has the message channel the runner was started with, to its last message", async () => {
  writeFileSync(
    join(fixture, "talks.cjs"),
    `process.once("message", (message) => {
      process.send({ message, long: "x".repeat(4e6) }, () => process.exit(3));
    });\n`,
  );
  for (const serialization of ["json", "advanced"]) {
    const child = spawn(process.execPath, [nubr, "talks.cjs"], {
      cwd: fixture,
      serialization,
      stdio: ["ignore", "inherit", "inherit", "ipc"],
    });
    const messages = [];
    child.on("message", (message) => messages.push(message));
    child.send({ hello: "\u00e9" });
    const closed = new Promise((resolve) => child.on("disconnect", resolve));
    const code = await new Promise((resolve) => child.on("exit", resolve));
    await closed;
    assert.equal(code, 3);
    assert.equal(messages.length, 1);
    assert.deepEqual(messages[0].message, { hello: "\u00e9" });
    assert.equal(messages[0].long.length, 4e6);
  }
});
