// Code written for Node starts `process.execPath` to run Node, and in an artifact that
// is the program: a dependency that does it at start began the program again, whose own
// copy of the dependency did the same, without end. The first command lines here are ones
// only Node can mean, and the last ones are for the program.
//
// Every child carries MARK, so a copy that should have been Node says so and stops.
import { execFile, execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const node = process.execPath;
const text = { encoding: "utf8" };
const input = resolve(process.argv[2] ?? "");
// How a program that knows it is one executable starts itself, and how Node starts it.
const itself = /[\\/]node(\.exe)?$/.test(node) ? [process.argv[1]] : [];
const marked = (MARK, cwd) => ({ ...text, cwd, env: { ...process.env, MARK }, timeout: 60_000 });
const start = (args, options) => String(spawnSync(node, args, options).stdout).trim();

if (process.env.MARK === "hands a pipe to a copy") {
  console.log(start([...itself, input], marked("1")));
} else if (process.env.MARK === "runs its input") {
  console.log(`runs ${start([input], marked("1"))}`);
} else if (process.env.MARK === "uses a shell") {
  console.log(start([input, "shell"], { ...text, shell: true }));
} else if (process.env.MARK) {
  console.log(`program(${process.argv.slice(2).map((arg) => basename(arg))})`);
} else {
  process.env.MARK = "1";
  const dir = mkdtempSync(join(tmpdir(), "nub-self-start-"));
  const script = join(dir, "check.cjs");
  const hook = join(dir, "hook.cjs");
  writeFileSync(script, "console.log(`script(${process.argv.slice(2)}${globalThis.hook ?? ''})`)");
  writeFileSync(hook, "globalThis.hook = ' after its hook';");
  if (process.platform !== "win32") spawnSync("mkfifo", [join(dir, "pipe")]);
  // An artifact that unpacks its Node into this one has a path to quote.
  const cache = join(dir, "a cache");
  mkdirSync(cache, { mode: 0o700 });
  const shell = marked("uses a shell", dir);
  shell.env.XDG_CACHE_HOME = cache;
  const answers = {
    source: start(["-p", "[1, 2].map(String).join()"], text),
    module: execFileSync(
      node,
      ["--input-type=module", "-e", "console.log(typeof import.meta.url)"],
      text,
    ),
    import: start(["--input-type", "module", "-e", `import "${pathToFileURL(script)}"`], text),
    flag: (await promisify(execFile)(node, ["--no-warnings", script, "later"])).stdout,
    value: start(["--title", "x", "-r", hook, script], text),
    missing: spawnSync(node, [join(dir, "missing.js")], text).status,
    shell: start([...itself, "check.cjs"], shell),
    runner: start([...itself, "check.cjs"], marked("runs its input", dir)),
    itself: start([process.argv[1], "again"], text),
    // Nobody writes to the pipe, so a copy that opens it is there until the timeout.
    pipe: start([...itself, "pipe"], marked("hands a pipe to a copy", dir)),
  };
  rmSync(dir, { recursive: true, maxRetries: 5 });
  console.log(
    Object.entries(answers)
      .map(([name, answer]) => `${name}=${String(answer).trim()}`)
      .join(" "),
  );
}
