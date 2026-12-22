// A download that stalls must end, not hang. Runs the real install.sh and
// install.ps1 against a local server that goes silent, with only their
// GitHub URLs and the length of their stall limit rewritten.
//
//   node --test tests/installer/stalls.test.mjs
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { after, before, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { sandboxUserEnv } from "../lib/host-guard.mjs";

const repo = process.env.NUB_INSTALLER_DIR ?? path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const windows = process.platform === "win32";
const STALL_SECONDS = 3;
// An installer still running after this has hung. Three attempts at the rewritten
// limit end within 30 seconds; the rest is for Windows PowerShell 5.1 to start,
// which takes 40 to 60 seconds on GitHub's Windows ARM image.
const DEADLINE_MS = 120_000;
const UNREACHABLE = "nub.invalid";

const shells = windows
  ? [
      { name: "install.ps1 on Windows PowerShell 5.1", exe: "powershell.exe", script: "install.ps1" },
      { name: "install.ps1 on pwsh", exe: "pwsh.exe", script: "install.ps1" },
    ]
  : [{ name: "install.sh", exe: "bash", script: "install.sh" }];

let root, origin, server, archive;
/** Requests seen, as `<scenario> <file>`. */
const requests = [];
const seen = (scenario, file) => requests.filter((r) => r === `${scenario} ${file}`).length;

before(async () => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), "nub-stalls-"));
  const bin = path.join(root, "archive", "bin");
  fs.mkdirSync(bin, { recursive: true });
  const exe = path.join(bin, windows ? "nub.exe" : "nub");
  // Incompressible, so the archive is long enough to cut partway through.
  fs.writeFileSync(exe, Buffer.concat(Array.from({ length: 4096 }, (_, i) => createHash("sha256").update(`${i}`).digest())));
  const packed = path.join(root, windows ? "nub.zip" : "nub.tar.gz");
  const tar = windows ? path.join(process.env.SystemRoot, "System32", "tar.exe") : "tar";
  execFileSync(tar, [windows ? "-acf" : "-czf", packed, "-C", path.join(root, "archive"), "bin"]);
  archive = fs.readFileSync(packed);

  server = http.createServer(respond);
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  origin = `http://127.0.0.1:${server.address().port}`;
});

after(() => {
  server.closeAllConnections();
  server.close();
  fs.rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
});

async function respond(req, res) {
  // A request sent through a proxy names its whole URL.
  const [, scenario, ...rest] = new URL(req.url, origin).pathname.split("/");
  const file = rest.at(-1);
  const kind = file.endsWith(".sha256") ? "checksum" : file.startsWith("nub-") ? "archive" : rest.at(-2) === "tag" ? "page" : file;
  requests.push(`${scenario} ${kind}`);
  const first = seen(scenario, kind) === 1;
  const body = file.endsWith(".sha256") ? sidecar(file) : archive;
  const send = () => res.writeHead(200, { "content-length": body.length }).end(body);
  const stallPartway = () => res.writeHead(200, { "content-length": body.length }).write(body.subarray(0, body.length / 2));

  const name = scenario.split(".")[0];
  // The latest release is looked up by the address its page redirects to.
  if (kind === "page") return res.writeHead(200).end();
  if (kind === "latest" && name !== "never-answers") {
    if (name === "stalls-partway" || (name === "stalls-once" && first)) {
      return res.socket.write("HTTP/1.1 302 Found\r\nlocation: /releases/tag/v9");
    }
    return res.writeHead(302, { location: `/${scenario}/releases/tag/v9.9.9` }).end();
  }

  switch (name) {
    case "bootstrap":
      if (first) return res.writeHead(200, { "content-length": 1024 }).write("Write-Host 'partial'\n");
      return res.end("Write-Host 'complete'\n");
    case "never-answers":
      return;
    case "stalls-partway":
      return stallPartway();
    case "stalls-once":
      return first ? stallPartway() : send();
    case "slow":
      if (file.endsWith(".sha256")) return send();
      res.writeHead(200, { "content-length": body.length });
      for (let i = 0; i < 8; i++) {
        await new Promise((resolve) => setTimeout(resolve, 1000));
        res.write(body.subarray((body.length * i) / 8, (body.length * (i + 1)) / 8));
      }
      return res.end();
    case "busy":
      return first ? res.writeHead(503, { "retry-after": 3600 }).end() : send();
    case "proxied":
      return req.headers.host === UNREACHABLE ? send() : res.writeHead(404).end();
    case "missing":
      return res.writeHead(404).end();
  }
}

function sidecar(file) {
  return Buffer.from(`${createHash("sha256").update(archive).digest("hex")}  ${file.replace(/\.sha256$/, "")}\n`);
}

