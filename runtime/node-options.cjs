"use strict";

// Node's option grammar, for every runtime question about how this process started.
// The preloads, the standalone loader and transform-core each used to scan the flags
// their own way (three regexes and a whitespace split over NODE_OPTIONS), and each
// disagreed with Node somewhere: `--title "a --import b"` read as a loader and moved
// Nub's hooks into a loader worker.
//
// NODE_OPTIONS splits as ParseNodeOptionsEnvVar (src/node_options.cc) splits it: on
// spaces only; a double quote opens or closes a quoted run and adds no character, so
// `""` adds no argument; inside a quoted run a backslash takes the next character
// literally, and outside one it is an ordinary character. A string Node refuses (an
// unclosed quote, a quoted run ending in a backslash) never reaches a running process,
// so the split just stops there. crates/nub-core/src/node/node_options_vectors.json
// holds the cases, checked against Node's own parser and the Rust copy
// (`split_node_options`) the launcher uses.

const {
  ArrayIsArray,
  ArrayPrototypePush,
  SetPrototypeHas,
  StringPrototypeIndexOf,
  StringPrototypeReplaceAll,
  StringPrototypeSlice,
  StringPrototypeStartsWith,
} = require("./primordials.cjs");

function splitNodeOptions(text) {
  const args = [];
  if (typeof text !== "string") return args;
  let quoted = false;
  let startNew = true;
  for (let i = 0; i < text.length; i++) {
    let c = text[i];
    if (c === "\\" && quoted) {
      if (i + 1 === text.length) break;
      c = text[++i];
    } else if (c === " " && !quoted) {
      startNew = true;
      continue;
    } else if (c === '"') {
      quoted = !quoted;
      continue;
    }
    if (startNew) {
      ArrayPrototypePush(args, c);
      startNew = false;
    } else {
      args[args.length - 1] += c;
    }
  }
  return args;
}

// The flags this process started with, in the order Node applies them: NODE_OPTIONS,
// then the command line. Read when asked; a caller whose answer must not change
// after startup memoizes it.
function startupArgs() {
  const args = splitNodeOptions(process.env.NODE_OPTIONS);
  let argv = [];
  try {
    if (ArrayIsArray(process.execArgv)) argv = process.execArgv;
  } catch { /* execArgv unavailable: NODE_OPTIONS still answers */ }
  for (let i = 0; i < argv.length; i++) ArrayPrototypePush(args, argv[i]);
  return args;
}

// An option's name as Node matches it: without its `=value`, and with `_` read as `-`
// in a long name (`--experimental_loader` is `--experimental-loader`).
function optionName(arg) {
  const eq = StringPrototypeIndexOf(arg, "=");
  const name = eq < 0 ? arg : StringPrototypeSlice(arg, 0, eq);
  return StringPrototypeStartsWith(name, "--") ? StringPrototypeReplaceAll(name, "_", "-") : name;
}

// The values given to any option in `names` (a Set of names as `optionName` spells
// them, aliases included), in order. A long option takes `--name=value` or
// `--name value`; a short one (`-r`) only the separate token, as Node does. Node
// refuses a value that starts with `-`, so a token that does is always an option.
function optionValues(args, names) {
  const values = [];
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (typeof arg !== "string" || !StringPrototypeStartsWith(arg, "-")) continue;
    if (!SetPrototypeHas(names, optionName(arg))) continue;
    const eq = StringPrototypeIndexOf(arg, "=");
    if (eq >= 0 && StringPrototypeStartsWith(arg, "--")) {
      ArrayPrototypePush(values, StringPrototypeSlice(arg, eq + 1));
    } else if (eq < 0 && typeof args[i + 1] === "string") {
      ArrayPrototypePush(values, args[++i]);
    }
  }
  return values;
}

// A boolean option's state (`name` spelled with its `--`): `name` or `name=<anything>`
// turns it on, its `--no-` form off, and the last spelling wins.
function optionEnabled(args, name, initial) {
  const negated = `--no-${StringPrototypeSlice(name, 2)}`;
  let value = initial;
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (typeof arg !== "string" || !StringPrototypeStartsWith(arg, "--")) continue;
    const flag = optionName(arg);
    if (flag === name) value = true;
    else if (flag === negated) value = false;
  }
  return value;
}

// A V8 flag as V8's own parser reads it (`SplitArgument`, deps/v8/src/flags/flags.cc):
// `{ name, negated }`, the name with `_` read as `-` and without `--`. One or two
// leading dashes, and `no` with or without a `-` after it, so `-nojs-x`,
// `--no_js_x` and `--no-js-x` all turn `js-x` off. `null` for an argument that is
// not a flag.
function v8Flag(arg) {
  if (typeof arg !== "string" || !StringPrototypeStartsWith(arg, "-")) return null;
  let rest = StringPrototypeSlice(arg, StringPrototypeStartsWith(arg, "--") ? 2 : 1);
  let negated = false;
  if (StringPrototypeStartsWith(rest, "no")) {
    rest = StringPrototypeSlice(rest, 2);
    if (StringPrototypeStartsWith(rest, "-") || StringPrototypeStartsWith(rest, "_")) {
      rest = StringPrototypeSlice(rest, 1);
    }
    negated = true;
  }
  const eq = StringPrototypeIndexOf(rest, "=");
  const name = eq < 0 ? rest : StringPrototypeSlice(rest, 0, eq);
  return { name: StringPrototypeReplaceAll(name, "_", "-"), negated };
}

// The options that start an async ESM loader. `--loader` is `--experimental-loader`.
const LOADER_OPTIONS = new Set(["--import", "--loader", "--experimental-loader"]);

module.exports = {
  splitNodeOptions,
  startupArgs,
  optionName,
  optionValues,
  optionEnabled,
  v8Flag,
  LOADER_OPTIONS,
};
//# sourceURL=nub-runtime/node-options.cjs
