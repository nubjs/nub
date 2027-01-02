// Compiled launchers load this fixed-root CJS file before user ESM hooks.
// It captures the builtin accessors the bundled preamble needs; this is private
// plumbing, not a security boundary.
const earlyRequire = require;
const key = Symbol.for("nub.compile.bootstrap");
// `undefined` in the inline (no-extract) shape, where this whole script arrives as
// Node's `-e` argument: there is no file, so `__filename` is Node's `[eval]`
// placeholder and nothing can be required by path. Every consumer treats a missing
// value as "do not prepend a preload", which is the truth there — a Worker started
// from such an artifact runs without this bootstrap.
const requireArg = __filename === "[eval]" ? undefined : `--require=${__filename}`;
// Whether the payload's sealed graph reaches these builtins. Loading either costs
// real startup time on EVERY run (measured on a quiet runner: child_process 1.9 ms,
// worker_threads 1.4 ms, 2.3 ms together), and a payload that touches neither pays
// it for nothing.
//
// The compiler removes a region only when its scan of the APP modules — the graph
// minus nub's own runtime tree — found no mention of the marker at all. That scan
// deliberately over-detects: keeping a region costs startup, whereas dropping one
// that was needed disables the fork policy below. Each region is independently
// removable and leaves the `false` initializer behind, so a removal cannot produce
// a syntax error or an undefined binding.
let needsChildProcess = false;
let needsWorker = false;
// #region nub:compile:childprocess
needsChildProcess = true;
// #endregion
// #region nub:compile:worker
needsWorker = true;
// #endregion
// Whether the program's static graph imports `node:http` and nothing in the payload reads
// one of `hideFetchNames`'s names from such an import. Kept or removed like the two above.
let importsHttp = false;
// #region nub:compile:http
importsHttp = true;
// #endregion
// Filled in by `nub compile` for a payload that can name Worker, as payload names
// relative to this file: the generated module that loads the preamble into a
// worker started on anything but a traced entry, and the traced entries' own
// wrappers, which import the program's preamble and so are left alone.
const workerScope = undefined;
const tracedWorkers = [];
// Filled in by `nub compile`, as payload names: the file a start of the program runs, and
// for each name that a module can have for its own file, the file that starts it
// (`findOwnStarts`).
const programFile = "";
const ownFiles = {};
const descriptor = Object.getOwnPropertyDescriptor(process, key);
const existing = descriptor?.value;
let validExisting = false;
const immutableDescriptor =
  descriptor !== undefined &&
  descriptor.enumerable === false &&
  descriptor.configurable === false &&
  descriptor.writable === false;
if (immutableDescriptor && existing !== null && typeof existing === "object") {
  try {
    const fields = Reflect.ownKeys(existing);
    validExisting =
      Object.isFrozen(existing) &&
      fields.length === 6 &&
      Object.hasOwn(existing, "createRequire") &&
      Object.hasOwn(existing, "getBuiltin") &&
      Object.hasOwn(existing, "requireArg") &&
      Object.hasOwn(existing, "needsChildProcess") &&
      Object.hasOwn(existing, "needsWorker") &&
      Object.hasOwn(existing, "hideFetchNames") &&
      typeof existing.createRequire === "function" &&
      typeof existing.getBuiltin === "function" &&
      existing.requireArg === requireArg;
  } catch {
    // Treat an exotic value that cannot be inspected as invalid.
  }
}

