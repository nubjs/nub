// Guards which versions the metadata primer holds. The resolver reads each
// `major.minor` line's highest from the versions a seed holds plus the line
// highests it lists as dropped, and refetches a pick one of them could outrank
// (`semver_util::sparse_pick_needs_refetch`). Both ways of choosing versions
// must give it every line's highest above the seed's lowest version, held or
// listed, or a cold install silently resolves an older version.
// Run: node --test scripts/primer-select.test.mts
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  selectChosen,
  selectVersions,
} from "../vendor/aube/scripts/primer-select.mjs";

const DAY = 86_400_000;

// Publish order is deliberately not version order: 1.0.1 is a backport
// published after 2.0.0.
function packument(distTags: Record<string, string>) {
  const published = [
    "0.9.0",
    "1.0.0",
    "1.1.0",
    "1.1.5",
    "2.0.0",
    "1.0.1",
    "2.0.3",
    "3.0.0-beta.1",
    "3.0.0",
  ];
  const start = Date.now() - 2000 * DAY;
  return {
    versions: Object.fromEntries(published.map((v) => [v, {}])),
    time: Object.fromEntries(
      published.map((v, i) => [v, new Date(start + i * 200 * DAY).toISOString()]),
    ),
    "dist-tags": distTags,
  };
}

void test("a selection holds the chosen versions and lists the line highests it leaves out", () => {
  const { selected, sparse, droppedTops } = selectChosen(
    packument({ latest: "3.0.0", next: "3.0.0-beta.1" }),
    new Set(["1.1.0", "2.0.0"]),
  );
  assert.deepEqual(selected, ["1.1.0", "2.0.0", "3.0.0-beta.1", "3.0.0"]);
  assert.equal(sparse, true);
  // 1.0.x and 0.9.x sit below the lowest held version, so a range they answer
  // finds nothing in the seed and refetches. 1.1.5 and 2.0.3 top lines the
  // seed holds below them; without them `^2.0.0` would settle on 2.0.0.
  assert.deepEqual(droppedTops, ["1.1.5", "2.0.3"]);
});

void test("a dist-tag target below the chosen versions lowers where the listed highests start", () => {
  const { selected, droppedTops } = selectChosen(
    packument({ latest: "3.0.0", legacy: "0.9.0" }),
    new Set(["2.0.3"]),
  );
  assert.deepEqual(selected, ["0.9.0", "2.0.3", "3.0.0"]);
  // A range `legacy` answers can reach 1.x, which the seed skips whole.
  assert.deepEqual(droppedTops, ["1.0.1", "1.1.5", "3.0.0-beta.1"]);
});

void test("a selection of every version is not sparse", () => {
  const all = packument({ latest: "3.0.0" });
  const { selected, sparse, droppedTops } = selectChosen(all, new Set(Object.keys(all.versions)));
  assert.equal(selected.length, 9);
  assert.equal(sparse, false);
  assert.deepEqual(droppedTops, []);
});

void test("a selection whose versions are all unpublished seeds nothing", () => {
  const { selected } = selectChosen(packument({ latest: "3.0.0" }), new Set(["9.9.9"]));
  assert.deepEqual(selected, []);
});

void test("the age prune drops old versions but keeps each line's highest", () => {
  // Published 2000 days ago in 200-day steps, so a 1000-day prune drops the
  // first five unless they top their line or carry a tag.
  const { selected, sparse } = selectVersions(packument({ latest: "3.0.0" }), Infinity, 1000);
  assert.deepEqual(selected, ["0.9.0", "1.1.5", "1.0.1", "2.0.3", "3.0.0-beta.1", "3.0.0"]);
  assert.equal(sparse, true);
});

// The release retries, then falls back to the public primer, on the exit status
// alone, so a run that could seed too little must fail rather than write.
void test("the generator fails, writing nothing, when it can't seed most of a selection", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "primer-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  // Every package publishes only 1.0.0.
  const registry = `globalThis.fetch = async (url) => Response.json({
    name: decodeURIComponent(new URL(url).pathname.slice(1)),
    versions: { "1.0.0": {} },
    time: { "1.0.0": "2024-01-01T00:00:00.000Z" },
    "dist-tags": { latest: "1.0.0" },
  })`;
  const generate = (stale: number) => {
    const names = Array.from({ length: 10 }, (_, i) => `pkg-${i}`);
    const selection = join(dir, `selection-${stale}.json`);
    const out = join(dir, `primer-${stale}.json`);
    writeFileSync(
      selection,
      JSON.stringify(Object.fromEntries(names.map((n, i) => [n, [i < stale ? "9.9.9" : "1.0.0"]]))),
    );
    const run = spawnSync(
      process.execPath,
      [
        "--import",
        `data:text/javascript,${encodeURIComponent(registry)}`,
        fileURLToPath(new URL("../vendor/aube/scripts/generate-primer.mjs", import.meta.url)),
        "--selection",
        selection,
        "--out",
        out,
      ],
      { encoding: "utf8" },
    );
    return { run, out };
  };

  const one = generate(1);
  assert.equal(one.run.status, 0, one.run.stderr);
  assert.equal(Object.keys(JSON.parse(readFileSync(one.out, "utf8"))).length, 9);

  const two = generate(2);
  assert.notEqual(two.run.status, 0);
  assert.match(two.run.stderr, /only 8 of 10 packages could be seeded/);
  assert.equal(existsSync(two.out), false);
});
