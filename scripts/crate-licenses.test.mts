// Run: node --test scripts/crate-licenses.test.mts
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { crateLicenses, licenseTexts } from "./crate-licenses.mts";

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

void test("a notice about other projects' code is shipped, and doesn't pass for the crate's own license", (t) => {
  const dir = mkdtempSync(path.join(tmpdir(), "crate-licenses-"));
  t.after(() => rmSync(dir, { recursive: true }));
  const textsOf = (license: string, files: Record<string, string>) => {
    for (const [name, text] of Object.entries(files)) writeFileSync(path.join(dir, name), text);
    return licenseTexts({ name: "acme", version: "1.0.0", source: null, license, repository: null, manifest_path: path.join(dir, "Cargo.toml") });
  };
  const mit = (holder: string) => `Copyright ${holder}\n\nPermission is hereby granted, free of charge`;

  assert.deepEqual(textsOf("MIT", { "NOTICE.md": mit("somebody else") }), [], "only a notice");
  const files = { LICENSE: "MIT or Apache-2.0. One file is from Go.", "LICENSE-APACHE": "TERMS AND CONDITIONS FOR USE", "LICENSE-MIT": mit("acme"), "LICENSE-THIRD-PARTY": mit("a third project") };
  assert.deepEqual(
    textsOf("MIT OR Apache-2.0", files),
    [files.LICENSE, files["LICENSE-MIT"], files["LICENSE-THIRD-PARTY"], mit("somebody else")],
    "everything but the Apache license",
  );
});