if (!validExisting) {
  if (descriptor !== undefined && descriptor.configurable === false) {
    throw new Error("nub: incompatible non-configurable compiled bootstrap record");
  }

  const getBuiltin =
    typeof process.getBuiltinModule === "function"
      ? process.getBuiltinModule.bind(process)
      : earlyRequire;
  const module_ = getBuiltin("node:module");
  // Only where the program's own graph is what loads next, because the names come back
  // with the next read of them, whoever makes it. The launcher marks the process it starts,
  // and with no file to require this script is the program's own start, unless it is a
  // single executable that its program started as Node. A worker and a child that runs
  // another script get neither, and `--import` puts other code in between.
  const hidesFetchNames =
    importsHttp &&
    process.env.__NUB_COMPILED_NODE === undefined &&
    (requireArg === undefined || process.env.__NUB_COMPILED_SERVE_ENTRY === "1") &&
    !(needsWorker && !getBuiltin("node:worker_threads").isMainThread) &&
    !process.execArgv.some((flag) => flag.startsWith("--import")) &&
    !process.env.NODE_OPTIONS?.includes("--import");
  if (hidesFetchNames) hideFetchNames();
  // On Node 22.4 to 24, Nub's own flag makes even `typeof localStorage` throw. The preamble
  // takes the getter away too, but a package that ships as files loads before it.
  if (process.env.__NUB_NEUTRALIZE_LOCALSTORAGE) delete globalThis.localStorage;
  const record = Object.freeze({
    createRequire: module_.createRequire,
    getBuiltin,
    requireArg,
    // Published so the bundled preamble can skip its own eager loads of the same
    // two builtins. The preamble is an INPUT to bundling, so it cannot be stripped
    // against the finished graph the way this file is; reading the decision off
    // the record is what lets one build-time scan drive both.
    needsChildProcess,
    needsWorker,
    // For the preamble, which makes Node read every name again.
    hideFetchNames: hidesFetchNames ? hideFetchNames : undefined,
  });

  Object.defineProperty(process, key, {
    value: record,
    enumerable: false,
    configurable: false,
    writable: false,
  });

  // A Node that was started from memory has a path that nothing can start.
  if (process.execPath.startsWith("/memfd:")) process.execPath = `/proc/${process.pid}/exe`;
  const ownStarts = () => {
    if (requireArg !== undefined) {
      const program = getBuiltin("node:path").join(__dirname, programFile);
      return findOwnStarts(__dirname, program, programFile, ownFiles, getBuiltin);
    }
    const root = getBuiltin("node:url").fileURLToPath("file:///N:/$nub/");
    return findOwnStarts(root, process.argv[1], programFile, ownFiles, getBuiltin);
  };
  if (needsChildProcess) {
    const { execPath } = process;
    installCompiledChildren(execPath, startRealNode(execPath), ownStarts(), getBuiltin);
  }
  // Only where the bootstrap is a file: the module it names sits beside this one.
  // A single executable installs the same thing from its own loader, and the
  // inline shape declines to inline any payload that carries the module.
  if (needsWorker && requireArg !== undefined && workerScope !== undefined) {
    const path = getBuiltin("node:path");
    const url = getBuiltin("node:url");
    let traced;
    const { startOf } = ownStarts();
    installCompiledWorkerScope(
      getBuiltin("node:worker_threads"),
      () => `--import=${url.pathToFileURL(path.join(__dirname, workerScope)).href}`,
      (target) => {
        traced ??= new Set(tracedWorkers.map((name) => path.join(__dirname, name)));
        const file =
          target instanceof URL
            ? target.protocol === "file:" && url.fileURLToPath(target)
            : typeof target === "string" && path.resolve(target);
        if (typeof file !== "string") return { target, isTraced: false };
        const own = startOf(target instanceof URL ? file : target);
        return { target: own ?? target, isTraced: traced.has(own ?? file) };
      },
    );
  }
}

// Has Node keep the program's compiled code for the next start, in a folder `key` of Nub's
// cache. That is found as `node::discovery::cache_dir` finds it: the XDG variable when set,
// else `~/.cache/nub`. Its Windows fallback for a system account is left out: that one only
// picks a directory that can be written, and here a directory that can't be costs
// milliseconds. Without a home the cache stays off, because Node's own default is a folder
// under the temporary directory and a cache belongs to one user. Forward slashes are accepted
// on Windows, so one join serves both.
function keepCompiledCode(key, Module) {
  const { XDG_CACHE_HOME, HOME, USERPROFILE } = process.env;
  const home = HOME || USERPROFILE;
  const caches = XDG_CACHE_HOME || (home && `${home}/.cache`);
  // Reports a directory it can't use as a status, and the chunks then compile from source.
  if (key && caches) Module.enableCompileCache(`${caches}/nub/${key}`);
}

