// Run: node --test scripts/crate-licenses.test.mts
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { crateLicenses } from "./crate-licenses.mts";

const release = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");
const targets = [...release.matchAll(/"platform":"[^"]+",.*"target":"([^"]+)"/g)].map((match) => match[1]);

void test("every crate in a release build has a license text", () => {
  assert.equal(targets.length, 8, "the targets of release.yml's build matrix");
  const missing = new Set<string>();
  for (const target of targets) {
    const found = crateLicenses(target);
    assert.match(found.text, /^serde \d|, serde \d/m, `${target}: the crates were not found`);
    for (const crate of found.missing) missing.add(crate);
  }
  assert.deepEqual([...missing], [], "add the license text of the project as scripts/crate-licenses/<owner>__<repository>");
});
