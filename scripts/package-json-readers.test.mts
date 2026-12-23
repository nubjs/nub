// Every `package.json` is read through crates/nub-package-json (as `package_json` from
// nub-core and aube-util). Some Windows editors start the file with a byte order mark,
// which `serde_json` refuses: a reader that opens and parses the file by itself takes a
// project's pins and dependencies for missing, or fails on a package that npm, pnpm, Yarn
// and Bun install.
//
// This follows a `package.json`'s path and content through each function by name, so it
// finds a read or a parse whose argument was built from "package.json", came in as a
// parameter of a function or type named for one, or was bound from either.
//
// Run: node --test scripts/package-json-readers.test.mts
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("..", import.meta.url));

// `file: function` of the reads and parses that stay, and why the mark can't hurt there.
const ALLOWED: Record<string, string> = {
  "runtime/loader-arm.cjs: OWN_PKG_NAME": "the published loader's own file",
  "vendor/aube/crates/aube-registry/src/osv_bloom_client.rs: fetch_manifest": "the manifest of the vulnerability filter, no package.json",
  "vendor/aube/crates/aube-resolver/src/local_source.rs: read_local_manifest": "reads a packed tarball, whose package.json LocalManifest::parse takes",
  "vendor/aube/crates/aube/src/state.rs: read": "hashes the bytes as they are, and parses them with package_json::parse",
};