// Node watches the evaluation of its own main module, and a program that a loader imports
// isn't that. Unwatched, one that ends in an unsettled top-level await exits 0 rather than
// 13, and one that throws under `--unhandled-rejections=warn` exits 0 rather than 1.
//
// `exit` is the only point at which an entry can be called unsettled. `beforeExit` runs
// again every time a listener schedules work, so no number of rounds is a proof, and a
// listener of the program's own can settle the entry there.
function watchEntry(entry, url, getBuiltin) {
  // The parsed `--no-warnings`, which is all that Node goes by. `NODE_NO_WARNINGS=1` only
  // removes its `warning` listener, and a `--require` preload can add one.
  const warningsEnabled = !process.noProcessWarnings;
  const { exit } = process;
  let settled = false;
  const unsettled = () => {
    if (settled || process.exitCode || exitWasCalled()) return;
    process.exitCode = 13;
    // Not a warning event: one emitted from an `exit` listener is written a tick later,
    // which never comes.
    if (warningsEnabled) {
      getBuiltin("node:fs").writeSync(
        2,
        `Warning: Detected unsettled top-level await at ${url}\n`,
      );
    }
    // The program's own listeners come after this one, and this round gives them 0. Node
    // gives them 13, so they are called here, and the process ends before the round goes on.
    const listeners = process.rawListeners("exit");
    for (const listener of listeners.slice(listeners.indexOf(unsettled) + 1)) {
      Reflect.apply(listener, process, [13]);
    }
    exit();
  };
  const done = () => {
    settled = true;
    process.off("exit", unsettled);
  };
  process.on("exit", unsettled);
  entry.then(done, (error) => {
    done();
    throwUncaught(error, getBuiltin);
  });
}

// Whether the program called `process.exit()`, which runs the `exit` listeners itself. Node
// looks at the entry only when a process ends without that.
function exitWasCalled() {
  const { stackTraceLimit } = Error;
  Error.stackTraceLimit = Infinity;
  const { stack } = new Error();
  Error.stackTraceLimit = stackTraceLimit;
  return String(stack).includes("node:internal/process/per_thread");
}

// A failed entry is an uncaught exception in Node and not an unhandled rejection: it fails
// the process whatever `--unhandled-rejections` says, and reaches an `uncaughtException`
// handler and no `unhandledRejection` one.
//
// A diagnostics_channel subscriber that throws is the one public route into Node's
// `triggerUncaughtException`, which its own entry runner calls. It builds the report from
// the error, so the header names the line that threw. A `throw` from here would name this
// one. Node's runner passes `fromPromise`, which this route cannot, so a handler's `origin`
// reads `uncaughtException` where `nub <file>` reads `unhandledRejection`.
function throwUncaught(error, getBuiltin) {
  const channel = Symbol("nub.compile.entry-failure");
  const dc = getBuiltin("node:diagnostics_channel");
  dc.subscribe(channel, () => {
    throw error;
  });
  dc.channel(channel).publish();
}

// An import of a builtin makes Node read every property of it, once, to fill the import's
// names. Three of `node:http`'s are getters that load Node's whole `fetch` client: 28 ms on
// a machine where `require("node:http")` takes 3 (nodejs/node#59686). So the next read finds
// each of them empty, and the getter puts itself back as it is read.
function hideFetchNames() {
  const http = process.getBuiltinModule("node:http");
  for (const name of ["WebSocket", "CloseEvent", "MessageEvent"]) {
    const own = Object.getOwnPropertyDescriptor(http, name);
    if (own?.get === undefined || !own.configurable) continue;
    Object.defineProperty(http, name, {
      ...own,
      get() {
        Object.defineProperty(http, name, own);
      },
    });
  }
}

