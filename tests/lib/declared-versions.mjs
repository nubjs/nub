// Prints the version every project of a workspace loads of each dependency, the copy
// Node finds from the project's own directory, and fails where a caret range declares
// another major.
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
  if (existsSync(join(dir, "package.json"))) return manifest(dir).version;
  return from === root ? "nothing" : installed(dirname(from), name);
}

let wrong = 0;
for (const project of [root, ...members]) {
  const { dependencies, devDependencies } = manifest(project);
  for (const [name, range] of Object.entries({ ...dependencies, ...devDependencies })) {
    const version = installed(project, name);
    console.log(`${manifest(project).name}: ${name} ${version}`);
    const major = /^\^([1-9]\d*)\./.exec(range)?.[1];
    if (major === undefined || version.split(".")[0] === major) continue;
    console.log(`FAILED: ${manifest(project).name} declares ${name}@${range} and loads ${version}`);
    wrong++;
  }
}
process.exit(wrong ? 1 : 0);