const NAMED = /package_json|pkg_json|manifest/i;
const FILE = "package.json";
const SINK = /\b(?:(?:std::)?fs::read(?:_to_string)?|File::open|(?:serde_json|sonic_rs)::from_(?:str|slice|reader))\s*(?=::<|\()/g;
// A value one of these made is parsed already, or has no mark.
const DONE = /\bpackage_json::(?:load|parse|read|text|bytes)\b|\b(?:serde_json|sonic_rs|toml|yaml_serde)::from_|\b\w*(?:PackageJson|Manifest)::\w+\(|\b(?:parse_json|load|read)_?\w*manifest\w*\(/;

/** `source` at its own length, with comments, and strings other than a path to the file, blanked. */
function mask(source: string): string {
  const token = /\/\/[^\n]*|\/\*[\s\S]*?\*\/|\bb?r(#*)"[\s\S]*?"\1|\bb?"(?:\\[\s\S]|[^"\\])*"|"(?:\\[\s\S]|[^"\\])*"|\bb?'(?:\\(?:u\{[^}]*\}|[\s\S])|[^\\'])'|'(?:\\(?:u\{[^}]*\}|[\s\S])|[^\\'])'/g;
  return source.replace(token, (text) => (text === `"${FILE}"` ? text : text.replace(/[^\n]/g, " ")));
}

/** The index after the bracket that closes the one at `open`. */
function close(code: string, open: number): number {
  const pairs: Record<string, string> = { "(": ")", "{": "}", "[": "]", "<": ">" };
  const [from, to] = [code[open]!, pairs[code[open]!]!];
  for (let i = open, depth = 0; i < code.length; i++) {
    if (code[i] === from) depth++;
    else if (code[i] === to && --depth === 0) return i + 1;
  }
  return code.length;
}

/** The end of the expression that starts at `at`: its `;`, or the `{`, `else` or `&&` that ends a condition. */
function expressionEnd(code: string, at: number, condition: boolean): number {
  for (let i = at; i < code.length; i++) {
    const c = code[i]!;
    if (condition && (c === "{" || code.startsWith("&&", i))) return i;
    if (c === ";" || c === "}" || c === ")") return i;
    if ("({[".includes(c)) i = close(code, i) - 1;
  }
  return code.length;
}

interface Found {
  key: string;
  at: string;
}

function scan(file: string, source: string): Found[] {
  let code = mask(source);
  for (const m of [...code.matchAll(/#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{/g)].reverse()) {
    const end = close(code, m.index + m[0].length - 1);
    code = code.slice(0, m.index) + code.slice(m.index, end).replace(/[^\n]/g, " ") + code.slice(end);
  }
  const typed = [...code.matchAll(/\bimpl\b[^{;]*\b\w*(?:PackageJson|Manifest)\w*\s*\{/g)].map((m) => [m.index, close(code, m.index + m[0].length - 1)] as const);
  const found = new Map<number, Found>();
  for (const fn of code.matchAll(/\bfn\s+(\w+)/g)) {
    let paren = code.indexOf("(", fn.index);
    // Past the generics, whose bounds may hold parentheses of their own.
    if (/^\s*</.test(code.slice(fn.index + fn[0].length))) {
      const generics = code.slice(fn.index).replace(/->/g, "  ");
      paren = code.indexOf("(", fn.index + close(generics, generics.indexOf("<")));
    }
    const params = code.slice(paren + 1, close(code, paren) - 1);
    const open = code.slice(close(code, paren)).search(/[{;]/) + close(code, paren);
    if (code[open] !== "{") continue;
    const body = code.slice(open, close(code, open));

    const ours = NAMED.test(fn[1]!) || typed.some(([from, to]) => from < fn.index && fn.index < to);
    const named = new Set<string>();
    for (const [, name, type] of params.matchAll(/(\w+)\s*:\s*([^,]+)/g)) {
      if (/\b(?:Path|PathBuf|str|String|Vec<u8>|AsRef)\b|\[u8\]/.test(type!) && (ours || NAMED.test(name!))) named.add(name!);
    }
    const holds = (text: string) => text.includes(FILE) || [...named].some((name) => new RegExp(`(?<![.\\w])${name}\\b`).test(text));
    for (let before = -1; before !== named.size; ) {
      before = named.size;
      for (const m of body.matchAll(/(\b(?:if|while)\s+|&&\s*)?\blet\s+(?:mut\s+)?(?:(?:Ok|Some)\(\s*(?:mut\s+)?)?(\w+)\)?\s*(?::[^=;]+)?=(?!=)/g)) {
        const start = m.index + m[0].length;
        const value = body.slice(start, expressionEnd(body, start, m[1] !== undefined));
        if (holds(value) && !DONE.test(value)) named.add(m[2]!);
      }
    }

    for (const m of body.matchAll(SINK)) {
      let at = m.index + m[0].length;
      if (body.startsWith("::<", at)) at = close(body, at + 2);
      const argument = body.slice(at + 1, close(body, at) - 1).trim();
      const whole = /^&?(?:mut\s+)?(\w+)(?:\.(?:\d|store_path|clone\(\)|as_ref\(\)|as_bytes\(\)|as_slice\(\)|as_str\(\)|as_path\(\)))*$/.exec(argument);
      if (!(argument.includes(FILE) || (whole && named.has(whole[1]!)))) continue;
      const index = open + m.index;
      // An inner function is seen from the outer one too: the innermost names it.
      found.set(index, { key: `${file}: ${fn[1]}`, at: `${file}:${code.slice(0, index).split("\n").length}: ${m[0].trim()}(${argument.replace(/\s+/g, " ")})` });
    }
  }
  return [...found.values()];
}

/** The same for the runtime's JavaScript, where Node reads past the mark and `JSON.parse` doesn't. */
function scanRuntime(file: string, source: string): Found[] {
  return [...source.matchAll(/\bJSON(?:\.p|P)arse\(/g)].flatMap((m) => {
    const open = m.index + m[0].length - 1;
    const argument = source.slice(open + 1, close(source, open) - 1);
    // The argument, and what each name in it was last bound to before the call.
    const names = new Set<string>();
    const add = (text: string) => [...text.matchAll(/\b[a-zA-Z_]\w*\b/g)].forEach(([name]) => names.add(name));
    let value = argument;
    add(argument);
    for (const name of names) {
      const bound = [...source.slice(0, m.index).matchAll(new RegExp(`\\b(?:const|let) ${name} = ([^;]*)`, "g"))].at(-1)?.[1] ?? "";
      value += `\n${bound}`;
      add(bound);
    }
    if (!/readFileSync\(/.test(value) || !value.includes(FILE) || /FEFF/.test(value)) return [];
    const line = source.slice(0, m.index).split("\n").length;
    const owner = [...source.slice(0, m.index).matchAll(/\bfunction (\w+)|^const (\w+) = \(/gm)].at(-1);
    return [{ key: `${file}: ${owner?.[1] ?? owner?.[2] ?? ""}`, at: `${file}:${line}: ${m[0]}${argument})` }];
  });
}

function sources(root: string, extension: RegExp): string[] {
  return readdirSync(join(repo, root), { withFileTypes: true }).flatMap((entry) => {
    const path = join(root, entry.name);
    if (entry.isDirectory()) return /^(?:target|node_modules|tests?|benches|examples)$/.test(entry.name) ? [] : sources(path, extension);
    return extension.test(entry.name) && !/(?:^|_)tests?\.rs$/.test(entry.name) ? [relative("", path).replaceAll("\\", "/")] : [];
  });
}

const rust = [...sources("crates", /\.rs$/), ...sources("vendor/aube/crates", /\.rs$/)].filter((file) => !file.startsWith("crates/nub-package-json/"));
const runtime = sources("runtime", /\.[mc]?js$/);
const read = (file: string) => readFileSync(join(repo, file), "utf8");
const found = [...rust.flatMap((file) => scan(file, read(file))), ...runtime.flatMap((file) => scanRuntime(file, read(file)))];

void test("the scan sees the ways a reader goes past the shared one (instrument check)", () => {
  const caught = (body: string, params = "dir: &Path") => scan("x.rs", `fn f(${params}) { ${body} }`).length;
  for (const body of [
    `let raw = std::fs::read_to_string(dir.join("package.json")).ok()?;`,
    `let path = dir.join("package.json"); let raw = fs::read(&path)?;`,
    `if let Ok(bytes) = tar.entry("package.json") && let Ok(v) = serde_json::from_slice::<Value>(&bytes) {}`,
    `let stored = index.get("package.json")?; let raw = match std::fs::read(&stored.store_path) { Ok(raw) => raw, Err(_) => return };`,
    `let v: Value = sonic_rs::from_slice(archive.read("package.json"))?;`,
  ]) assert.equal(caught(body), 1, body);
  assert.equal(caught("let v = serde_json::from_str::<Value>(manifest)?;", "manifest: &str"), 1);
  assert.equal(scan("x.rs", "fn read_manifest(path: &Path) { std::fs::File::open(path)?; }").length, 1);
  assert.equal(scan("x.rs", "impl PackageJson { fn from(raw: &[u8]) -> Self { sonic_rs::from_slice(raw) } }").length, 1);
  for (const body of [
    `let v: Value = package_json::load(dir.join("package.json"))?; let s = v["x"].as_str()?; serde_json::from_str::<Value>(s)?;`,
    `let raw = package_json::read(dir.join("package.json"))?; let v: Value = sonic_rs::from_str(&raw)?;`,
    `let path = dir.join("package.json"); let lock = fs::read(path.parent()?.join("bun.lock"))?;`,
    `// fs::read(dir.join("package.json"))\n let raw = fs::read(dir.join("tsconfig.json"))?;`,
  ]) assert.equal(caught(body), 0, body);
  assert.equal(scan("x.rs", `#[cfg(test)]\nmod tests { fn f() { fs::read(dir.join("package.json")); } }`).length, 0);

  const js = `const file = join(dir, "package.json"); JSON.parse(readFileSync(file, "utf8"))`;
  assert.equal(scanRuntime("x.mjs", js).length, 1);
  assert.equal(scanRuntime("x.cjs", js.replace("JSON.parse", "JSONParse")).length, 1);
  assert.equal(scanRuntime("x.mjs", `const file = join(dir, "package.json"); const raw = readFileSync(file, "utf8"); JSON.parse(raw)`).length, 1);
  assert.equal(scanRuntime("x.mjs", js.replace(`"utf8")`, `"utf8").replace(/^\\uFEFF/, "")`)).length, 0);

  assert.ok(rust.length > 400, `expected the Rust tree, found ${rust.length} files`);
  assert.ok(runtime.length > 20, `expected the runtime, found ${runtime.length} files`);
});

void test("every package.json is read through nub-package-json", () => {
  assert.deepEqual(
    found.filter(({ key }) => !(key in ALLOWED)).map(({ at }) => at),
    [],
    "read the file with package_json::load, or package_json::read and package_json::parse (nub_core or aube_util); in the " +
      "runtime drop a leading \\uFEFF before JSON.parse. If the mark can't hurt, add the function to ALLOWED with the reason",
  );
});

void test("Plug'n'Play reads the type of a package.json that starts with the mark", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "nub-pnp-mark-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, "package.json"), '\uFEFF{ "type": "module" }');
  const { pnpResolveEsm } = createRequire(import.meta.url)("../runtime/pnp-util.cjs");
  const api = { resolveRequest: () => join(dir, "index.js") };
  assert.equal(pnpResolveEsm(api, "dep", { conditions: ["import"] }).format, "module");
});

void test("every allowlist entry is still needed", () => {
  const keys = new Set(found.map(({ key }) => key));
  for (const [key, reason] of Object.entries(ALLOWED)) {
    assert.ok(reason.length > 0, `${key}: give a reason`);
    assert.ok(keys.has(key), `${key} no longer needs its ALLOWED entry; remove it`);
  }
});
