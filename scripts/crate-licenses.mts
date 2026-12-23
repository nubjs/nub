// Writes the licenses of the Rust crates in a release build into one text file, each
// text once, below the crates it applies to.
//
// Most crates ship their license text. For the others it is in scripts/crate-licenses/,
// in a file named <owner>__<repository>, which the test asks for.
//
// Usage: node scripts/crate-licenses.mts <target triple> <output file>
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("..", import.meta.url));
const TEXTS = path.join(ROOT, "scripts/crate-licenses");

/** The workspaces whose code is in a platform package, with the features of the release build. */
const BINARIES = [
  { dir: ".", crate: "nub-cli", features: "embed-runtime,compile" },
  { dir: "crates/nub-native", crate: "nub-native", features: "" },
  { dir: "crates/nub-launcher", crate: "nub-launcher", features: "" },
];

/** Projects of crates that don't name their repository. */
const PROJECTS: Record<string, string> = {
  rolldown_plugin_asset_module: "rolldown/rolldown",
  rolldown_plugin_chunk_import_map: "rolldown/rolldown",
  rolldown_plugin_copy_module: "rolldown/rolldown",
  rolldown_plugin_data_url: "rolldown/rolldown",
  string_wizard: "rolldown/rolldown",
  "tree-sitter-iter": "zizmorcore/zizmor",
};

interface Crate {
  name: string;
  version: string;
  source: string | null;
  license: string | null;
  repository: string | null;
  manifest_path: string;
}

const LICENSE_FILE = /^(li[cs]en[cs]es?|copying|copyright|notices?|unlicense)([-_. ][^/]*)?$/i;
/** Files about code a crate took from others. A license in one isn't the crate's own. */
const NOTICE_FILE = /^notices?([-_. ]|$)|third.?party/i;
/** Every file in a folder of this name is a license text. */
const LICENSE_FOLDER = /^\.?licen[cs]es$/i;
const SOURCE_FILE = /\.(rs|c|h|py|js|json|toml|sh)$/;
/** Tests and docs aren't linked. `spdx` has license texts as data, in src/text/. */
const NOT_LINKED = /^(tests?|benches|examples?|fixtures|docs?|fuzz|assets|text|\..*)$/;
/**
 * No crate needs the GPL. Some ship its text beside another license to choose from, and
 * liblzma-sys for build tools of xz. A crate under the GPL alone is left without a text.
 */
const GPL = /^\s*GNU (LESSER )?GENERAL PUBLIC LICENSE/;
/** What a license says, as opposed to a file that only names one and points elsewhere. */
const GRANT =
  /Permission (is hereby granted|is granted to anyone|to use, copy)|Redistribution and use|TERMS AND CONDITIONS FOR USE|free and unencumbered software|Statement of Purpose|Community Data License Agreement/i;

const read = (file: string) => readFileSync(file, "utf8").replaceAll("\r\n", "\n").trim();

function cargo(dir: string, args: string[]): string {
  return execFileSync("cargo", args, {
    cwd: path.join(ROOT, dir),
    encoding: "utf8",
    maxBuffer: 2 ** 28,
    stdio: ["ignore", "pipe", "inherit"],
  });
}

/** The registry crates linked into the binaries for a target. */
function linkedCrates(target: string): Crate[] {
  const crates = new Map<string, Crate>();
  for (const { dir, crate, features } of BINARIES) {
    // `cargo metadata` has the paths, but it unites the features of the whole
    // workspace, so what is linked comes from `cargo tree`.
    const flags = ["--locked", ...(features ? ["--features", features] : [])];
    const tree = cargo(dir, ["tree", ...flags, "-p", crate, "--target", target, "-e", "normal,no-proc-macro", "--prefix", "none"]);
    const linked = new Set(tree.split("\n").map((line) => line.split(" ", 2).join(" ")));
    const metadata = cargo(dir, ["metadata", ...flags, "--format-version", "1", "--filter-platform", target]);
    for (const pkg of (JSON.parse(metadata) as { packages: Crate[] }).packages) {
      const id = `${pkg.name} v${pkg.version}`;
      if (pkg.source && linked.has(id)) crates.set(id, pkg);
    }
  }
  return [...crates].sort(([a], [b]) => (a < b ? -1 : 1)).map(([, crate]) => crate);
}

