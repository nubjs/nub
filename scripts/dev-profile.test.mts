// Run with: node --test scripts/dev-profile.test.mts
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const read = (path: string) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8").replaceAll("\r\n", "\n");

// Cargo has no pattern for "path dependencies", so the root Cargo.toml lists the engine's crates by
// name. One left out builds optimized: nothing fails, and each edit below it just takes longer.
void test("dev builds leave every engine crate unoptimized", () => {
  const profile = read("Cargo.toml").match(/^\[profile\.dev\.package\]\n((?:.+\n)+)/m)?.[1] ?? "";
  const listed = [...profile.matchAll(/^(aube[\w-]*) = \{ opt-level = 0 \}$/gm)].map((m) => m[1]);
  const locked = [...read("Cargo.lock").matchAll(/^name = "(aube[\w-]*)"$/gm)].map((m) => m[1]);
  assert.ok(locked.length > 10, `parse broke: Cargo.lock names only ${locked.join(", ")}`);
  assert.deepEqual(listed, locked);
});
