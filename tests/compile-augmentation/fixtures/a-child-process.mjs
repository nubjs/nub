// Node starts a script of its own with `fork`, and in an artifact `process.execPath` is the
// program, which runs itself whatever its arguments are. So each child here says which
// script it runs, with which arguments and flags. A copy of the program that was meant to be
// something else says so and stops.
import { fork, spawnSync } from "node:child_process";
import cluster from "node:cluster";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const heard = (child) =>
  new Promise((resolve) => {
    let message;
    child.on("message", (sent) => (message = sent));
    child.on("exit", (code) => resolve(`${message}:${code}`));
  });

const args = process.argv.slice(2);
// The property for the opposite has a name that makes the build unpack a `--smol` program,
// as it does for one with worker threads. From memory, a fork is started differently.
if (!cluster.isPrimary) {
  process.send(`worker(${args})`, () => process.disconnect());
} else if (args[0] === "again") {
  process.send(`program(${args.slice(1)})`, () => process.disconnect());
} else if (process.env.MARK) {
  console.log(`program(${args})`);
} else {
  process.env.MARK = "1";
  const dir = mkdtempSync(join(tmpdir(), "nub-child-process-"));
  const script = join(dir, "child.cjs");
  writeFileSync(
    script,
    `const said = \`script(\${process.argv.slice(2)}) \${typeof gc} \${!!process.noDeprecation}\`;
    if (process.argv[2] === "last") console.log(said);
    else {
      const { execSync, spawnSync } = require("node:child_process");
      const own = { cwd: __dirname, encoding: "utf8" };
      const { stdout } = spawnSync(process.execPath, ["-p", "6 * 7"], own);
      const shell = execSync(\`"\${process.execPath}" child.cjs last\`, own);
      process.send([said, stdout.trim(), shell.trim()].join(", "), () => process.disconnect());
    }`,
  );
  // One variable of the environment can't hold this with its quotes escaped.
  const long = '"\n'.repeat(process.platform === "win32" ? 10_000 : 45_000);
  const source = `/* ${long} */ String(typeof require)`;
  const answers = {
    script: await heard(fork(script, ["a b"], { execArgv: ["--expose-gc", "--no-deprecation"] })),
    program: await heard(fork(process.argv[1], ["again", "c d"])),
    worker: await heard(cluster.fork()),
    source: String(spawnSync(process.execPath, ["-p", source], { encoding: "utf8" }).stdout),
    named: String(spawnSync(process.argv0, ["-p", "Math.max(6, 7)"], { encoding: "utf8" }).stdout),
  };
  rmSync(dir, { recursive: true, maxRetries: 5 });
  console.log(
    Object.entries(answers)
      .map(([name, answer]) => `${name}=${answer.trim()}`)
      .join(" | "),
  );
}