// `nub <file>` hands every worker its preload, so a `data:`, `blob:` or untraced
// file worker sees `self`, `postMessage` and the polyfilled globals. A compiled
// artifact has no preload to inherit: only a traced worker's own wrapper imports
// the preamble. So every other worker is started with one more `--import`, the
// generated module that loads the preamble, ahead of its entry — which still runs
// as Node's own entry, so its module format, `require.main` and error frames are
// the ones `node` gives it.
//
// Replaced HERE, before the ESM graph, because a static `import { Worker }` binds
// the builtin's ESM facade when the graph links, and only a replacement made
// earlier reaches it. The global Worker polyfill constructs through this too.
//
// An omitted `execArgv` means "inherit", which an added flag cannot express, so it
// becomes this process's flags. Node accepts per-process flags such as
// `--max-old-space-size` only by inheritance, and refuses them in a list, naming
// each; those are dropped, with any separate value, since a worker takes none of
// them from its parent's list either. Should Node still refuse, or name them in a
// way that does not line up with the list, the worker starts as it would have,
// without the preamble. `eval: true` is left alone: Node runs no `--import`
// before eval source.
function installCompiledWorkerScope(threads, scopeArgFor, find) {
  const OriginalWorker = threads.Worker;
  let scopeArg;
  class Worker extends OriginalWorker {
    constructor(asked, options) {
      if (options?.eval === true) {
        super(asked, options);
        return;
      }
      const { target, isTraced } = find(asked);
      const given = options?.execArgv;
      if (given !== undefined && !Array.isArray(given)) {
        super(target, options);
        return;
      }
      scopeArg ??= scopeArgFor();
      const inherited = given ?? process.execArgv;
      const rest = inherited.filter((arg) => arg !== scopeArg);
      // A traced entry's wrapper loads the program's preamble, so it must not
      // also inherit the scope module from an untraced parent: the second copy
      // would read the first's lazy globals and evaluate them.
      let execArgv;
      if (!isTraced) execArgv = [scopeArg, ...rest];
      else if (rest.length < inherited.length) execArgv = rest;
      else {
        super(target, options);
        return;
      }
      // Node stops reading flags at a stray value, so a retry can surface more.
      for (;;) {
        try {
          super(target, { ...options, execArgv });
          return;
        } catch (error) {
          if (given !== undefined || error?.code !== "ERR_WORKER_INVALID_EXEC_ARGV") throw error;
          const retry = withoutRefusedExecArgv(execArgv, error);
          if (retry === null) break;
          execArgv = retry.kept;
        }
      }
      super(target, options);
    }
  }
  threads.Worker = Worker;
}

// Node names the flags it refused in one message, joined with ", ", and a flag
// whose value is a separate token by the flag alone (`--title` for
// `--title demo`). So the report is matched against `execArgv` in order rather
// than split: a refused flag takes its operand with it, and a report that does
// not line up with the list returns null. Copied verbatim into worker-polyfill.mjs,
// which cannot share a module with this file; scripts/worker-exec-argv.test.mts
// drives both.
function withoutRefusedExecArgv(execArgv, error) {
  if (error?.code !== "ERR_WORKER_INVALID_EXEC_ARGV") return null;
  const report = String(error.message);
  const start = report.indexOf(": ");
  if (start === -1) return null;
  let cursor = start + 2;
  const kept = [];
  const refused = [];
  for (let i = 0; i < execArgv.length; i++) {
    const arg = execArgv[i];
    const end = cursor + arg.length;
    if (
      arg !== "" &&
      report.startsWith(arg, cursor) &&
      (end === report.length || report.startsWith(", ", end))
    ) {
      refused.push(arg);
      cursor = end === report.length ? end : end + 2;
      const next = execArgv[i + 1];
      if (!arg.includes("=") && next !== undefined && !next.startsWith("-")) {
        refused.push(next);
        i++;
      }
    } else {
      kept.push(arg);
    }
  }
  return cursor === report.length && refused.length > 0 ? { kept, refused } : null;
}

// A compiled artifact publishes the outer executable as `process.execPath`, and
// `child_process.fork` defaults its executable to that value — so an unguarded fork
// re-runs the ARTIFACT, whose launcher then reads the forwarded Node command line as
// application arguments and hands the child a `process.argv` carrying nub's private
// flags plus a duplicated entry.
//
// This override MUST be installed from the bootstrap rather than the bundled
// preamble. The emitted entry chunk hoists the program's static builtin imports
// above its body, so `node:cluster` is evaluated first, and Node's
// internal/cluster/primary.js binds `const { fork } = require('child_process')` into
// a module-local const at that moment. Patching the exports object afterwards — all
// the preamble can do — never reaches that binding, so every cluster worker silently
// bypassed the policy. `--require` runs before the ESM graph, so nothing can capture
// `fork` ahead of this.
//
// Both inputs are read at CALL time from process state rather than threaded in from
// the preamble: `process.execPath` having moved off the value captured here IS the
// compiled-identity signal, and it is absent in a plain forked child (which loads
// this bootstrap but no preamble), where fork must behave exactly as Node's does.
//
// A single executable has no `realNode`: it is its own (compile-sea-loader.cjs).
// `startNode(flags, line, options)` is where the containers differ. It answers what to
// spawn, and with which options, for a Node that runs `line`: a script and its arguments.
// `ownStarts` is from `findOwnStarts`.
function installCompiledChildren(realNode, startNode, ownStarts, getBuiltin) {
  const childProcess = getBuiltin("node:child_process");
  installCompiledFork(childProcess, realNode, startNode, ownStarts, getBuiltin);
  installCompiledSelfStart(childProcess, realNode, startNode, ownStarts, getBuiltin);
}

