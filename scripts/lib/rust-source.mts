// What the tests that read the sources share: the files that ship, and a Rust file without
// its comments, its strings and its test modules, so that a pattern finds code alone.
import { readFileSync, readdirSync } from "node:fs";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("../..", import.meta.url));

export const read = (file: string): string => readFileSync(join(repo, file), "utf8");

/** The files under `root` with this extension, without tests and build output. */
export function sources(root: string, extension: RegExp): string[] {
  return readdirSync(join(repo, root), { withFileTypes: true }).flatMap((entry) => {
    const path = join(root, entry.name);
    if (entry.isDirectory()) return /^(?:target|node_modules|tests?|benches|examples)$/.test(entry.name) ? [] : sources(path, extension);
    return extension.test(entry.name) && !/(?:^|_)tests?\.rs$/.test(entry.name) ? [relative("", path).replaceAll("\\", "/")] : [];
  });
}

export const rustSources = (): string[] => [...sources("crates", /\.rs$/), ...sources("vendor/aube/crates", /\.rs$/)];

/** The index after the bracket that closes the one at `open`. */
export function close(code: string, open: number): number {
  const pairs: Record<string, string> = { "(": ")", "{": "}", "[": "]", "<": ">" };
  const [from, to] = [code[open]!, pairs[code[open]!]!];
  for (let i = open, depth = 0; i < code.length; i++) {
    if (code[i] === from) depth++;
    else if (code[i] === to && --depth === 0) return i + 1;
  }
  return code.length;
}

/** Rust `source` at its own length, with comments, test modules and the strings `keep` doesn't name blanked. */
export function shipped(source: string, keep: (string: string) => boolean): string {
  const token = /\/\/[^\n]*|\/\*[\s\S]*?\*\/|\bb?r(#*)"[\s\S]*?"\1|\bb?"(?:\\[\s\S]|[^"\\])*"|"(?:\\[\s\S]|[^"\\])*"|\bb?'(?:\\(?:u\{[^}]*\}|[\s\S])|[^\\'])'|'(?:\\(?:u\{[^}]*\}|[\s\S])|[^\\'])'/g;
  const blank = (text: string) => text.replace(/[^\n]/g, " ");
  let code = source.replace(token, (text) => (!text.startsWith("/") && keep(text) ? text : blank(text)));
  for (const m of [...code.matchAll(/#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{/g)].reverse()) {
    const end = close(code, m.index + m[0].length - 1);
    code = code.slice(0, m.index) + blank(code.slice(m.index, end)) + code.slice(end);
  }
  return code;
}

/** The functions of `shipped` code that have a body, which is `code.slice(open, end)`. An inner one follows its outer one. */
export function functions(code: string): { name: string; index: number; params: string; open: number; end: number }[] {
  return [...code.matchAll(/\bfn\s+(\w+)/g)].flatMap((fn) => {
    let paren = code.indexOf("(", fn.index);
    // Past the generics, whose bounds may hold parentheses of their own.
    if (/^\s*</.test(code.slice(fn.index + fn[0].length))) {
      const generics = code.slice(fn.index).replace(/->/g, "  ");
      paren = code.indexOf("(", fn.index + close(generics, generics.indexOf("<")));
    }
    const after = close(code, paren);
    const open = code.slice(after).search(/[{;]/) + after;
    if (code[open] !== "{") return [];
    return [{ name: fn[1]!, index: fn.index, params: code.slice(paren + 1, after - 1), open, end: close(code, open) }];
  });
}
