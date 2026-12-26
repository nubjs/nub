# Architecture

Nub is a Rust CLI that augments the user's installed Node. It ships no runtime, patches no Node source, and embeds no `libnode`.

Everything Nub adds reaches the process through a mechanism Node already publishes:

| Surface | Carries |
| --- | --- |
| Preload injection | One entry file that registers everything below |
| Module hooks | TypeScript, JSX, path aliases, extensionless imports, data formats |
| Flag injection | Experimental features the installed Node has but keeps gated |
| Environment | Files read before the spawn, prepended to the child |
| Native addon | The transpiler, the TypeScript resolver, the data parsers |
| Path shim | A `node` that resolves back to Nub, so augmentation survives a subprocess |

> [!NOTE]
> The test that decides whether a feature is in scope: would a user on plain Node, plus the corresponding `module.register()` call, preload, or addon, get the same result? If not, the feature needs a different mechanism or it is dropped.

The choice of per-file hooks over a bundler pass is in [[research/augmentation-layers]].

## Feature support across Node versions

Nub supports Node 18.19 and above. Across that range a feature may be native, gated behind a flag, or absent — so making it work means a different action per version.

All of it lives in one feature table. Each carries sorted, non-overlapping version bands, and each band names exactly one mitigation:

| Mitigation | What Nub does |
| --- | --- |
| Native | Nothing. The version already ships it. |
| Unflag | Injects the experimental flag, across the exact range where it exists and is still required |
| Polyfill | Installs a JavaScript polyfill, guarded by a method or accessor feature detect |
| Storage file | Injects nothing. `localStorage` needs a `--localstorage-file` path, which the user supplies and Nub forwards, for Web Storage only |
| Unflag on argv | Injects a V8 flag Node accepts only on the command line, never through `NODE_OPTIONS` |
| Runtime V8 flag | Turns a V8 flag on from inside the process, the first time a module that uses its syntax is loaded |

Thirteen distinct flags are injected this way. They gate builtin modules (`node:sqlite`, `node:ffi`, `node:vfs`, `node:stream/iter`), web globals (EventSource, WebSocket, Web Storage), module kinds (vm, wasm, addon, text import), module-syntax detection, and one performance path: `AsyncLocalStorage` on V8 context frames, Node 24's default, on the 22 and 23 lines. A fourteenth, `--js-defer-import-eval` for `import defer`, never rides the command line at all. Node refuses it in `NODE_OPTIONS` by name, and a V8 flag that is non-default at startup makes Node reject its embedded code cache for every internal module compiled afterwards, which cost every program on Node 26.4+ several milliseconds while the flag rode argv. So the preload turns it on with `v8.setFlagsFromString` the first time it loads a module whose source uses the syntax, which V8 honors because it reads that flag only in the parser, and a program that never uses the syntax runs with V8's default flags. The polyfilled set is web and TC39 globals: Temporal, URLPattern, Worker, `navigator`, Float16Array, the disposable stack types, and the iterator, promise and collection helpers. Two Node APIs join them, `util.debounce` and `util.throttle`, which are plain JavaScript; a resolve hook routes ESM imports of `node:util` through a facade module, because a builtin's named exports are fixed when it first loads.

Below a feature's floor no band matches and Nub does nothing — the feature is unavailable rather than half-present.

Banding is exact because it has to be. Injecting an experimental flag on a version that does not have it is a hard startup abort, not a warning. Several rows carry two disjoint bands where a backport reached one release line and not another; `node:sqlite` is the clearest case, having been unflagged, re-flagged, and unflagged again. ShadowRealm is never injected at all, because the flag crashes embedded Node through a snapshot hash mismatch. That hazard generalizes, and it is why no version-gated flag rides `NODE_OPTIONS`. That string is inherited by every process below, including an embedded Node booting from a V8 snapshot, and the set Nub builds is matched to the version of the Node it resolved — so a descendant running an older Node meets a flag it cannot parse and aborts at startup. Every injected flag travels on argv instead, reaching the process Nub spawns and nothing beneath it; a child `node` gets its own copy by re-entering Nub through the PATH shim. What stays in `NODE_OPTIONS` is the preload, which every Node accepts, and flags whose floor sits at or below Nub's own support floor.

