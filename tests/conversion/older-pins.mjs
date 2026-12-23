// The releases that the manifests in a fixture's `older/` pin, where the fixture's own have
// ranges.
//
// Usage: node older-pins.mjs hold <fixture> <yarn.lock>   put each under its range
//        node older-pins.mjs check <fixture> <locked>     fail unless declared-versions.mjs
//                                                         printed them to <locked>
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [mode, fixture, file] = process.argv.slice(2);
const packages = join(fixture, "packages");
const members = existsSync(packages) ? readdirSync(packages).map((name) => join("packages", name)) : [];
const projects = [".", ...members].map((dir) => {
  const read = (path) => (existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : {});
  const own = read(join(fixture, dir, "package.json"));
  return { own, older: read(join(fixture, "older", dir, "package.json")) };
});
const text = readFileSync(file, "utf8");

if (mode === "hold") {
  const renamed = new Map();
  for (const { own, older } of projects) {
    for (const field of ["dependencies", "resolutions"]) {
      for (const [name, release] of Object.entries(older[field] ?? {})) {
        renamed.set(`${name}@${release}`, `${name}@${own[field][name]}`);
        // Yarn 4 writes `npm:` before every range.
        renamed.set(`${name}@npm:${release}`, `${name}@npm:${own[field][name]}`);
      }
    }
  }
  // An entry begins with a line of all the ranges it is for.
  const separator = text.includes("__metadata:") ? ", " : '", "';
  const held = text.replace(/^[^\s#].*(?=:$)/gm, (line) => {
    const ranges = line.replaceAll('"', "").split(", ");
    if (!ranges.some((range) => renamed.has(range))) return line;
    return `"${ranges.map((range) => renamed.get(range) ?? range).join(separator)}"`;
  });
  writeFileSync(file, held);
} else {
  const lines = text.split("\n");
  const forced = projects[0].older.resolutions ?? {};
  const pinned = projects.flatMap(({ own, older }) =>
    Object.entries(own.dependencies ?? {}).flatMap(([name, range]) => {
      const release = forced[name] ?? older.dependencies?.[name] ?? range;
      return release === range ? [] : `${own.name}: ${name} ${release.replace(/.*@/, "")}`;
    }),
  );
  const moved = pinned.filter((line) => !lines.includes(line));
  for (const line of moved) console.log(`not in the source lockfile: ${line}`);
  process.exitCode = moved.length > 0 || pinned.length === 0 ? 1 : 0;
}
