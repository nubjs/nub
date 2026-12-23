// Code written for Node starts `process.execPath` to run Node, and in an artifact that
// is the program: a dependency that does it at start began the program again, whose own
// copy of the dependency did the same, without end. Each command line here is one only
// Node can mean, except the last, which names the program's own path.
//
// Every child carries MARK, so a copy that should have been Node says so and stops.
import { execFile, execFileSync, spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";

if (process.env.MARK) {
  console.log(`program(${process.argv.slice(2)})`);
} else {
  process.env.MARK = "1";
  const node = process.execPath;
  const dir = mkdtempSync(join(tmpdir(), "nub-self-start-"));
  const script = join(dir, "check.cjs");
  writeFileSync(script, "console.log(`script(${process.argv.slice(2)})`)");
  const text = { encoding: "utf8" };
  const answers = [
    spawnSync(node, ["-p", "[1, 2].map(String).join()"], text).stdout,
    execFileSync(node, ["--input-type=module", "-e", "console.log(typeof import.meta.url)"], text),
    (await promisify(execFile)(node, ["--no-warnings", script, "later"])).stdout,
    spawnSync(node, [join(dir, "missing.js")], text).status,
    spawnSync(node, [process.argv[1], "again"], text).stdout,
  ];
  rmSync(dir, { recursive: true });
  console.log(`ok:${answers.map((answer) => String(answer).trim()).join(":")}`);
}
