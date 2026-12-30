// Compiles a few programs with each given nub and compares what they print with Node.
//   node .github/compile-programs.mjs <folder in the temp dir> [<name>=<nub binary>…]
// ONLY=spelling runs the last part alone: projects in a folder that is spelled another way.
// `released`, the published 0.11.9, is installed here and is one of them unless RELEASED=no.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { requireDisposableHost, sandboxUserEnv } from "../tests/lib/host-guard.mjs";

requireDisposableHost("package installs and compiled programs");
const [folder, ...given] = process.argv.slice(2);
fs.mkdirSync(folder, { recursive: true });
const root = fs.realpathSync.native(folder);
const env = sandboxUserEnv(path.join(root, "user"));
const win = process.platform === "win32";
const exe = win ? ".exe" : "";
const nodeDir = path.dirname(process.execPath);
const npmCli = [
  path.join(nodeDir, "node_modules/npm/bin/npm-cli.js"),
  path.join(nodeDir, "../lib/node_modules/npm/bin/npm-cli.js"),
].find((at) => fs.existsSync(at));

function run(program, args, cwd, more = {}, timeout = 600_000) {
  const began = performance.now();
  const done = spawnSync(program, args, { cwd, env: { ...env, ...more }, encoding: "utf8", timeout, maxBuffer: 1 << 26 });
  return {
    ok: done.status === 0,
    status: done.status ?? done.signal ?? done.error?.code,
    out: (done.stdout ?? "").replaceAll("\r\n", "\n"),
    err: done.stderr ?? "",
    s: (performance.now() - began) / 1000,
  };
}
const lines = (text, count) =>
  text
    .trim()
    .split(/\r?\n/)
    .filter((line) => line.trim())
    .slice(0, count)
    .map((line) => `      ${line.slice(0, 260)}`)
    .join("\n");
function must(done, what) {
  if (!done.ok) throw new Error(`${what}: ${done.status}\n${lines(done.out + done.err, 30)}`);
  return done;
}
function write(dir, files) {
  for (const [name, body] of Object.entries(files)) {
    const at = path.join(dir, name);
    fs.mkdirSync(path.dirname(at), { recursive: true });
    fs.writeFileSync(at, typeof body === "string" ? body : JSON.stringify(body));
  }
}

const tools = path.join(root, "tools");
write(tools, { "package.json": { private: true } });
const packages = ["pnpm@10.28.0", "@nubjs/nub@0.11.9"];
must(run(process.execPath, [npmCli, "install", "--ignore-scripts", "--no-audit", "--no-fund", ...packages], tools), "tools");
const pnpmCli = path.join(tools, "node_modules/pnpm/bin/pnpm.cjs");
const released = path.join(tools, `node_modules/@nubjs/nub-${process.platform}-${process.arch}/bin/nub${exe}`);
if (!win) fs.chmodSync(released, 0o755);
const builds = [
  ...(process.env.RELEASED === "no" ? [] : [["released", released, { __NUB_LAUNCHER_TEMPLATE: undefined }]]),
  ...given.map((pair) => [pair.slice(0, pair.indexOf("=")), pair.slice(pair.indexOf("=") + 1), {}]),
];
for (const [name, nub, more] of builds) {
  const asked = run(nub, ["--version"], root, more);
  console.log(`${name}: ${asked.status} ${(asked.out + asked.err).trim().split("\n")[0]} ${nub}`);
}

