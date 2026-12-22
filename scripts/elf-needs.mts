// What a glibc binary we ship needs from the system it lands on: the oldest glibc it
// starts on, and the libraries it links. Both are read out of the file, so the answer holds
// for either architecture and doesn't depend on what this machine has installed. Fails above
// the glibc that Node's own builds need (nodejs/node, BUILDING.md), above the libgcc_s of a
// system with that glibc, and on a library that a stock image may lack.
//
// Usage: node scripts/elf-needs.mts <file or directory>...
import { closeSync, lstatSync, openSync, readdirSync, readFileSync, readSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

/** The newest symbol version a file may ask for. AlmaLinux 8 has glibc 2.28 and GCC 8's libgcc_s. */
const NEWEST = { GLIBC_: "2.28", GCC_: "8.0.0" };
const newest = (version: string) => Object.entries(NEWEST).find(([prefix]) => version.startsWith(prefix))?.[1];

/** glibc's own libraries, and the compiler's, which every distribution's base has. */
const LIBRARIES = new Set([
  "libc.so.6",
  "libm.so.6",
  "libdl.so.2",
  "librt.so.1",
  "libpthread.so.0",
  "libgcc_s.so.1",
  "ld-linux-x86-64.so.2",
  "ld-linux-aarch64.so.1",
]);

const SHT_DYNAMIC = 6;
const DT_NEEDED = 1;
const SHT_DYNSYM = 11;
const SHT_GNU_VERNEED = 0x6ffffffe;
const SHT_GNU_VERSYM = 0x6fffffff;

const isElf = (head: Buffer) => head.toString("latin1", 0, 4) === "\x7fELF";

/** The libraries an ELF file links, and every `GLIBC_…` and `GCC_…` version with the symbols that need it. */
function needs(elf: Buffer): { libraries: string[]; versions: Map<string, string[]> } {
  if (!isElf(elf) || elf[4] !== 2 || elf[5] !== 1) throw new Error("not a 64-bit little-endian ELF file");
  const u16 = (at: number) => elf.readUInt16LE(at);
  const u32 = (at: number) => elf.readUInt32LE(at);
  const u64 = (at: number) => Number(elf.readBigUInt64LE(at));
  const table = u64(0x28);
  const sections = Array.from({ length: u16(0x3c) }, (_, i) => {
    const at = table + i * u16(0x3a);
    return { type: u32(at + 4), offset: u64(at + 24), size: u64(at + 32), link: u32(at + 40), info: u32(at + 44) };
  });
  const find = (type: number) => sections.find((s) => s.type === type);
  const text = (strings: { offset: number }, at: number) => {
    const start = strings.offset + at;
    return elf.toString("latin1", start, elf.indexOf(0, start));
  };

  const libraries: string[] = [];
  const dynamic = find(SHT_DYNAMIC);
  for (let at = 0; dynamic && at < dynamic.size; at += 16) {
    if (u64(dynamic.offset + at) === DT_NEEDED) libraries.push(text(sections[dynamic.link], u64(dynamic.offset + at + 8)));
  }

  const versions = new Map<string, string[]>();
  const byIndex = new Map<number, string>();
  const needed = find(SHT_GNU_VERNEED);
  if (!needed) return { libraries, versions };
  let entry = needed.offset;
  for (let i = 0; i < needed.info; i++) {
    let aux = entry + u32(entry + 8);
    for (let j = 0; j < u16(entry + 2); j++) {
      const name = text(sections[needed.link], u32(aux + 8));
      if (newest(name)) {
        byIndex.set(u16(aux + 6), name);
        if (!versions.has(name)) versions.set(name, []);
      }
      aux += u32(aux + 12);
    }
    entry += u32(entry + 12);
  }

  const symbols = find(SHT_DYNSYM);
  const symbolVersions = find(SHT_GNU_VERSYM);
  if (symbols && symbolVersions) {
    for (let i = 0; i < symbolVersions.size / 2; i++) {
      const version = byIndex.get(u16(symbolVersions.offset + i * 2) & 0x7fff);
      if (version) versions.get(version)!.push(text(sections[symbols.link], u32(symbols.offset + i * 24)));
    }
  }
  return { libraries, versions };
}

/** `GLIBC_2.9` as [2, 9]; a version with no number, such as GLIBC_ABI_DT_RELR, sorts above all. */
const parts = (version: string) => /^(?:GLIBC_|GCC_)?(\d+(?:\.\d+)*)$/.exec(version)?.[1].split(".").map(Number) ?? [Infinity];

export function compare(a: string, b: string): number {
  const [x, y] = [parts(a), parts(b)];
  for (let i = 0; i < Math.max(x.length, y.length); i++) {
    if ((x[i] ?? 0) !== (y[i] ?? 0)) return (x[i] ?? 0) < (y[i] ?? 0) ? -1 : 1;
  }
  return 0;
}

function elfFiles(entry: string): string[] {
  if (lstatSync(entry).isSymbolicLink()) return [];
  if (lstatSync(entry).isDirectory()) return readdirSync(entry).flatMap((name) => elfFiles(path.join(entry, name)));
  const head = Buffer.alloc(4);
  const file = openSync(entry, "r");
  readSync(file, head, 0, 4, 0);
  closeSync(file);
  return isElf(head) ? [entry] : [];
}

/** One line per binary, and what is wrong with it if it can't start on a stock system. */
export function check(entries: string[]): { report: string[]; errors: string[] } {
  const report: string[] = [];
  const errors: string[] = [];
  for (const entry of entries) {
    const files = elfFiles(entry);
    if (files.length === 0) errors.push(`${entry}: no ELF file here`);
    for (const file of files) {
      const { libraries, versions } = needs(readFileSync(file));
      const highest = [...versions.keys()].filter((version) => version.startsWith("GLIBC_")).sort(compare).at(-1);
      if (!highest) {
        errors.push(`${file}: asks for no glibc version, so it is static or built for another libc`);
        continue;
      }
      report.push(`${highest.replace("GLIBC_", "glibc ").padEnd(12)} ${file}`);
      for (const [version, symbols] of versions) {
        const limit = newest(version)!;
        if (compare(version, limit) > 0) errors.push(`${file}: needs ${version}, above ${limit}: ${symbols.join(", ")}`);
      }
      for (const library of libraries) {
        if (!LIBRARIES.has(library)) errors.push(`${file}: links ${library}, which a stock image may not have`);
      }
    }
  }
  return { report, errors };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const entries = process.argv.slice(2);
  if (entries.length === 0) {
    console.error("usage: node scripts/elf-needs.mts <file or directory>...");
    process.exit(2);
  }
  const { report, errors } = check(entries);
  for (const line of report) console.log(line);
  for (const error of errors) console.error(process.env.GITHUB_ACTIONS ? `::error::${error}` : `error: ${error}`);
  process.exit(errors.length ? 1 : 0);
}