Nub's runtime runs inside the process a coverage report measures, and needs no flag to stay out of that report. Each runtime file ends with a `//# sourceURL=nub-runtime/…` comment. V8 reports a script under that name when it has one, and Node's test runner lists only scripts whose name is a `file:` URL. That holds however the process was started, on every supported Node. An exclusion glob did not: it switched off Node's default exclusion of test files, and reached only launches Nub made itself.

Native Web Workers are opt-in with Node's `--experimental-web-worker` flag (26.9+), and on by default in Node 28 nightlies. The runtime and compiled preamble preserve an existing constructor. The worker shim recognizes `DedicatedWorkerGlobalScope` and leaves its native event handlers and descriptors intact; ordinary `node:worker_threads` still receive the fallback scope. Native workers read Blob URLs directly, so the main preload skips the fallback Blob source capture when a Worker already exists. Node reads and evaluates a native worker's entry directly, without consulting module hooks, so Nub transpiles only what that entry imports.

The flag-injection logic in [[crates/nub-core/src/node/flags.rs#compute_inject_flags]] reads the table in [[crates/nub-core/src/node/feature_matrix.rs#FEATURES]] rather than keeping its own copy, so a version-gated claim traces to a row. A band that runs to infinity would eventually inject a flag the running Node has dropped, so both unflag shapes are checked against the real binary before injection, by different probes. The ordinary set is filtered against the list Node reports as accepted in `NODE_OPTIONS` — a cheap read that stays a valid existence check even though the flags themselves travel on argv. The argv-only and runtime sets cannot use that list, since a flag Node refuses there is absent from it by construction, so each is checked by spawning the binary with it once and caching the verdict. A flag the binary no longer takes is dropped rather than aborting it at startup. Surveys behind the bands: [[research/node-experimental-flag-lifecycle]], [[research/node-flag-arity]].

When Node lacks Temporal, the shared runtime installer copies the polyfill's members into an ordinary extensible namespace. Its value properties are writable, non-enumerable, and configurable; its `Symbol.toStringTag` is `"Temporal"`, non-writable, non-enumerable, and configurable. Member identities are preserved. Both lazy preload and compiled-artifact getters use this installer, and the package replacement exports the resulting global. See [The Temporal Object](https://tc39.es/proposal-temporal/#sec-temporal-objects) and the [built-in property defaults](https://tc39.es/ecma262/#sec-ecmascript-standard-built-in-objects).

The shared polyfills cover Node 27 Alpha's `Math.sumPrecise`, `Intl.Locale.prototype.variants` and its constructor option, `Iterator.zip`, `Iterator.zipKeyed`, and iterator `includes`/`join`. Their feature-table bands record native support starting at 27, while runtime guards preserve any implementation already supplied by Node. Where the option is absent, a wrapper around `Intl.Locale` applies it, sharing the native prototype. Math sums accumulate exact integer multiples of the smallest subnormal before one ties-to-even rounding; joint iteration closes remaining inputs in reverse order, and where the host has native helpers, a fallback helper wraps in a native `map` so its prototype is the engine's. Missing `Promise.try`, iterator `take`/`drop`, and async iterator disposal follow the revised specification, without replacing earlier native implementations. The native-versus-fallback regression corpus is `scripts/node27-polyfills.test.mts`.

## Two tiers

The runtime exists in two shapes, chosen by the availability of the synchronous hooks API and carried as [[crates/nub-core/src/node/version.rs#SupportTier]]. The floor of 18.19 is set by what the extension mechanisms permit.

The CJS preload loads `runtime/primordials.cjs` before application code. It captures built-in references once per realm, following [Node's primordials](https://github.com/nodejs/node/blob/main/lib/internal/per_context/primordials.js) with receiver-first prototype methods. Shared preload helpers, lazy property installation, PnP format checks, the util facade, and Blob source bookkeeping use these references so later replacement of the adopted built-ins does not redirect internal operations. Node APIs that support user hooks remain live. This is scoped hardening, not a sandbox: runtime code outside these paths and some string/iterator operations still read mutable properties. Nothing freezes application globals.

| | Fast tier | Compat tier |
| --- | --- | --- |
| Node | 22.15 and above, except 23.0 to 23.4 | 18.19 to 22.14, and 23.0 to 23.4 |
| Preload channel | `--require` | `--import` |
| Hooks | `module.registerHooks`, synchronous, in-thread | `module.register`, in a loader worker |
| Polyfills | Lazy getters | Eager import |

The 23.x exclusion is not a special case, it is the tier definition applied correctly. `module.registerHooks` is a semver-minor that reached the 23.x Current line at 23.5.0 and the 22.x LTS line only later, at 22.15.0, so 23.0 to 23.4 sorts above the 22.x floor while carrying no synchronous hooks API. A version comparison against 22.15 alone therefore claims a capability those releases do not have.

Using `--require` on the fast tier is a correctness mechanism, not an optimization. An `--import` preload forces eager ESM loader initialization, which routes even a CommonJS entry point through the async module job and breaks `executionAsyncId`, sync exception origin, `require.main.id` and `module.parent`. Coverage and composition behavior of the hooks API is measured in [[research/registerhooks-coverage-matrix]].

A process loads one Nub preload. `NODE_OPTIONS` is inherited, so a `node` that resolves to the other tier, through a nested pin for example, finds the outer launch's preload already there. [[crates/nub-core/src/node/spawn.rs#without_ancestor_preloads]] removes it before the launch adds its own. A nested `nub` command removes it before anything else, so each of its launches starts from the user's value. Two preloads can't share a process: the fast tier's lazy `Worker` getter, read while the compat tier's eager polyfill is still loading, ends the process with `ERR_REQUIRE_CYCLE_MODULE`.

The standalone runner also accepts `--import @nubjs/runner`. Its own preload is excluded from foreign-loader detection, while additional loader flags and runtime hook registrations retain the composition guards. Earlier foreign `--require` preloads conservatively disable the CommonJS cache repair because they may register hooks before detection starts. When it is the only loader, imported CommonJS dependencies retain their `require.cache`, `require.extensions` and `require.resolve.paths` APIs.

## TypeScript and resolution

Both ride the same hook pair, and both run in Rust behind a single call across the addon boundary.

The load hook handles type stripping, the non-erasable syntax other strippers refuse (enums, parameter properties, `namespace`, `import =`), JSX, legacy decorators with metadata emission, down-levelling of `using` and the RegExp `v` flag, and the YAML, TOML, JSON5 and JSONC loaders. Output is content-addressed on disk with the source map already inlined, so a cache hit does no work in JavaScript. Stage 3 decorators are not transformed; the runtime raises a diagnostic rather than emitting wrong code.

The resolve hook is additive only. It layers tsconfig path aliases, extensionless probing for TypeScript extensions, and Yarn Plug'n'Play reads on top of Node's own resolver, and returns nothing when it has no additive answer — at which point resolution falls straight through. There is no reimplementation of Node's resolution algorithm anywhere in Nub, which confines the risk to what Nub adds. That is validated by running Node's own resolution test subset twice, once in passthrough and once augmented, and asserting parity: [[research/resolution-conformance]].

A tsconfig that cannot be read in full stops the runs it governs and no others: a file entry's nearest config, or the working directory's when the test runner is given no file. An installed package's entry, a script's shell line, `-e` code and an install start no project file, so they run without what the config would have added, and the addon names it if a project file is loaded under it later. The distinction matters before an install, when `extends` often points into a package that is not there yet. [[crates/nub-cli/src/cli.rs#TsconfigGate]] holds the rule, and the standalone runner applies the same one.

When JavaScript syntax inspection identifies a required transform, the transform reuses the inspected bytes instead of reading the file again. Loader execution order remains unchanged on both tiers.

Background: [[research/tsgo-vs-oxc-for-transpile]], [[research/wasm-vs-napi-for-transpile]], [[research/emit-decorator-metadata]], [[research/tsconfig-paths]], [[research/ts-extension-precedence]].

## Composition

Real toolchains shell out. If augmentation stopped at the first process, TypeScript would work in an entry point and fail in everything it launched.

So Nub writes a private `node` into a temporary directory named with [[crates/nub-core/src/node/spawn.rs#PATH_SHIM_PREFIX]] and puts it first on `PATH` for the subtree it started. A child that spawns `node` lands back in Nub and gets the same treatment. The directory is per-invocation, owner-only, reclaimed on exit, and swept by a background reaper for runs that were killed. The argv contract that shim honors is in [[research/node-flag-hijack-compat]]; the general technique is surveyed in [[research/node-impersonation]].

A preload the user put in `NODE_OPTIONS`, a monitoring agent for example, rides along the same way. Nub folds it into a file of its own, because a consumer that re-parses the variable keeps one `--require` and one `--import` ([[research/preload-ecosystem]]). `NODE_OPTIONS` stays the only carrier: the token that was Nub's preload names a launch file, [[crates/nub-core/src/node/spawn.rs#launch_file_stem]], which loads the preload and then the user's, and which records the options it replaced so the next launch can fold them again. A task runner that passes on `NODE_OPTIONS` and drops the variables it does not know, as Turborepo's strict mode does, therefore keeps both. A child that clears or replaces `NODE_OPTIONS` loses both, as it would under plain Node. The files live in Nub's cache, so a read-only checkout works and `npm ci` cannot delete one a running process still needs.

The persistent shim installed by `nub node shim` is the opposite: it runs the resolved Node unaugmented. Version management is its job. A globally augmenting `node` would load environment files and inject globals into every Node process on the machine.

## Process lifetime

Nub stays alive as the parent of the program it runs, so the two processes have to end like one. Each platform needs its own mechanism for that.

[[crates/nub-core/src/node/spawn.rs#spawn_tracked]] sets it up. It is one call on every platform, so no caller can cover one and forget another.

| | Signals and Ctrl+C | Parent killed outright |
|---|---|---|
| Linux and macOS | Nub passes them on to the child's process group | A watcher process in that group, which ends it when its connection to Nub closes |
| Windows | The console delivers them to both processes, and Nub waits | A job object that ends its processes when Nub's handle closes |

The two Windows columns depend on each other. The job ends the child the moment Nub dies, so Nub must not die of a Ctrl+C the child is still handling. While a child runs, [[crates/nub-core/src/node/windows_child.rs#track]] leaves the event to the child and exits with its status. Nub then starts nothing else, so an interrupted `nub -r run` stops there.

How far the job reaches depends on the child. Node already puts its own children in such a job, so killing it is enough, and a daemon it started `detached` survives as it would under plain Node. A shell takes nothing down with it, so there the job holds everything beneath the shell. On a normal exit Nub releases the job first, and a program the script left in the background keeps running. The Unix watcher stands down then too.

A batch file is the one child Nub does not wait out. After Ctrl+C `cmd` asks whether to terminate the job and holds the terminal, so once the program it ran has gone, Nub ends `cmd` as well.

When Nub has no console, as under `detached` of Node's `spawn`, Windows would open a window with one for the program. Plain Node opens none there, so [[crates/nub-given-files/src/windows.rs#console_flags]] asks for a start without a window.

The same rule holds for the wrappers in front of Nub on Windows. The `nubx.exe` stub holds `nub.exe` in a job of its own, and the npm launcher outlives Ctrl+C without passing it on, because Node's `kill` on Windows ends the target at once.

### The terminal on Linux and macOS

A program gets a process group of its own, so Nub can signal everything it started without touching the rest of a pipeline. The shell only knows Nub's group, so [[crates/nub-core/src/node/unix_child.rs#Job]] makes the two act as one job.

- **Who has the terminal.** When Nub is the whole job, the program gets the terminal as it starts, because git, rsync and wget look for it before they show progress. When something shares Nub's group, such as `less` in `nub x | less`, a parallel `make` or a shell script, the terminal stays with that group until the program reads from it. Ctrl+C then reaches all of them, and Nub passes it on.
- **Ctrl+Z.** When the program stops, Nub takes the terminal back and stops too. `fg` and `bg` resume Nub, which resumes the program.
- **Keys while a program has the terminal.** The kernel sends Ctrl+C to that program's group alone. The watcher in the group tells Nub, and Nub passes the key to its other programs and to its own group. One Ctrl+C or Ctrl+Z therefore reaches every package of a `-r` run while one of them is asking a question, and the shell script that started Nub.

The `node` a script runs is Nub as well, and it has nothing left to do once Node ends. It replaces itself with Node, so the script's shell and its program share a group and the terminal as they do without Nub.

A program that handles Ctrl+C or SIGTERM and exits with 0 has succeeded. Its `post` script and the next package run after it, as with npm and pnpm.

With no program running, between two scripts for instance, a signal acts on Nub itself. One that arrives while Nub is starting a program is passed on as soon as the program runs. [[crates/nub-core/src/node/unix_child.rs#spawn]] keeps that order, and the table at the top of its file checks every step against a key and against `kill -9`.

A script that starts something with `&` ends right away, while Nub still reads the output of what it left running. The script counts as gone from then on, so Ctrl+Z works, and a signal with nothing else running ends the run within a second.

If Ctrl+C killed the program, Nub dies of SIGINT too instead of exiting with 130. A shell ends its loop or script only when the command died of the signal.

### The files a program gets

A program gets the files Nub was started with and none of Nub's own.

macOS opens a pipe first and marks it as not inherited second, so a program that another thread starts in between would keep it.

Whatever reads that pipe would then wait until the program ends, and a daemon that a lifecycle script leaves running may never end. [[crates/nub-given-files/src/lib.rs#only]] marks everything else in the new process, just before it becomes the program. `nub run` and the package manager both start programs through it. Linux and Windows have no such gap.

On every Unix a new process has all of Nub's open files until it runs its program. Linux runs no file that some process has open for writing and says "Text file busy". A script that is just starting can hold a package's file that way after Nub has written and closed it. So [[crates/nub-given-files/src/lib.rs#start]] lets a program start only once the one before it runs. Linux says that a program runs a moment before it closes the files that came with it, so a file that is still busy gets another try, for up to half a second. Scripts, Git, and the probes of Node all start through it.

### An output that several programs share

What Nub prints waits until the reader has room, even when another program has switched the shared output to non-blocking. Node does that to every pipe it gets, and it then holds for all programs that write to the same one.

A write that finds no room fails there instead of waiting. Rust's `println!` panics on that, and text whose errors are ignored is lost. So Nub prints through [[crates/nub-output/src/lib.rs#Waiting]], which asks the system when there is room again and goes on from there. The macros of that crate replace the standard four in every crate that prints. `scripts/output-writes.test.mts` fails if something writes past it.

Giving each script a pipe of its own would cover less. The program that switched the output can also be the one that started Nub, or another one in the same pipeline. It would also change the order in which a script's two outputs arrive.

On Windows a program is handed its stdio and nothing else. Files past that, such as the message channel of Node's `fork`, travel in a table that the C runtime of the parent writes into the start and the one in the program reads. Rust's `Command` leaves the table empty. Nub keeps the one it was started with ([[crates/nub-given-files/src/lib.rs#remember]]), and only when there is one does it start the program with a `CreateProcessW` of its own ([[crates/nub-given-files/src/windows.rs#start]]). Every other start stays Rust's.

`cmd` keeps the table to itself, so a tool that comes as a `.cmd` is then started by the shell script beside it, as `nub run` always does. With `script-shell=cmd` the files are lost, under Nub as under plain Node.

A parent sees that a program closed a pipe once nobody else has it open. Where Nub replaces itself with the program on Unix, it closes its copies on Windows ([[crates/nub-core/src/node/spawn.rs#run_in_place]]).

## Nub from npm on Windows

npm's command files start Node, which starts Nub. The npm launcher spares cmd that step with an `.exe` of the same name, which cmd prefers.

On the first run, [[npm/nub/bin/launch.js#healWindowsBinDir]] puts `nub.exe`, `nubx.exe` and `nubr.exe` beside npm's files. Each is a copy of one small program, which finds the binary in the npm package ([[crates/nub-alias/src/main.rs#nub_candidates]]) and starts it. It is the same for every version of Nub, so it stays right when npm installs another one, also where npm skips install scripts. The release zip has it as `nubx.exe` and `nubr.exe`.

On Windows Server 2022, a start takes 47 ms through Node, 13 ms through the small program, and 10 ms without either (medians of 200).

PowerShell and Git Bash prefer npm's own files, which Nub leaves alone, so they always go through Node.

## Shims follow the installed Nub

The commands that `nub pm shim` and `nub node shim` create are hard links to the binary, and an update puts a new file in its place. So each shim folder records its binary, and a shim that starts checks it.

The record is a file named `.nub-binary` with the binary's path, size and modification time ([[crates/nub-core/src/pm/shim_origin.rs#RECORD]]). If those have changed, the shim links the whole folder again and starts itself anew ([[crates/nub-core/src/pm/shim_origin.rs#renewed]]), so the first command after an update already runs in the new version. For Homebrew the path is the one below `opt`, which leads to the current version.

A folder without a record, or with the record of a Nub elsewhere, is taken over by the next global install: by its install script, or where none runs, as with npm 12 and pnpm, by the first `nub` ([[crates/nub-cli/src/shim_renewal.rs#at_start]]). A project's own Nub never does that. mise keeps each version in a folder of its own and picks one per project, so its shims stay on the version that made them until the command is repeated.

A symlink would need no record, but three things break. npm 12 leaves the binary without its executable bit until the first `nub`, so `pnpm` and `node` would fail after every update. Homebrew and mise remove the folder of an old version. And on Linux a process that was started through a symlink sees only the binary's own path, while the `node` shim has to know that it is one, as it adds nothing to the Node it runs.

## The shell for scripts on Windows

Windows has no POSIX shell, so Nub ships busybox beside its executable. `nub run` and the package manager run scripts in it, unless `script-shell` names another shell.

The x64 package has two builds. `busybox-unicode.exe` keeps every character, but it needs Windows 10 1903 (build 18362) or later. Elsewhere, and where Nub can't read the version, `busybox.exe` runs, which turns a character outside the system's code page into a `?`. The arm64 package has one file, `busybox.exe`, and it is a Unicode build. [[crates/nub-cli/src/cli.rs#resolve_bundled_busybox]] picks the file for both callers.

## Turning it off

Both `--node` and a truthy `NODE_COMPAT` disable runtime augmentation — no hooks, no preload, no injected flags, no path shim. They compose, and they differ in reach.

`NODE_COMPAT` is the user's variable, so every descendant `node` and `nub` inherits it. A compat launch the user did not export — `--node`, `nodeCompat`, a plain `node` through the persistent shim — covers that process and the bare `node` processes beneath it. It travels as a private marker, [[crates/nub-core/src/node/spawn.rs#COMPAT_LAUNCH_ENV]], that only the `node` shim reads. A `nub` command started beneath it is a fresh invocation: it drops the marker and augments.

Two details make the switch trustworthy. Compat mode does not merely skip augmentation; it restores a parent's augmented environment to its pre-Nub state. And version provisioning stays on, because running on stock Node and running on no particular Node are different requests.

## Main-heap memory tuning

Direct Node launches on Linux x64 use a small semi-space floor only in a measured, closed set of Node releases and cgroup budgets. File runs and Node-backed `exec`/`nubx` binaries share this launch path.

The policy in [[crates/nub-core/src/node/gc.rs#eligible]] requires at least 512 MiB after accounting for ancestors and physical memory. The leaf budget must also be within the release-specific range below; a tighter parent alone cannot enable an override of an already-large nursery.

| Node release | Eligible leaf budget, inclusive | Default semi-space in that range |
|---|---|---|
| 22.23.2 | 512 MiB–1 GiB | 1–4 MiB |
| 24.20.0 | 512 MiB | 1 MiB |

Node 24's own nursery reaches 16 MiB immediately above its upper bound. Node 22 above 1 GiB and Node 26 retain their defaults because production-mode SSR regressed with the larger nursery, despite gains in retained-object workloads. Smaller budgets retain Node's defaults because the larger nursery can increase cgroup OOM kills under allocation pressure. Explicit startup options, PnP, environment-owner loaders, compatibility mode, and inherited augmented processes disable it. Watch and compiled launchers do not apply this policy.

The launcher supplies `--max-semi-space-size=16` for main-isolate initialization. Before any application preload or entry code runs, the fast CJS preload resets the process-global flag to zero. V8 has already stored main's limit, while later Worker isolates can still apply their own `resourceLimits`. Keeping the global override would silently replace explicit Worker young-generation limits, even with an empty `execArgv`.

This is a one-shot, release-specific startup operation, not a live GC controller. Adding a release requires auditing V8's flag readers and Node's preload ordering, then running constrained-memory and Worker/fork acceptance tests. The startup helper also rides argv so Workers with a replacement environment still run its argument cleanup. Both injected arguments are hidden from `process.execArgv`; application-created child processes do not inherit them as explicit heap settings. User heap flags remain visible and unchanged.

## Environment files

Four files load in precedence order, with the real process environment always winning:

- `.env.<mode>.local`
- `.env.local`
- `.env.<mode>`
- `.env`

Loading happens in the CLI before the spawn rather than in a preload. Cross-runtime load order, the expansion subset, and the security case for the ordering are in [[research/env-file-loading]].

## HTTP DNS resolution

Every HTTP client in the binary resolves host names through the operating system (`getaddrinfo`), so VPN-scoped and split DNS apply exactly as they do for other programs.

That covers a VPN's interface-scoped resolver and `/etc/resolver/*` on macOS, NRPT and per-adapter servers on Windows, and `nsswitch` and `systemd-resolved` on Linux. An in-process resolver such as Hickory reads only the global nameserver list, and under a macOS TUN VPN that scopes DNS to its interface it fails every lookup.

The registry clients wrap the system resolver in a process-wide cache. `getaddrinfo` keeps no cache of its own and an install opens hundreds of connections to a few origins, so each host is resolved once and reused for the rest of the process, and concurrent lookups of one host share a single query. A failed lookup is not cached.

reqwest's `hickory-dns` Cargo feature must stay out of the dependency graph: through feature unification it switches every reqwest client in the binary to Hickory. `scripts/check-dns-features.sh` fails CI if it reappears.

## How the code is laid out

Three Cargo workspaces, and the splits are structural rather than organizational.

| Workspace | Holds | Why it is separate |
| --- | --- | --- |
| Root | The CLI, Node discovery and spawn, version management, workspace handling | — |
| Native addon | The transpiler and parsers, as a cdylib | The panic strategy is profile-global, and a library loaded into the user's Node must unwind rather than abort |
| Package manager | The install engine, vendored | Its own workspace root |

The JavaScript runtime — preloads, hooks, polyfills, worker shims — is compressed into the binary at build time and inflated once into a per-user cache directory, verified against digests baked into the executable. Extraction publishes by rename, so a concurrent reader sees a complete directory or none. The directory of a version that is no longer used is [[compile-architecture#When unpacked files are removed|removed later]], but not while a process of that version runs.

The full transformer links into the addon only. The CLI binary carries a parser subset and never the transformer.