function licenseFiles(dir: string, all = false): string[] {
  return readdirSync(dir, { withFileTypes: true })
    .sort((a, b) => (a.name < b.name ? -1 : 1))
    .flatMap((entry) => {
      const file = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (LICENSE_FOLDER.test(entry.name)) return licenseFiles(file, true);
        return NOT_LINKED.test(entry.name) ? [] : licenseFiles(file);
      }
      return (all || LICENSE_FILE.test(entry.name)) && !SOURCE_FILE.test(entry.name) ? [file] : [];
    });
}

function projectText(crate: Crate): string | undefined {
  const project = /^https:\/\/github\.com\/([^/]+\/[^/]+?)(\.git)?(\/|$)/.exec(crate.repository ?? "")?.[1] ?? PROJECTS[crate.name];
  const file = path.join(TEXTS, project?.replace("/", "__") ?? "");
  return project && existsSync(file) ? read(file) : undefined;
}

/** The texts to ship for a crate, or none without a license of its own. */
export function licenseTexts(crate: Crate): string[] {
  const dir = path.dirname(crate.manifest_path);
  const files = licenseFiles(dir).filter((file) => read(file) && !GPL.test(read(file)));
  const isOwn = (file: string) => {
    const folder = path.dirname(file);
    return folder === dir || (path.dirname(folder) === dir && LICENSE_FOLDER.test(path.basename(folder)));
  };
  const own = files.filter(isOwn);
  const nested = files.filter((file) => !isOwn(file));
  if (!own.some((file) => !NOTICE_FILE.test(path.basename(file)) && GRANT.test(read(file).replace(/[\s/*#]+/g, " ")))) {
    const text = projectText(crate);
    return text ? [text, ...[...own, ...nested].map(read)] : [];
  }
  // Of a choice such as "MIT OR Apache-2.0", the shorter text is enough. Only the files
  // named after the other licenses go: the rest can be about code taken from others.
  const choice = /^[^()]+$/.test(crate.license ?? "") && !/ AND /.test(crate.license ?? "") ? (crate.license ?? "").split(/ OR | ?\/ ?/) : [];
  const isMit = (file: string) => /mit/i.test(path.basename(file));
  const others = choice.includes("MIT") && own.some(isMit) ? choice.filter((name) => name !== "MIT").map((name) => name.split("-")[0].toLowerCase()) : [];
  const isOther = (file: string) => !isMit(file) && others.some((name) => path.basename(file).toLowerCase().includes(name));
  return [...own.filter((file) => !isOther(file)), ...nested].map(read);
}

/** The text file for a target, and the crates no license text was found for. */
export function crateLicenses(target: string): { text: string; missing: string[] } {
  const texts = new Map<string, { text: string; of: string[] }>();
  const add = (of: string, text: string) => {
    // Many copies differ in nothing but line breaks.
    const key = text.replace(/\s+/g, " ");
    const entry = texts.get(key) ?? { text, of: [] };
    if (!entry.of.includes(of)) entry.of.push(of);
    texts.set(key, entry);
  };
  const missing: string[] = [];
  // Cargo doesn't list these two.
  add("The Rust standard library", read(path.join(TEXTS, "rust-lang__rust")));
  if (target.includes("musl")) add("musl", read(path.join(TEXTS, "musl")));
  for (const crate of linkedCrates(target)) {
    const id = `${crate.name} ${crate.version}`;
    const found = licenseTexts(crate);
    for (const text of found) add(id, text);
    if (found.length === 0) missing.push(`${id} (${crate.license ?? "no license stated"}) ${crate.repository ?? ""}`.trim());
  }

  // Not "=", which AWS-LC's license uses for headings of its own.
  const line = "#".repeat(80);
  const sections = [...texts.values()].map(({ text, of }) => `${line}\n${of.join(", ")}\n${line}\n\n${text}\n`);
  if (missing.length) sections.push(`${line}\nWithout a license text\n${line}\n\n${missing.join("\n")}\n`);
  const intro = "The Rust code from other projects in this build of Nub, with its licenses. Each text\nstands below the crates it applies to.\n";
  return { text: [intro, ...sections].join("\n"), missing };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [target, output] = process.argv.slice(2);
  if (!target || !output) throw new Error("usage: node scripts/crate-licenses.mts <target triple> <output file>");
  const { text, missing } = crateLicenses(target);
  writeFileSync(output, text);
  // The test stops a missing text. A release doesn't.
  for (const crate of missing) console.log(`::warning::no license text for ${crate}`);
  console.log(`✓ wrote ${output} (${text.length} characters)`);
}