const installers = {
  npm: (dir) => must(run(process.execPath, [npmCli, "install", "--no-audit", "--no-fund"], dir), "npm"),
  pnpm: (dir) => must(run(process.execPath, [pnpmCli, "install", "--config.dangerouslyAllowAllBuilds=true"], dir), "pnpm"),
};
const schema = `generator client {
  provider = "prisma-client-js"
}
datasource db {
  provider = "sqlite"
  url      = env("DATABASE_URL")
}
model User {
  id   Int    @id @default(autoincrement())
  name String @unique
}
`;
const prisma = {
  deps: { prisma: "6.19.3", "@prisma/client": "6.19.3" },
  files: {
    "prisma/schema.prisma": schema,
    "index.js": `const { PrismaClient, Prisma } = require("@prisma/client");
process.env.DATABASE_URL = "file:" + process.cwd().split(require("path").sep).join("/") + "/t.db";
(async () => {
  const p = new PrismaClient();
  await p.$executeRawUnsafe('CREATE TABLE "User" ("id" INTEGER PRIMARY KEY AUTOINCREMENT, "name" TEXT NOT NULL UNIQUE)');
  console.log(await p.user.create({ data: { name: "ada" } }), await p.user.count());
  await p.user.create({ data: { name: "ada" } }).catch((e) => console.log(e.code, e.constructor.name, e instanceof Prisma.PrismaClientKnownRequestError));
  await p.$disconnect();
})();
`,
  },
  setup: (dir) =>
    must(run(process.execPath, [path.join(dir, "node_modules/prisma/build/index.js"), "generate"], dir, { DATABASE_URL: "file:./dev.db" }), "generate"),
};
const programs = {
  "prisma (npm)": { by: "npm", ...prisma },
  "prisma (pnpm)": { by: "pnpm", ...prisma },
  // Without the query engine the generated client holds no addon.
  "prisma, no engine (npm)": {
    by: "npm",
    ...prisma,
    deps: { ...prisma.deps, "@prisma/adapter-libsql": "6.19.3" },
    files: {
      "prisma/schema.prisma": schema.replace('"prisma-client-js"', '"prisma-client-js"\n  engineType = "client"'),
      "index.js": prisma.files["index.js"]
        .replace("new PrismaClient()", 'new PrismaClient({ adapter: new Adapter({ url: "file:t.db" }) })')
        .replace("process.env.", 'const sqlite = require("@prisma/adapter-libsql");\nconst Adapter = sqlite.PrismaLibSQL ?? sqlite.PrismaLibSql;\nprocess.env.'),
    },
  },
  "jsdom (pnpm)": {
    by: "pnpm",
    deps: { jsdom: "26.1.0" },
    files: {
      "index.js": `const { JSDOM } = require("jsdom");
const { window } = new JSDOM("<style>p { color: red }</style><p>hi <b>there</b></p>", { url: "https://example.com/a?b=1" });
const p = window.document.querySelector("p");
console.log(p.textContent, window.getComputedStyle(p).color, window.getComputedStyle(p).display, window.location.search);
console.log(new window.URL("x", "https://example.com/a/").href, new window.DOMParser().parseFromString("<a/>", "text/xml").documentElement.nodeName);
`,
    },
  },
  "pino (pnpm)": {
    by: "pnpm",
    deps: { pino: "9.14.0", "pino-pretty": "13.1.2" },
    files: {
      "index.js": `const pino = require("pino");
const log = pino({ base: null, timestamp: false, transport: { target: "pino-pretty", options: { colorize: false, sync: true } } });
log.info({ a: 1 }, "hello");
log.error(new Error("no").message);
`,
    },
  },
};

/// What a program unpacked, by file.
function shipped(dir) {
  for (const entry of fs.readdirSync(dir, { recursive: true, withFileTypes: true })) {
    if (!entry.isFile()) continue;
    const at = path.join(entry.parentPath, entry.name);
    const name = path.relative(dir, at).split(path.sep).join("/").replace(/\b[0-9a-f]{16,}\b/g, "#");
    console.log(`   FILE ${name} ${fs.statSync(at).size}`);
  }
}

