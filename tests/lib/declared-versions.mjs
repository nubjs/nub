// Prints the version every project of a workspace loads of each dependency, the copy
// Node finds from the project's own directory, and what that copy loads of its own
// dependencies. Fails where a project's caret range declares another major.
//
// Usage: node declared-versions.mjs <workspace root>
import { existsSync, readdirSync, readFileSync, realpathSync } from "node:fs";
import { dirname, join } from "node:path";

const root = realpathSync(process.argv[2]);
const manifest = (dir) => JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
const packages = join(root, "packages");
const members = existsSync(packages) ? readdirSync(packages).map((name) => join(packages, name)) : [];

function installed(from, name) {
  const dir = join(from, "node_modules", name);
  if (existsSync(join(dir, "package.json"))) return realpathSync(dir);
  return from === root ? undefined : installed(dirname(from), name);
}
const versionOf = (dir) => (dir ? manifest(dir).version : "nothing");

let wrong = 0;
for (const project of [root, ...members]) {
  const { dependencies, devDependencies } = manifest(project);
  for (const [name, range] of Object.entries({ ...dependencies, ...devDependencies })) {
    const copy = installed(project, name);
    const version = versionOf(copy);
    console.log(`${manifest(project).name}: ${name} ${version}`);
    for (const own of Object.keys((copy && manifest(copy).dependencies) ?? {}).sort()) {
      console.log(`  ${name}: ${own} ${versionOf(installed(copy, own))}`);
    }
    const major = /^\^([1-9]\d*)\./.exec(range)?.[1];
    if (major === undefined || version.split(".")[0] === major) continue;
    console.log(`FAILED: ${manifest(project).name} declares ${name}@${range} and loads ${version}`);
    wrong++;
  }
}
process.exit(wrong ? 1 : 0);
