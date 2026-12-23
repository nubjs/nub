#!/usr/bin/env node
// PreToolUse hook for Claude Code and Codex: on a developer Mac, refuse shell
// commands that install or run packages, pipe a download into a shell, or run
// Nub's tests.
//
// Nub's own host guard governs only the Nub it is compiled into, so a command
// that calls npm, node or an installed release never reaches it. This closes the
// direct forms before the shell sees them. It reads the command line alone: what
// a script file does is out of its reach, and the repo's own harnesses gate
// themselves (tests/lib/host-guard.sh).
//
// It parses shell structure rather than matching text, because most commands
// that contain `npm install` are commit messages, searches and heredocs. An
// expansion it cannot resolve is taken to be a Nub checkout when it is a path,
// and ignored when it is the command's name.
//
// There is no override variable: an agent could set it.
import { existsSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

// Splits a command line into events: a command, or "open"/"close" around a
// subshell. A command has:
//   words     its words with the quotes removed; a command substitution inside one
//             reads `$()` and a process substitution `<()`
//   subs      the events of each of those substitutions
//   stdin     heredoc and here-string text
//   upstream  the commands before it in its pipeline
// With `nested`, parsing stops at the `)` that closes a substitution.
function parse(src, start = 0, nested = false) {
  const command = () => ({ words: [], stdin: [], subs: [], upstream: [] });
  const events = [];
  const heredocs = [];
  let pipeline = [];
  let current = command();
  let word = null;
  // What the next word is, when it is not an argument: "file", "text",
  // "heredoc" or "heredoc-tabs".
  let target = "";
  let depth = 0;
  // Between `in` or `;;` and `)`, words are case patterns, not commands.
  let pattern = false;
  let i = start;

  const endWord = () => {
    if (word === null) return;
    if (target === "text") current.stdin.push(word);
    else if (target.startsWith("heredoc")) heredocs.push({ delimiter: word, tabs: target === "heredoc-tabs", owner: current });
    else if (target === "") current.words.push(word);
    word = null;
    target = "";
  };
  const endCommand = (by) => {
    endWord();
    target = "";
    const ended = current;
    current = command();
    const caseHead = ended.words[0] === "case";
    if (pattern) {
      if (by === ")" || ended.words[0] === "esac") pattern = false;
      return;
    }
    if (ended.words.length > 0 || ended.subs.length > 0) {
      ended.upstream = pipeline;
      events.push(ended);
    }
    pipeline = by === "|" ? [...pipeline, ended] : [];
    if (caseHead && by !== ")") pattern = true;
  };
  const append = (text) => (word = (word ?? "") + text);
  const after = (close, from) => {
    const at = src.indexOf(close, from);
    return at === -1 ? src.length : at + close.length;
  };
  // Consumes an expansion starting at `i`, inside or outside double quotes.
  const expansion = () => {
    if (src.startsWith("$((", i)) {
      append("$");
      i = after("))", i);
    } else if (src.startsWith("$(", i)) {
      const inner = parse(src, i + 2, true);
      current.subs.push(inner.events);
      append("$()");
      i = inner.end;
    } else if (src.startsWith("${", i)) {
      const end = after("}", i);
      append(src.slice(i, end));
      i = end;
    } else if (src[i] === "`") {
      let end = i + 1;
      while (end < src.length && src[end] !== "`") end += src[end] === "\\" ? 2 : 1;
      current.subs.push(parse(src.slice(i + 1, end).replace(/\\([`\\$])/g, "$1")).events);
      append("$()");
      i = end + 1;
    } else {
      return false;
    }
    return true;
  };

  while (i < src.length) {
    const c = src[i];
    if (c === "\\") {
      if (src[i + 1] !== "\n") append(src[i + 1] ?? "");
      i += 2;
    } else if (c === "'") {
      const end = after("'", i + 1);
      append(src.slice(i + 1, end - 1));
      i = end;
    } else if (src.startsWith("$'", i)) {
      i += 2;
      append("");
      while (i < src.length && src[i] !== "'") {
        if (src[i] === "\\") i++;
        append(src[i++] ?? "");
      }
      i++;
    } else if (c === '"') {
      i++;
      append("");
      while (i < src.length && src[i] !== '"') {
        if (src[i] === "\\") {
          append(src[i + 1] === "\n" ? "" : (src[i + 1] ?? ""));
          i += 2;
        } else if (!expansion()) {
          append(src[i++]);
        }
      }
      i++;
    } else if (expansion()) {
      // consumed
    } else if (src.startsWith("<(", i) || src.startsWith(">(", i)) {
      const inner = parse(src, i + 2, true);
      current.subs.push(inner.events);
      append("<()");
      i = inner.end;
    } else if (c === "\n") {
      endCommand("\n");
      i++;
      for (const { delimiter, tabs, owner } of heredocs.splice(0)) {
        const body = [];
        while (i < src.length) {
          const end = src.indexOf("\n", i) === -1 ? src.length : src.indexOf("\n", i);
          const line = src.slice(i, end);
          i = end + 1;
          if ((tabs ? line.replace(/^\t+/, "") : line) === delimiter) break;
          body.push(line);
        }
        owner.stdin.push(body.join("\n"));
      }
    } else if (/\s/.test(c)) {
      endWord();
      i++;
      // `[[ … ]]` has its own grammar: `(`, `|` and `<` there are operators on text.
      if (current.words.at(-1) === "[[") {
        const close = /\s\]\](?=[\s;&|)]|$)/.exec(src.slice(i - 1));
        i = close ? i - 1 + close.index + close[0].length : src.length;
        current.words.push("]]");
      }
    } else if (c === "#" && word === null) {
      while (i < src.length && src[i] !== "\n") i++;
    } else if (c === ";") {
      endCommand(";");
      if (src[i + 1] === ";") pattern = true;
      i += src[i + 1] === ";" ? 2 : 1;
    } else if (src.startsWith("&>", i)) {
      endWord();
      target = "file";
      i += src[i + 2] === ">" ? 3 : 2;
    } else if (c === "&") {
      endCommand("&");
      i += src[i + 1] === "&" ? 2 : 1;
    } else if (c === "|") {
      endCommand(src[i + 1] === "|" ? "||" : "|");
      i += /[|&]/.test(src[i + 1] ?? "") ? 2 : 1;
    } else if (c === "<" || c === ">") {
      if (word !== null && /^\d+$/.test(word)) word = null; // the descriptor in `2>`
      endWord();
      if (src.startsWith("<<<", i)) {
        target = "text";
        i += 3;
      } else if (src.startsWith("<<", i)) {
        target = src[i + 2] === "-" ? "heredoc-tabs" : "heredoc";
        i += src[i + 2] === "-" ? 3 : 2;
      } else {
        target = "file";
        i += /[>&|]/.test(src[i + 1] ?? "") ? 2 : 1;
      }
    } else if (c === "(") {
      if (word !== null && /=$/.test(word)) {
        // An array literal: its words are data.
        const inner = parse(src, i + 1, true);
        append("()");
        i = inner.end;
      } else if (src[i + 1] === ")") {
        word = null; // `name() {`
        current = command();
        i += 2;
      } else if (word === null && src.startsWith("((", i)) {
        i = after("))", i);
      } else {
        if (!pattern) {
          endCommand("(");
          events.push("open");
          depth++;
        }
        i++;
      }
    } else if (c === ")") {
      if (!pattern && current.words[0] !== "case") {
        if (depth === 0 && nested) {
          i++;
          break;
        }
        endCommand(")");
        if (depth > 0) {
          events.push("close");
          depth--;
        }
      } else {
        endCommand(")");
      }
      i++;
    } else {
      append(c);
      i++;
    }
  }
  endCommand("");
  return { events, end: i };
}

const RESERVED = new Set(["if", "then", "elif", "else", "while", "until", "do", "!", "{"]);
const SHELLS = new Set(["sh", "bash", "zsh", "dash", "ksh"]);
const DOWNLOADERS = new Set(["curl", "wget"]);
const INTERPRETERS = new Set(["node", "tsx", "deno", "python", "python3", "ruby", "perl"]);
const INTERPRETER_VALUED = /^(-[rCWX]|--(conditions|env-file|experimental-loader|import|loader|require))$/;

// Commands that run the command in their arguments, with their flags that take a value.
const WRAPPERS = {
  arch: /^-[de]$/,
  builtin: /^$/,
  caffeinate: /^-[tw]$/,
  command: /^$/,
  corepack: /^$/,
  env: /^-[uCPS]$/,
  exec: /^-a$/,
  gtimeout: /^-[ks]$/,
  nice: /^-n$/,
  noglob: /^$/,
  nohup: /^$/,
  "one-local-build.sh": /^$/,
  script: /^-[tT]$/,
  stdbuf: /^-[ioe]$/,
  sudo: /^-[ugp]$/,
  taskpolicy: /^-[cdgtl]$/,
  time: /^-[of]$/,
  timeout: /^-[ks]$/,
  "with-time-limit.pl": /^$/,
  xargs: /^-[IJLnPsERd]$/,
};
// Wrappers with an operand of their own before the command: a duration or a log file.
const TAKES_OPERAND = new Set(["gtimeout", "script", "timeout", "with-time-limit.pl"]);
const ASSIGNMENT = /^([A-Za-z_]\w*)\+?=([\s\S]*)$/;

const name = (word) => word.slice(word.lastIndexOf("/") + 1);

// Index of the first argument that is neither a flag nor a flag's value.
function positional(args, valued) {
  let k = 0;
  while (k < args.length && /^-./.test(args[k]) && args[k] !== "--") k += valued.test(args[k]) ? 2 : 1;
  return args[k] === "--" ? k + 1 : k;
}

// The command a wrapped one runs: `env A=1 timeout 60 npm ci` becomes `npm ci`.
function unwrap(words) {
  let rest = words;
  for (;;) {
    if (rest[0] === "function") rest = rest.slice(2); // `function name {`
    while (rest.length > 0 && (RESERVED.has(rest[0]) || ASSIGNMENT.test(rest[0]))) rest = rest.slice(1);
    if (rest.length === 0) return rest;
    const tool = name(rest[0]);
    if (tool === "rust-build.sh") return ["cargo", ...rest.slice(1)];
    if (tool === "command" && /^-[vV]$/.test(rest[1] ?? "")) return []; // a lookup
    if (tool === "lowkey" || tool === "keyward") {
      const dashes = rest.indexOf("--");
      if (dashes === -1) return rest;
      rest = rest.slice(dashes + 1);
    } else if (tool === "perl" && name(rest[1] ?? "") === "with-time-limit.pl") {
      rest = rest.slice(1);
    } else if (Object.hasOwn(WRAPPERS, tool)) {
      const args = rest.slice(1);
      rest = args.slice(positional(args, WRAPPERS[tool]) + (TAKES_OPERAND.has(tool) ? 1 : 0));
    } else {
      return rest;
    }
  }
}

const PM_VALUED =
  /^(-C|-F|--(cache|cache-dir|config|cwd|dir|env-file|filter|filter-prod|loglevel|prefix|registry|reporter|store-dir|userconfig|workspace))$/;
const NPM_VALUED = new RegExp(`${PM_VALUED.source}|^-w$`);
const RUNNERS = new Set(["npx", "pnpx", "bunx", "nubx", "nubx-dev"]);
const MANAGERS = new Set(["npm", "pnpm", "yarn", "bun", "nub", "nub-dev"]);
// Every command name the rules act on, for host-guard-patterns.mjs. The rest of
// them need a path through tests/, or one of these inside another command.
export const TOOLS = [...MANAGERS, ...RUNNERS, ...DOWNLOADERS, "cargo", "rust-build.sh", "make", "gmake"];
// Verbs that run a package's code, so a later flag belongs to that package.
const RUN_VERBS = new Set(["create", "dlx", "exec", "init", "innit", "x"]);
const INSTALL_VERBS = new Set(
  "a add ci cit clean-install dedupe fetch i ic install install-test it link ln rb rebuild up update upgrade".split(" "),
);

// Whether a package-manager command installs or runs packages. `args` starts at the verb.
function usesPackages(tool, args) {
  const [verb, ...rest] = args;
  const help = (flags) => flags.some((a) => a === "--help" || a === "-h");
  const own = tool.startsWith("nub");
  if (verb === undefined) return false;
  // Self-updates, and `nub exec`, which runs only what is already installed.
  if ((verb === "upgrade" && (own || tool === "bun")) || (verb === "exec" && own)) return false;
  if (RUN_VERBS.has(verb)) {
    const operand = positional(rest, /^$/);
    // Without a template name, `init` only writes a package.json.
    if (verb.startsWith("in") && (own || operand >= rest.length)) return false;
    return !help(rest.slice(0, operand));
  }
  return INSTALL_VERBS.has(verb) && !help(rest);
}

const isCheckout = (dir) => existsSync(path.join(dir, "crates/nub-cli/Cargo.toml"));

function insideNub(dir) {
  if (dir.includes("$")) return true;
  for (let at = dir; ; at = path.dirname(at)) {
    if (isCheckout(at)) return true;
    if (path.dirname(at) === at) return false;
  }
}

// `to` seen from `cwd`. Either may start with an expansion nothing resolved.
function resolve(cwd, to) {
  if (to === "~" || to.startsWith("~/")) return path.join(homedir(), to.slice(1));
  return path.isAbsolute(to) || to.startsWith("$") ? path.normalize(to) : path.join(cwd, to);
}

function isNubTest(cwd, file) {
  const full = `${resolve(cwd, file)}/`;
  for (let at = full.indexOf("/tests/"); at !== -1; at = full.indexOf("/tests/", at + 1)) {
    const root = full.slice(0, at);
    if (root.includes("$") || isCheckout(root)) return true;
  }
  return false;
}

const downloads = (events) =>
  events.some((event) => typeof event !== "string" && DOWNLOADERS.has(name(unwrap(event.words)[0] ?? "")));

// The Makefile's targets that run Nub's tests, benchmarks included.
const TEST_TARGET = /^(bench|cli-reference|test|verify)(-|$)/;

const PACKAGES = "installs or runs packages";
const HARNESS = "runs a script from tests/";
const TESTS = "builds and runs Nub's tests or binaries";
const DOWNLOAD = "runs a download in a shell";

// The first refused command, as { what, why }, or null.
function check(events, cwd, vars) {
  const scopes = [];
  for (const event of events) {
    if (event === "open") {
      scopes.push(cwd);
      continue;
    }
    if (event === "close") {
      cwd = scopes.pop() ?? cwd;
      continue;
    }
    for (const sub of event.subs) {
      const refusal = check(sub, cwd, vars);
      if (refusal) return refusal;
    }
    const words = event.words.map((word) =>
      word.replace(/\$(?:\{(\w+)\}|(\w+))/g, (whole, braced, bare) => vars.get(braced ?? bare) ?? whole),
    );
    for (const word of words[0] === "export" ? words.slice(1) : words) {
      const assignment = ASSIGNMENT.exec(word);
      if (!assignment) break;
      vars.set(assignment[1], assignment[2]);
    }
    const [head = "", ...args] = unwrap(words);
    if (head === "cd" || head === "pushd") {
      const to = args[positional(args, /^$/)] ?? "~";
      cwd = to === "-" ? "$OLDPWD" : resolve(cwd, to);
    } else if (head === "popd") {
      cwd = "$OLDPWD";
    } else {
      const refusal = refuse(head, args, event, cwd, vars);
      if (refusal) return refusal;
    }
  }
  return null;
}

function refuse(head, args, command, cwd, vars) {
  const tool = name(head);
  const text = (code) => check(parse(code).events, cwd, vars);
  const downloaded = command.subs.some(downloads);

  if (tool === "source" || tool === ".") return downloaded ? { what: tool, why: DOWNLOAD } : null;
  if (tool === "eval") return downloaded ? { what: tool, why: DOWNLOAD } : text(args.join(" "));

  if (SHELLS.has(tool)) {
    let k = 0;
    let flags = "";
    for (; k < args.length && /^[-+]./.test(args[k]) && args[k] !== "--"; k++) {
      if (args[k].startsWith("--")) continue;
      flags += args[k].slice(1);
      if (/[oO]$/.test(args[k])) k++; // `-euo pipefail`
    }
    if (args[k] === "--") k++;
    if (flags.includes("n")) return null; // syntax check only
    const operand = flags.includes("s") ? undefined : args[k];
    if (downloaded && (operand === undefined || /^[$<]\(\)/.test(operand))) return { what: tool, why: DOWNLOAD };
    if (operand !== undefined) {
      if (flags.includes("c")) return text(operand);
      return isNubTest(cwd, operand) ? { what: `${tool} ${operand}`, why: HARNESS } : null;
    }
    if (downloads(command.upstream)) return { what: tool, why: DOWNLOAD };
    return command.stdin.reduce((refusal, code) => refusal ?? text(code), null);
  }

  if (RUNNERS.has(tool)) {
    const at = positional(args, /^$/);
    const help = args.slice(0, at).some((a) => a === "--help" || a === "-h");
    return at < args.length && !help ? { what: tool, why: PACKAGES } : null;
  }

  if (MANAGERS.has(tool)) {
    let at = positional(args, tool === "npm" ? NPM_VALUED : PM_VALUED);
    if (tool === "yarn" && args[at] === "global") at++;
    const bareYarn = tool === "yarn" && at >= args.length && !args.some((a) => /^(-v|-h|--version|--help)$/.test(a));
    if (bareYarn || usesPackages(tool, args.slice(at))) {
      return { what: [tool, args[at]].filter(Boolean).join(" "), why: PACKAGES };
    }
    if (/^(run|test|watch)$/.test(args[at] ?? "")) at += 1 + positional(args.slice(at + 1), PM_VALUED);
    return args[at] && isNubTest(cwd, args[at]) ? { what: `${tool} ${args[at]}`, why: HARNESS } : null;
  }

  if (tool === "cargo") {
    const rest = args[0]?.startsWith("+") ? args.slice(1) : args;
    const verb = rest[positional(rest, /^(-[CZ]|--(color|config))$/)] ?? "";
    if (!["t", "test", "r", "run", "nextest"].includes(verb)) return null;
    const manifest = args.indexOf("--manifest-path");
    const dir = manifest === -1 ? cwd : path.dirname(resolve(cwd, args[manifest + 1] ?? ""));
    return insideNub(dir) ? { what: `cargo ${verb}`, why: TESTS } : null;
  }

  if (tool === "make" || tool === "gmake") {
    if (args.some((a) => /^(-[a-zA-Z]*n|--dry-run)$/.test(a))) return null;
    const target = args.find((a) => TEST_TARGET.test(a));
    const moved = args.indexOf("-C");
    const dir = moved === -1 ? cwd : resolve(cwd, args[moved + 1] ?? "");
    return target && insideNub(dir) ? { what: `make ${target}`, why: TESTS } : null;
  }

  if (INTERPRETERS.has(tool)) {
    let at = positional(args, INTERPRETER_VALUED);
    const flags = args.slice(0, at);
    // Code on the command line, or a syntax check.
    if (flags.some((a) => /^(-[a-zA-Z]*[cepm]|--(check|eval|print))$/.test(a))) return null;
    if (tool === "deno" && /^(run|test)$/.test(args[at] ?? "")) at += 1 + positional(args.slice(at + 1), INTERPRETER_VALUED);
    const files = flags.includes("--test") ? args.slice(at) : args.slice(at, at + 1);
    const file = files.find((a) => a !== "-" && isNubTest(cwd, a));
    return file ? { what: `${tool} ${file}`, why: HARNESS } : null;
  }

  return head.includes("/") && isNubTest(cwd, head) ? { what: head, why: HARNESS } : null;
}

/**
 * The reason to refuse a tool call, or null to let it run.
 * @param {{ cwd?: string, tool_input?: { command?: unknown } } | null} payload
 * @param {{ platform: string, env: Record<string, string | undefined> }} [host]
 * @returns {string | null}
 */
export function decide(payload, host = process) {
  if (host.platform !== "darwin" || host.env.GITHUB_ACTIONS === "true") return null;
  const command = payload?.tool_input?.command;
  if (typeof command !== "string") return null;
  const refusal = check(parse(command).events, payload?.cwd ?? process.cwd(), new Map());
  if (!refusal) return null;
  return [
    `Blocked on this Mac: \`${refusal.what}\` ${refusal.why}. That happens only on the disposable builder or in CI.`,
    "Put the commands in a script and run `nub scripts/remote-build.ts --job adhoc --script <file> --detach`",
    "(the remote-build skill), or use a branch-scoped CI probe (the ci-adhoc-test skill).",
    ...(refusal.why === PACKAGES
      ? ["A tool that is already installed still runs through a package.json script: `nub run <script>`."]
      : []),
    "Do not reword the command or move it into a local script to get past this check.",
    'Rule: AGENTS.md, "Third-party code and persistent writes never run on a developer machine".',
  ].join(" ");
}

if (process.argv[1] && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  let input = "";
  for await (const chunk of process.stdin.setEncoding("utf8")) input += chunk;
  const reason = decide(JSON.parse(input));
  if (reason) {
    console.log(
      JSON.stringify({
        hookSpecificOutput: { hookEventName: "PreToolUse", permissionDecision: "deny", permissionDecisionReason: reason },
      }),
    );
  }
}
