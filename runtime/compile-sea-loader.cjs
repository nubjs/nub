// The second half of a compiled artifact's single-executable main.
//
// `nub compile` concatenates compile-bootstrap.cjs and this file, substitutes the
// `__NUB_SEA_*__` placeholders, and stores the result as the SEA blob's `main`.
// Node runs it as CommonJS through its embedder loader, before any ESM in the
// process, with the bootstrap's frozen builtin accessors already published.
//
// The chunks are served through `module.registerHooks` at ordinary `file:` URLs, as the
// inline (`no-extract`) loader does where Node has the hooks. Its fallback, a `data:` URL
// for each chunk, costs 8.3 ms on an 60 KB chunk: a base64 encode of the source, a `data:`
// URL parse, and a base64 decode back, none of which any cache covers. Measured on Linux
// against plain `node` running the same source (baseline spread 1.49 ms):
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
// A real URL also buys capability a `data:` one cannot have: cross-chunk relative
// specifiers resolve against it, so there is no specifier-substitution pass; a source
// map can attach to it; and a Worker can be pointed at one.
//
// The one thing a SEA takes away is the main's own `import()`, which is the
// EMBEDDER's and resolves builtins only — see the synthetic module at the bottom.

(() => {
  const boot = process[Symbol.for("nub.compile.bootstrap")];
  const sea = boot.getBuiltin("node:sea");
  const Module = boot.getBuiltin("node:module");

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
  // The files that Node leaves to the main script of a single executable: see `importAll`.
  // Read now, because the program can change the variable.
  const imports = importsIn(process.env.NODE_OPTIONS, []);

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
    installPayloadContainer(ROOT, [], [], null, BAKED_FLAGS, null, {}, []);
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

  keepCompiledCode(COMPILE_CACHE_KEY, Module);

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
  function installPayloadContainer(
    root,
    names,
    workerNames,
    scope,
    baked,
    entry,
    ownFiles,
    imports,
  ) {
    const sea = process.getBuiltinModule("node:sea");
    const Module = process.getBuiltinModule("node:module");
    const files = new Set(names);

    // `fork`, `cluster` and a start of `process.execPath` get an executable that runs the
    // program whatever its arguments are. They are replaced the first time either module is
    // asked for, by any route a program has, because loading `child_process` costs a program
    // that never does 1.9 ms. `cluster` keeps the `fork` it finds, so it counts as well.
    const { getBuiltinModule } = process;
    const getBuiltin = getBuiltinModule.bind(process);
    const ownStarts = () => {
      const { fileURLToPath } = getBuiltin("node:url");
      return findOwnStarts(fileURLToPath(root), process.execPath, entry, ownFiles, getBuiltin);
    };
    let replaced = false;
    const replaceChildren = (id) => {
      if (replaced || !/^(?:node:)?(?:child_process|cluster)$/.test(id)) return;
      replaced = true;
      installCompiledChildren(undefined, startOwnNode(baked), ownStarts(), getBuiltin);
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
    const { fileURLToPath } = process.getBuiltinModule("node:url");
    const rootPath = fileURLToPath(root);
    const { program, startOf } = ownStarts();
    const workers = new Set(workerNames);

    // The same worker reaches this constructor spelled two ways. The traced form
    // the compiler emits — `new Worker(new URL("./w.mjs", import.meta.url))` —
    // arrives as a payload URL, because a chunk's `import.meta.url` IS its payload
    // URL. The WHATWG `globalThis.Worker` the runtime polyfills converts a `file:`
    // URL to a path before it delegates here (`worker-polyfill.mjs`), so the same
    // worker arrives as `/N:/$nub/w.mjs`.
    //
    // The program's own path is that of the executable, which holds its entry.
    //
    // Anything else is passed straight through. A bare string is a filesystem path
    // resolved against the cwd rather than a specifier resolved against the
    // importing module, so a payload whose worker really is a file on disk keeps
    // reaching that file.
    const findWorker = (asked) => {
      const spec = asked instanceof URL ? asked.href : typeof asked === "string" ? asked : "";
      let file = spec.startsWith(root) ? rootPath + spec.slice(root.length) : spec;
      if (file === spec && asked instanceof URL && asked.protocol === "file:") {
        file = fileURLToPath(asked);
      }
      if (file !== program && !file.startsWith(rootPath)) return { name: null, target: asked };
      const start = startOf(file) ?? file;
      if (start === program) {
        return { name: null, target: entry === null ? asked : rootPath + entry };
      }
      const name = start.slice(rootPath.length).split("\\").join("/");
      return { name: workers.has(name) ? name : null, target: asked };
    };

    // Built per construction rather than once, so a payload that never starts a
    // worker does not pay to serialize its own file list.
    const installer = (first) =>
      `(() => {\nconst requireArg = undefined;\n` +
      [
        importAll,
        importsIn,
        findOwnStarts,
        installCompiledChildren,
        installCompiledFork,
        installCompiledSelfStart,
        installPayloadContainer,
        isForScripts,
        readNodeArguments,
        shellWord,
        startOwnNode,
        withBootstrapFirst,
        withCompiledIdentity,
        withoutQuotes,
        withoutRefusedExecArgv,
      ].join("\n") +
      `\ninstallPayloadContainer(${[root, names, workerNames, scope, baked, entry, ownFiles].map((value) => JSON.stringify(value)).join(", ")}, ${first});\n})();\n`;
    const bootstrapFor = (name, first) => {
      const entry = `import(${JSON.stringify(root + name)})`;
      const main =
        first.length === 0
          ? entry
          : `(${importAll})(${JSON.stringify(first)}).then(() => ${entry})`;
      return (
        installer(JSON.stringify(first)) +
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
        `${main}.catch((error) => {\n` +
        `  setImmediate(() => {\n    throw error;\n  });\n});\n`
      );
    };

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
          `${installer("importsIn(process.env.NODE_OPTIONS, process.execArgv)")}await import(${JSON.stringify(root + scope)});\n`,
          "utf8",
        ).toString("base64"));

    class Worker extends OriginalWorker {
      constructor(asked, options) {
        if (options?.eval === true) {
          // Nothing loads ahead of eval source, so what it starts reads the arguments itself.
          const env = options.env ?? process.env;
          super(
            asked,
            typeof env === "object" ? { ...options, env: { ...env, __NUB_COMPILED_NODE: "1" } } : options,
          );
          return;
        }
        const { name, target } = findWorker(asked);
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
        // Node reads a worker's options from what the worker is given, else it has its parent's.
        const { env, execArgv } = options ?? {};
        const own = env !== null && typeof env === "object";
        const first =
          own || Array.isArray(execArgv)
            ? importsIn(
                (own ? env : process.env).NODE_OPTIONS,
                Array.isArray(execArgv) ? execArgv : [],
              )
            : imports;
        super(bootstrapFor(name, first), { ...options, eval: true });
      }
    }
    threads.Worker = Worker;
  }

  installPayloadContainer(
    ROOT,
    FILES,
    WORKERS,
    WORKER_SCOPE,
    BAKED_FLAGS,
    ENTRY,
    ownFiles,
    imports,
  );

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
    const mode = asked.execArgv.find(isForScripts);
    if (mode !== undefined) checkAsNode(process.argv[1], mode);
    if (process.argv[1] === PROGRAM) return null;
    const rootPath = boot.getBuiltin("node:url").fileURLToPath(ROOT);
    if (process.argv[1].startsWith(rootPath)) {
      const name = process.argv[1].slice(rootPath.length).split("\\").join("/");
      if (FILES.includes(name)) asked.chunk = name;
    }
    return asked;
  }

  // Node's options that do something else with a script than run it. A single executable
  // ignores them, and would run it.
  function isForScripts(flag) {
    return /^(?:-c|--check|--test)$/.test(flag);
  }

  // What `node --check` does, and the end of this process.
  function checkAsNode(file, mode) {
    if (mode === "--test") {
      process.stderr.write(`${file}: this program can't run Node with --test\n`);
      process.exit(1);
    }
    // The program and what it carries went through a build.
    const root = boot.getBuiltin("node:url").fileURLToPath(ROOT);
    if (file === PROGRAM || file.startsWith(root)) process.exit(0);
    // Says what Node says when nothing is there.
    file = Module._resolveFilename(file);
    const vm = boot.getBuiltin("node:vm");
    const text = boot.getBuiltin("node:fs").readFileSync(file, "utf8").replace(/^#!.*/, "");
    const source = /ts$/.test(file) ? Module.stripTypeScriptTypes(text) : text;
    if (!/\.m[jt]s$/.test(file)) {
      try {
        new vm.Script(Module.wrap(source), { filename: file });
        process.exit(0);
      } catch (error) {
        if (/\.c[jt]s$/.test(file) || !isOfModules(error)) throw error;
      }
    }
    new vm.SourceTextModule(source, { identifier: file });
    process.exit(0);
  }

  function isOfModules({ message }) {
    return /import statement|import\.meta|token 'export'|await is only/.test(message);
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
      if (flags.some((flag) => /^(?:-c|--check)$/.test(flag))) {
        // For `checkAsNode`.
        early.push("--experimental-vm-modules", "--disable-warning=ExperimentalWarning");
      }
      for (const flag of flags) {
        if (baked.includes(flag) || isForScripts(flag)) continue;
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
        if (!isOfModules(error)) throw error;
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
    afterImports(() => {
      const result = script.runInThisContext();
      if (prints) process.on("exit", () => console.log(result));
    });
  }

  // One that never settles ends Node without a word, so nothing watches these.
  function afterImports(start) {
    if (imports.length === 0) start();
    else importAll(imports).then(start).catch((error) => throwUncaught(error, boot.getBuiltin));
  }

  // The `--import` values of `NODE_OPTIONS`, then of `args`, as Node reads both.
  function importsIn(nodeOptions, args) {
    // Almost no start has one. Quotes and backslashes may stand in the option's name.
    if (!/import/.test([nodeOptions, ...args].join(" ").replace(/["\\]/g, ""))) return [];
    // runtime/node-options.cjs. Reading it takes half a millisecond, so it isn't in this file.
    const grammar = process.getBuiltinModule("node:sea").getAsset("__nub_node_options", "utf8");
    const { Script } = process.getBuiltinModule("node:vm");
    const { optionValues, splitNodeOptions } = new Script(grammar).runInThisContext();
    const given = optionValues([...splitNodeOptions(nodeOptions), ...args], new Set(["--import"]));
    // The container's own preload, in the flags of a worker that passes them on.
    return given.filter((specifier) => !/^data:[^,]*;by=nub;/.test(specifier));
  }

  // Node imports the files `--import` names ahead of its own main script, one after the other,
  // and only checks the option in a single executable. They are found from the working
  // directory, so a module of that name has to ask for them: see `importEntry`.
  async function importAll(specifiers) {
    const Module = process.getBuiltinModule("node:module");
    const { pathToFileURL } = process.getBuiltinModule("node:url");
    const from = new Module("--import", null);
    from.filename = pathToFileURL(`${process.cwd()}/`).href;
    from._compile("module.exports = (specifier) => import(specifier);", from.filename);
    for (const specifier of specifiers) await from.exports(specifier);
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
    shim._compile(`module.exports = () => import(${JSON.stringify(url)});`, shim.filename);
    afterImports(() => watchEntry(shim.exports(), url, boot.getBuiltin));
  }
})();
