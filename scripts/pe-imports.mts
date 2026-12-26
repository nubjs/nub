// The DLLs that each Windows file we ship loads, read out of the file, so the answer holds
// for either architecture and doesn't depend on what this machine has installed. Fails on a
// DLL of the Visual C++ redistributable, which a stock Windows lacks: an executable that
// needs one dies at 0xC0000135 before any code runs, with nothing on stderr, and an addon
// fails to load.
//
// It walks the import tables because a DLL's name is an ordinary string. Searching the whole
// file finds five of these DLLs in Node's own node.exe, which imports none of them.
//
// Usage: node scripts/pe-imports.mts <file or directory>...
import { closeSync, lstatSync, openSync, readdirSync, readFileSync, readSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

/**
 * The redistributable's families, by Microsoft's "Determining which DLLs to redistribute".
 * `msvcrt.dll`, `ucrtbase.dll` and `api-ms-win-crt-*` aren't here because Windows has them;
 * the digit after `msvcr` is what lets the first of them pass.
 */
const REDISTRIBUTABLE = /^(vcruntime|vccorlib|msvcp|msvcr|concrt|vcomp|vcamp|mfcm?)\d/i;

const MZ = 0x5a4d;
const PE = 0x4550;

/** Every DLL in the import table and in the delay-load table, which names what is loaded on first use. */
export function imports(pe: Buffer): string[] {
  const header = pe.readUInt32LE(0x3c);
  const optional = header + 24;
  const magic = pe.readUInt16LE(optional);
  if (magic !== 0x20b && magic !== 0x10b) throw new Error(`unknown optional header 0x${magic.toString(16)}`);
  const directories = optional + (magic === 0x20b ? 112 : 96);
  const table = optional + pe.readUInt16LE(header + 20);
  const sections = Array.from({ length: pe.readUInt16LE(header + 6) }, (_, i) => {
    const at = table + i * 40;
    return { address: pe.readUInt32LE(at + 12), size: pe.readUInt32LE(at + 16), offset: pe.readUInt32LE(at + 20) };
  });
  const locate = (address: number) => {
    const section = sections.find((s) => address >= s.address && address < s.address + s.size);
    if (!section) throw new Error(`address 0x${address.toString(16)} is in no section`);
    return address - section.address + section.offset;
  };

  const names = new Set<string>();
  const read = (directory: number, entry: number, name: number) => {
    const address = pe.readUInt32LE(directories + directory * 8);
    if (address === 0) return;
    for (let at = locate(address); pe.readUInt32LE(at + name) !== 0; at += entry) {
      const start = locate(pe.readUInt32LE(at + name));
      names.add(pe.toString("latin1", start, pe.indexOf(0, start)));
    }
  };
  read(1, 20, 12);
  read(13, 32, 4);
  return [...names].sort((a, b) => a.localeCompare(b, "en"));
}

function peFiles(entry: string): string[] {
  if (lstatSync(entry).isSymbolicLink()) return [];
  if (lstatSync(entry).isDirectory()) return readdirSync(entry).flatMap((name) => peFiles(path.join(entry, name)));
  const file = openSync(entry, "r");
  const read = (length: number, at: number) => {
    const bytes = Buffer.alloc(length);
    readSync(file, bytes, 0, length, at);
    return bytes;
  };
  const dos = read(64, 0);
  const isPe = dos.readUInt16LE(0) === MZ && read(4, dos.readUInt32LE(0x3c)).readUInt32LE(0) === PE;
  closeSync(file);
  return isPe ? [entry] : [];
}

/** One line per file, and what is wrong with it if it can't start on a stock Windows. */
export function check(entries: string[]): { report: string[]; errors: string[] } {
  const report: string[] = [];
  const errors: string[] = [];
  for (const entry of entries) {
    const files = peFiles(entry);
    if (files.length === 0) errors.push(`${entry}: no Windows executable or DLL here`);
    for (const file of files) {
      const names = imports(readFileSync(file));
      // Every one of ours imports it, so without it the table wasn't read.
      if (!names.some((name) => name.toLowerCase() === "kernel32.dll")) errors.push(`${file}: doesn't import kernel32.dll`);
      report.push(`${file}: ${names.join(" ")}`);
      for (const name of names) {
        if (REDISTRIBUTABLE.test(name)) errors.push(`${file}: needs ${name} from the Visual C++ redistributable`);
      }
    }
  }
  return { report, errors };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const entries = process.argv.slice(2);
  if (entries.length === 0) {
    console.error("usage: node scripts/pe-imports.mts <file or directory>...");
    process.exit(2);
  }
  const { report, errors } = check(entries);
  for (const line of report) console.log(line);
  for (const error of errors) console.error(process.env.GITHUB_ACTIONS ? `::error::${error}` : `error: ${error}`);
  process.exit(errors.length ? 1 : 0);
}
