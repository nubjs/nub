// Records what npm, pnpm and Node answer for the inputs in cases.mjs, into the
// JSON files beside it that the Rust tests compare Nub with. See README.md.
import { spawnSync, spawn } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseEnv } from "node:util";
import { requireDisposableHost, sandboxUserEnv } from "../lib/host-guard.mjs";
import * as cases from "./cases.mjs";

requireDisposableHost("installs npm's and pnpm's own packages and runs three pnpm releases");

const REFERENCES = {
  semver: "7.8.6",
  "@npmcli/map-workspaces": "5.0.3",
  pnpm10: "npm:pnpm@10.34.10",
  pnpm11: "npm:pnpm@11.29.1",
  pnpm12: "npm:pnpm@12.30.1",
};
const PNPM = ["pnpm10", "pnpm11", "pnpm12"];

const out = process.argv[2] ?? path.dirname(fileURLToPath(import.meta.url));
const tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "reference-answers-")));
const env = {
  ...sandboxUserEnv(path.join(tmp, "home")),
  // `pnpm exec` may otherwise install first; nothing here has dependencies to install.
  pnpm_config_verify_deps_before_run: "false",
  npm_config_verify_deps_before_run: "false",
  CI: "1",
};
const tools = path.join(tmp, "tools");
fs.mkdirSync(tools);
fs.writeFileSync(path.join(tools, "package.json"), JSON.stringify({ dependencies: REFERENCES }));
// pnpm 12's own install script puts its binary in place.
const install = spawnSync("npm", ["install", "--no-audit", "--no-fund"], {
  cwd: tools,
  env,
  encoding: "utf8",
});
if (install.status !== 0) throw new Error(install.stdout + install.stderr);
const require = createRequire(path.join(tools, "index.js"));
const installed = (name) => JSON.parse(fs.readFileSync(path.join(tools, "node_modules", name, "package.json"), "utf8"));

/** Writes one JSON file with each case on its own line, so a diff names cases. */
function write(name, head, lists) {
  const parts = Object.entries(head).map(([k, v]) => `  ${JSON.stringify(k)}: ${JSON.stringify(v)}`);
  for (const [k, rows] of Object.entries(lists)) {
    parts.push(`  ${JSON.stringify(k)}: [\n${rows.map((r) => `    ${JSON.stringify(r)}`).join(",\n")}\n  ]`);
  }
  fs.writeFileSync(path.join(out, `${name}.json`), `{\n${parts.join(",\n")}\n}\n`);
}

/** `fn` over `items`, a few at a time, results in order. */
async function pool(items, fn) {
  const results = [];
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const i = next++;
      results[i] = await fn(items[i], i);
    }
  };
  await Promise.all(Array.from({ length: os.availableParallelism() }, worker));
  return results;
}

/** What `pnpm <argv>` prints, and its error if it fails. */
function pnpm(version, options, argv) {
  const manifest = installed(version);
  const bin = path.join(tools, "node_modules", version, manifest.bin.pnpm ?? manifest.bin);
  const js = /\.[cm]?js$/.test(bin);
  return new Promise((resolve, reject) => {
    const child = spawn(js ? process.execPath : bin, js ? [bin, ...argv] : argv, { env, ...options });
    let stdout = "";
    let all = "";
    child.stdout.on("data", (d) => ((stdout += d), (all += d)));
    child.stderr.on("data", (d) => (all += d));
    child.on("error", reject);
    child.on("close", (status) => {
      const error = /ERR_PNPM_\w+/.exec(all)?.[0] ?? /\berror\b\W+(.+)/i.exec(all)?.[1] ?? all;
      resolve({ stdout, error: status === 0 ? undefined : error.trim() });
    });
  });
}

/** The project directories `pnpm <args> exec pwd` runs in, in order, or its error. */
async function pnpmRuns(version, root, args) {
  const { stdout, error } = await pnpm(version, { cwd: root }, [...args, "--workspace-concurrency=1", "exec", "pwd"]);
  if (error !== undefined) return error;
  const dirs = stdout.split("\n").filter((line) => line.startsWith(path.dirname(root)));
  return dirs.map((dir) => path.relative(root, dir)).filter((dir) => dir !== "");
}

const put = (file, text) => {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, text);
};

function semverAnswers() {
  const semver = require("semver");
  const { versions, engines, pins, ordered } = cases.semver;
  const row = (range, options) => [
    range,
    semver.validRange(range, options) === null
      ? null
      : versions.map((v) => (semver.satisfies(v, range, options) ? "Y" : "n")).join(""),
  ];
  write("semver", { recorded: `semver ${installed("semver").version}`, versions, ordered }, {
    // `checkEngine` in npm-install-checks, and pnpm's package-is-installable.
    engines: engines.map((range) => row(range, { includePrerelease: true })),
    pins: pins.map((range) => row(range)),
    order: ordered.map((a) => ordered.map((b) => "<=>"[semver.compare(a, b) + 1]).join("")),
  });
}

