// The second half of a compiled artifact's single-executable main.
//
// `nub compile` concatenates compile-bootstrap.cjs and this file, substitutes the
// `__NUB_SEA_*__` placeholders, and stores the result as the SEA blob's `main`.
// Node runs it as CommonJS through its embedder loader, before any ESM in the
// process, with the bootstrap's frozen builtin accessors already published.
//
// It looks like the inline (`no-extract`) loader and is a different design in the
// one place that decides the artifact's start time. The inline shape has no
// choice: with nothing on disk and no hook API on its floor, each chunk has to
// become a `data:` URL. Inside a SEA there IS a choice, and taking the same one
// costs 8.3 ms on an 60 KB chunk — a base64 encode of the source, a `data:` URL
// parse, and a base64 decode back, none of which any cache covers. So the chunks
// are served through `module.registerHooks` at ordinary `file:` URLs instead, and
// three things follow, measured on Linux against plain `node` running the same
// source (baseline spread 1.49 ms):
//
//   * `data:` URL loader                            +12.14 ms
//   * hook-served `file:` URLs, `getRawAsset`        +3.81 ms
//   * ... plus `enableCompileCache`                  +0.53 ms
//
// The last row is parity: a plain SEA carrying no nub code at all measures
// -0.70 ms on the same instrument. `getRawAsset` is worth 1.0 ms of that on its
// own — module hooks accept an ArrayBuffer as `source`, so the blob is decoded
// where it is mapped and never copied into a JavaScript string.
//
// A real URL also buys capability the inline shape cannot have: cross-chunk
// relative specifiers resolve against it, so there is no specifier-substitution
// pass; a source map can attach to it; and a Worker can be pointed at one.
//
// The one thing a SEA takes away is the main's own `import()`, which is the
// EMBEDDER's and resolves builtins only — see the synthetic module at the bottom.

