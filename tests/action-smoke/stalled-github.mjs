// Stands in for github.com on this machine: every download sends half of what it
// promised, then nothing. For a throwaway CI runner only, since it trusts a new
// certificate and edits the hosts file. Needs root or an administrator.
//
//   node stalled-github.mjs <log>    one line per request is appended to <log>
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import https from "node:https";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const [log, dir] = process.argv.slice(2);

if (dir) {
  const server = https.createServer(
    { key: fs.readFileSync(path.join(dir, "key.pem")), cert: fs.readFileSync(path.join(dir, "cert.pem")) },
    (req, res) => {
      fs.appendFileSync(log, `${req.method} ${req.url}\n`);
      res.writeHead(200, { "content-length": 2_000_000 }).write(Buffer.alloc(1_000_000));
    },
  );
  server.listen(443, "127.0.0.1", () => fs.writeFileSync(path.join(dir, "ready"), ""));
} else {
  const windows = process.platform === "win32";
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "stalled-github-"));
  const cert = path.join(temp, "cert.pem");
  execFileSync("openssl", [
    "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
    "-keyout", path.join(temp, "key.pem"), "-out", cert,
    "-subj", "/CN=github.com", "-addext", "subjectAltName=DNS:github.com",
  ], { stdio: ["ignore", "ignore", "inherit"] });
  if (windows) {
    execFileSync("certutil", ["-addstore", "-f", "Root", cert], { stdio: "inherit" });
  } else {
    fs.copyFileSync(cert, "/usr/local/share/ca-certificates/stalled-github.crt");
    execFileSync("update-ca-certificates", { stdio: "inherit" });
  }
  fs.writeFileSync(log, "");
  spawn(process.execPath, [fileURLToPath(import.meta.url), log, temp], { detached: true, stdio: "ignore" }).unref();
  for (let i = 0; !fs.existsSync(path.join(temp, "ready")); i++) {
    if (i === 100) throw new Error("nothing is listening on port 443");
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  const hosts = windows ? path.join(process.env.SystemRoot, "System32", "drivers", "etc", "hosts") : "/etc/hosts";
  fs.appendFileSync(hosts, `${os.EOL}127.0.0.1 github.com${os.EOL}`);
  console.log("github.com now stalls every download on this machine");
}