// A module of the program that names its own file, to start it again, names the chunk that
// holds it, or the place its source would have. That is no file that starts the program, or
// a script it carries, and may be no file at all. `startOf` answers with the one that does
// and with undefined for any other file, also one in the same folder: to take a missing
// file for the program would start it without end. Such a name is always absolute, and
// anything else is a word for the program, also where its file has that name.
//
// `files` leads from such a name to the one to start, or to null in a chunk that several
// scripts share, where it is the one that is running.
function findOwnStarts(root, program, programFile, files, getBuiltin) {
  const { isAbsolute, join, relative, resolve, sep } = getBuiltin("node:path");
  const startOf = (given) => {
    if (!isAbsolute(given)) return undefined;
    const file = resolve(given);
    if (file === program) return program;
    let real = file;
    if (file === process.argv[1]) {
      try {
        // Node gives a module its real path, and leaves this one as it was given.
        real = getBuiltin("node:fs").realpathSync(file);
      } catch {}
    }
    const name = relative(root, real).split(sep).join("/");
    if (name === programFile) return program;
    if (!Object.hasOwn(files, name)) return undefined;
    if (files[name] !== null) return join(root, files[name]);
    return file === process.argv[1] ? file : (startOf(process.argv[1]) ?? process.argv[1]);
  };
  return { program, startOf };
}

