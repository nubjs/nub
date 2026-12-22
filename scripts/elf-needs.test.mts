// Run: node --test scripts/elf-needs.test.mts
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test, { after } from "node:test";
import { check, compare } from "./elf-needs.mts";

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "nub-elf-needs-"));
after(() => fs.rmSync(dir, { recursive: true, force: true }));

/** A 64-bit ELF file with nothing but the symbols it takes from libc.so.6, by version, and the libraries it links. */
function elf(name: string, wanted: Record<string, string[]>, libraries = ["libc.so.6"]): string {
  let strings = "\0";
  const str = (s: string) => (strings += `${s}\0`, strings.length - s.length - 1);
  const versions = Object.entries(wanted);
  const need = Buffer.alloc(versions.length ? 16 + versions.length * 16 : 0);
  const symbols = [Buffer.alloc(24)];
  const indexes = [0];
  if (versions.length) {
    need.writeUInt16LE(1, 0);
    need.writeUInt16LE(versions.length, 2);
    need.writeUInt32LE(str("libc.so.6"), 4);
    need.writeUInt32LE(16, 8);
  }
  versions.forEach(([version, names], i) => {
    const at = 16 + i * 16;
    need.writeUInt16LE(i + 2, at + 6);
    need.writeUInt32LE(str(version), at + 8);
    need.writeUInt32LE(i + 1 < versions.length ? 16 : 0, at + 12);
    for (const symbol of names) {
      const entry = Buffer.alloc(24);
      entry.writeUInt32LE(str(symbol), 0);
      symbols.push(entry);
      indexes.push(i + 2);
    }
  });
  const dynamic = Buffer.alloc((libraries.length + 1) * 16);
  libraries.forEach((library, i) => {
    dynamic.writeBigUInt64LE(1n, i * 16);
    dynamic.writeBigUInt64LE(BigInt(str(library)), i * 16 + 8);
  });
  const versym = Buffer.alloc(indexes.length * 2);
  indexes.forEach((index, i) => versym.writeUInt16LE(index, i * 2));
  // Section types: DYNSYM, STRTAB, GNU_versym, DYNAMIC, GNU_verneed.
  const sections: [number, Buffer, number, number][] = [
    [11, Buffer.concat(symbols), 2, 0],
    [3, Buffer.from(strings, "latin1"), 0, 0],
    [0x6fffffff, versym, 1, 0],
    [6, dynamic, 2, 0],
  ];
  if (versions.length) sections.push([0x6ffffffe, need, 2, 1]);
  const header = Buffer.alloc(64);
  header.write("\x7fELF\x02\x01\x01", 0, "latin1");
  let offset = 64;
  const table = [Buffer.alloc(64)];
  for (const [type, data, link, info] of sections) {
    const row = Buffer.alloc(64);
    row.writeUInt32LE(type, 4);
    row.writeBigUInt64LE(BigInt(offset), 24);
    row.writeBigUInt64LE(BigInt(data.length), 32);
    row.writeUInt32LE(link, 40);
    row.writeUInt32LE(info, 44);
    table.push(row);
    offset += data.length;
  }
  header.writeBigUInt64LE(BigInt(offset), 0x28);
  header.writeUInt16LE(64, 0x3a);
  header.writeUInt16LE(table.length, 0x3c);
  const file = path.join(dir, name);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, Buffer.concat([header, ...sections.map(([, data]) => data), ...table]));
  return file;
}

void test("a binary at the floor passes, and its highest version is reported", () => {
  const file = elf("ok", { "GLIBC_2.2.5": ["write"], "GLIBC_2.28": ["fcntl64"], "GLIBC_2.9": ["pipe2"] });
  assert.deepEqual(check([file]), { report: [`glibc 2.28   ${file}`], errors: [] });
});

void test("a binary above the floor fails, naming the version and what needs it", () => {
  const file = elf("new", { "GLIBC_2.2.5": ["write"], "GLIBC_2.34": ["pthread_create", "dlsym"] });
  assert.deepEqual(check([file]).errors, [`${file}: needs GLIBC_2.34, above 2.28: pthread_create, dlsym`]);
});

void test("a libgcc_s newer than the floor's system has fails, while glibc is fine", () => {
  const wanted = { "GLIBC_2.17": ["write"], "GCC_7.0.0": ["__divmodti4"] };
  assert.deepEqual(check([elf("gcc7", wanted)]).errors, []);
  const file = elf("gcc12", { ...wanted, "GCC_12.0.0": ["__truncdfhf2"] });
  assert.deepEqual(check([file]).errors, [`${file}: needs GCC_12.0.0, above 8.0.0: __truncdfhf2`]);
});

void test("a version without a number counts as above the floor", () => {
  const file = elf("relr", { "GLIBC_2.2.5": ["write"], GLIBC_ABI_DT_RELR: [] });
  assert.match(check([file]).errors.join(), /needs GLIBC_ABI_DT_RELR/);
});

void test("a library outside a stock image's own fails", () => {
  const wanted = { "GLIBC_2.17": ["write"] };
  assert.deepEqual(check([elf("base", wanted, ["libgcc_s.so.1", "libm.so.6", "libc.so.6"])]).errors, []);
  const file = elf("extra", wanted, ["libatomic.so.1", "libc.so.6"]);
  assert.deepEqual(check([file]).errors, [`${file}: links libatomic.so.1, which a stock image may not have`]);
});

void test("a directory is searched, and nothing to check is an error", () => {
  elf("pkg/bin/a", { "GLIBC_2.17": ["clock_gettime"] });
  elf("pkg/b.node", { "GLIBC_2.30": ["gettid"] });
  fs.writeFileSync(path.join(dir, "pkg/README.md"), "text");
  const found = check([path.join(dir, "pkg")]);
  assert.equal(found.report.length, 2);
  assert.equal(found.errors.length, 1);
  fs.mkdirSync(path.join(dir, "empty"));
  assert.match(check([path.join(dir, "empty")]).errors.join(), /no ELF file here/);
  assert.match(check([elf("musl", {})]).errors.join(), /no glibc version/);
});

void test("versions compare as numbers", () => {
  assert.equal(compare("GLIBC_2.9", "2.28"), -1);
  assert.equal(compare("GLIBC_2.28", "2.28"), 0);
  assert.equal(compare("GLIBC_2.28.1", "2.28"), 1);
});
