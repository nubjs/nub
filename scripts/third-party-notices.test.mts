// The npm package is where a user of the binary finds the licenses of what is in
// it. A license text added to the tree has to reach that file too.
//
// Run: node --test scripts/third-party-notices.test.mts
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("..", import.meta.url));
const read = (path: string) => readFileSync(join(ROOT, path), "utf8").replaceAll("\r\n", "\n");

// Benchmark fixtures, which are not in the binary.
const NOT_SHIPPED = "vltpkg-benchmarks-LICENSE";

void test("the npm package carries the license of all vendored code and data in the binary", () => {
  const texts = ["vendor/aube", "vendor/aube/licenses", "vendor/libsui"].flatMap((dir) =>
    readdirSync(join(ROOT, dir))
      .filter((name) => /LICENSE|NOTICE/.test(name) && name !== NOT_SHIPPED)
      .map((name) => `${dir}/${name}`),
  );
  const notices = read("npm/nub/THIRD_PARTY_NOTICES.md");
  const missing = texts.filter((path) => !notices.includes(read(path).trim()));
  assert.deepEqual(missing, [], "add these texts to npm/nub/THIRD_PARTY_NOTICES.md");

  const { files } = JSON.parse(read("npm/nub/package.json"));
  assert.ok(files.includes("THIRD_PARTY_NOTICES.md"), "npm/nub/package.json does not publish the notices");
});