/** Run the installer against `scenario`; resolves with what it did and how long it took. */
async function install({ exe, script }, scenario, version = "9.9.9") {
  const id = `${scenario}.${path.basename(exe, ".exe")}.${version}`;
  const home = path.join(root, id);
  const temp = path.join(home, "tmp");
  fs.mkdirSync(temp, { recursive: true });
  let source = fs.readFileSync(path.join(repo, script), "utf8");
  const host = scenario === "proxied" ? `http://${UNREACHABLE}` : origin;
  const urls = [
    ["https://github.com/nubjs/nub/releases/download", `${host}/${id}`],
    ["https://github.com/nubjs/nub/releases/latest", `${host}/${id}/latest`],
  ];
  if (scenario === "bootstrap") {
    urls.push(["https://raw.githubusercontent.com/nubjs/nub/main/install.ps1", `${host}/${id}/install.ps1`]);
  }
  for (const [url, local] of urls) {
    assert.equal(source.split(url).length, 2, `${script} names ${url} once`);
    source = source.replace(url, local);
  }
  source = source.replace(/^(stall_seconds=|\$StallSeconds = )\d+$/m, `$1${STALL_SECONDS}`);
  // A profile can turn strict mode on, which makes a missing property an error.
  const powershell = script === "install.ps1";
  if (powershell) source = `Set-StrictMode -Version Latest\n${source}`;
  if (scenario === "proxied") source = `$PSDefaultParameterValues["*:Proxy"] = "${origin}"\n${source}`;
  const copy = path.join(home, script);
  // Windows PowerShell 5.1 reads a file with no byte-order mark in the ANSI code page.
  fs.writeFileSync(copy, powershell ? `\uFEFF${source}` : source);

  const env = { ...process.env };
  // CI starts this from pwsh, whose module path hides Get-FileHash from 5.1.
  if (exe === "powershell.exe" || scenario === "bootstrap") delete env.PSModulePath;
  const args = powershell ? ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", copy] : [copy.replaceAll("\\", "/")];
  const started = Date.now();
  const child = spawn(exe, [...args, version], {
    detached: !windows,
    env: {
      // The shim refresh reads XDG_DATA_HOME and LOCALAPPDATA, not just HOME.
      ...sandboxUserEnv(home, env),
      TMPDIR: temp,
      TEMP: temp,
      TMP: temp,
      NUB_INSTALL_DIR: path.join(home, "install"),
      NUB_NO_MODIFY_PATH: "1",
      no_proxy: "127.0.0.1",
    },
  });
  let output = "";
  child.stdout.on("data", (d) => (output += d));
  child.stderr.on("data", (d) => (output += d));
  let hung = false;
  const timer = setTimeout(() => {
    hung = true;
    if (windows) execFileSync("taskkill", ["/pid", `${child.pid}`, "/T", "/F"], { stdio: "ignore" });
    else process.kill(-child.pid, "SIGKILL");
  }, DEADLINE_MS);
  const status = await new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", resolve);
  }).finally(() => clearTimeout(timer));
  const seconds = (Date.now() - started) / 1000;
  assert.ok(!hung, `${script} was still running after ${seconds}s:\n${output}`);
  return {
    status,
    seconds,
    output,
    installed: fs.existsSync(path.join(home, "install", "bin", windows ? "nub.exe" : "nub")),
    leftovers: fs.readdirSync(temp),
    count: (file) => seen(id, file),
  };
}

if (windows) {
  test("Git Bash retries a partial install.ps1 before handing it to PowerShell", async () => {
    // The bash.exe in System32 starts WSL.
    const exe = path.join(process.env.ProgramFiles, "Git", "bin", "bash.exe");
    const run = await install({ exe, script: "install.sh" }, "bootstrap");
    assert.equal(run.status, 0, run.output);
    assert.equal(run.count("install.ps1"), 2, run.output);
    assert.match(run.output, /complete/);
    assert.doesNotMatch(run.output, /partial/);
  });
}

for (const shell of shells) {
  describe(shell.name, { concurrency: true }, () => {
    for (const scenario of ["never-answers", "stalls-partway"]) {
      test(`an archive download that ${scenario.replace("-", " ")} fails after three attempts`, async () => {
        const run = await install(shell, scenario);
        assert.notEqual(run.status, 0, run.output);
        assert.equal(run.count("archive"), 3, run.output);
        assert.match(run.output, /npm install -g @nubjs\/nub/, "the error says what to do next");
        assert.deepEqual(run.leftovers, []);
      });
      test(`a latest-version lookup that ${scenario.replace("-", " ")} fails after three attempts`, async () => {
        const run = await install(shell, scenario, "latest");
        assert.notEqual(run.status, 0, run.output);
        assert.equal(run.count("latest"), 3, run.output);
        assert.match(run.output, /npm install -g @nubjs\/nub/, "the error says what to do next");
        assert.deepEqual(run.leftovers, []);
      });
    }

    test("a download that stalls once is retried and installs", async () => {
      const run = await install(shell, "stalls-once", "latest");
      assert.equal(run.status, 0, run.output);
      assert.ok(run.installed, run.output);
      assert.equal(run.count("latest"), 2, run.output);
      assert.equal(run.count("archive"), 2, run.output);
      assert.equal(run.count("checksum"), 2, run.output);
      assert.match(run.output, /v9\.9\.9/);
    });

    test("a slow download that keeps moving outlasts the limit", async () => {
      const run = await install(shell, "slow");
      assert.equal(run.status, 0, run.output);
      assert.ok(run.installed, run.output);
      assert.ok(run.seconds > STALL_SECONDS * 2, `took ${run.seconds}s`);
      assert.equal(run.count("archive"), 1, run.output);
    });

    test("a busy server is retried without waiting as long as it asks, a missing release is not", async () => {
      const [busy, missing] = await Promise.all([install(shell, "busy"), install(shell, "missing")]);
      assert.equal(busy.status, 0, busy.output);
      assert.notEqual(missing.status, 0, missing.output);
      assert.equal(missing.count("archive"), 1, missing.output);
    });

    test("a proxy set as Invoke-WebRequest's default is used", { skip: !windows && "PowerShell only" }, async () => {
      const run = await install(shell, "proxied", "latest");
      assert.equal(run.status, 0, run.output);
      assert.ok(run.installed, run.output);
    });
  });
}
