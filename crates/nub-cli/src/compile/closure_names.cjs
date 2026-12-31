// The names Node's import of each CommonJS file finds: what cjs-module-lexer reads in
// its text, and in the files its re-exports reach, resolved and followed as Node does.
// Files arrive on stdin as JSON; `null` answers one that is an ES module.
"use strict";

const { readFileSync } = require("node:fs");
const { createRequire } = require("node:module");
const { extname, isAbsolute } = require("node:path");
const { parse } = require("./cjs-lexer.cjs");

function scan(file, seen) {
  let scanned = { exports: [], reexports: [] };
  try {
    scanned = parse(readFileSync(file, "utf8"));
  } catch (err) {
    if (err.code === "ERR_LEXER_ESM_SYNTAX") return null;
  }
  const names = new Set(scanned.exports);
  for (const specifier of scanned.reexports) {
    let target;
    try {
      target = createRequire(file).resolve(specifier);
    } catch {
      continue;
    }
    if (!isAbsolute(target) || seen.has(target) || [".json", ".node", ".mjs"].includes(extname(target))) continue;
    seen.add(target);
    for (const name of scan(target, seen) ?? []) names.add(name);
  }
  return names;
}

const files = JSON.parse(readFileSync(0, "utf8"));
const answers = files.map((file) => {
  const names = scan(file, new Set([file]));
  return names && [...names];
});
process.stdout.write(JSON.stringify(answers));