async function memberAnswers() {
  const mapWorkspaces = require("@npmcli/map-workspaces");
  const { tree, patterns, yaml } = cases.members;
  const plant = (root) => {
    for (const dir of tree) put(path.join(root, dir, "package.json"), JSON.stringify({ name: dir.replace(/\W/g, "_"), version: "1.0.0" }));
  };
  const ask = async (root, text) => {
    put(path.join(root, "pnpm-workspace.yaml"), text);
    const answers = {};
    for (const version of PNPM) {
      const dirs = await pnpmRuns(version, root, ["-r"]);
      answers[version] = Array.isArray(dirs) ? dirs.sort() : dirs;
    }
    return answers;
  };
  const byPatterns = await pool(patterns, async (list, i) => {
    const root = path.join(tmp, `members-${i}`, "root");
    plant(root);
    put(path.join(root, "package.json"), JSON.stringify({ name: "root", version: "1.0.0", workspaces: list }));
    const npm = await mapWorkspaces({ cwd: root, pkg: { workspaces: list } }).then(
      (found) => [...found.values()].map((dir) => path.relative(root, dir)).sort(),
      (error) => error.code,
    );
    return { patterns: list, npm, ...(await ask(root, `packages: ${JSON.stringify(list)}\n`)) };
  });
  const byYaml = await pool(yaml, async (text, i) => {
    const root = path.join(tmp, `yaml-${i}`, "root");
    plant(root);
    put(path.join(root, "package.json"), JSON.stringify({ name: "root", version: "1.0.0", workspaces: ["tools"] }));
    return { yaml: text, ...(await ask(root, text)) };
  });
  write("members", { recorded: versions(), tree }, { patterns: byPatterns, yaml: byYaml });
}

async function graphAnswers() {
  const rows = await pool(Object.entries(cases.graph), async ([name, workspace], i) => {
    const { projects, yaml = "linkWorkspacePackages: true\n", args } = workspace;
    const root = path.join(tmp, `graph-${i}`, "root");
    put(path.join(root, "package.json"), JSON.stringify({ name: "root", version: "1.0.0", private: true }));
    put(path.join(root, "pnpm-workspace.yaml"), `packages: ["*"]\n${yaml}`);
    for (const [dir, manifest] of Object.entries(projects)) {
      const fields = Object.entries({ name: dir, version: "1.0.0", ...manifest }).filter(([, value]) => value !== null);
      put(path.join(root, dir, "package.json"), JSON.stringify(Object.fromEntries(fields)));
    }
    const answers = {};
    for (const version of PNPM) answers[version] = await pnpmRuns(version, root, args);
    return { name, projects, yaml, args, ...answers };
  });
  write("graph", { recorded: versions() }, { cases: rows });
}

function envAnswers() {
  write("env", { recorded: `node ${process.versions.node}` }, { files: cases.env.map((text) => [text, parseEnv(text)]) });
}

/** Every name pnpm reads from pnpm-workspace.yaml: the fields of the struct it parses the file into. */
async function settingAnswers() {
  const { version } = installed("pnpm12");
  const url = `https://raw.githubusercontent.com/pnpm/pnpm/v${version}/pnpm/crates/config/src/workspace_yaml/settings.rs`;
  const source = await (await fetch(url)).text();
  const [, struct] = /pub struct WorkspaceSettings \{\n(.*?)\n\}/s.exec(source);
  const fields = struct.matchAll(/^(?<attributes>(?: *(?:\/\/|#).*\n)*) *pub (?:r#)?(?<field>\w+):/gm);
  const settings = [];
  for (const { groups: { attributes, field } } of fields) {
    if (attributes.includes("serde(skip)")) continue;
    settings.push(/rename = "(\w+)"/.exec(attributes)?.[1] ?? field.replace(/_(\w)/g, (_, letter) => letter.toUpperCase()));
  }
  if (settings.length < 200) throw new Error(`only ${settings.length} settings in ${url}`);
  settings.sort();
  // The ones that `pnpm config set --global` refuses to put in pnpm's own config.yaml.
  const majors = ["pnpm11", "pnpm12"];
  const asked = settings.flatMap((name) => majors.map((major) => [major, name]));
  const refused = await pool(asked, async ([major, name], i) => {
    const cwd = path.join(tmp, "global", String(i));
    fs.mkdirSync(cwd, { recursive: true });
    const { error } = await pnpm(major, { cwd, env: { ...env, XDG_CONFIG_HOME: cwd } }, ["config", "set", "--global", name, "true"]);
    return error === "ERR_PNPM_CONFIG_SET_UNSUPPORTED_YAML_CONFIG_KEY" && name;
  });
  const notGlobal = settings.filter((name) => refused.includes(name));
  if (!notGlobal.includes("autoInstallPeers") || notGlobal.includes("scriptShell")) {
    throw new Error(`refused globally: ${notGlobal.join(" ")}`);
  }
  const recorded = majors.map((major) => `pnpm ${installed(major).version}`).join(", ");
  write("settings", { recorded }, { settings, notGlobal });
}

const versions = () => ["@npmcli/map-workspaces", ...PNPM].map((name) => `${installed(name).name} ${installed(name).version}`);

try {
  semverAnswers();
  envAnswers();
  await memberAnswers();
  await graphAnswers();
  await settingAnswers();
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}
