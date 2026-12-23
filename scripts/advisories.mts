// Fails when a crate Nub is built from, or an npm package inside its binary, has a published
// security advisory that nobody has looked at yet. .github/workflows/advisories.yml runs it
// every day.
//
//   node scripts/advisories.mts
//
// It asks OSV (https://osv.dev), which carries both the RustSec and the GitHub databases: some
// advisories are only in one, and most are in both under two names. The crates come from
// `cargo tree`, not from the lockfiles, because cargo also locks crates that no feature
// combination compiles (quinn, behind reqwest's `quinn?/…` weak feature). Nothing is compiled.
// A crate copied into vendor/ counts as the one it was copied from, at the version it still names.
// The npm packages are the ones the build vendors into the runtime, at nub.lock's versions.
//
// An advisory Nub isn't affected by goes in advisories-acknowledged.json with the reason. Any of
// its names will do, and the entry covers that advisory alone.
import { execFileSync } from "node:child_process";
import { appendFileSync, readFileSync, realpathSync } from "node:fs";
import { dirname, resolve, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { vendoredRuntimePackages } from "./vendored-runtime.mts";

export type Package = { ecosystem: "crates.io" | "npm"; name: string; version: string; lockfiles: string[] };
export type Vuln = {
  id: string;
  aliases?: string[];
  summary?: string;
  affected?: { package?: { name: string }; ranges?: { events: { fixed?: string }[] }[] }[];
};
export type Finding = { ids: string[]; summary: string; fixed: string[]; packages: Package[] };

// One old advisory per ecosystem. If OSV doesn't name it, its silence about the rest means nothing.
const KNOWN = [
  { ecosystem: "crates.io", name: "zip", version: "8.6.0", id: "GHSA-m665-v7pm-7grj" },
  { ecosystem: "npm", name: "semver", version: "7.5.1", id: "GHSA-c2qf-rxjj-qqgw" },
];

const TREE = "tree --locked --workspace --all-features --target all --edges normal,build,dev --prefix none --format {p}".split(" ");

/** The crates in `cargo tree` output, as "name version", without Nub's own: the ones it prints with a path in `own`. */
export function upstreamCrates(tree: string, own: string): string[] {
  const theirs = tree.split("\n").filter((line) => line && !line.includes(` (${own}${sep}`));
  return [...new Set(theirs.map((line) => line.replace(/^(\S+) v(\S+).*$/, "$1 $2")))];
}

/** The versions nub.lock has of these packages. A name it doesn't have is an error. */
export function lockedVersions(lock: string, names: string[]): [name: string, version: string][] {
  const packages = lock.slice(lock.indexOf("\npackages:\n"), lock.indexOf("\nsnapshots:\n"));
  const all = [...packages.matchAll(/^ {2}'?(@?[^@'\s]+)@([^:'(]+)'?:$/gm)].map((m): [string, string] => [m[1], m[2]]);
  for (const name of names) if (!all.some((p) => p[0] === name)) throw new Error(`nub.lock has no ${name}`);
  return all.filter(([name]) => names.includes(name));
}

/** One finding per advisory and package name. OSV lists an advisory once per database, linked by aliases. */
export function findings(matches: { pkg: Package; vulns: Vuln[] }[]): Finding[] {
  const found: Finding[] = [];
  const add = <T,>(into: T[], items: T[]) => into.push(...items.filter((item) => !into.includes(item)));
  // Some advisories spell a crate with underscores.
  const same = (a: string | undefined, b: string) => a?.replaceAll("_", "-") === b.replaceAll("_", "-");
  for (const { pkg, vulns } of matches) {
    for (const vuln of vulns) {
      const ids = [vuln.id, ...(vuln.aliases ?? [])];
      let finding = found.find((f) => f.packages[0].name === pkg.name && f.ids.some((id) => ids.includes(id)));
      if (!finding) found.push((finding = { ids: [], summary: vuln.summary?.trim() ?? "", fixed: [], packages: [] }));
      add(finding.ids, ids);
      add(finding.packages, [pkg]);
      const ranges = (vuln.affected ?? []).filter((a) => same(a.package?.name, pkg.name)).flatMap((a) => a.ranges ?? []);
      add(finding.fixed, ranges.flatMap((range) => range.events.flatMap((event) => event.fixed ?? [])));
    }
  }
  return found;
}

/** The advisories under the package they are about, with exactly the versions and lockfiles they apply to. */
export function report(open: Finding[]): string {
  const affected = ({ packages }: Finding) =>
    `${packages[0].name} ${packages.map((p) => `${p.version} (${p.lockfiles.join(", ")})`).join(", ")}`;
  const groups = [...Map.groupBy(open, affected)].sort(([a], [b]) => a.localeCompare(b));
  return groups.map(([heading, group]) => [
    heading,
    ...group.flatMap(({ ids, summary, fixed }) => [
      `  ${summary}`,
      `    ${fixed.length ? `fixed in ${fixed.join(", ")}` : "no fixed version"}, https://osv.dev/vulnerability/${ids[0]}`,
    ]),
    "",
  ].join("\n")).join("\n");
}

function shippedPackages(): Package[] {
  const crates = new Map<string, Package>();
  const lockfiles = execFileSync("git", ["ls-files", "Cargo.lock", "*/Cargo.lock"], { encoding: "utf8" }).trim().split("\n");
  for (const lockfile of lockfiles) {
    const tree = execFileSync("cargo", TREE, { cwd: dirname(lockfile), encoding: "utf8", maxBuffer: 1 << 28, stdio: "pipe" });
    for (const key of upstreamCrates(tree, resolve("crates"))) {
      const [name, version] = key.split(" ");
      if (!crates.has(key)) crates.set(key, { ecosystem: "crates.io", name, version, lockfiles: [] });
      crates.get(key)!.lockfiles.push(lockfile);
    }
  }
  const vendored = lockedVersions(readFileSync("nub.lock", "utf8"), vendoredRuntimePackages());
  return [...crates.values(), ...vendored.map(([name, version]): Package => ({ ecosystem: "npm", name, version, lockfiles: ["nub.lock"] }))];
}

async function osv(path: string, body?: unknown): Promise<any> {
  for (let attempt = 1; ; attempt++) {
    try {
      const response = await fetch(`https://api.osv.dev/v1/${path}`, {
        method: body ? "POST" : "GET",
        body: body ? JSON.stringify(body) : undefined,
        signal: AbortSignal.timeout(30_000),
      });
      if (!response.ok) throw new Error(`OSV answered ${response.status} for ${path}`);
      return await response.json();
    } catch (error) {
      // A run that fails opens an issue, so one dropped connection must not fail it.
      if (attempt === 4) throw error;
      await new Promise((resolve) => setTimeout(resolve, attempt * 5_000));
    }
  }
}

async function main() {
  process.chdir(fileURLToPath(new URL("..", import.meta.url)));
  const acknowledged: Record<string, string> = JSON.parse(readFileSync("scripts/advisories-acknowledged.json", "utf8"));
  const packages = shippedPackages();

  const asked = [...KNOWN, ...packages];
  const ids: string[][] = [];
  // OSV takes at most 1000 queries at a time.
  for (let i = 0; i < asked.length; i += 1000) {
    const queries = asked.slice(i, i + 1000).map(({ ecosystem, name, version }) => ({ package: { ecosystem, name }, version }));
    const { results } = await osv("querybatch", { queries });
    if (results.length !== queries.length || results.some((r: any) => r.next_page_token)) throw new Error("OSV gave an incomplete answer");
    ids.push(...results.map((r: any) => (r.vulns ?? []).map((v: any) => v.id)));
  }
  for (const [i, { id, name, version }] of KNOWN.entries()) {
    if (!ids[i].includes(id)) throw new Error(`OSV no longer lists ${id} for ${name} ${version}, so its answer can't be trusted`);
  }
  const answers = ids.slice(KNOWN.length);

  const vulns = new Map<string, Vuln>();
  await Promise.all([...new Set(answers.flat())].map(async (id) => vulns.set(id, await osv(`vulns/${id}`))));
  const all = findings(packages.map((pkg, i) => ({ pkg, vulns: answers[i].map((id) => vulns.get(id)!) })));
  const open = all.filter((f) => !f.ids.some((id) => id in acknowledged));
  const unused = Object.keys(acknowledged).filter((id) => !all.some((f) => f.ids.includes(id)));

  let text = open.length
    ? `${report(open)}\n${open.length} ${open.length === 1 ? "advisory" : "advisories"} for ${packages.length} packages. Update the package, or record in scripts/advisories-acknowledged.json why Nub isn't affected.`
    : `No new advisories for ${packages.length} packages, ${all.length} acknowledged.`;
  if (unused.length) text += `\nNothing matches these any more, so they can go from scripts/advisories-acknowledged.json: ${unused.join(", ")}`;
  console.log(text);
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `\`\`\`\n${text}\n\`\`\`\n`);
  if (open.length) process.exitCode = 1;
}

if (process.argv[1] && pathToFileURL(realpathSync(process.argv[1])).href === import.meta.url) await main();
