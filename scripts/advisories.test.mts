// The daily advisory check's own rules. Its answers come from OSV and cargo, and the script checks
// those on every run by asking about versions it knows to be vulnerable.
//
// Run: node --test scripts/advisories.test.mts
import { test } from "node:test";
import assert from "node:assert/strict";
import { join } from "node:path";
import { readFileSync } from "node:fs";
import { findings, lockedVersions, report, upstreamCrates, type Package, type Vuln } from "./advisories.mts";
import { vendoredRuntimePackages } from "./vendored-runtime.mts";

const crate = (name: string, version: string, lockfile: string): Package => ({ ecosystem: "crates.io", name, version, lockfiles: [lockfile] });
const advisory = (id: string, aliases: string[], name: string, fixed: string): Vuln => ({
  id,
  aliases,
  summary: `About ${id}`,
  affected: [
    { package: { name }, ranges: [{ events: [{}, { fixed }] }] },
    { package: { name: "another-crate" }, ranges: [{ events: [{ fixed: "1.2.3" }] }] },
  ],
});

void test("an advisory is reported once, whichever databases, versions and lockfiles it comes from", () => {
  // How OSV really answers: one advisory under two databases' names, linked both ways, and a
  // crate spelled with an underscore in one of them.
  const vulns = [
    advisory("GHSA-aaaa", ["CVE-1", "RUSTSEC-1"], "block_buffer", "0.12.1"),
    advisory("RUSTSEC-1", ["CVE-1", "GHSA-aaaa"], "block-buffer", "0.12.1"),
    advisory("RUSTSEC-2", [], "block-buffer", "0.12.2"),
  ];
  const found = findings([
    { pkg: crate("block-buffer", "0.12.0", "Cargo.lock"), vulns },
    { pkg: crate("block-buffer", "0.12.1", "vendor/aube/Cargo.lock"), vulns: [vulns[2]] },
    { pkg: crate("sha2", "0.11.0", "Cargo.lock"), vulns: [] },
  ]);
  assert.deepEqual(found.map((f) => f.ids), [["GHSA-aaaa", "CVE-1", "RUSTSEC-1"], ["RUSTSEC-2"]]);
  assert.equal(
    report(found),
    [
      "block-buffer 0.12.0 (Cargo.lock)",
      "  About GHSA-aaaa",
      "    fixed in 0.12.1, https://osv.dev/vulnerability/GHSA-aaaa",
      "",
      "block-buffer 0.12.0 (Cargo.lock), 0.12.1 (vendor/aube/Cargo.lock)",
      "  About RUSTSEC-2",
      "    fixed in 0.12.2, https://osv.dev/vulnerability/RUSTSEC-2",
      "",
    ].join("\n"),
  );
});

void test("reads crates from cargo tree, the ones copied into vendor/ too, but not Nub's own", () => {
  const root = join("/home", "me", "nub");
  const tree = [
    `nub-core v0.11.7 (${join(root, "crates", "nub-core")})`,
    `nub-core v0.11.7 (${join(root, "crates", "nub-core")}) (*)`,
    "zstd-sys v2.1.3+zstd.1.5.7",
    "serde_derive v1.0.228 (proc-macro)",
    "zstd-sys v2.1.3+zstd.1.5.7 (*)",
    "serde_derive v1.0.228 (proc-macro) (*)",
    `libsui v0.16.4 (${join(root, "vendor", "libsui")})`,
    `aube-util v2.2.9 (${join(root, "vendor", "aube", "crates", "aube-util")}) (*)`,
    "",
  ].join("\n");
  assert.deepEqual(upstreamCrates(tree, join(root, "crates")), [
    "zstd-sys 2.1.3+zstd.1.5.7",
    "serde_derive 1.0.228",
    "libsui 0.16.4",
    "aube-util 2.2.9",
  ]);
});

void test("reads a vendored npm package's version from nub.lock, and refuses one that isn't there", () => {
  const lock = readFileSync("nub.lock", "utf8");
  const names = vendoredRuntimePackages();
  assert.deepEqual(lockedVersions(lock, names).map(([name]) => name).sort(), names);
  const [, version] = lockedVersions(lock, ["@oxc-project/runtime"])[0];
  assert.equal(version, JSON.parse(readFileSync("package.json", "utf8")).dependencies["@oxc-project/runtime"]);
  assert.throws(() => lockedVersions(lock, ["left-pad"]), /nub\.lock has no left-pad/);
});

void test("every acknowledged advisory says why", () => {
  const acknowledged: Record<string, string> = JSON.parse(readFileSync("scripts/advisories-acknowledged.json", "utf8"));
  for (const [id, why] of Object.entries(acknowledged)) {
    assert.match(id, /^(RUSTSEC|GHSA|CVE)-/, id);
    assert.ok(why.length > 20, `${id} has no reason`);
  }
});
