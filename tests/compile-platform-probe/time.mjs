// How long programs take from their start to their end, or to their first answer.
//
//   before    built by Nub before the change
//   unpacks   built by Nub now, as an executable that unpacks Node on its first start
//   one file  built by Nub now, as an executable that is Node itself
import { execFileSync, spawn, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { compile, copyOf, dropCopy, envWith, fresh, here, mac, median, node, out, quantile, windows } from "./lib.mjs";

const only = process.env.PROBE_ONLY?.split(",");
const wants = (name) => !only || only.includes(name);

const source = path.join(out, "source");
fs.cpSync(path.join(here, "programs"), source, { recursive: true });
fs.writeFileSync(path.join(source, ".node-version"), `${process.versions.node}\n`);
fs.writeFileSync(path.join(source, "note.txt"), "x");
const npm = path.join(path.dirname(node), windows ? "" : "../lib", "node_modules/npm/bin/npm-cli.js");
execFileSync(node, [npm, "install", "--no-audit", "--no-fund", "--ignore-scripts", "--loglevel=error", "--no-update-notifier"], {
  cwd: source,
  env: envWith(path.join(out, "npm-cache")),
  stdio: "inherit",
});

const more = { CHILD_SCRIPT: path.join(source, "message.mjs") };
const programs = {
  child: { says: /hello, Ada 3[^]*a word from the child/ },
  cli: { says: /hello, Ada 3/ },
  express: { server: true },
  typescript: { says: /^6\.0\.3 [^]*const a = 1/ },
};
const shapes = { before: ["before", []], unpacks: ["after", ["--include", "note.txt"]], "one file": ["after", []] };

/** The milliseconds from the start of `file` to its end, or to the first answer. */
function start(file, program, cache) {
  return new Promise((resolve, reject) => {
    const from = performance.now();
    const child = spawn(file, [], {
      cwd: source,
      env: envWith(cache, more),
      stdio: ["ignore", program.server ? "pipe" : "ignore", "ignore"],
      windowsHide: true,
    });
    let answered;
    child.on("error", reject);
    child.on("exit", (code, signal) => {
      const took = answered ?? performance.now() - from;
      if (code === 0 && (!program.server || answered)) resolve(took);
      else reject(new Error(`${file} ended with ${code ?? signal}`));
    });
    if (!program.server) return;
    let said = "";
    let asked = false;
    child.stdout.on("data", async (data) => {
      const port = /port (\d+)\n/.exec((said += data))?.[1];
      if (!port || asked) return;
      asked = true;
      const response = await fetch(`http://127.0.0.1:${port}/items/7`, { headers: { connection: "close" } });
      if ((await response.json()).id === 7) answered = performance.now() - from;
    });
  });
}

/** Check what `file` prints before timing it. */
function check(name, file, program) {
  if (program.server) return;
  const ran = spawnSync(file, [], { cwd: source, env: envWith(fresh("check-cache"), more), encoding: "utf8" });
  if (ran.status !== 0 || !program.says.test(ran.stdout)) {
    throw new Error(`${name} printed ${JSON.stringify(ran.stdout)}, ${ran.status}, ${ran.stderr}`);
  }
}

const shown = (value) => value.toFixed(value < 100 ? 1 : 0).padStart(6);

/** Time `arms` in turns, each round in another order, and print what came out. */
async function compare(title, arms, rounds, time) {
  const names = Object.keys(arms);
  const took = Object.fromEntries(names.map((name) => [name, []]));
  for (let round = 0; round < rounds; round++) {
    for (let i = 0; i < names.length; i++) {
      const name = names[(i + round) % names.length];
      took[name].push(await time(arms[name], name, round));
    }
  }
  console.log(`\n${title}, ${rounds} each`);
  for (const name of names) {
    const all = took[name];
    console.log(
      `  ${name.padEnd(22)} ${shown(median(all))} ms   middle half ${shown(quantile(all, 0.25))} to ${shown(quantile(all, 0.75))}` +
        `   all ${shown(Math.min(...all))} to ${shown(Math.max(...all))}   first ${shown(all[0])}`,
    );
  }
  const ratio = (a, b) => {
    if (!took[a] || !took[b]) return;
    const each = took[a].map((value, round) => value / took[b][round]);
    console.log(`  ${a} / ${b}: ${median(each).toFixed(2)} (${quantile(each, 0.25).toFixed(2)} to ${quantile(each, 0.75).toFixed(2)})`);
  };
  ratio("one file", "unpacks");
  ratio("one file", "before");
  ratio("unpacks", "before");
  return took;
}

const cacheOf = (name) => `caches/${name.replace(/\W+/g, "_")}`;

/** A first start: the file is at a new path, and the cache is empty. */
async function firstStart(file, program, name) {
  const copy = copyOf(file);
  const took = await start(copy, program, fresh(cacheOf(name)));
  dropCopy(copy);
  return took;
}

function shell(command, args) {
  const ran = spawnSync(command, args, { encoding: "utf8" });
  return `${ran.stdout ?? ""}${ran.stderr ?? ""}${ran.error ?? ""}`.trim();
}

if (mac) {
  console.log(shell("sw_vers", []));
  console.log(shell("sysctl", ["-n", "machdep.cpu.brand_string", "hw.ncpu", "hw.memsize"]));
  console.log(`${shell("csrutil", ["status"])}\n${shell("spctl", ["--status"])}`);
}
const defender = (what) =>
  console.log(shell("powershell", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", path.join(here, "defender.ps1"), what]));
if (windows) defender("status");

const files = {};
for (const [name, program] of Object.entries(programs)) {
  files[name] = {};
  for (const [shape, [build, flags]] of Object.entries(shapes)) {
    const file = compile(build, source, `${name}.mjs`, `${name}-${shape.replace(" ", "-")}`, flags);
    check(`${name} ${shape}`, file, program);
    files[name][shape] = file;
  }
}

async function starts(label, firsts, laters) {
  for (const [name, program] of Object.entries(programs)) {
    await compare(`${label}first start, ${name}`, files[name], firsts, (file, arm) => firstStart(file, program, arm));
  }
  for (const [name, program] of Object.entries(programs)) {
    for (const [shape, file] of Object.entries(files[name])) {
      const cache = fresh(cacheOf(shape));
      for (let i = 0; i < 4; i++) await start(file, program, cache);
    }
    await compare(`${label}later start, ${name}`, files[name], laters, (file, arm) =>
      start(file, program, path.join(out, cacheOf(arm))),
    );
  }
}
if (wants("starts")) await starts("", 11, 15);

// Whether the system keeps what it found out about a file, and by what: the path or the content.
async function content(label) {
  const rounds = 7;
  const many = {};
  for (const shape of ["unpacks", "one file"]) {
    const [build, flags] = shapes[shape];
    many[shape] = [];
    for (let i = 0; i < rounds; i++) {
      const entry = `cli-${i}.mjs`;
      fs.writeFileSync(path.join(source, entry), `globalThis.copy = "${label}${i}";\n${fs.readFileSync(path.join(source, "cli.mjs"))}`);
      many[shape].push(compile(build, source, entry, `cli-${shape.replace(" ", "-")}-${i}`, flags));
    }
  }
  const once = {};
  for (const shape of Object.keys(many)) {
    once[`${shape}, new content`] = { file: (round) => many[shape][round] };
    once[`${shape}, seen before`] = { file: () => many[shape][0] };
  }
  await compare(`${label}first start of a small tool by content`, once, rounds, ({ file }, arm, round) =>
    firstStart(file(round), programs.cli, arm),
  );
}
if (wants("content")) await content("");

if (mac && wants("system")) {
  // The system's part alone: Node itself, which does as little as it can.
  const original = path.join(out, "system", "node");
  fs.mkdirSync(path.dirname(original), { recursive: true });
  fs.copyFileSync(node, original);
  const signed = (i) => {
    const copy = copyOf(original);
    execFileSync("codesign", ["--force", "--sign", "-", "--identifier", `probe${i}`, copy], { stdio: "ignore" });
    return copy;
  };
  const run = (file) => {
    const from = performance.now();
    execFileSync(file, ["--version"], { stdio: "ignore", env: envWith(path.join(out, "caches")) });
    return performance.now() - from;
  };
  const known = signed("-known");
  run(known);
  let count = 0;
  const arms = {
    "new signature": () => signed(++count),
    "known, new path": () => copyOf(known),
    "same path": () => known,
  };
  await compare("node --version", arms, 9, (make) => {
    const file = make();
    const took = run(file);
    if (file !== known) dropCopy(file);
    return took;
  });
  console.log(`  size ${(fs.statSync(known).size / 1e6).toFixed(0)} MB`);
  // What the system's policy service wrote down meanwhile.
  const log = shell("log", ["show", "--last", "15m", "--style", "compact", "--predicate", 'process == "syspolicyd" OR process == "XprotectService"']);
  const lines = log.split("\n");
  console.log(`\nthe policy service logged ${lines.length} lines in 15 minutes, the last ones`);
  console.log(lines.slice(-25).map((line) => line.slice(0, 260)).join("\n"));
}

if (windows && wants("defender")) {
  defender("on");
  await starts("with Defender on, ", 9, 9);
  await content("with Defender on, ");
  defender("status");
  defender("scan");
}