const rows = [];
function compare(name, dir, entry, flags) {
  const node = run(process.execPath, [entry], dir, {}, 60_000);
  console.log(`\n== ${name}\n   node: ${node.status}\n${lines(node.out, 8)}`);
  if (!node.ok) console.log(lines(node.err, 8));
  for (const [build, nub, more] of builds) {
    const away = fs.mkdtempSync(path.join(root, "run-"));
    const artifact = path.join(away, `program${exe}`);
    const made = run(nub, ["compile", "--target", process.versions.node, ...flags, "--out", artifact, entry], dir, more);
    let verdict = "refused";
    if (made.ok) {
      const ran = run(artifact, [], away, { XDG_CACHE_HOME: path.join(away, "cache") }, 60_000);
      const same = ran.ok === node.ok && ran.out === node.out;
      verdict = `${same ? "same as Node" : "DIFFERENT"}, ${(fs.statSync(artifact).size / 1e6).toFixed(2)} MB`;
      if (!same) console.log(`   ${build}: program ended with ${ran.status}\n${lines(ran.out, 6)}\n${lines(ran.err, 14)}`);
      const said = made.err.split("\n").filter((line) => /unbundled|copies|twice|warning|not find/i.test(line));
      if (said.length) console.log(`   ${build} said\n${lines(said.join("\n"), 6)}`);
      if (all && build !== "released") shipped(path.join(away, "cache"));
    } else {
      console.log(`   ${build}: compile ended with ${made.status}\n${lines(made.err, 14)}`);
    }
    rows.push([name, build, verdict, `${made.s.toFixed(0)} s`]);
  }
}

let number = 0;
const all = process.env.ONLY !== "spelling";
for (const [name, { by, deps, files, setup }] of all ? Object.entries(programs) : []) {
  const dir = path.join(root, `p${number++}`);
  try {
    write(dir, { "package.json": { name: "program", private: true, dependencies: deps }, ...files });
    installers[by](dir);
    setup?.(dir);
    compare(name, dir, "index.js", []);
  } catch (error) {
    console.log(`\n== ${name}\n   ${error.message}`);
    rows.push([name, "-", "NOT RUN", ""]);
  }
}

// One small program, started from a plain folder, from a share and from a path too long for the
// short form. `one` and `two` share `state`, and `host` loads a client that it doesn't list.
const pkg = (name, body, deps = []) => ({
  [`node_modules/${name}/package.json`]: {
    name,
    version: "1.0.0",
    main: "index.js",
    dependencies: Object.fromEntries(deps.map((dep) => [dep, "*"])),
  },
  [`node_modules/${name}/index.js`]: body,
});
const kit = {
  "package.json": { name: "kit", private: true },
  "data/words.txt": "words",
  "main.mjs": `import fs from "node:fs";
import { host } from "host";
import { one } from "one";
import { two } from "@two/two";
import far from "./src/far.cjs";
console.log(host(), one === two, far.name, fs.readFileSync(new URL("./data/words.txt", import.meta.url), "utf8"));
`,
  "src/far.cjs": 'exports.name = require("node:path").basename(__dirname);\n',
  ...pkg("host", "exports.host = () => require('.host/client/default');\n"),
  ...pkg("one", "exports.one = require('state');\n", ["state"]),
  ...pkg("@two/two", "exports.two = require('state');\n", ["state"]),
  ...pkg("state", "module.exports = {};\n"),
  "node_modules/.host/client/package.json": { name: ".host/client", main: "default.js" },
  "node_modules/.host/client/default.js": "module.exports = 'generated';\n",
};
const flags = ["host", "one", "@two/two", "state"].flatMap((name) => ["--unbundled", name]);
if (all) {
  const plain = path.join(root, "kit");
  write(plain, kit);
  compare("kit", plain, "main.mjs", [...flags, "--include", "data"]);
  const long = path.join(root, "l".repeat(120), "o".repeat(120), "kit");
  write(long, kit);
  const far = path.join(long, "main.mjs");
  compare(`kit, ${far.length} characters`, root, far, [...flags, "--include", path.join(long, "data")]);
  if (win) {
    // Not by `localhost`, which a file URL drops, so Node can't load a module from there.
    const hosts = ["127.0.0.1", process.env.COMPUTERNAME];
    const shares = hosts.map((host) => `\\\\${host}\\${plain[0]}$${plain.slice(2)}`);
    const share = shares.find((at) => fs.existsSync(at));
    console.log(`\nshare ${share}`);
    compare("kit on a share", share, "main.mjs", [...flags, "--include", "data"]);
    compare("kit by its path on a share", root, path.join(share, "main.mjs"), [...flags, "--include", path.join(share, "data")]);
  }
}