(() => {
  const boot = process[Symbol.for("nub.compile.bootstrap")];
  const sea = boot.getBuiltin("node:sea");
  const Module = boot.getBuiltin("node:module");
  const fs = boot.getBuiltin("node:fs");

  const ENTRY = "__NUB_SEA_ENTRY__";
  // Every payload file the module loader may be asked for, by payload name.
  const FILES = __NUB_SEA_FILES__;
  // The subset of `FILES` a `new Worker(...)` is allowed to name — the generated
  // wrapper the compiler emits per traced worker root, and nothing else. A payload
  // with no worker leaves the `Worker` replacement below unbuilt entirely.
  const WORKERS = __NUB_SEA_WORKERS__;
  // The payload name of the generated module that loads the preamble into any
  // other worker, or null for a payload whose app never names Worker.
  const WORKER_SCOPE = __NUB_SEA_WORKER_SCOPE__;
  // Whether this Node's `localStorage` getter throws without a storage file, and
  // so has to be neutralized by the preamble. The launcher sets the same signal in
  // the child's environment; here the artifact sets it on itself, because a SEA
  // has no parent process to be handed anything by.
  const NEUTRALIZE_LOCALSTORAGE = __NUB_SEA_NEUTRALIZE_LOCALSTORAGE__;
  // This artifact's subdirectory under nub's cache root, or "" to leave the
  // compile cache off. The same mechanism the extracted shape drives through
  // `NODE_COMPILE_CACHE`, and worth 3.3 ms: without it every chunk is compiled
  // from source on every start.
  const COMPILE_CACHE_KEY = "__NUB_SEA_COMPILE_CACHE__";
  // The virtual root every chunk reports as its own location — identical to the
  // inline shape's, and for the same reason. See `compile::inline::VIRTUAL_ROOT`
  // for why it carries a drive letter.
  const ROOT = "file:///N:/$nub/";
  const PROGRAM = process.execPath;
  // The flags the build gave this program. Node adds them to every process of it.
  const BAKED_FLAGS = process.execArgv;

  // What a process of this program that started this executable wants it to run, or null
  // for the program: see `startOwnNode`, which wrote it.
  const asked = readAsked();

  // Release CI's embedded-notice gate, on the same private environment channel the
  // launcher uses. It rides an environment variable rather than a reserved
  // argument spelling so a compiled app keeps its whole argv surface — no flag a
  // publisher might already use is intercepted, at any argument count. A SEA's
  // argv with no application arguments is [execPath, execPath].
  if (process.env.__NUB_COMPILED_LAUNCHER_MODE === "licenses" && process.argv.length === 2) {
    process.stdout.write(Buffer.from(sea.getRawAsset("__nub_node_license")));
    return;
  }

  // Node repeats the command as typed at position 1 in place of the missing entry
  // path (`FixupArgsForSEA`), and leaves it that way: `./app`, or `app` found on
  // `PATH`. A program expects its own path there. `process.execArgv` holds the real
  // flags because Node parsed them out of the blob.
  if (asked === null) process.argv[1] = PROGRAM;

  // A child that runs a file or a source of its own is Node, with nothing of the program.
  if (asked !== null && asked.chunk === undefined) {
    process.env.__NUB_COMPILED_NODE = "1";
    process.env.__NUB_COMPILED_EXEC_PATH = PROGRAM;
    installPayloadContainer(ROOT, [], [], null, BAKED_FLAGS);
    runAsNode(asked);
    return;
  }

  // The build could only ask whether this Node's `localStorage` throws WITHOUT a
  // storage file, because a blob is written once and the user's `NODE_OPTIONS`
  // does not exist yet. The launcher recomputes it per run from the real
  // environment; here the run itself answers, which is better than either — the
  // getter is the property, so reading it cannot drift from Node's own accepted
  // spellings of `--localstorage-file`. Without a file it throws and the preamble
  // must remove it; with one it returns a working Storage and must not. Measured:
  // an artifact on Node 22.20 deleted a `localStorage` that
  // `NODE_OPTIONS=--localstorage-file=…` had made work.
  let neutralize = NEUTRALIZE_LOCALSTORAGE;
  if (neutralize) {
    try {
      void globalThis.localStorage;
      neutralize = false;
    } catch {
      // Still the throwing getter, so the baked answer stands.
    }
  }
  if (neutralize) process.env.__NUB_NEUTRALIZE_LOCALSTORAGE = "1";
  // Set or REMOVED, never inherited: a sealed artifact launched from an armed nub
  // process must not take its parent's runtime-V8 signal. Every SEA payload is
  // sealed — an unsealed one stays on the launcher — so the removal is
  // unconditional here, where the launcher has to compute the set first.
  delete process.env.__NUB_RUNTIME_V8_FLAGS;
  delete process.env.__NUB_ARGV_ONLY_FLAGS;

  // A top-level launch may serve a default-exported `fetch` handler, as `nub <file>`
  // would (`serveCompiledEntry`, compile-preamble.mjs). The launcher marks its child
  // from outside; a SEA marks itself — unless this run IS the program re-executing
  // its own executable (`spawn(process.execPath)`), which under `nub <file>` is
  // plain `node` with the marker already consumed, and never serves. The identity
  // variable is the one the launcher publishes for the same test, and publishing it
  // here is also what stops an artifact launched from inside another one from
  // inheriting THAT executable's identity as its own.
  if (process.env.__NUB_COMPILED_EXEC_PATH === PROGRAM) {
    delete process.env.__NUB_COMPILED_SERVE_ENTRY;
  } else {
    process.env.__NUB_COMPILED_SERVE_ENTRY = "1";
  }
  process.env.__NUB_COMPILED_EXEC_PATH = PROGRAM;

  if (COMPILE_CACHE_KEY) {
    try {
      // nub's cache root, as `node::discovery::cache_dir` resolves it: the XDG
      // variable when set, else `~/.cache/nub` — which is also what the Windows
      // branch uses for an ordinary user profile. Deliberately NOT a full mirror
      // of that function: its remaining branch is the Windows SYSTEM-account
      // fallback, and reproducing it here would put a second copy of a rule that
      // only exists to pick a WRITABLE directory. Passing `undefined` when the
      // root cannot be determined hands Node its own default under `os.tmpdir()`,
      // and an unwritable directory throws into the catch below — so every way
      // this can be wrong costs milliseconds and nothing else. Forward slashes
      // are accepted on Windows, so one join serves both.
      const root = process.env.XDG_CACHE_HOME
        ? `${process.env.XDG_CACHE_HOME}/nub`
        : process.env.HOME || process.env.USERPROFILE
          ? `${process.env.HOME || process.env.USERPROFILE}/.cache/nub`
          : undefined;
      Module.enableCompileCache(root === undefined ? undefined : `${root}/${COMPILE_CACHE_KEY}`);
    } catch {
      // An unwritable cache directory is not a reason to refuse to start: every
      // chunk still compiles from source, exactly as a first run does.
    }
  }

  // Everything a realm needs to reach the payload, written as ONE function because
  // a worker is a realm that has to install all of it again. It reinstalls by
  // evaluating this same text, which it receives from `Function.prototype.toString`
  // — see the `Worker` replacement at the bottom of the body. The loader ships
  // verbatim rather than bundled, so what that returns is what is written here.
  //
  // Outside its parameters the body uses globals and the functions of `SHARED`, and can
  // use nothing else: a worker realm holds none of this scope. `process.getBuiltinModule`
  // in place of the bootstrap's accessor is the same rule — and it arrived in 22.3, far
  // below the 22.20 / 24.7 floor this container already carries for the blob's own
  // `execArgv`. In a worker it is also the only route: the bootstrap that publishes that
  // accessor has not run there yet, because this is what starts the module that runs it.
  function installPayloadContainer(root, names, workerNames, scope, baked) {
    const sea = process.getBuiltinModule("node:sea");
    const Module = process.getBuiltinModule("node:module");
    const files = new Set(names);

    // `fork`, `cluster` and a start of `process.execPath` get an executable that runs the
    // program whatever its arguments are. They are replaced the first time either module is
    // asked for, by any route a program has, because loading `child_process` costs a program
    // that never does 1.9 ms. `cluster` keeps the `fork` it finds, so it counts as well.
    const { getBuiltinModule } = process;
    let replaced = false;
    const replaceChildren = (id) => {
      if (replaced || !/^(?:node:)?(?:child_process|cluster)$/.test(id)) return;
      replaced = true;
      const getBuiltin = getBuiltinModule.bind(process);
      installCompiledChildren(undefined, startOwnNode(baked), getBuiltin);
    };
    process.getBuiltinModule = function getBuiltinModule_(id) {
      replaceChildren(id);
      return getBuiltinModule.call(process, id);
    };

    // An absolute `root` URL names a payload file and nothing else, so it needs no
    // parent to disambiguate. A relative specifier does: these hooks are
    // process-global, and a module loaded from DISK whose own relative import
    // happens to spell a payload name would otherwise be handed the embedded file
    // instead. Nothing can reach that today — every route to a disk module (an
    // `--external` package, a retained computed `import()`, a computed `require`)
    // also refuses this container — but the scoping is what makes that safety
    // local rather than a consequence of an unrelated eligibility rule.
    //
    // RESOLVED against the parent rather than sliced, because a payload name is
    // not always a bare word: `--include` moves every chunk under a layout prefix,
    // and a generated worker wrapper reaches the bootstrap through `../`.
    const nameOf = (specifier, parentURL) => {
      if (specifier.startsWith(root)) return specifier.slice(root.length);
      if (!specifier.startsWith("./") && !specifier.startsWith("../")) return null;
      if (!(parentURL ?? "").startsWith(root)) return null;
      const resolved = new URL(specifier, parentURL).href;
      return resolved.startsWith(root) ? resolved.slice(root.length) : null;
    };
    // `.cjs` is the extension every generated CommonJS support file carries, and
    // the payload names are nub's own, so the extension is a reliable format tag
    // here in a way it would not be for arbitrary user files.
    const formatOf = (name) => (name.endsWith(".cjs") ? "commonjs" : "module");

    Module.registerHooks({
      resolve(specifier, context, next) {
        replaceChildren(specifier);
        const name = nameOf(specifier, context.parentURL);
        if (name !== null && files.has(name)) {
          return { url: root + name, format: formatOf(name), shortCircuit: true };
        }
        return next(specifier, context);
      },
      load: files.size === 0 ? undefined : ((url, context, next) => {
        // A load URL is always the absolute one `resolve` returned, so the parent
        // is not consulted and cannot be.
        const name = nameOf(url, root);
        if (name !== null && files.has(name)) {
          // The ArrayBuffer straight out of the mapped blob. Node decodes it in
          // C++; handing it a string instead costs a copy of the whole chunk.
          return { source: sea.getRawAsset(name), format: formatOf(name), shortCircuit: true };
        }
        return next(url, context);
      }),
    });

    // Workers, which need all of the above installed in a realm that cannot see it.
    //
    // `Module.registerHooks` is per-THREAD. Measured on 22.20, 24.19 and 26.7: a
    // worker importing a specifier the parent thread's resolve hook invents fails
    // with `ERR_UNSUPPORTED_ESM_URL_SCHEME`, because the hook never ran there. A
    // worker started on a payload URL could therefore never load it, which is why a
    // payload carrying one kept the launcher until now.
    //
    // The replacement starts such a worker on a generated CommonJS bootstrap that
    // calls THIS function — so a worker's own worker is served exactly as the main
    // thread's is, at any depth, which is what the extracted shape gets for free
    // from having real paths. Three measured facts carry it, and any one of them
    // being false would sink the approach:
    //
    //   * Replacing `Worker` here reaches a static `import { Worker }` in the
    //     application. The builtin's ESM facade is built lazily on first ESM
    //     import, and this runs from CommonJS before any — so no chunk rewriting
    //     and no bundler change are needed.
    //   * `node:sea` answers on a worker thread: `isSea()` is true and
    //     `getRawAsset` returns the same bytes, so a worker serves chunks straight
    //     out of the blob exactly as the main thread does.
    //   * A direct `import()` from that bootstrap REACHES the hooks. It does not
    //     from the blob's MAIN, where `import()` is the embedder's and refuses
    //     anything that is not a builtin — the reason the entry shim below exists.
    //     An `eval: true` worker runs through the ordinary CommonJS loader instead,
    //     so it needs no such trick.
    //
    // Gated on the payload actually carrying a worker, because reading
    // `node:worker_threads` LOADS it: 1.4 ms on a quiet box, against the ~3.7 ms a
    // whole compiled application costs to start. Same reason the compile bootstrap
    // strips its own `needsWorker` region.
    if (workerNames.length === 0 && scope === null) return;
    const threads = process.getBuiltinModule("node:worker_threads");
    const OriginalWorker = threads.Worker;
    // The payload root as a PATH, derived rather than written down: on Windows
    // `file:///N:/$nub/` is `N:\$nub\`.
    const rootPath = process.getBuiltinModule("node:url").fileURLToPath(root);
    const workers = new Set(workerNames);

    // The same worker reaches this constructor spelled two ways. The traced form
    // the compiler emits — `new Worker(new URL("./w.mjs", import.meta.url))` —
    // arrives as a payload URL, because a chunk's `import.meta.url` IS its payload
    // URL. The WHATWG `globalThis.Worker` the runtime polyfills converts a `file:`
    // URL to a path before it delegates here (`worker-polyfill.mjs`), so the same
    // worker arrives as `/N:/$nub/w.mjs`.
    //
    // Anything else is passed straight through. A bare string is a filesystem path
    // resolved against the cwd rather than a specifier resolved against the
    // importing module, so a payload whose worker really is a file on disk keeps
    // reaching that file.
    const payloadWorker = (target) => {
      const spec =
        target instanceof URL ? target.href : typeof target === "string" ? target : null;
      if (spec === null) return null;
      let name = null;
      if (spec.startsWith(root)) name = spec.slice(root.length);
      else if (spec.startsWith(rootPath)) {
        name = spec.slice(rootPath.length).split("\\").join("/");
      }
      return name !== null && workers.has(name) ? name : null;
    };

    // Built per construction rather than once, so a payload that never starts a
    // worker does not pay to serialize its own file list.
    const installer = () =>
      `(() => {\nconst requireArg = undefined;\n` +
      [
        installCompiledChildren,
        installCompiledFork,
        installCompiledSelfStart,
        installPayloadContainer,
        readNodeArguments,
        shellWord,
        startOwnNode,
        withBootstrapFirst,
        withCompiledIdentity,
        withoutRefusedExecArgv,
      ].join("\n") +
      `\ninstallPayloadContainer(${[root, names, workerNames, scope, baked].map((value) => JSON.stringify(value)).join(", ")});\n})();\n`;
    const bootstrapFor = (name) =>
      installer() +
      // Node publishes the CommonJS wrapper's names as globals for eval source, which
      // this is and the worker's own file is not.
      `for (const name of ["exports", "require", "module", "__filename", "__dirname"]) ` +
      `delete globalThis[name];\n` +
      // Node names eval source `[worker eval]`, and a worker's file by its path.
      `process.argv[1] = ${JSON.stringify(rootPath + name)};\n` +
      // The entry failing to LOAD is reported the same way a throw inside it is:
      // rethrown out of the microtask queue, so it becomes this thread's uncaught
      // exception and the parent's `error` event. An unhandled rejection would
      // reach the same place under Node's default, but only by that default.
      `import(${JSON.stringify(root + name)}).catch((error) => {\n` +
      `  setImmediate(() => {\n    throw error;\n  });\n});\n`;

    // Any other worker keeps its own target and gains one `--import` that installs
    // this container and then loads the preamble through the generated scope
    // module — the single-executable counterpart of the compile bootstrap's
    // `installCompiledWorkerScope`, which carries the reasoning. A `data:` URL
    // because nothing on disk can be preloaded, and a payload URL cannot resolve
    // until the hooks it installs exist. Built on first use and kept: the worker
    // re-creates the identical string, so a nested worker forwarding
    // `process.execArgv` drops the duplicate.
    let scopeArg;
    const scopeArgFor = () =>
      (scopeArg ??=
        "--import=data:text/javascript;by=nub;base64," +
        Buffer.from(
          `${installer()}await import(${JSON.stringify(root + scope)});\n`,
          "utf8",
        ).toString("base64"));

    class Worker extends OriginalWorker {
      constructor(target, options) {
        if (options?.eval === true) {
          // Nothing loads ahead of eval source, so what it starts reads the arguments itself.
          const env = options.env ?? process.env;
          super(
            target,
            typeof env === "object" ? { ...options, env: { ...env, __NUB_COMPILED_NODE: "1" } } : options,
          );
          return;
        }
        const name = payloadWorker(target);
        if (name === null) {
          const given = options?.execArgv;
          if (scope === null || (given !== undefined && !Array.isArray(given))) {
            super(target, options);
            return;
          }
          const arg = scopeArgFor();
          let execArgv = [arg, ...(given ?? process.execArgv).filter((flag) => flag !== arg)];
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
          return;
        }
        // A traced entry starts as eval source, and Node runs no `--import` ahead
        // of that, so a scope module inherited from an untraced parent never loads.
        // `eval` last, so an application that passed `eval: false` beside a payload
        // target cannot turn the generated bootstrap back into a path. Everything
        // else — `workerData`, `env`, `execArgv`, `transferList` — passes through.
        super(bootstrapFor(name), { ...options, eval: true });
      }
    }
    threads.Worker = Worker;
  }

  installPayloadContainer(ROOT, FILES, WORKERS, WORKER_SCOPE, BAKED_FLAGS);

  // `nub compile`'s build-time self-check, the counterpart to the launcher's
  // probe mode and deliberately the LAST thing before the app would start: every
  // line above has already run, so reaching here proves Node accepted the blob,
  // found the main, and got the whole loader installed. Reading the entry asset
  // proves the chunks are in the blob and reachable through the official
  // `getRawAsset` — which is what a drift in Node's blob layout would break, and
  // what nothing static can check, because the layout is Node's rather than ours.
  //
  // Placed after the hooks rather than beside the licenses gate for exactly that
  // reason: an early return would prove only that Node ran SOMETHING.
  if (process.env.__NUB_COMPILED_LAUNCHER_MODE === "probe" && process.argv.length === 2) {
    const bytes = sea.getRawAsset(ENTRY);
    process.stdout.write(`nub-probe ok ${ENTRY} ${bytes.byteLength}\n`);
    return;
  }

  importEntry(ROOT + (asked === null ? ENTRY : asked.chunk));

  // What the process that started this one asked for, or null for the program. `argv`,
  // `execArgv` and `NODE_OPTIONS` read as they would under Node from here on.
  function readAsked() {
    let note = process.env.__NUB_COMPILED_NODE;
    if (note === undefined) return null;
    if (note === "1") {
      // A script that runs as Node here started this executable in a way that carries no
      // note, through a shell or from a worker. By its path: the name a user types is the
      // program's own command, also in a script.
      const args = process.argv.slice(2);
      const ours =
        process.argv0 === PROGRAM && process.env.__NUB_COMPILED_EXEC_PATH === PROGRAM;
      const script = ours ? readNodeArguments(args, boot.getBuiltin) : undefined;
      if (script !== undefined) {
        const at = script === -1 ? args.length : script;
        const start = startOwnNode(BAKED_FLAGS);
        const [command, line, { env }] = start(args.slice(0, at), args.slice(at));
        if (env.NODE_OPTIONS !== process.env.NODE_OPTIONS) {
          // Node flags, and Node has read its own by now.
          const { spawnSync } = boot.getBuiltin("node:child_process");
          const { status, signal } = spawnSync(command, line, { env, stdio: "inherit" });
          if (signal !== null) process.kill(process.pid, signal);
          process.exit(status ?? 1);
        }
        process.argv = [PROGRAM, PROGRAM, ...line];
        note = env.__NUB_COMPILED_NODE;
      }
    }
    delete process.env.__NUB_COMPILED_NODE;
    if (note === "1") return null;

    const asked = JSON.parse(note);
    if (asked.nodeOptions === undefined) delete process.env.NODE_OPTIONS;
    else process.env.NODE_OPTIONS = asked.nodeOptions;
    for (const flag of asked.late) boot.getBuiltin("node:v8").setFlagsFromString(flag);
    process.execArgv = asked.execArgv;
    // The command, which Node repeats in place of a script.
    process.argv.splice(1, 1);
    if (asked.sourceAt !== undefined) {
      [asked.source] = process.argv.splice(1, 1);
      process.execArgv[asked.sourceAt] += asked.source;
      return asked;
    }
    // `--v8-options`: V8 has printed them.
    if (process.argv.length === 1) process.exit(0);
    process.argv[1] = boot.getBuiltin("node:path").resolve(process.argv[1]);
    if (process.argv[1] === PROGRAM) return null;
    const rootPath = boot.getBuiltin("node:url").fileURLToPath(ROOT);
    if (process.argv[1].startsWith(rootPath)) {
      const name = process.argv[1].slice(rootPath.length).split("\\").join("/");
      if (FILES.includes(name)) asked.chunk = name;
    }
    return asked;
  }

  // Node gives a single executable no way to be Node: it drops the script from the command
  // line and reads no flags there. So the flags travel in `NODE_OPTIONS`, and a note beside
  // them tells the child about the rest (`readAsked`).
  function startOwnNode(baked) {
    return (flags, line, options) => {
      const env = { ...(options?.env ?? process.env) };
      const note = { nodeOptions: env.NODE_OPTIONS, late: [] };
      // The container's own preload is for a worker.
      flags = flags.filter((flag) => !/^--import=data:[^,]*;by=nub;/.test(flag));
      note.execArgv = flags;
      if (line.length === 0) {
        const at = flags.findIndex((flag) => /^(?:-e|-p|-pe|--eval|--print)(?:=|$)/.test(flag));
        if (at === -1) {
          flags = ["--help"];
        } else {
          const inline = flags[at].indexOf("=");
          const [source, ...rest] =
            inline === -1
              ? flags.slice(at + 1)
              : [flags[at].slice(inline + 1), ...flags.slice(at + 1)];
          let end = rest.findIndex((arg) => arg === "--" || !arg.startsWith("-"));
          if (end === -1) end = rest.length;
          note.prints = /^-(?:p|-print)/.test(flags[at]);
          note.execArgv = flags.slice(0, flags.length - rest.length + end);
          // The child reads the source from its command line. A single variable holds 128 KiB
          // on Linux and 32,767 characters on Windows, less than a command line.
          note.sourceAt = inline === -1 ? at + 1 : at;
          note.execArgv[note.sourceAt] = flags[at].slice(0, inline + 1);
          flags = [...flags.slice(0, at), ...rest.slice(0, end)];
          line = [source, ...rest.slice(rest[end] === "--" ? end + 1 : end)];
        }
      }
      const early = [];
      // For `runAsNode`: Node refuses it to a process that runs a file.
      const inputType = [];
      let read = early;
      for (const flag of flags) {
        if (baked.includes(flag)) continue;
        if (/^--input[-_]type\b/.test(flag)) {
          read = inputType;
        } else if (flag.startsWith("-")) {
          // What `NODE_OPTIONS` refuses is V8's, and V8 takes it later too.
          read = process.allowedNodeEnvironmentFlags.has(flag) ? early : note.late;
        }
        read.push(flag);
      }
      note.isModule = inputType.join("=").endsWith("=module");
      if (early.length > 0) {
        const quoted = early.map((flag) => `"${flag.replace(/["\\]/g, "\\$&")}"`);
        env.NODE_OPTIONS = [env.NODE_OPTIONS, ...quoted].filter(Boolean).join(" ");
      }
      env.__NUB_COMPILED_NODE = JSON.stringify(note);
      return [process.execPath, line, { ...options, env }];
    };
  }

  function runAsNode({ isModule, prints, source }) {
    if (source === undefined) {
      Module.runMain();
      return;
    }
    // `node -e` and `-p`, as lib/internal/main/eval_string.js has them.
    process._eval = source;
    const vm = boot.getBuiltin("node:vm");
    const path = boot.getBuiltin("node:path");
    let script;
    if (!isModule) {
      try {
        script = new vm.Script(source, {
          filename: "[eval]",
          importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER,
        });
      } catch (error) {
        if (!/import statement|import\.meta|token 'export'|await is only/.test(error.message)) {
          throw error;
        }
      }
    }
    if (script === undefined) {
      const { pathToFileURL } = boot.getBuiltin("node:url");
      const url = `${pathToFileURL(`${process.cwd()}/`).href}[eval1]`;
      const module = { url, format: "module", source, shortCircuit: true };
      Module.registerHooks({
        resolve: (specifier, context, next) =>
          specifier === url ? module : next(specifier, context),
        load: (loaded, context, next) => (loaded === url ? module : next(loaded, context)),
      });
      importEntry(url);
      return;
    }
    const main = new Module("[eval]");
    main.filename = path.resolve("[eval]");
    main.paths = Module._nodeModulePaths(process.cwd());
    main._compile(
      "Object.assign(globalThis, { module, exports, require, __dirname, __filename: '[eval]' });",
      "[eval]-wrapper",
    );
    const { require } = globalThis;
    for (const name of Module.builtinModules) {
      if (/[/:]|^_/.test(name) || (name in globalThis && name !== "crypto")) continue;
      const define = (value) =>
        Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
      Object.defineProperty(globalThis, name, {
        configurable: true,
        get() {
          const loaded = require(name);
          define(loaded);
          return loaded;
        },
        set: define,
      });
    }
    const result = script.runInThisContext();
    if (prints) process.on("exit", () => console.log(result));
  }

  function importEntry(url) {
    // The one line a SEA needs that no other shape does. `import()` from here is the
    // embedder's and throws ERR_UNKNOWN_BUILTIN_MODULE for anything that is not a
    // builtin — the hooks above are irrelevant to it, because the rejection happens
    // before resolution. A module compiled through the REAL CommonJS loader gets the
    // ordinary dynamic-import callback, which goes through them.
    const shim = new Module(ROOT + "__nub_sea_entry", null);
    shim.filename = ROOT + "__nub_sea_entry";
    shim.paths = [];
    shim._compile(`module.exports = import(${JSON.stringify(url)});`, shim.filename);

    // The promise has to be OBSERVED, because Node decides two things by watching
    // its own entry module's evaluation and this import is not that. Measured
    // against `nub app.mjs` on the same file: an entry ending in an unsettled
    // top-level await exited 0 rather than 13, and a throwing entry under
    // `--unhandled-rejections=warn` exited 0 rather than 1.
    // Both the exit code and the diagnostic are raised from `exit`, because that is
    // the ONLY point at which an entry can be called unsettled. `beforeExit` runs
    // again every time a listener schedules work, so no number of rounds is a proof
    // — and this loader's listener would necessarily run before the application's,
    // which is where an entry awaiting something resolved from `beforeExit` gets
    // settled. Measured, both shapes: an entry resolved on the first such round and
    // one resolved on the second each exit 0 in silence.
    //
    // The line is therefore written to fd 2 rather than emitted. `process.emitWarning`
    // queues its write behind a tick, so one emitted from an `exit` listener is
    // composed and dropped; a synchronous write is also exactly what Node does for
    // this same diagnostic in `ModuleWrap::…`.
    //
    // Node gates its copy on `env()->options()->warnings`, which is the parsed
    // `--no-warnings` and nothing else — `process.noProcessWarnings` is a read-only
    // alias of exactly that option (`pre_execution.js::addReadOnlyProcessAlias`),
    // present since Node 10 and so below every version either shape supports.
    //
    // Reading the option rather than anything downstream of it is what makes this
    // right in the two places a proxy is not. `NODE_NO_WARNINGS=1` removes Node's
    // own `warning` listener but does NOT suppress this diagnostic — measured, the
    // control still prints it — so listener state answers a different question; and
    // a `--require` preload can add a listener of its own before either loader runs.
    const warningsEnabled = !process.noProcessWarnings;

    let settled = false;
    const unsettled = () => {
      if (settled || process.exitCode !== undefined) return;
      process.exitCode = 13;
      if (warningsEnabled) {
        fs.writeSync(2, `Warning: Detected unsettled top-level await at ${url}\n`);
      }
    };
    const done = () => {
      settled = true;
      process.off("exit", unsettled);
    };
    process.on("exit", unsettled);
    shim.exports.then(
      () => {
        done();
      },
      (error) => {
        done();
        // A failed ESM ENTRY is an uncaught exception in Node and not an unhandled
        // rejection — so it must fail the process whatever `--unhandled-rejections`
        // says, never reach an `unhandledRejection` listener, and still reach an
        // `uncaughtException` handler the application installed.
        //
        // Raised through a throwing diagnostics_channel subscriber because that is
        // the one public route into Node's `triggerUncaughtException`, which is
        // what Node's own entry runner calls. It builds the report from the
        // ERROR, so the header names the line that threw. A `throw` from here
        // builds it from the throw site instead, and every compiled program's
        // uncaught error printed this loader's line as its location. Measured on
        // 22.23, 24.8 and 26.13. Node's runner passes `fromPromise`, which this
        // route cannot, so a handler's `origin` reads `uncaughtException` where
        // `nub <file>` reads `unhandledRejection`.
        const channel = Symbol("nub.compile.entry-failure");
        const dc = boot.getBuiltin("node:diagnostics_channel");
        dc.subscribe(channel, () => {
          throw error;
        });
        dc.channel(channel).publish();
      },
    );
  }
})();
