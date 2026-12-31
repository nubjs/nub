// Run: node --test scripts/pe-imports.test.mts
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test, { after } from "node:test";
import { check } from "./pe-imports.mts";

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "nub-pe-imports-"));
after(() => fs.rmSync(dir, { recursive: true, force: true }));

/** A 64-bit PE file of one section, which holds nothing but the DLLs it loads at the start and on first use. */
function pe(name: string, loaded: string[], delayed: string[] = []): string {
  const [headers, address] = [0x200, 0x1000];
  const tables = (loaded.length + 1) * 20 + (delayed.length + 1) * 32;
  const names = [...loaded, ...delayed];
  const at = (i: number) => address + tables + names.slice(0, i).reduce((sum, dll) => sum + dll.length + 1, 0);
  const section = Buffer.concat([Buffer.alloc(tables), Buffer.from(names.map((dll) => `${dll}\0`).join(""), "latin1")]);
  loaded.forEach((_, i) => section.writeUInt32LE(at(i), i * 20 + 12));
  const delayTable = (loaded.length + 1) * 20;
  delayed.forEach((_, i) => section.writeUInt32LE(at(loaded.length + i), delayTable + i * 32 + 4));

  const header = Buffer.alloc(headers);
  header.write("MZ", 0, "latin1");
  header.writeUInt32LE(0x40, 0x3c);
  header.write("PE\0\0", 0x40, "latin1");
  header.writeUInt16LE(1, 0x40 + 6);
  header.writeUInt16LE(240, 0x40 + 20);
  const optional = 0x40 + 24;
  header.writeUInt16LE(0x20b, optional);
  header.writeUInt32LE(address, optional + 112 + 8);
  if (delayed.length) header.writeUInt32LE(address + delayTable, optional + 112 + 13 * 8);
  const row = optional + 240;
  header.writeUInt32LE(address, row + 12);
  header.writeUInt32LE(section.length, row + 16);
  header.writeUInt32LE(headers, row + 20);

  const file = path.join(dir, name);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, Buffer.concat([header, section]));
  return file;
}

void test("a file passes with the C libraries that are part of Windows", () => {
  const file = pe("ok.exe", ["KERNEL32.dll", "msvcrt.dll", "ucrtbase.dll", "api-ms-win-crt-heap-l1-1-0.dll"]);
  assert.deepEqual(check([file]), {
    report: [`${file}: api-ms-win-crt-heap-l1-1-0.dll KERNEL32.dll msvcrt.dll ucrtbase.dll`],
    errors: [],
  });
});

void test("a DLL of the redistributable fails, also when it is loaded on first use", () => {
  const now = pe("now.node", ["KERNEL32.dll", "VCRUNTIME140.dll", "MSVCP140_1.dll"]);
  const later = pe("later.dll", ["KERNEL32.dll"], ["vcruntime140_1.dll", "VCCORLIB140.dll"]);
  assert.deepEqual(check([now, later]).errors, [
    `${now}: needs MSVCP140_1.dll from the Visual C++ redistributable`,
    `${now}: needs VCRUNTIME140.dll from the Visual C++ redistributable`,
    `${later}: needs VCCORLIB140.dll from the Visual C++ redistributable`,
    `${later}: needs vcruntime140_1.dll from the Visual C++ redistributable`,
  ]);
});

void test("a directory is searched by content, and nothing to check is an error", () => {
  pe("pkg/bin/nub.exe", ["KERNEL32.dll"]);
  pe("pkg/addon.node", ["KERNEL32.dll", "VCRUNTIME140.dll"]);
  pe("pkg/no-extension", ["KERNEL32.dll", "VCRUNTIME140.dll"]);
  fs.writeFileSync(path.join(dir, "pkg/VCRUNTIME140.dll.txt"), "MZ, but no program: VCRUNTIME140.dll");
  const found = check([path.join(dir, "pkg")]);
  assert.equal(found.report.length, 3);
  assert.equal(found.errors.length, 2);
  fs.mkdirSync(path.join(dir, "empty"));
  assert.match(check([path.join(dir, "empty")]).errors.join(), /no Windows executable or DLL here/);
});

void test("a file whose imports can't be right is an error", () => {
  assert.match(check([pe("none.exe", [])]).errors.join(), /doesn't import kernel32\.dll/);
});

void test("the script shells that ship for Windows pass", () => {
  const found = check([path.join(import.meta.dirname, "../vendor/busybox-w32")]);
  assert.deepEqual(found.errors, []);
  assert.equal(found.report.length, 3);
});
