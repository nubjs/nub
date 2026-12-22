// The Linux musl and arm64 releases build the addon and the compile launcher with `cross`,
// each from inside its own workspace. `cross` mounts that workspace and its path dependencies
// into the container and leaves the repository's root manifest out, so a crate it reaches
// that inherits anything (`version.workspace = true`, `[lints] workspace = true`) fails to
// load there: "failed to find a workspace root". Every build outside the container still
// passes, so without this the first thing to fail is a release.
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, normalize } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("..", import.meta.url));

/** The manifest's lines, numbered, without comments. */
const lines = (manifest: string) =>
  readFileSync(join(repo, manifest), "utf8")
    .split(/\r?\n/)
    .map((text, i) => ({ line: i + 1, text: text.replace(/(^|\s)#.*/, "") }));

/** Manifests of the crates `manifest` depends on by path, build and dev dependencies included. */
const pathDependencies = (manifest: string) =>
  lines(manifest)
    .flatMap(({ text }) => [...text.matchAll(/\bpath\s*=\s*["']([^"']+)["']/g)])
    .map(([, path]) => normalize(join(dirname(manifest), path, "Cargo.toml")).replaceAll("\\", "/"))
    .filter((dependency) => existsSync(join(repo, dependency)));

for (const workspace of ["crates/nub-native", "crates/nub-launcher"]) {
  void test(`every crate ${workspace} is cross-built with has a self-contained manifest`, () => {
    const root = `${workspace}/Cargo.toml`;
    const reached = new Set([root]);
    for (const manifest of reached) for (const found of pathDependencies(manifest)) reached.add(found);
    reached.delete(root);
    assert.ok(reached.size > 0, `found no path dependencies in ${root}`);

    const inherited = [...reached].flatMap((manifest) =>
      lines(manifest)
        .filter(({ text }) => /\bworkspace\s*=/.test(text))
        .map(({ line, text }) => `${manifest}:${line}: ${text.trim()}`),
    );
    assert.deepEqual(
      inherited,
      [],
      `write these out in full, as crates/nub-cache-key/Cargo.toml does:\n  ${inherited.join("\n  ")}`,
    );
  });
}
