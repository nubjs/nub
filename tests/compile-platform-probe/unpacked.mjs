// What an executable that unpacks Node keeps in its cache: the note about the boot, files that
// were damaged, files in use, and what interrupted starts leave behind.
import { spawn, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { compile, envWith, fresh, mac, node, out, windows } from "./lib.mjs";

let bad = 0;
function expect(what, met, detail = "") {
  if (!met) bad++;
  console.log(`${met ? "ok     " : "NOT OK "} ${what}${detail && ` (${detail})`}`);
}

const source = fresh("unpacked/source");
const write = (name, text) => fs.writeFileSync(path.join(source, name), text);
write(".node-version", `${process.versions.node}\n`);
write("package.json", '{"private":true}');
// The name is put together, so the file is read at run time and not bundled.
write(
  "one.mjs",
  'import { createRequire } from "node:module";\nconsole.log(createRequire(import.meta.url)(["./text", "cjs"].join(".")));\n',
);
write("text.cjs", 'module.exports = "as it was built";\n');
write("stay.mjs", 'console.log("up");\nprocess.stdin.once("data", () => { console.log("still here"); process.exit(); });\n');
fs.mkdirSync(path.join(source, "more"));
write("more/code.cjs", "module.exports = 1;\n".repeat(50));
write("more/data.txt", "some data\n");
fs.copyFileSync(path.join(out, "after/runtime/addons/nub-native.node"), path.join(source, "more", "library.node"));

const flags = ["--include", "text.cjs", "--include", "more"];
const one = compile("after", source, "one.mjs", "one", flags);
const stay = compile("after", source, "stay.mjs", "stay", flags);
const cache = fresh("unpacked/cache");
const nub = path.join(cache, "nub");

function run(file, more) {
  const ran = spawnSync(file, [], { cwd: source, env: envWith(cache, more), encoding: "utf8", timeout: 120_000 });
  return { code: ran.status, said: ran.stdout.trim(), err: ran.stderr.trim() };
}
const list = (directory) => (fs.existsSync(directory) ? fs.readdirSync(directory) : []);
const notes = () =>
  ["compile-app", "compile-node"].flatMap((kind) =>
    list(path.join(nub, kind)).filter((name) => name.endsWith(".nub-unwritten")).map((name) => path.join(nub, kind, name)),
  );
const directoriesOf = (kind) =>
  list(path.join(nub, kind)).map((name) => path.join(nub, kind, name)).filter((name) => fs.statSync(name).isDirectory());
const leftovers = () => list(nub).filter((name) => name.startsWith(".compile-"));

/** Make every note one from an earlier boot. It is changed in place: a new file is a copy. */
function restart() {
  for (const note of notes()) {
    const { mtimeMs } = fs.statSync(note);
    const rest = fs.readFileSync(note, "utf8").split("\n").slice(1).join("\n");
    const handle = fs.openSync(note, "r+");
    fs.ftruncateSync(handle);
    fs.writeSync(handle, `${windows ? "1000" : "another boot"}\n${rest}`, 0);
    fs.closeSync(handle);
    fs.utimesSync(note, Math.ceil(mtimeMs) / 1000, Math.ceil(mtimeMs) / 1000);
  }
}

/** Overwrite a byte of `file` and leave its length and its date. */
function damage(file, at) {
  const { atimeMs, mtimeMs, mode } = fs.statSync(file);
  fs.chmodSync(file, 0o755);
  const handle = fs.openSync(file, "r+");
  const byte = Buffer.alloc(1);
  fs.readSync(handle, byte, 0, 1, at);
  byte[0] = byte[0] === 0x75 ? 0x76 : 0x75;
  fs.writeSync(handle, byte, 0, 1, at);
  fs.closeSync(handle);
  fs.chmodSync(file, mode);
  fs.utimesSync(file, atimeMs / 1000, mtimeMs / 1000);
}

function bootNow() {
  if (windows) return Date.now() / 1000 - os.uptime();
  if (mac) return spawnSync("sysctl", ["-n", "kern.bootsessionuuid"], { encoding: "utf8" }).stdout.trim();
  return fs.readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();
}

console.log("\nThe note about the boot");
const first = run(one);
expect("a first start works", first.code === 0 && first.said === "as it was built", `${first.code} ${first.said} ${first.err}`);
expect("it leaves a note for the app and one for Node", notes().length === 2, notes().map((name) => path.basename(name)).join(", "));
for (const note of notes()) {
  const [boot, identity] = fs.readFileSync(note, "utf8").split("\n");
  const now = bootNow();
  expect(
    `the note says which boot it is: ${path.basename(path.dirname(note))}`,
    windows ? Math.abs(Number(boot) - now) <= 2 : boot === now,
    windows ? `noted ${boot}, now ${now.toFixed(1)}` : boot,
  );
  expect("  and which file it is", identity === (windows ? "-" : String(fs.statSync(note).ino)), identity);
}
if (windows) {
  const asked = spawnSync(
    "powershell",
    ["-NoProfile", "-Command", "([DateTimeOffset](Get-CimInstance Win32_OperatingSystem).LastBootUpTime).ToUnixTimeSeconds()"],
    { encoding: "utf8" },
  );
  console.log(`        Windows says that it started at ${asked.stdout.trim()}`);
}
const again = run(one);
expect("a second start in the same boot keeps it", again.said === "as it was built" && notes().length === 2);

const [app] = directoriesOf("compile-app");
const text = path.join(app, fs.readdirSync(app, { recursive: true }).find((name) => path.basename(name) === "text.cjs"));
const letter = fs.readFileSync(text, "utf8").indexOf("built") + 1;
damage(text, letter);
const trusting = run(one);
console.log(`        with a changed byte in the same boot it prints "${trusting.said}"`);
restart();
const doubting = run(one);
expect("a start in another boot restores a damaged file", doubting.said === "as it was built", doubting.said);
expect("  and then the notes go", notes().length === 0, notes().join(", "));

const [nodeDirectory] = directoriesOf("compile-node");
const unpackedNode = path.join(nodeDirectory, windows ? "node.exe" : "node");
fs.rmSync(cache, { recursive: true, maxRetries: 20, retryDelay: 100 });
fs.mkdirSync(cache, { mode: 0o700 });
run(one);
const whole = fs.readFileSync(unpackedNode);
damage(unpackedNode, Math.floor(whole.length / 2));
restart();
const repaired = run(one);
expect(
  "the same for Node",
  repaired.said === "as it was built" && whole.equals(fs.readFileSync(unpackedNode)),
  `${repaired.code} ${repaired.said} ${repaired.err}`,
);
const settled = run(one);
expect("  and one more start works", settled.said === "as it was built", `${notes().length} notes left`);

console.log("\nFiles that go while a program runs");
const running = spawn(stay, [], { cwd: source, env: envWith(cache), stdio: ["pipe", "pipe", "inherit"] });
let said = "";
running.stdout.on("data", (data) => (said += data));
const ended = new Promise((resolve) => running.on("exit", resolve));
while (!said.includes("up")) await new Promise((resolve) => setTimeout(resolve, 20));
const stayApp = directoriesOf("compile-app").find((name) => name !== app);
const inside = (name) => path.join(stayApp, fs.readdirSync(stayApp, { recursive: true }).find((found) => path.basename(found) === name));
const code = inside("code.cjs");
const data = inside("data.txt");
const library = inside("library.node");
fs.rmSync(code);
fs.truncateSync(data, 0);
fs.rmSync(library);
const second = spawnSync(stay, [], { cwd: source, env: envWith(cache), input: "go\n", encoding: "utf8" });
expect("a second copy starts", second.status === 0 && second.stdout.includes("still here"), `${second.status} ${second.stderr.trim()}`);
expect(
  "  and what was deleted is back",
  fs.existsSync(code) && fs.existsSync(library) && fs.statSync(code).size === 1000,
);
running.stdin.write("go\n");
expect("  and the first copy went on", (await ended) === 0 && said.includes("still here"));

if (windows) {
  console.log("\nA file in use");
  const intact = fs.readFileSync(library);
  fs.appendFileSync(library, "x");
  const hold = async (how) => {
    const holder = spawn(node, ["-e", `${how}; console.log("holds"); setInterval(() => {}, 1000);`], {
      env: envWith(cache, { LIBRARY: library, DATA: data }),
      stdio: ["ignore", "pipe", "inherit"],
    });
    await new Promise((resolve) => holder.stdout.once("data", resolve));
    return () => {
      const gone = new Promise((resolve) => holder.on("exit", resolve));
      holder.kill();
      return gone;
    };
  };
  const input = { cwd: source, env: envWith(cache), input: "go\n", encoding: "utf8" };
  const marker = path.join(stayApp, ".nub-complete");
  const refuses = (what) => {
    const refused = spawnSync(stay, [], input);
    expect(what, refused.status !== 0 && /in use by another process/.test(refused.stderr), `exit ${refused.status}`);
    console.log(refused.stderr.trim().replace(/^/gm, "        | "));
  };
  const works = (what) => {
    const ran = spawnSync(stay, [], input);
    expect(what, ran.status === 0 && fs.readFileSync(library).equals(intact), `exit ${ran.status} ${ran.stderr.trim()}`);
  };
  const letGo = await hold("process.dlopen({ exports: {} }, process.env.LIBRARY)");
  refuses("a damaged library that another program loaded is reported");
  await letGo();
  works("once that program is gone, the next start puts it back");
  fs.rmSync(marker);
  const close = await hold('require("fs").openSync(process.env.DATA)');
  refuses("a whole folder that has to go, with a file open in it, is reported");
  await close();
  works("once the file is closed, the next start replaces the folder");
  fs.rmSync(marker);
  const unload = await hold("process.dlopen({ exports: {} }, process.env.LIBRARY)");
  works("a folder with a loaded library is moved out of the way");
  await unload();
  console.log(`        left next to it: ${[...list(path.join(nub, "compile-app")), ...leftovers()].filter((name) => name.startsWith(".")).join(", ") || "nothing"}`);
}

console.log("\nWhat interrupted starts leave behind");
fs.rmSync(cache, { recursive: true, maxRetries: 20, retryDelay: 100 });
fs.mkdirSync(cache, { mode: 0o700 });
for (let i = 0; i < 4; i++) {
  const before = leftovers().length;
  const child = spawn(one, [], { cwd: source, env: envWith(cache), stdio: "ignore" });
  const end = new Promise((resolve) => child.on("exit", (exit, signal) => resolve(exit ?? signal)));
  // Without giving up the thread, since this has to be faster than the unpacking.
  const limit = performance.now() + 5000;
  while (leftovers().length === before && performance.now() < limit);
  child.kill("SIGKILL");
  await end;
}
const left = leftovers().length;
expect("four starts that were killed leave something", left > 0, `${left} folders`);
const next = run(one);
expect("a start right after works and leaves the young ones", next.said === "as it was built" && leftovers().length === left, `${leftovers().length} folders, ${next.err}`);
const old = Date.now() / 1000 - 11 * 60;
for (const name of leftovers()) fs.utimesSync(path.join(nub, name), old, old);
run(one);
expect("eleven minutes later a start removes them", leftovers().length === 0, `${leftovers().length} folders`);

console.log(`\n${bad === 0 ? "all as expected" : `${bad} not as expected`}`);
process.exitCode = bad === 0 ? 0 : 1;
