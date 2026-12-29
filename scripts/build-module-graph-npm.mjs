// Stage npm/module-graph, the package that runs many instances of an app in one Node
// process. Its own code is tracked there; the resolver and transpiler it shares with the
// `nub` binary and the standalone runner are copied from runtime/ to npm/module-graph/runtime/.
//
//   node scripts/build-module-graph-npm.mjs [--pack]
//
// The native addon isn't staged: the package depends on the runner's platform packages,
// which scripts/build-runner-npm.mjs fills. `--pack` also runs `npm pack`.
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { dirname, join, posix, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repo = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const packageDir = join(repo, "npm", "module-graph");

// What npm/module-graph/lib imports, and every file those load in turn.
const files = new Set(["transform-core.mjs", "floor-builtin.mjs", "loader-platform.cjs"]);
for (const file of files) {
  const source = readFileSync(join(repo, "runtime", file), "utf8");
  for (const [, specifier] of source.matchAll(/(?:\bfrom |\bimport\(|require\()"(\.{1,2}\/[\w./-]+\.[cm]js)"/g)) {
    files.add(posix.join(posix.dirname(file), specifier));
  }
}

rmSync(join(packageDir, "runtime"), { recursive: true, force: true });
for (const file of files) {
  const to = join(packageDir, "runtime", file);
  mkdirSync(dirname(to), { recursive: true });
  cpSync(join(repo, "runtime", file), to);
}
cpSync(join(repo, "LICENSE"), join(packageDir, "LICENSE"));
console.log(`staged ${[...files].sort().join(", ")}`);

if (process.argv.includes("--pack")) {
  execFileSync("npm", ["pack"], { cwd: packageDir, stdio: "inherit", shell: process.platform === "win32" });
}