// Node joins the words for a shell as they are, so the caller may have quoted one.
function withoutQuotes(word, options) {
  return options?.shell ? word.replace(/^(["'])(.*)\1$/, "$2") : word;
}

// Node's `fork` spawns its flags, the module and the arguments as one list, so any list
// goes through it.
function installCompiledFork(childProcess, realNode, startNode, { startOf }, getBuiltin) {
  const originalFork = childProcess.fork;
  childProcess.fork = function fork(modulePath, ...rest) {
    // fork(modulePath, args?, options?): find the options slot without rejecting or
    // reshaping any accepted call form.
    let optIdx = -1;
    if (rest.length === 0) {
      optIdx = 0;
    } else if (rest.length === 1) {
      const [arg] = rest;
      if (Array.isArray(arg)) optIdx = 1;
      else if (arg == null || typeof arg === "object") optIdx = 0;
    } else if (rest.length === 2) {
      const [args, options] = rest;
      if ((Array.isArray(args) || args == null) &&
          (options == null || (typeof options === "object" && !Array.isArray(options)))) {
        optIdx = 1;
      }
    }
    const program = process.execPath;
    const options = rest[optIdx];
    const flags = options?.execArgv || process.execArgv;
    const otherNode = options?.execPath && options.execPath !== program ? options.execPath : null;
    const script =
      modulePath instanceof URL && modulePath.protocol === "file:"
        ? getBuiltin("node:url").fileURLToPath(modulePath)
        : modulePath;
    if (
      program === realNode ||
      (otherNode !== null && realNode === undefined) ||
      // What Node's own `fork` refuses, by name.
      optIdx === -1 ||
      typeof script !== "string" ||
      !Array.isArray(flags)
    ) {
      return originalFork.call(this, modulePath, ...rest);
    }
    const own = startOf(script);
    const [command, line, started] = startNode(
      withBootstrapFirst(flags),
      [own ?? script, ...((optIdx === 1 && rest[0]) || [])],
      withCompiledIdentity(options, program),
    );
    return originalFork.call(this, line[0], line.slice(1), {
      ...started,
      execPath: otherNode ?? command,
      execArgv: [],
    });
  };
}

function withBootstrapFirst(flags) {
  // A program that runs from memory has no bootstrap to load by path.
  if (requireArg === undefined) return flags;
  return [requireArg, ...flags.filter((flag) => flag !== requireArg)];
}

// For a program whose Node is a file of its own. One that runs from memory has no file to
// give that Node for itself: it is the script this process was started with.
function startRealNode(realNode) {
  return (flags, line, options) => {
    // Right before a child starts it, that child is still this Node. A shell isn't.
    const inMemory = realNode === `/proc/${process.pid}/exe` && !options?.shell;
    const node = inMemory ? "/proc/self/exe" : realNode;
    if (requireArg !== undefined || line[0] !== shellWord(process.argv[1], options)) {
      return [node, [...flags, ...line], options];
    }
    const env = { ...(options.env ?? process.env), __NUB_COMPILED_EXEC_ARGV: JSON.stringify(flags) };
    return [
      node,
      [...flags, "-e", shellWord(process._eval, options), "--", ...line],
      { ...options, env },
    ];
  };
}

// An explicit env replaces the inherited one, dropping the private identity channel the
// launcher set; restore it so the child's own preamble can still resolve the compiled
// executable.
function withCompiledIdentity(options, compiledExecPath) {
  if (options === null || typeof options !== "object") return {};
  const { env } = options;
  if (env === null || typeof env !== "object" || Array.isArray(env)) return { ...options };
  return {
    ...options,
    env: {
      ...env,
      __NUB_COMPILED_EXEC_PATH: compiledExecPath,
      ...(process.env.__NUB_NEUTRALIZE_LOCALSTORAGE !== undefined
        ? { __NUB_NEUTRALIZE_LOCALSTORAGE: "1" }
        : {}),
    },
  };
}

// Code written for Node starts `process.execPath` to run Node, and here that is the program:
// Rollup asks it for a report with `-p`, `update-notifier` runs its check script in the
// background, and each copy did the same again, without end. Where the arguments can only be
// Node's, the Node this program runs on gets them, as `fork` does. Any others are the
// program's own, and start it.
//
// Counting the starts instead would refuse a daemon that restarts itself, on a day nobody
// can predict (nub-core's nesting.rs weighed the same). A command line in one string, as
// `exec` takes it, is not read.
function installCompiledSelfStart(childProcess, realNode, startNode, ownStarts, getBuiltin) {
  const { program, startOf } = ownStarts;
  const redirect = (call) => {
    let [command, args, given] = call;
    // The program's other name, as it was typed. From another folder it finds nothing, and it
    // can be `node`, which the call keeps where the arguments are not read as Node's.
    if (command === process.argv0) command = process.execPath;
    if (command !== process.execPath || command === realNode || !Array.isArray(args)) {
      return call;
    }
    // A script that this executable runs as Node has a `process.execPath` that is Node.
    const isNode = process.env.__NUB_COMPILED_NODE === "1";
    if (isNode && /^(?:-v|--version)$/.test(args[0])) {
      // Node ends this line as the system does.
      args = ["-p", process.platform === "win32" ? 'process.version + "\\r"' : "process.version"];
    }
    const script = readNodeArguments(args, getBuiltin, isNode, given, startOf);
    if (script === undefined) return call;
    const file = script === -1 ? undefined : startOf(withoutQuotes(args[script], given));
    const own = file === program;
    if (own && script === 0) return [shellWord(command, given), args.slice(1), ...call.slice(2)];
    let options = given !== null && typeof given === "object" ? given : undefined;
    let flags = script === -1 ? args : args.slice(0, script);
    if (own) {
      // Node flags for the program itself, which only its Node can take.
      const inherited = withBootstrapFirst(process.execArgv);
      flags = flags.filter((flag) => !inherited.includes(flag));
      // A single executable gets them through its environment.
      const word = (flag) => (realNode === undefined ? flag : shellWord(flag, options));
      flags = [...inherited.map(word), ...flags];
      options = withCompiledIdentity(options, command);
    }
    const line = script === -1 ? [] : args.slice(script);
    if (file !== undefined) line[0] = shellWord(file, options);
    const [started, ...rest] = startNode(flags, line, options);
    // `execFile` may have its callback where the options would be.
    return [shellWord(started, options), ...rest, ...call.slice(typeof given === "function" ? 2 : 3)];
  };

  const promisified = Symbol.for("nodejs.util.promisify.custom");
  for (const name of ["spawn", "spawnSync", "execFile", "execFileSync"]) {
    const original = childProcess[name];
    if (typeof original !== "function") continue;
    childProcess[name] = function (...call) {
      return original.apply(this, redirect(call));
    };
    if (typeof original[promisified] === "function") {
      Object.defineProperty(childProcess[name], promisified, {
        ...Object.getOwnPropertyDescriptor(original, promisified),
        value: (...call) => original[promisified](...redirect(call)),
      });
    }
  }
}

// `text` as one word where the options ask for a shell, for which Node joins the words as they
// are. The caller could quote only its own.
function shellWord(text, options) {
  if (!options?.shell || /^[\w./:\\=-]*$/.test(text)) return text;
  if (process.platform === "win32") return `"${text}"`;
  return `'${text.replaceAll("'", "'\\''")}'`;
}

// The index of the script in a Node command line, -1 for one without a script, and undefined
// for arguments that may be the program's own, which `isNode` rules out.
function readNodeArguments(args, getBuiltin, isNode, options, startOf) {
  // Node's options with a value, which may be the next argument. `nub compile` fills them in.
  const valueOptions = [];

  const isNodeScript = (given) => {
    const fs = getBuiltin("node:fs");
    const cwd = options?.cwd;
    const from = cwd instanceof URL ? getBuiltin("node:url").fileURLToPath(cwd) : (cwd ?? "");
    const file = getBuiltin("node:path").resolve(from, given);
    if (/\.[cm]?[jt]s$/.test(file)) return fs.existsSync(file);
    // Node adds the ending itself.
    if (fs.existsSync(`${file}.js`)) return true;
    let fd;
    try {
      // To open a named pipe is to wait for its other end.
      if (!fs.statSync(file).isFile()) return false;
      fd = fs.openSync(file, "r");
      const start = Buffer.alloc(64);
      fs.readSync(fd, start, 0, start.length, 0);
      return /^#!.*\bnode\b/.test(start.toString("latin1"));
    } catch {
      return false;
    } finally {
      if (fd !== undefined) fs.closeSync(fd);
    }
  };

  let index = 0;
  let sourceIsNodes = false;
  let checksOrTests = false;
  for (; typeof args[index] === "string" && args[index].startsWith("-"); index++) {
    const arg = args[index];
    const [typed] = arg.split("=", 1);
    const name = typed.replaceAll("_", "-");
    if (/^(?:-e|-p|-pe|--eval|--print)$/.test(name)) {
      if (isNode) return -1;
      // A program may have a `-p <port>` or `-e <environment>` too.
      const source = String(typed === arg ? args[index + 1] : arg.slice(name.length));
      return sourceIsNodes || /[\w$\])]\(|\bprocess\./.test(source) ? -1 : undefined;
    }
    if (name === "--v8-options") return -1;
    const isForFiles =
      /^(?:-c|--check|--test)$/.test(name) ||
      (name.startsWith("--test-") && args.includes("--test"));
    checksOrTests ||= isForFiles;
    if (
      !isNode &&
      !isForFiles &&
      !(
        (name.startsWith("--") || name === "-r") &&
        (process.allowedNodeEnvironmentFlags.has(name) || name === "--expose-gc")
      )
    ) {
      return undefined;
    }
    // Says what the source after `-e` is, and nothing else.
    if (name === "--input-type") sourceIsNodes = true;
    if (typed === arg && valueOptions.includes(name)) index++;
  }
  const file = args[index];
  if (typeof file !== "string") return undefined;
  if (isNode || file === process.argv[1]) return index;
  if (startOf?.(withoutQuotes(file, options)) !== undefined) return index;
  // A program may have a `-c <file>` too, so there the script has to be one that is there.
  if (!args.slice(0, index).includes("-c") && /\.[cm]?[jt]s$/.test(file)) return index;
  if (checksOrTests) return isNodeScript(withoutQuotes(file, options)) ? index : undefined;
  // A bare word is the program's own, also where a file has that name, unless a script that
  // runs as Node started this process through a shell (compile-sea-loader.cjs).
  const isPath = getBuiltin("node:path").isAbsolute(file) || /^\.\.?[\\/]/.test(file);
  if (!isPath && process.env.__NUB_COMPILED_NODE !== "1") return undefined;
  return isNodeScript(file) ? index : undefined;
}
