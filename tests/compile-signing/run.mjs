// A compiled program signed with the tool of its system, on macOS and Windows.
//
// People sign what they ship, and `codesign` and Authenticode refuse a file for reasons that
// no test of the writer knows. So this signs each shape, asks the system whether the
// signature is good, and starts the program. The identities are made here and trusted by
// nothing: macOS signs without one, and Windows gets a certificate that no store holds.
//
// Usage: NUB=<nub> __NUB_LAUNCHER_TEMPLATE=<launcher> node run.mjs <node version>
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import { requireDisposableHost, sandboxUserEnv } from "../lib/host-guard.mjs";

requireDisposableHost("this downloads a Node and runs compiled programs");

const [target] = process.argv.slice(2);
assert.ok(target && process.env.NUB, "usage: NUB=<nub> node run.mjs <node version>");
const here = path.dirname(fileURLToPath(import.meta.url));
const work = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "nub-signing-")));
const env = sandboxUserEnv(path.join(work, "user"));
const windows = process.platform === "win32";

function run(command, args) {
  const ran = spawnSync(command, args, { cwd: work, env, encoding: "utf8" });
  return { ok: ran.status === 0, text: `${ran.stdout}${ran.stderr}${ran.error ?? ""}`.trim() };
}

function must(command, args) {
  const ran = run(command, args);
  assert.ok(ran.ok, `${path.basename(command)} ${args.join(" ")}:\n${ran.text}`);
  return ran.text;
}

const powershell = (...args) =>
  must("pwsh", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", path.join(here, "authenticode.ps1"), ...args]);

const { sign, state } = windows
  ? {
      sign: (file) => powershell("sign", file),
      state: (file) => powershell("state", file),
    }
  : {
      // What notarization asks for: the hardened runtime. Under it Node can't start without
      // the first entitlement on an arm64 Mac, and without the second on an Intel one.
      sign: (file) =>
        must("codesign", ["--force", "--options", "runtime", "--entitlements", path.join(here, "node.entitlements"), "--sign", "-", file]),
      state: (file) => (run("codesign", ["--verify", "--strict", file]).ok ? "good" : "broken"),
    };

fs.writeFileSync(path.join(work, "package.json"), '{ "name": "signed", "version": "1.2.3", "type": "module" }');
fs.writeFileSync(path.join(work, "note.txt"), "a file of its own");
fs.writeFileSync(path.join(work, "app.js"), "console.log(`runs on ${process.version}`);");

const shapes = { "one-file": [], unpacks: ["--include", "note.txt"], smol: ["--smol"] };
for (const [shape, flags] of Object.entries(shapes)) {
  const file = path.join(work, `${shape}${windows ? ".exe" : ""}`);
  must(process.env.NUB, ["compile", "app.js", "--target", target, "--out", file, ...flags]);
  assert.equal(state(file), windows ? "unsigned" : "good", `${shape}, as it was built`);
  sign(file);
  assert.equal(state(file), "good", `${shape}, signed`);
  assert.equal(must(file, []), `runs on v${target}`, `${shape}, signed`);
  assert.equal(state(file), "good", `${shape}, after it ran`);

  // Without this the checks above could pass on any file.
  const bytes = fs.readFileSync(file);
  bytes[Math.floor(bytes.length / 2)] ^= 1;
  const changed = path.join(work, `changed-${path.basename(file)}`);
  fs.writeFileSync(changed, bytes);
  assert.equal(state(changed), "broken", `${shape}, one byte changed`);
  console.log(`ok: ${shape}`);
}
fs.rmSync(work, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
