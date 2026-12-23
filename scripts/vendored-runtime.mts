// The npm packages every Nub binary carries in its runtime's node_modules, read from the list
// the build itself checks: VENDORED_RUNTIME_PACKAGES, which crates/nub-core/build.rs requires.
import { readFileSync } from "node:fs";

export function vendoredRuntimePackages(): string[] {
  const source = readFileSync(new URL("../crates/nub-core/src/node/vendored_runtime.rs", import.meta.url), "utf8");
  const list = /VENDORED_RUNTIME_PACKAGES: &\[&str\] = &\[([^\]]*)\];/.exec(source)?.[1];
  if (!list) throw new Error("could not find VENDORED_RUNTIME_PACKAGES in vendored_runtime.rs");
  return [...list.matchAll(/"([^"]+)"/g)].map((m) => m[1]);
}
