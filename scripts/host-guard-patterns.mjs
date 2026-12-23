#!/usr/bin/env node
// Writes scripts/host-guard-hook.patterns, what host-guard-hook.sh greps a hook
// payload for before it starts Node.
//
// Every refusal needs the name of a refused tool or a `tests` path segment, so a
// payload with neither is one the rules in host-guard-hook.mjs allow. A pattern may
// match a command they allow, which costs one Node start; it may never miss one
// they refuse. The names come from the rules' own lists, and the tests fail when
// the file is out of date or a refused command gets past it.
//
// The patterns read the raw JSON, where a quote is `\"`, a backslash `\\` and a
// newline `\n`. They are extended regular expressions for grep in the C locale, with
// no `^` or `$`: a payload is one line of JSON, so a name always has a character on
// either side, and macOS's grep misses matches when `^` sits inside a group.
import { realpathSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { TOOLS } from "./host-guard-hook.mjs";

export const PATTERN_FILE = fileURLToPath(new URL("host-guard-hook.patterns", import.meta.url));

// Quotes, backslashes and line continuations, which the shell drops from inside a word.
const QUOTE = String.raw`(\\"|'|\\\\|\\\\\\n)`;
// What a word, or a path's last segment, can start after.
const START = String.raw`([^A-Za-z0-9_.+\\-]|\\[bfnrt"/\\])`;
const NAME_END = "[^A-Za-z0-9_./+-]";
const SEGMENT_END = "[^A-Za-z0-9_.+-]";
const spell = (word) => [...word].map((c) => (c === "." ? "[.]" : c)).join(`${QUOTE}*`);
const oneOf = (words) => `(${words.map(spell).join("|")})`;

export function patterns(tools = TOOLS) {
  const nub = oneOf(tools.filter((tool) => /^nub(-dev)?$/.test(tool)));
  const others = oneOf(tools.filter((tool) => !/^nub(-dev)?$/.test(tool)));
  // The first argument of `nub`: not the end of the command, and not a file, which is never a verb.
  const argument = String.raw`([^A-Za-z0-9_/.~[:space:];&|)"#\\]|[A-Za-z0-9_][A-Za-z0-9_-]*[^A-Za-z0-9_/.-]|&>|\\[^nr])`;
  // Part of a name before a variable, or after one. No refused name is longer than 13 characters.
  const part = "[a-z.-]{1,13}";
  // `-` and `.` end a variable's name without braces: $X-build.sh
  const ends = [...new Set(tools.join(" ").match(/[.-][a-z]/g))].map((pair) => `[${pair[0]}]${pair[1]}`).join("|");
  return [
    `${START}${others}${QUOTE}*${NAME_END}`,
    // The checkout is itself called nub, so its name alone is in every payload.
    `${START}${nub}${QUOTE}*(([[:space:]]|\\\\[tfr])+${argument}|[<>$\`({]|&>|[^ -~])`,
    // NUB=target/fast/nub; $NUB install
    `${START}[A-Za-z0-9_]*${QUOTE}*[+]?=(.*${START})?${QUOTE}*${nub}${QUOTE}*${NAME_END}`,
    `${START}${spell("tests")}${QUOTE}*${SEGMENT_END}`,
    // A name put together from variables: A=np; ${A}m install
    `${START}${part}${QUOTE}*[$]([A-Za-z0-9_{]|${QUOTE}|[(][(])`,
    `[$]([A-Za-z0-9_{}]|${QUOTE})*((${QUOTE}|[}])${part}${SEGMENT_END}|[.-](${QUOTE}|[$])|${ends}|[$])`,
    `[)][)]${QUOTE}*[A-Za-z0-9_{$]`,
    // An escape no agent's JSON encoder needs for a plain character.
    String.raw`\\u`,
  ];
}

if (process.argv[1] && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  writeFileSync(PATTERN_FILE, `${patterns().join("\n")}\n`);
}