// Projects that are installed, started and compiled in a folder by another spelling than its
// own. The links of an install hold that spelling.
const sdl = {
  "package.json": { name: "team", private: true, workspaces: ["packages/*"] },
  "pnpm-workspace.yaml": "packages:\n  - packages/*\n",
  "packages/schema/package.json": {
    name: "@acme/schema",
    version: "1.0.0",
    main: "index.js",
    dependencies: { graphql: "16.11.0" },
  },
  "packages/schema/index.js": `const { GraphQLObjectType, GraphQLSchema, GraphQLString } = require("graphql");
const fields = { hello: { type: GraphQLString, resolve: () => "world" } };
exports.schema = new GraphQLSchema({ query: new GraphQLObjectType({ name: "Query", fields }) });
exports.graphql = require("graphql");
`,
};
const app = (range) => ({
  "packages/app/package.json": {
    name: "app",
    version: "1.0.0",
    private: true,
    dependencies: { "@acme/schema": range, graphql: "16.11.0" },
  },
  "packages/app/index.js": `const lib = require("@acme/schema");
const graphql = require("graphql");
console.log("one graphql:", lib.graphql === graphql);
graphql.graphql({ schema: lib.schema, source: "{ hello }" }).then((done) => console.log(JSON.stringify(done)));
`,
});
const project = (name) => {
  const { by, deps, files, setup } = programs[name];
  return { by, setup, at: ".", files: { "package.json": { name: "program", private: true, dependencies: deps }, ...files } };
};
const spelledPrograms = {
  "workspace (npm)": { by: "npm", at: "packages/app", files: { ...sdl, ...app("*") }, link: "node_modules/@acme/schema" },
  "workspace (pnpm)": { by: "pnpm", at: "packages/app", files: { ...sdl, ...app("workspace:*") }, link: "packages/app/node_modules/@acme/schema" },
  "pino (pnpm)": { ...project("pino (pnpm)"), link: "node_modules/pino" },
  "jsdom (pnpm)": { ...project("jsdom (pnpm)"), link: "node_modules/jsdom" },
  "prisma (pnpm)": { ...project("prisma (pnpm)"), link: "node_modules/@prisma/client" },
};
if (win) {
  const folder = path.join(root, "Spelled");
  fs.mkdirSync(folder, { recursive: true });
  must(run("subst", ["X:", folder], root), "subst");
  const other = (drive) => (drive === drive.toLowerCase() ? drive.toUpperCase() : drive.toLowerCase());
  const spellings = {
    "its own name": folder,
    "short name": fs.mkdtempSync(path.join(os.tmpdir(), "spelled-")),
    "lower case": folder.toLowerCase(),
    "other drive letter": other(folder[0]) + folder.slice(1),
    "subst drive": "X:\\",
  };
  for (const [spelling, base] of Object.entries(spellings)) {
    for (const [name, { by, at, files, setup, link }] of Object.entries(spelledPrograms)) {
      const title = `${name}, ${spelling}`;
      const dir = path.join(base, `s${number++}`);
      try {
        write(dir, files);
        installers[by](dir);
        setup?.(dir);
        console.log(`\n${title}: ${dir} links to ${fs.readlinkSync(path.join(dir, link))}`);
        compare(title, path.join(dir, at), "index.js", []);
      } catch (error) {
        console.log(`\n== ${title}\n   ${error.message}`);
        rows.push([title, "-", "NOT RUN", ""]);
      }
    }
  }
  // What asking Windows for a folder's own name costs.
  const folders = fs.readdirSync(folder, { recursive: true, withFileTypes: true }).filter((entry) => entry.isDirectory());
  const paths = [...new Set(folders.map((entry) => path.join(entry.parentPath, entry.name)))].slice(0, 5000);
  for (const round of ["first", "again"]) {
    const began = performance.now();
    for (const at of paths) fs.realpathSync.native(at);
    const ms = performance.now() - began;
    console.log(`\nreal path of ${paths.length} folders, ${round}: ${ms.toFixed(0)} ms, ${((ms / paths.length) * 1000).toFixed(0)} us each`);
  }
}
console.log(`\n${rows.map((row) => row.join(" | ")).join("\n")}`);
