import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";

const require = createRequire(import.meta.url);
const { nubCacheRoot } = require("../runtime/cache-root.cjs") as {
  nubCacheRoot: (input: { env: Record<string, string>; platform: string; homedir: () => string | null }) => string | null;
};
type Case = { platform: string; env: Record<string, string>; home: string | null; root: string | null };
const vectors = JSON.parse(
  readFileSync(new URL("../crates/nub-core/src/node/cache_root_vectors.json", import.meta.url), "utf8"),
) as { cases: Case[]; resolved: { platform: string; XDG_CACHE_HOME: string; root: string }[] };

void test("the runtime finds the cache root the launcher creates", () => {
  for (const { platform, env, home, root } of vectors.cases) {
    assert.equal(nubCacheRoot({ env, platform, homedir: () => home }), root, JSON.stringify({ platform, env, home }));
  }
});

// What the root is resolved against is the host's, so each platform checks its own.
void test("a relative cache root resolves as the launcher resolves it", () => {
  const platform = process.platform === "win32" ? "win32" : "posix";
  const cwd = process.cwd();
  const fill = (text: string) => text.replace("{cwd}", cwd).replace("{drive}", cwd.slice(0, 2));
  for (const { XDG_CACHE_HOME, root } of vectors.resolved.filter((c) => c.platform === platform)) {
    const env = { XDG_CACHE_HOME: fill(XDG_CACHE_HOME) };
    assert.equal(nubCacheRoot({ env, platform: process.platform, homedir: () => null }), fill(root), XDG_CACHE_HOME);
  }
});

void test("a process the launcher spawned takes the launcher's cache root", () => {
  const env = { __NUB_RUNTIME_CONFIG: JSON.stringify({ cacheRoot: "C:\\Windows\\system32\\config\\systemprofile\\AppData\\Local\\nub" }) };
  const home = () => "C:\\Windows\\system32\\config\\systemprofile";
  assert.equal(nubCacheRoot({ env, platform: "win32", homedir: home }), "C:\\Windows\\system32\\config\\systemprofile\\AppData\\Local\\nub");
  assert.equal(nubCacheRoot({ env: { __NUB_RUNTIME_CONFIG: "{}" }, platform: "win32", homedir: home }), null);
});
