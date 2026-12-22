import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";

const require = createRequire(import.meta.url);
const { nubCacheRoot } = require("../runtime/cache-root.cjs") as {
  nubCacheRoot: (input: { env: Record<string, string>; platform: string; homedir: () => string | null; cwd?: () => string | null }) => string | null;
};
type Case = { platform: string; env: Record<string, string>; home: string | null; cwd?: string | null; root: string | null };
const vectors = JSON.parse(
  readFileSync(new URL("../crates/nub-core/src/node/cache_root_vectors.json", import.meta.url), "utf8"),
) as { cases: Case[] };

void test("the runtime finds the cache root the launcher creates", () => {
  for (const { platform, env, home, cwd = null, root } of vectors.cases) {
    const found = nubCacheRoot({ env, platform, homedir: () => home, cwd: () => cwd });
    assert.equal(found, root, JSON.stringify({ platform, env, home, cwd }));
  }
});

void test("a process the launcher spawned takes the launcher's cache root", () => {
  const env = { __NUB_RUNTIME_CONFIG: JSON.stringify({ cacheRoot: "C:\\Windows\\system32\\config\\systemprofile\\AppData\\Local\\nub" }) };
  const home = () => "C:\\Windows\\system32\\config\\systemprofile";
  assert.equal(nubCacheRoot({ env, platform: "win32", homedir: home }), "C:\\Windows\\system32\\config\\systemprofile\\AppData\\Local\\nub");
  assert.equal(nubCacheRoot({ env: { __NUB_RUNTIME_CONFIG: "{}" }, platform: "win32", homedir: home }), null);
});
