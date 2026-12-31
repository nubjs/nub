# `nub compile` — system design

This document describes how a Nub project becomes a target-specific executable. Keep it synchronized with changes to the compile subsystem.

The implementation spans `crates/nub-cli/src/compile/` for the build, `crates/nub-launcher/` for the runtime launcher, and `crates/nub-core/src/compile.rs` for the shared payload format.

## Compile-time transformation and runtime support

A compiled artifact carries neither Nub's transpiler nor its resolver. What normal execution does through Node's extension surfaces, the build does ahead of time — and what is left is a small runtime the launcher still has to install.

Normal Nub execution augments the user's Node through preloads, module hooks, and injected flags. Rolldown instead transpiles TypeScript and JSX, substitutes target values such as `process.platform` and `process.arch`, and resolves the static module graph during the build.

The runtime is still more than a bare script spawn. Official, unpatched Node runs with version-appropriate flags and the bundled entry, and is handed a fixed internal CommonJS bootstrap that captures fixed-root builtin access before user hooks run; the bundle's preamble restores the runtime globals the compiled program needs. A launcher artifact starts that Node and passes the extracted entry; a single-executable artifact is that Node, and reaches its entry through the blob. The bootstrap is a `--require` preload only when the payload needs it to run before the ESM graph — when the sealed graph reaches `child_process`/`cluster` (the fork identity fix-up) or `Worker`/`worker_threads`. Otherwise, on Node 22.3 and later, the bootstrap's path travels in the environment and the preamble publishes the same record itself, which saves the preload's cost on every start. A single-executable artifact never preloads it, because the bootstrap is already the first thing its blob main runs.

"Unpatched" describes the default and the source, not an invariant of the byte stream: the build already strips the binary and re-signs it on macOS, and `--icu` additionally rewrites its ICU data package in place. A Node for Linux that links `libatomic.so.1` also gets [[compiled-executables#Cross-compilation#System libraries on the target|its own folder as a place to look for libraries]]. Node's own code is never altered.

The preamble is injected into the main root and each supported static worker root. It installs feature-detected polyfills, including the supported Web Storage surface for `sessionStorage`. A polyfill the target Node ships natively is stripped from the bundle before it is built; one the target lacks — Temporal, URLPattern, Float16Array — is bundled but installed as a lazy global, so its package evaluates on the first read of the global rather than at every start. That storage is process-local and does not add browser-origin sharing or unsupported Web Storage APIs.

A static worker is a file-backed `new Worker(new URL("./worker.js", import.meta.url))` written through the global `Worker` or a named ESM import from `node:worker_threads` or `worker_threads`, and it becomes a preamble-bearing root. Every other worker runs as Node's own entry, with the preamble preloaded ahead of it as `nub <file>` preloads its runtime. That covers a `data:` or `blob:` URL and a shipped file reached through a URL built elsewhere.

- The compile bootstrap, or the single-executable loader, replaces `worker_threads.Worker` before the ESM graph links, so a static `import { Worker }` and the global `Worker` both reach it.
- Each such worker gets one more `--import` at the front of its `execArgv`: a generated module that installs the bootstrap record and any `--external` hook, then loads a preamble-only chunk. In a single-executable the `--import` is a `data:` URL that reinstalls the payload's module hooks first.
- The preamble-only chunk is a separate bundle rather than a second root, which keeps the program in one entry chunk. A second root split the preamble into a shared chunk, and that cost a program naming `Worker` 2.3 ms of every start. Traced roots are left out, so no worker loads both copies.
- A payload whose app can name `Worker` carries that chunk, so `--smol` extracts it rather than running it inline.

Statically recognized `{ eval: true }` workers are refused, because Node runs no `--import` ahead of eval source. CommonJS `require("node:worker_threads")` worker bindings are refused because the compiler cannot tie them to Node's Worker.

## Two shapes

The default shape embeds a Node; `--smol` does not, and finds one at startup instead. That single choice decides the artifact's size, what its cache has to hold, and how much of the target version is settled at build time.

| Shape | Size | Contains | Node comes from |
| --- | --- | --- | --- |
| default (embed) | ~108 MB | a stripped Node carrying the bundled JS and assets in a single-executable blob | it is the binary |
| `--smol` | ~1.0 MB | launcher + manifest + bundled JS + assets | discovered locally, else provisioned |

Both figures are a hello-world artifact on Node 26 for darwin-arm64. Neither floor is the bundled program: a `--smol` artifact is 851 KB of launcher template before it carries a byte of application code, and an embed artifact is a whole Node before it carries one.

### The container the default shape uses

An embedding artifact is a [Node single-executable application](https://nodejs.org/api/single-executable-applications.html): official Node carrying a serialized preparation blob, with a one-byte fuse flipped so Node's own embedder loader runs the blob's main.

Nothing is extracted and no second process is created. The artifact's `process.execPath` is Node's execPath, because the two are one file.

Nub writes that blob and that container itself rather than calling `node --experimental-sea-config`, which would require a host Node of the target's exact version for every cross-build. The format is Node's, and two of its fields move between releases: the header's `mainFormat` byte arrives in 25.7, and blob `execArgv` landed as three separate backports whose bands leave the whole 23.x line without it.

`execArgv` is what decides the container. Nub's runtime flags reach a compiled artifact through that field, and an artifact that could not carry them would diverge from `nub <file>` on the first program that uses one — so a target Node below the backport bands keeps the launcher, as does any payload that needs real filesystem paths (`--external` packages, a retained computed `import()`, `--include`d files, native addons, a linked source map). A module that opens its own file or directory keeps it too, as `fs.watch(__filename)` or a child started with `{ cwd: __dirname }` does, because neither exists where nothing is unpacked. So does a `--node-options` value that a single executable can't keep. Node reads an env file there without setting the variables, and gives a stored `--import` to each child that runs a script, also in a folder where that file isn't. The start that checks a build would also stop at an option whose file only the program's own folder has, or wait for a debugger. A Node that links `libatomic.so.1` needs the launcher too, as every glibc Linux build since 25.0.0 does: the system's loader would stop it where that library is missing, before any code of the program runs. Only [[compiled-executables#Cross-compilation#System libraries on the target|a program that gives up root's rights]] does without. A program that starts child processes needs no launcher: [[compile-architecture#Forks and workers]] says how a child of it reaches Node. `--smol` is never a single-executable application: one *is* a Node, and the sub-1 MB shape embeds none.

Two consequences follow the shape. An artifact's Node flags are fixed at build time, where the launcher recomputed them per run — `NODE_OPTIONS` still reaches the process, since the blob's `execArgvExtension` is Node's own `env` default, but a `--no-…` in it no longer subtracts a flag Nub injects, because argv beats the environment. Node imports nothing that `--import` names in it either, because it does that only for a main script of its own. The loader does it before the program starts: one file after the other, found from the working directory. And `--icu` no longer changes the size on disk: the trim rewrites ICU's package in place without shortening it, and the compression pass that used to turn that into a smaller artifact is gone. It still pays on the wire, where the zero-filled remainder compresses away.

### Trimming ICU out of the embedded Node

`--icu=en,de,fr` rewrites the embedded Node's ICU data package in place to hold only the named languages. The default keeps every locale, because a dropped one falls back silently rather than failing.

An official Node is built `--with-intl=full-icu`, so one linked-in package covering ~700 locales accounts for 31.6 MiB of the ~102 MiB stripped binary. The rewrite zero-fills what it vacates, and that padding survives zstd at under a kilobyte.

Where the saving lands depends on the shape, because the rewrite frees bytes without shortening the file. A `--smol` build embeds no Node and refuses the option. An artifact that extracts its Node carries it compressed, so it gets smaller: 28.5 MB instead of 32.9 MB on linux-x64 with English alone. A single-executable artifact is the Node, so its size on disk does not move at all — measured on Node 26 for darwin-arm64, a hello-world artifact is 107.8 MB either way — while compressing it for distribution falls from 28.8 MB to 24.2 MB at zstd-19, and from 39.2 MB to 33.0 MB at gzip -9.

Three properties make the rewrite safe to do after linking. ICU reaches the package through a bare pointer and navigates it by its own table of contents, so nothing records the length a smaller package would contradict. The package announces itself with a magic and a `CmnD` format tag that occur exactly once per binary in all three container formats, so locating it needs no symbol table — which matters because `strip` removes the ELF symbol that would otherwise name it. And only locale-shaped resources are dropped, so the charset converters, break iterators, normalization tables and supplemental resources all remain: no API changes behavior, and a dropped language falls back through ICU's normal chain to `root`.

That fallback is silent, which is why the default keeps every locale and why the trim is never inferred. A language the package has no data for is refused, and one that takes its text from another's files keeps those too: `nb` keeps `no`, `iw` keeps `he`. Two consequences follow the artifact. A trimmed payload never dedups against an official Node in Nub's store — the dedup assumes the embedded and provisioned binaries run identically, and a trim falsifies exactly that — and a trimmed macOS Node must be re-signed, so `--icu` requires `codesign` rather than degrading to an unsigned binary. Because a broken ICU package still answers `--version` before aborting at the first format call, a host-target trim is verified by formatting a date and segmenting a string, not by launching.

The `--smol` launcher downloads through curl or wget, verifies the selected archive against `SHASUMS256.txt`, and extracts it through Nub core's capped archive reader. Unix hosts use the published `.tar.xz`; Windows hosts use the published `.zip`. The verified tree is staged and atomically published under the ordinary Node store before discovery can return it.

### Which Nodes a `--smol` artifact accepts

Selection depends on the target form. An exact version reuses only that Node. A range is enforced in full, upper bound included, but only when the version the bundle was gated on is that range's own minimum. Everything else resolves to a floor.

A range qualifies when its lower bound is representable and floor resolution returns it: `>=22 <23`, `^22`, and wildcards such as `24.x`, whose floor is `24.0.0`. A major or minor pin, an alias, and an upper-only range such as `<23` do not, and any discovered Node at or above the floor qualifies for those.

The split is not cosmetic. The bundle is stripped against the resolved gate, so a form whose gate is not the range's minimum must not have its range enforced — the artifact would otherwise accept a Node whose polyfills it already removed. Two cases miss: an upper-only range, whose gate falls back to the newest matching release, and a range whose minimum is published but carries no artifact for the target, where the gate lands above it. [[crates/nub-core/src/version_management/mod.rs#range_minimum_is]] is the single predicate both sides read.

The launcher looks in the version managers' folders, then along `PATH`, then in Nub's own store. On `PATH` it takes the first `node` that runs and qualifies, so one that is too old doesn't hide another behind it.

When no installed Node qualifies, the launcher provisions the newest matching release resolved at compile time — provided that release can run the payload. A bundle carrying a `module.registerHooks` shim needs a Node that has the API, and version order does not imply it: 23.0 through 23.4 sort above a 22.15 floor and satisfy a range built on it, yet predate `registerHooks` on the 23.x line. Where the newest match fails that test the compiler records no preference at all, and the launcher provisions the floor, which the build already gated on the same capability.

## Anatomy of a compiled binary

Both shapes are one host binary with one injected region; which binary and which region differ.

A single-executable artifact is the target's official Node carrying a Node preparation blob. Every other artifact is a target-specific `nub-launcher` carrying a JSON manifest and its payload.

Payload V3 carries the app files, the length each one extracts to, and — for a launcher that embeds a Node — the exact aggregate Node-root `LICENSE` as a compressed notice. The decoder remains compatible with V2 payloads, which record no extracted length, and with V1 payloads, which carry neither that nor the notice. A single-executable artifact carries the same notice as a blob asset instead, reached through the same private `__NUB_COMPILED_LAUNCHER_MODE=licenses` channel.

Injection is format-specific. The blob's segment, section, note and resource names are not Nub's to choose: Node's runtime has them compiled in, and reads itself with them.

- **Mach-O** uses a new section and is ad-hoc-signed by the pure-Rust injector, for both architectures and on every host. The signature supplies neither a Developer ID identity nor notarization. It is also not a fixed cost: the CodeDirectory holds one SHA-256 per 4 KiB page, so it scales with the image at roughly 0.78% of it — 8 KB on a `--smol` artifact and 835 KB on a 108 MB embed one. It takes the place of the signature that an arm64 launcher template or an official Node has. An x86_64 template has none, because Apple's linker signs only for arm64, and gets the load command for it from the injector.
- **ELF** uses a `SUI` note for a payload, a `NODE_SEA_BLOB` note for a blob, and remains unsigned. The last loaded segment grows over the note, and the note segment the linker wrote moves to it with a copy of the notes it had. No program header is added, so their table stays at the front of the file, where every loader finds it and `strip` leaves it. A section covers the notes, because `strip` keeps only what a section covers. A template therefore needs a note segment, which every official Node has and the launchers get from a build ID.
- **PE** uses a resource and remains unsigned. The official Node is signed, so its signature and the certificate table entry that names it are taken out, and a signing tool finds a file that was never signed. Authenticode signing is the distributor's responsibility.

A single-executable artifact also keeps the manifest of the Node it is built from. The injector rebuilds the PE resource directory rather than editing it, so whatever the input carried has to be handed back deliberately — and for a launcher template there is nothing to hand back, since it carries no resource directory at all. For Node there is, and it is load-bearing: Windows reports version 6.2 to any image that declares no `<supportedOS>` GUID, `IsWindows10OrGreater` is the first call in Node's `wmain`, and Node exits 216 when it returns false. Root-table entries are emitted in insertion order and the resource loader binary-searches them, which fixes the order: `RT_ICON` 3, `RT_RCDATA` 10, `RT_GROUP_ICON` 14, `RT_VERSION` 16, `RT_MANIFEST` 24.

Writing the blob into the existing header slack is also what gives darwin-x64 an artifact at all. `node --build-sea` and `postject` inject through LIEF, which grows `__TEXT` by a page and shifts every later segment including the three `__thread_*` sections; dyld computes its thread-local span across those in load-command order, so the shifted binary fails a sanity check and dies at exec before any code runs. Nub's writer fits a one-section `LC_SEGMENT_64`, 152 bytes, into the slack that is already there and moves only `__LINKEDIT`. How much slack Intel Node has differs from release to release: 2,288 bytes in 24.12.0, 112 in 24.24.0, 80 in 26.0.0 and 288 in 26.15.1. More load commands than fit would overwrite the first functions of Node, so the compiler asks the Node it is about to embed, and where there is too little slack the program unpacks its Node instead.

The `compile/inject.rs::verify_template` function validates the template's format and architecture: Mach-O cputype, ELF `e_machine`, or PE COFF Machine. A checksum alone only proves that the downloaded bytes match their publisher; it does not prove that the asset matches the requested target.

## Build pipeline

Five stages, in order. The ordering is load-bearing at two points: the target is resolved before bundling, and a launcher, when one is needed, is acquired before injection.

The target decides which polyfills are stripped. A foreign target has no host launcher to fall back to.

1. **Resolve the target.** The `--target` flag selects the Node version; otherwise the compiler uses the project's pin chain and refuses when it finds no pin. The `--platform` flag selects the target triple. Repeated, it builds one executable for each: the names, the Node version of every platform, the included files and the output paths are checked before the first build, and the rest of the pipeline then runs once per platform, in order, up to the first failure. Each platform gets its own bundle, because `process.platform`, `process.arch` and the native packages are settled while bundling. The triple goes into the name of every file such a build writes, the `--metafile` report and detached source maps included. `--icon`, `--metadata` and `--hide-console` apply to the Windows executables among them.
2. **Bundle.** Rolldown runs in-process as a Rust library. The plugins and their ordering are defined in `compile/bundle.rs`.
3. **Collect assets.** Include globs, loader-claimed files, literal `new URL(..., import.meta.url)` references, worker roots, and native addons feed one `Assets` collector. The payload stores identical physical bytes once while retaining each logical name.
4. **Acquire the launcher, when the artifact needs one.** Normal lookup checks beside the running `nub`, then the local cache, then the immutable release for this exact Nub version. Downloaded launchers and their `.sha256` sidecars are verified before the launcher is cached. A foreign target has no host-template fallback; an offline build needs the exact target launcher already cached, and an unpublished version cannot fetch a release asset that does not exist. A build that could produce a single-executable artifact skips the lookup entirely and repeats it only if the payload turns out to need real paths, because the alternative is fetching a template nothing opens — and failing an otherwise valid build on a platform for which this release published no launcher.
5. **Inject and stage.** The compiler injects the payload or the blob into a staged copy, verifies what the host can verify, then replaces the requested output. A foreign artifact cannot be executed on the build host, so cross-target verification is structural rather than an execution probe: for a single-executable artifact that means reading the written file back, confirming the fuse byte is set, that a blob carrying Node's magic sits where that platform's Node will look for it, and on Windows that the application manifest survived the rewrite.

## Runtime path

A single-executable artifact has almost no path to describe: Node starts and reads its own blob.

Node compiles the blob's main as an ordinary CommonJS wrapper — `exports`, `require`, `module`, `__filename` and `__dirname` arrive as parameters rather than globals, so the eval-global cleanup and the IIFE the inline shape needs have no counterpart here. That main is the compile bootstrap followed by a loader, which registers `module.registerHooks` to serve each chunk from the blob at a `file:` URL under a fixed virtual root, turns on Node's on-disk compile cache, and imports the entry.

The chunks travel verbatim: at a real URL each one keeps its own `import.meta.url` and its own relative specifiers, so there is no specifier substitution pass and no re-encoding. Serving `sea.getRawAsset` through hooks avoids a copy as well: the source is handed to Node as the ArrayBuffer the blob is already mapped at.

A `--smol` program that runs from memory (the inline shape) has its loader as Node's `-e` script, and that loader does the same with chunks it reads from the end of the executable. Node before 22.15, and 23.0 to 23.4, has no `module.registerHooks`. There each chunk becomes a `data:` URL: the source is encoded, parsed as a URL and decoded again, no cache covers any of it, and the start of a small program takes 13 to 24 ms longer.

Node watches the evaluation of its own main module, and an entry that a loader imports isn't one. So where the program runs from memory, here and in the inline shape, the bootstrap watches it. An entry that throws is an uncaught exception, and one whose top-level await never settles ends the process with 13. The program's `exit` listeners get that 13 as well. Node has begun to call them with 0 by the time the bootstrap can tell, so it calls the rest itself and ends the process there.

The remaining steps describe a launcher artifact. The cache is chosen before anything is extracted, because whether the artifact needs an executable mount depends on whether that cache will have to supply Node.

1. The launcher decodes its payload. No argument spelling is reserved at any argument count; the embedded Node notice is reached only through the private `__NUB_COMPILED_LAUNCHER_MODE=licenses` channel with no application arguments (release CI's gate), which prints it before cache resolution or Node startup.
2. A `--smol` launcher first proves whether a usable external Node exists. This determines whether the selected cache will hold app data only or must supply Node.
3. `cache::resolve()` selects one cache root and threads it through the run. Normal candidates are the XDG cache, the home cache, and a per-user temporary directory. A cold cache must be writable; it must permit execution only when it will supply Node. On Linux it must also have room for what is left to unpack. A proven external `--smol` Node makes a `noexec` app cache valid. Where no candidate can hold an embedded Node, [[compile-architecture#Runtime path#Where no folder can hold Node|Node may start from memory]].
4. `acquire_node` extracts or provisions Node when no external `--smol` Node was found. `ensure_app` extracts the bundled entry and assets. The staged app tree is validated against the payload's names, recorded lengths and executable bits before atomic publication. Starts that need the same files at the same time take turns, so one unpacks and the others use what it unpacked. A warm run checks the private app directory and its parent, the completion marker, and each file as [[compile-architecture#Runtime path#What a warm start checks]] describes. The embedded Node has to be executable and have its recorded length.
5. `compute_inject_flags` selects flags for the Node version. The launcher prepends the absolute compile bootstrap as a `--require` preload, or hands over its path in the environment for a payload whose preamble bootstraps itself, appends the extracted entry and application arguments, and inherits `NODE_OPTIONS` unchanged. A payload with packages that ship as files always gets the preload: Node loads those packages before the preamble, and the bootstrap is then what takes away the `localStorage` getter that throws on Node 22.4 to 24. A payload that runs from memory has no file to preload, so Node gets the bootstrap and loader as `-e`, without their comments: on Windows a whole command line, the program's own arguments included, has 32,767 characters. A payload whose module graph is sealed — no `--external` packages, no retained computed `import()`, and no verbatim payload file — additionally skips the V8 syntax flags, both the argv-only rows and the runtime rows the preload turns on inside the process: those enable in-progress syntax in files Node parses at runtime, which a sealed bundle does not have, and a V8 flag that is non-default at startup makes Node reject its embedded builtin code cache for every internal module compiled afterwards.
6. On Unix the launcher replaces its own process image with Node via `exec`, so the artifact and Node are one process: the terminal delivers signals directly, the exit status is Node's own, and no per-run child process is created or torn down. Capabilities that `setcap` gave the artifact end there, because they belong to a file and Node is another one. The launcher says so on Linux. It doesn't hand them on, since every program that this one starts would then have them too. A single-executable artifact keeps them. Windows has no `exec`, so the launcher there starts Node as a child in its own process group, forwards signals and the exit status, and hands an interactive terminal to it.

Cache selection validates the properties it relies on before using extracted files, including ownership or access control. It checks for an executable mount where supported only when Node will run from that cache. This protects the launcher's cache handoff from other principals; it is not a sandbox, and code running as the same user can modify user-owned files.

### Unpacking Node

Node is about 120 MB, so its unpacking decides how long a first start takes. The payload holds it as parts of 8 MiB, each a zstd frame of its own, and [[crates/nub-launcher/src/main.rs#unpack_frames]] unpacks up to four at a time.

One thread needs about 200 ms for all of Node, two on two CPUs 105, and four 60. More threads gain nothing, because the parts are written to the file one after the other: Windows fills the space before a part that comes too early with zeros, and Linux lets one thread at a time write to a file. Each thread holds one part in memory. Smaller parts would need less of it and compress worse, and at this size the executable is 1 MB larger than with Node in one piece.

The manifest records the length of each frame, so that the launcher doesn't have to read through the payload to find them.

### Where no folder can hold Node

The files of a container can be read-only, and its `/tmp` can be read-only too, mounted `noexec`, or too small. On Linux [[crates/nub-launcher/src/in_memory.rs#unpack]] then writes Node to a file in memory and starts it from there.

The program's own files still need a folder, but only one that holds data, and `/dev/shm` will do.

This is the last resort. Every start unpacks Node again, and the copy takes up memory until the program and all its forks have ended. The launcher doesn't try it for a program that has native addons or files that run, because those need a folder that allows it. It also doesn't where the system has no `libatomic.so.1` and Node needs it, because a file in memory has no folder to put [[compiled-executables#Cross-compilation#System libraries on the target|the library]] in, or where a container's memory limit is less than twice the size of Node: once for the copy, and once for what the program does.

The program then ends with a message that names each folder and why it won't do, why memory won't, and the ways out. The first one is to run the program once while the image is built. That unpacks everything into the image, and a start from it writes nothing. `XDG_CACHE_HOME` has to name the folder at each start. A child that the program starts from its own file with an `env` that leaves it out unpacks again.

`process.execPath` is `/proc/<pid>/exe` there, because the path that the system gives such a file names nothing. The file is closed when Node starts, so no program that this one starts inherits it.

### What a warm start checks

A cache directory loses files one by one when a tool cleans up old ones, and the program must not run from what is left. [[crates/nub-launcher/src/main.rs#app_cache_is_ready]] looks at every unpacked file on each start, and one that doesn't fit is unpacked again.

- **Code**, meaning `.js`, `.cjs`, `.mjs`, `.node`, `.wasm` and anything executable, must have the length recorded in the payload.
- **Any other file** only has to be there, because a program may write to a data file it ships, such as a database, or empty it.

The check reads no file, so a change that keeps the length goes unnoticed.

[[crates/nub-launcher/src/main.rs#restore_app_files]] writes only the files that don't fit, each under a temporary name first. Everything else in the directory stays, because what the program saved there has no other copy. A restored file fits the ones around it, since the directory's name is a hash of the payload. The whole directory is replaced only where it can't be trusted or was never complete: without its marker, with a mode that lets others write to it, or with a link in the place of a directory.

Windows doesn't let go of a `.node` or `.exe` file while a program has it loaded. If such a file is damaged and another copy of the program runs from it, the start ends with an error that asks to close that copy.

### Files that never reached the disk

A first start doesn't wait for the disk, and a power cut soon after it can leave files empty or full of zeros. The launcher finds out at the first start after the computer was restarted.

The system writes new files out by itself within a minute. Asking for it and waiting takes several times as long as unpacking, and much longer when many programs start at once. So [[crates/nub-launcher/src/on_disk.rs]] puts a note next to an unpacked directory that names the current boot of the computer.

- **In the same boot** the files are whole, whether they are still in memory or already on the disk.
- **In another boot** one start reads every file and compares it with the payload. Files that differ are unpacked again as above, and then the note goes, so that no later start reads them. A data file that was changed after the unpacking is the program's own and isn't compared.
- **In a copy**, such as a layer of a container image, the note is another file than the one it describes. Making the copy read all the files, so they count as whole.

Three cases wait for the disk before the program starts:

- **Without a name for the boot**, as in a container that has no `/proc`, there is nothing to note.
- **With a memory limit below 256 MiB**, what was written could fill the memory before it is on the disk, and Linux would end the program. Each part of Node is then written out before the next one.
- **A restored file** can't be covered by a note, whose new date would also cover what the program wrote before. The same goes for a Node that is put into Nub's own store, where others start from it that know nothing of the note.

The boot is named by `/proc/sys/kernel/random/boot_id` on Linux, by `kern.bootsessionuuid` on macOS, and on Windows by the time at which the computer started. The note is next to the directory because launchers of earlier versions refuse a Node with another file beside it.

## Build-time code cache

Large, native-target extracted artifacts on Node 24 and later carry eagerly compiled ESM bytecode. Node still loads the original source and validates every cache entry before using it.

The [[crates/nub-cli/src/compile/code_cache.rs#attach|cache builder]] runs the target Node in a separate process. It compiles modules without linking or evaluating them, restores normal V8 flags before serializing, and packages the caches as one compressed asset. A file that does not parse, such as a test fixture in a package shipped as installed, goes without one. The same modules give the same pack in every build. V8 runs with `--predictable`, and a module's name is handed over as one flat string: V8 caches a joined one in a form that depends on when it last collected garbage. The bootstrap installs them atomically into Node's ordinary cache before the ESM graph loads; later starts check a completion marker.

The cache requires the same Node version, architecture, and V8 flags. Disabled, portable, or read-only caches, an unwritable cache directory, and missing or incompatible data skip packaged-cache installation. Node retains its normal source-loading fallback. SEA, inline, `--smol`, and cross-target artifacts do not use this optimization.

The pack remains compressed in the extracted tree and is decompressed only when seeding a new cache. Builds include it when the ESM sources it covers total at least 256 KiB. Bytecode increases the executable and cache sizes in exchange for avoiding repeated compilation; application code is never evaluated during the build.

The body of a large entry is left out of it. The pack holds every function of a module, also those that no start calls, and Node reads all of a module's cache each time. The [[compile-architecture#Code cache written after a start|cache that the first start writes]] holds what ran. TypeScript is one entry of 8 MB: later starts of a program that uses it take 97 ms with the written cache and 149 with a packed one. The first start takes 353 ms and 273, and the executable is 4 MB smaller. A program of many chunks keeps the pack for them, because the written cache covers the entry alone.

## Code cache written after a start

A program compiles its code on its first start and keeps the result for the later ones, in Node's own compile cache. It writes 100 ms after the start, or when it ends if that is sooner.

Node alone writes only at the end of a program, and a server that is stopped by a signal has no such end. So the preamble asks Node to write early, once. The 100 ms begin when the program has nothing left to do at once, which is after a server has started to listen. What a program compiles later is written when it ends.

For a large entry that isn't enough. Node takes a module's code cache right after compiling it, before the module has run, so the cache holds what V8 compiled while parsing. Each function that a start calls is compiled again on every start. V8 can give the cache of a `vm.Script` at any time, so [[crates/nub-cli/src/compile/entry_script.rs#split|the build moves the entry's body into one]]:

- The module keeps the chunk's name, its static imports, its exports and its `import.meta`. It passes them to the script, which is one function around the chunk's own text. Lines keep their numbers, and a stack frame names the same URL.
- An imported binding is read from the module's namespace object at each use, so it stays live and a called function gets no `this`.
- An `import()` in the script goes through the module, so relative specifiers resolve against the entry and reach the single-executable hooks.

A program that runs from memory, as a single executable or with `--smol`, keeps this under `$XDG_CACHE_HOME/nub`, else `~/.cache/nub`. Started without a home, as some services are, it keeps nothing, where Node by itself would use a folder under the temporary directory.

The build never runs the program, so a cross-compiled artifact gains the same as a native one. The script's cache is one more file in Node's directory, whose name carries the Node version, the V8 flags, the architecture and the user. It ends in a checksum, because V8 trusts the bytes it is given and a power loss can leave a file without its content; one that fails the check is ignored and written again. Turning Node's compile cache off, or running under `NODE_V8_COVERAGE`, turns this off too.

A chunk ships as the plain module when the script cannot mean the same thing: it reassigns an export, re-exports another module, calls `eval` directly, reads `arguments` outside a function, or is imported back by a chunk it statically imports. So do entries under 256 KiB, builds with source maps, `--smol` artifacts that carry no files, and targets below Node 22.3.

## Process identity

The outer artifact remains the application's executable identity even though the process that ends up running is Node.

For a launcher artifact that process is the launcher's own after `exec` on Unix, a child on Windows. For a single-executable artifact there is no distinction to draw.

| Value | Launcher artifact | Single-executable artifact |
| --- | --- | --- |
| `process.execPath` | outer compiled executable | the artifact, natively |
| `process.argv[0]` | outer compiled executable | the artifact, natively |
| `process.argv[1]` | extracted bundled entry | the artifact |
| `process.argv0` | the artifact as invoked | the artifact as invoked |
| initial `process.title` | the artifact as invoked | the artifact as invoked |
| `process.execArgv` | actual underlying Node CLI flags | the blob's `execArgv` |

A module that asks whether it is the program compares its own location with `process.argv[1]`, and bundling would answer wrongly in both containers: a chunk of a single-executable artifact is at a virtual path, and an extracted entry's chunk holds other modules too. So where a module can make that comparison, the entry reports the program's path as its `import.meta.url`, `import.meta.filename` or `__filename`, and another module in the program's own chunk reports a file of its own name beside it. An `import.meta.url` that a file is resolved against, `import.meta.dirname` and `__dirname` keep the chunk's place. `require.main === module` and `import.meta.main` are answered at build time. A CommonJS entry is also `process.mainModule`, with the `id`, `filename` and `parent` Node gives it, for a program or a dependency that reads `require.main`, unless the file declares one of the names this takes (`module`, `process`, `require` or `__filename`) at its own top level. A CommonJS file that reads `module.parent` gets the program's module when a `require` names it, and `undefined` when an ES module imports it, so `if (!module.parent)` runs a file as a program where Node does. [[crates/nub-cli/src/compile/module_parent.rs#ModuleParent|The answer]] goes into the finished chunk, because which modules load a file is known only once all of them are read. `module.filename`, `module.path` and `module.require` are [[crates/nub-cli/src/compile/module_place.rs#ModulePlace|written as]] `__filename`, `__dirname` and `require`, so what is known about the one spelling holds for the other. Only a call for something the build can't resolve stays a `module.require`. It fails when the program gets to it, where a plain `require` would stop the build. A file that gives its `module` to a function has a `module.require` for it to call. A file that declares `module` or `exports` itself, for the case that nothing gave it one, [[crates/nub-cli/src/compile/wrapper_names.rs#WrapperNames|keeps the ones it was given]], as it does under Node, where the two are parameters and a `var` of the same name declares nothing.

In a launcher artifact the compile preamble rewrites `process.execPath` and `process.argv[0]`. No script can set `process.argv0`, so the launcher starts Node by the name it was itself started by, which `ps` shows too. A program installed under several names tells them apart by it. Two cases keep another name: Windows, where a process can't be given one and both values are the path of `node.exe`, and a version manager's shim that a `--smol` artifact found on `PATH`. The shim reads its name to know which tool to run, so it gets `node`. A single-executable artifact needs no rewrite of those: Node's native values already name the artifact, because it is the Node. Node leaves `process.argv[1]` as the command was typed, so the loader makes it the artifact's path.

Code written for Node starts `process.execPath` to run Node. Rollup asks it for a report with `-p` on Windows, and `update-notifier` starts its check script in the background a day after the first run. The program in Node's place would repeat the call in its own copy, and that one in the next, without end. `child_process.spawn`, `spawnSync`, `execFile` and `execFileSync` therefore read the arguments when a program names its own executable, with `process.execPath` or `process.argv0`:

| Arguments | What starts |
| --- | --- |
| `-e` or `-p` with source that calls something or reads `process.`, or `--v8-options` | the underlying Node |
| a JavaScript or TypeScript file, by its ending | the underlying Node |
| a path to a file with a Node shebang, or to `name` where `name.js` is there | the underlying Node |
| `--check` or `--test`, then such a file | the underlying Node |
| `-c`, then such a file that is there | the underlying Node |
| the program's own path, then any arguments | the program, with those arguments |
| anything else | the program, with every argument |

Node's own options may come first in all but the last, with their values. A path is absolute or starts with `./` or `../`, and `options.cwd` is where a relative one begins. A bare `-p 3000`, a word like `build` and an option Node does not have stay the program's, because a program may take them itself, and a file with that name changes nothing. `--input-type` makes any source after `-e` Node's.

Such a call gets the program's path in place of `process.argv0`, which is the name as it was typed and finds nothing from another folder. That name can be `node`, so a call whose arguments are the program's own is left as it is.

The path of a script alone means Node, also when the program was given that path as an argument, and a program starts itself with its own path first, as it does under Node. That is `process.argv[1]`, or what its file gives as its own location.

With `shell: true` the arguments still come as a list and are read in the same way, and the paths put in are quoted if they need it. A command line in one string, as `exec` takes it, is not read. A limit on how often a program can start itself was not used: it would refuse a daemon that restarts itself, after months, on a start like any other.

Node doesn't print some deprecations where a file under `node_modules` causes them: `Buffer()`, `url.parse()` and the `punycode` module. A bundle has no such place for its packages, so the program gets `--disable-warning` for each code that the text of a package in it may cause. The flag would also hide what the program's own files cause, so there is none for a code that the text of one of those may cause. [[crates/nub-cli/src/compile/deprecations.rs#KNOWN]] lists the codes, and from which Node on each is printed for a program only.

A program that unpacks an ES module as a `.js` or `.ts` file, such as a worker for a pool, starts with `--disable-warning=MODULE_TYPELESS_PACKAGE_JSON`. Node finds out what such a file is when no `package.json` says so, and then prints that one should have `"type": "module"`. The `package.json` of the program has no `"type"` so that a CommonJS file beside it runs too, and nobody can change it in the cache.

The `process.execArgv` array truthfully exposes the flags passed to the underlying Node, including the version-dependent flags and, when it is preloaded, the private bootstrap. It is runtime plumbing rather than a stable API. Combining the outer `process.execPath` with those underlying Node flags alone is not a plain-Node re-execution recipe.

## Forks and workers

A child process of a compiled program is Node, although `process.execPath` names the program. `fork` is replaced for that, and so are the functions that start an executable by its path. How the child gets its Node depends on the container.

**A launcher artifact** has the underlying Node as a file. A fork uses it when `options.execPath` is omitted, falsy or the program's own path. Any other `execPath` remains authoritative.

**A `--smol` program that runs from memory** has that file too, but no entry to give it. When a program starts its own file, as `cluster` does, the child gets the `-e` script this process was started with.

**A single executable** is its own Node, and Node gives it no way to run anything else: it drops the script from the command line and reads no flags there. So the program starts its own file again, with a note in the environment that says what the child is. The child's loader takes the note out before anything else runs. Then it runs the script, evaluates the source, or starts the program. Node's flags travel in `NODE_OPTIONS`, and V8's, which `NODE_OPTIONS` refuses, are set by the loader. `process.argv`, `process.execArgv` and `NODE_OPTIONS` read as they do under Node.

A script that runs this way can start `process.execPath` through a shell, which carries no note. That child finds only a mark it inherited, and reads its arguments by the rule for [[compile-architecture#Process identity]]. It does so if the command is the program's path. A command by the program's name is the program.

In a single executable the functions are replaced when the program first asks for `child_process` or `cluster`, because loading them costs almost two milliseconds. Two things stay different there. An option that Node takes only on its command line has no effect in a child, except for two that would otherwise run the script: with `--check`, the loader compiles the file and ends the process, and with `--test` the child says that it can't and exits with code 1. A preload from `NODE_OPTIONS` that loads `cluster` before the program does leaves it with Node's own `fork`.

A module gives the chunk that holds it as its location, or the place its source has among the files that ship. The first can't always be started, since a script's chunk needs what its wrapper installs, and nothing is at the second. So the build [[crates/nub-cli/src/compile/bundle.rs#own_files|lists]] what each of the program's scripts can call its own file, with the file that starts it, and `spawn`, `fork`, `cluster` and `Worker` start that one. Only the names on the list count, and only as absolute paths, because a word may be the program's own argument. To take any path in the program's folder for the program would start it without end, where a file is missing.

In a launcher artifact each fork prepends the canonical private bootstrap exactly once. Missing or falsy `execArgv` otherwise inherits the parent's actual Node flags; an explicit `execArgv` array retains its authored relative order after the bootstrap. The requested module must still exist at a runtime path because bundling does not preserve its source-tree path.

For native `node:worker_threads.Worker`, an explicit `execArgv` retains Node's replacement semantics. A compiled static worker uses a generated wrapper that installs the bootstrap independently, so replacing native worker flags does not remove compiled initialization. The global `Worker` compatibility API merges explicit flags after inherited flags and normalizes the bootstrap to one leading copy.

A worker payload runs in a single-executable application too, and it needs one thing the main thread does not. Module hooks are registered per thread, so a worker started on a payload URL cannot load it: the hooks that serve that URL never ran in the new realm. The single-executable loader therefore replaces `Worker` itself. A target naming a payload file starts on a generated bootstrap that registers the same hooks, imports what `--import` names for that worker, and then imports the file; every other target is passed through unchanged, so a worker whose entry really is a file on disk still reaches that file. The replacement is built only for a payload that carries a worker, because reading `node:worker_threads` to build it loads that builtin on every start. Both spellings reach it: `node:worker_threads` hands over the URL the chunk built, while the global `Worker` converts that URL to a path before it delegates. The blob carries the bootstrap as an asset as well as as its main, since the wrapper the worker runs has to install it in a realm that inherits nothing from the first.

## Why extraction uses real files

A native addon loads through the platform dynamic loader, which reads a path, so any payload carrying one extracts — and keeps the launcher rather than becoming a single-executable application.

Extracted addons use mode `644`; `dlopen` needs read access, not the executable bit.

A launcher that embeds a Node stores it under `compile-node/<version>-<hash>`, keyed by content. Matching compiled binaries can share that extraction, and such an artifact can adopt a matching Node from Nub's ordinary store. The app files use their own payload-keyed extraction with a completion marker.

The extracted app mirrors the source tree, rooted at the deepest directory holding the entry and every file that ships with it. A bundled module under that root that reads `__dirname`, `import.meta.dirname` or `import.meta.url` gets the place it had in the source, whenever the payload carries a file beside the chunks: an `--include`, a file the program names, an imported asset, or an unbundled package. A directory that holds only code is named in the manifest and created empty, because a path like `__dirname + "/../data"` resolves only through a directory that exists. A payload with no such file gives every module the entry's directory instead, which lets it run without being extracted. A dependency bundled into the entry's own chunk always gets the entry's directory.

An extracted app has a `package.json` at its root with the program's `name`, `version` and `description`, for a package that climbs from the program's folder to find it. The other fields can name private packages and paths, and whoever runs the program can read the file. An `--include`d `package.json` takes its place, and so does one that the program names by a path from its own folder. A program that unpacks nothing has no such file, so one with a bundled package that looks for it unpacks: the package searches for `package.json` by its name, or puts it onto a path that doesn't start from its own folder. A module that speaks of `node_modules` too, as TypeScript does, mostly reads the `package.json` of other packages. For such a package the program stays as it is, and the build prints a note.

A single-executable artifact extracts nothing, and still writes Node's compile cache — exactly as `node app.js` does.

## Files a program names by path

A file or folder that the program's own code names by a path from its folder ships without a flag, and the build lists what it took with the sizes.

```js
readFile(join(import.meta.dirname, "words.txt"));               // the file
serve(join(import.meta.dirname, "..", "public"));               // the folder
readFile(join(import.meta.dirname, "pages", `${name}.html`));   // pages/*.html
```

[[crates/nub-cli/src/compile/own_uses.rs#uses]] follows the module's location through its variables to the call that uses the path, and [[crates/nub-cli/src/compile/own_links.rs#Links]] follows it from one of the program's modules to another: through a named export that is imported by a relative path, and through a global variable that holds where the module that sets it is, which is how Nitro finds the public files beside a server's entry. A program that would run from memory is extracted when it ships files this way, since the files have to be on disk.

A module that is named this way by a `require` comes from the bundle, and its file ships only for what lists, checks or resolves it: see [[compile-architecture#Build-time and runtime resolution]].

The bundle embeds a file named by `new URL("./x", import.meta.url)` as a copy beside the chunks, and points the URL there. A script that imports something or asks where it is would find nothing from there, so [[crates/nub-cli/src/compile/own_shipment.rs#keeps_its_place]] leaves the URL as it is and the script ships like one that is named by a path. `new Worker(new URL(…))` is neither: it's bundled.

Nobody asked for these files, so [[crates/nub-cli/src/compile/own_shipment.rs#Rules]] holds back what may not belong in a program. Each case prints a note with the `--include` that ships it:

- A folder with a file in it that can hold a secret stays out whole, because the next file in it can hold one under an ordinary name. A secret in a file with an ordinary name isn't recognized, which is what the printed list is for. A `.pem` goes by its content, since the list of the CAs a client trusts is one too: it is a secret unless it is PEM text with only certificates and public keys. This rule, and no other of these, also holds for a file named by `new URL("./x", import.meta.url)`.
- A database, a log or a dotfile is this machine's own data. A folder ships without them.
- A path outside the project, directly or through a link. The project is the folder of the outermost `package.json` in the repository.
- A folder of more than 1000 files or 20 MB is a dataset or a build output that the program happens to point at.
- A path the program also writes to. The first start would otherwise bring back what a run changed.
- A file beside the entry or in the project's root folder that the program can do without, because each read of it is in a `try` with a `catch`, has a `.catch()`, or is behind a check that it is there. A handler that looks at the error's code counts by what it does when the file is missing. That is mostly a user's settings. When the code doesn't show that the program can do without it, it ships, and so does `package.json`.

`--include` and `--exclude` decide before any of these. A path that could lead to any file in a folder the program itself is in ships nothing: the build prints one note with the first place that has one, unless the command has an `--include`. A dependency that reads its own files ships unbundled, with the files: see [[design/compiled-executables]].

A script that the program starts by such a path is bundled when it isn't plain JavaScript, imports a file or a package, under a condition or not, or starts another script that is bundled. [[crates/nub-cli/src/compile/own_programs.rs#programs]] finds it in `new Worker` from `node:worker_threads`, `fork`, `cluster.setupPrimary({ exec })`, and any call with `process.execPath` and an array, whose first word that isn't an option of Node's is the script. It leaves these as they are:

- A script that asks whether it is the program, because only its own file answers that right.
- A script that imports nothing by name, or that would make the build fail over an `import()` of a computed name. It keeps what a bundle would take away: its own file to read or to start again, sloppy mode, and that `import()`.
- A script that `--include` ships with every file and package it imports. The flag promises the file as it is on disk. TypeScript is bundled all the same unless a bundle would fail, because Node only strips types.
- A plain JavaScript script that would fail in a bundle, and imports only files. It asks where a file beside it is, with `require.resolve("./x")` or `import.meta.resolve("./x")`, it starts its own file again, or it gives a value to a name that nothing declares, as sloppy mode allows.

None of them stays a file when Node can't load it, or a file it imports by a relative name, as it is. [[crates/nub-cli/src/compile/as_written.rs#runs]] looks for what only a build makes a module of: a YAML, TOML or text file, JSON that an `import` gives no `type`, JSX, and TypeScript that has to be compiled and not only stripped, like an `enum`. A `.wasm` file is a module in Node too, of what it exports, and in a bundle it's the path of a file, so it only counts for a script that takes its default export. Such a script is bundled, where a file that it asks the place of isn't beside it.

A script that ships as written is read like a module of the bundle. The files it names by a path, the files it imports and the scripts it starts ship with it, and theirs too. A package it imports doesn't, and the build names the `--unbundled` that ships it.

Another call that gets the path of a script can run it too: a pool of workers, a class of the program's own, or `spawn("node", …)`. What it expects of the file isn't known, so the script ships as written, with what it needs. The build says so when Node can't load it like that. Only a call that reads a file, like `readFile`, gets the file alone.

## When unpacked files are removed

Content-keyed directories pile up: every rebuild unpacks under a new key. An unpacked directory is removed once no program has started from it for 30 days and no running program holds it.

[[crates/nub-core/src/unpacked.rs#clean_compiled]] applies the rule each time a launcher artifact starts and each time `nub compile` runs. The Node that [[compiled-executables#Startup#Build time|a build keeps for the next one]] and the extracted runtime of each Nub version follow the same rule, the latter when another version starts.

The last start is the directory's own modification time, renewed at most once a day. The hold is a shared lock on the directory itself, which the system drops when the process ends, however it ends. Neither is enough alone: the date would remove the files of a server that has been up for over 30 days, and the lock would remove those of a program that isn't running right now.

- **At a start** the launcher takes the lock first and checks the files after, so a removal that was already under way is noticed and the files are unpacked again. On Unix the lock's file descriptor stays open in the Node the launcher turns into. Node marks inherited descriptors close-on-exec, so the program's own children don't get it.
- **What is held** is the extracted app and the extracted Node. `child_process.fork()` starts that Node directly, long after the launcher has gone. The hold ends with the program itself. What outlives it on Linux or macOS, like a daemon that a script started or a detached child, holds nothing and has only the date.
- **A removal** needs the exclusive lock, renames the directory in one step, and deletes it under its new name. A directory whose lock can't be taken for any reason, including a file system without locks, stays. The same failure at a start is ignored.
- **What an interrupted start left behind** goes as well. The launcher holds the directory it unpacks into, so one that nobody holds belongs to a start that was stopped. It is removed when it is ten minutes old, and after a day on a file system without locks.
- **On Windows** a directory can't be locked. The start keeps a handle open instead, and a removal opens the directory exclusively and renames it through that handle. It also skips a directory with a running executable or loaded library in it: Windows allows the rename and then stops deleting part-way.
- **Node's compile cache** has its own date and no lock, because Node starts without it too. A single-executable artifact has only this directory and doesn't renew its date.

A lock is visible on one machine only. When several machines, or a virtual machine and its host, share a cache directory, the date alone protects a program from the others.

## Build-time and runtime resolution

Build time settles TypeScript and JSX transformation, definitions, platform and architecture branches, tree-shaking, chunk layout, asset names, and static worker roots.

An `--alias` target that starts with `./` or `../` is resolved against the directory the command runs in, the anchor `--include` uses, so one alias names one file whichever module imports it. A package target resolves from the importing module, and an absolute target is used as written. A key matches itself and its subpaths, or any specifier that fits its `*`; a key that ends in `/` matches only that exact spelling.

Chunk layout is Rolldown's own: a payload with no static worker and no dynamic import is one chunk, and every extra file costs a start. CommonJS and authored ESM therefore share a chunk, and the chunk's scope declares no `require`: each CommonJS module's wrapper binds the chunk's loader as its own `require`, so a builtin or external `require()` left in a wrapped module resolves while an ESM module's `typeof require` stays `undefined`, as on plain Node. A file's module kind is Node's, not Rolldown's: the extension, then the package's `"type"`, then the file's own syntax, which makes a file an ES module when it holds an `import` or `export` that survives type erasure, `import.meta`, a top-level `await`, or a top-level `const` that takes one of the CommonJS wrapper's names. `nub <file>` asks the same function (`module_syntax` in `nub-phantom-core`). `require` takes a file whose extension Node doesn't know for CommonJS without asking the package, and one without an extension too before Node 26, so the build notes which files a `require` led to: [[crates/nub-cli/src/compile/loads.rs#Loads]]. A `.cts` file, and a `.ts` file whose tsconfig says `"module": "commonjs"`, is CommonJS whatever statements it holds, as under `nub <file>`, unless it needs `import.meta` or a top-level `await`; one with an `export` stays unwrapped, so its `__dirname`, `__filename` and `require.main === module` are written in. Rolldown decides by `export`, then by any `module` or `exports` reference, then by extension and package, so wherever the two would differ the compiler appends the statement that settles it: an empty export, or a `module` reference that makes Rolldown wrap the file. The wrapper has an `exports` only when the file refers to `exports` or `module`, and Rolldown writes a top-level `this` as `exports`, so a file with a `this` gets the reference too.

The chunk is also shaped for Node's compile cache. Node serializes a module's V8 code cache right after compiling it, so the cache holds bytecode only for the functions V8 compiled at parse time, and everything else that runs at start is compiled again from source on every warm start. V8 compiles a parenthesized function literal eagerly, and that eagerness reaches the parenthesized literals inside it, so on a target that has the compile cache (22.1 and later) each module wrapper is bound as a parenthesized function expression and each of the runtime's own helper functions is hoisted as one. The second run of an artifact then finds the runtime's startup functions in the cache; an application's own helpers are left lazy, since most never run at start and would only inflate the cache.

An import of `node:http` normally makes Node load its whole `fetch` client. Node fills the names of an imported built-in once, when the graph that imports it loads, by reading every property of the module, and three of them (`WebSocket`, `CloseEvent` and `MessageEvent`) are getters that load the client: 28 ms where `require` takes 3 (nodejs/node#59686). Before the program's graph loads, the bootstrap replaces each of the three with a getter that answers `undefined` once and puts the original back. That one read is Node's, so the import keeps Node's own semantics for every other name, and a later read of the module gets the real value. The build turns this on only when the program's static graph imports `node:http` and [[crates/nub-cli/src/compile/http_import.rs#can_skip_fetch|nothing it ships]] can read one of the three names through an import. It stays off for targets before Node 24, and when `--external` or a computed `import()` leaves code the build cannot read. A process started with `--import`, a worker, and a child that runs another script load `node:http` as Node does.

A package without an `exports` map is loaded from its `main`, as Node loads it. Its `module` field is not read, because the two files can differ in more than their format: one can export a function and the other an object that holds it. The exception is a `main` that a bundle can't hold: a UMD file passes `require` to a function, and `require("./part")` through that parameter is a plain call that the build can't follow. There the `module` file is used, and a package that has none ships as files. An `import` of such a package also finds all of it as the default, which is what Node gives for a CommonJS file. [[crates/nub-cli/src/compile/main_file.rs#MainFile]] holds the rule for the program's bundle and for the chunks of an unbundled package.

It also settles what `import d from "./file.cjs"` gives. In Node `d` is always `module.exports`. The bundler takes `exports.default` when the file marks itself as compiled from an ES module and the importing file's package doesn't say `"type": "module"`. A `.js` or `.ts` file can be an ES module without that, so such a file is handed to the bundler with a manifest that says it. A file reached through `module` keeps the bundler's rule, since it is written for one. When something imports a file of that package by its path, the bundler can load it before it gets to the package. Then the bundle is made again with [[crates/nub-cli/src/compile/main_file.rs#FromModule|the package known from the start]], so that the order in which files were loaded decides nothing. The bundler's rule also holds for a `.ts` file whose tsconfig says `"module": "commonjs"`: its compiler makes a `require` of the import and has the same rule, and `nub <file>` follows it.

A CommonJS file runs where a module only passes its names on, with `export * from "./file.cjs"`. The bundler runs such a file as a part of copying the names, and leaves both out when the program asks for none of them. So [[crates/nub-cli/src/compile/star_exports.rs#StarExports]] puts an `import` of the file beside the statement, which is a call of its own.

An `import()` of such a module finds those names too. What a chunk exports is fixed when it is written, and a CommonJS file's names are known when it has run. So [[crates/nub-cli/src/compile/import_calls.rs#ImportCalls]] leads the call to a module that has all of the other one as its default export, and the program gets that: the same object that `import * as all` gives.

`exports` and `imports` are read when the program is built, with the conditions that `nub <file>` has: Node's own, `nub`, the `customConditions` of the tsconfig, and `--conditions`. `module-sync` is among Node's own only where it can `require` an ES module, so it goes by the version the program is built for. [[crates/nub-cli/src/compile/bundle.rs#conditions]] holds the list for the program and for the dependencies of the packages that ship as files.

The `require` that TypeScript makes of an `import` decides which file of a package the import finds. A package can have one in `exports` or `imports` for `import` and another for `require`, and TypeScript that is compiled to CommonJS gets the second, as under `nub <file>`. The CommonJS packages in the program load the same file, so it runs once and its classes are the same ones. Where a package has a file for `import` only, that one is used. An import of a package that ships as files is a `require` in the program too: [[crates/nub-cli/src/compile/shipped_requires.rs#ShippedRequires]]. Left as an `import`, Node would stop the program at a name its scan of the package doesn't find, where a `require` gives `undefined` for an interface and the value for a name the package makes at run time. A `.cts` file's `import()` stays an `import` under the `module` settings that TypeScript leaves it alone for: `node16` to `nodenext`, and `preserve`.

With `emitDecoratorMetadata`, the program asks for the types of a decorated class when it runs, `Object` standing for one without a value. An interface or a type alias that is imported by name has none, and one file alone doesn't tell it from a class, so the import stays. TypeScript that is compiled to CommonJS then runs without the name. In the program, a name of one of Node's own modules that only stands for a type, such as `IncomingHttpHeaders` of `http`, comes from a `require` for that reason. For the names of the program's own files, and of packages in the bundle, the bundler says that they don't exist, and it runs again with `Object` in their place: [[crates/nub-cli/src/compile/absent_types.rs#AbsentTypes]]. A file can also only pass such a name on, as in `export { Order } from "./order"`. The module that it names still runs, and has to have a type of that name, so that a misspelled one is refused. A name that is also used as a value is still refused. So is every one in an ES module, which doesn't run under Node either, and there the build says to use `import type` or a namespace import.

Runtime resolution is limited to deliberate exceptions. Packages named by `--external` and computed imports retained by `--allow-dynamic-import` use a bundled `module.registerHooks` shim. Path-like specifiers try the artifact first, while bare package specifiers try the launch directory first.

An installed package can hold an `import()` of a name it works out, mostly for a config file or a plugin that a user names. [[crates/nub-cli/src/compile/bundle.rs#computed_imports]] collects these, and the package ships as files, so a path, a URL and a file of its own lead where they do under Node. The shim refuses it a plain name that only a `node_modules` above the payload has, because that is whatever the user keeps beside Nub's cache. The error has the code Node gives for a package that is not installed, so a package that can do without goes on. The build names each such `import()`. Two cases stay refused: the program's own code, whose author can write the name down, and a target Node without `module.registerHooks`.

A dependency's import of a package that is not installed is settled at build time, and so is one of a path that an installed package doesn't have. Node fails only when such an import is reached, and many are in a function for a feature that the program doesn't use. The import becomes a generated module that throws the error Node gives it, with the same code. `require.resolve` and `import.meta.resolve` of a package get the same answer when the dependency marks the package optional: the lookup is in a `try`, or the manifest lists the package so. Nothing is looked up on the machine the program runs on. The build prints what it left out.

These stay refused: an import in the project's own files, one whose name is computed, and one that runs before the program can do anything. The first has an exception. A path that an installed package doesn't export gets the generated module where the import is in a `try` or has a `catch`, because the program asks what the installed version has. [[crates/nub-cli/src/compile/absent.rs#AbsentImports#starts]] finds the last kind. It follows static imports from the entry, and each `require` and `import()` that is in no function, condition or `try`. [[crates/nub-cli/src/compile/absent.rs#AbsentImports]] makes the generated modules.

A missing file of a package's own, such as a `require("./dev")` for a file that was never published, stops the bundler even when the program never gets to that line. Nub can't tell whether it does, so the build is refused. The refusal names the package and `--unbundled`, which leaves the package's own `require` calls to Node.

A specifier with a value in it is still settled at build time when it fixes the folder and the extension, as `` import(`./locales/${lang}.js`) `` does. Every file it can name is bundled, and the call becomes a lookup among them; a name with no file rejects with Node's `ERR_MODULE_NOT_FOUND`. `require` of the same shape works the same way in CommonJS, and falls back to the ordinary `require` for a name that is not in the table. [[crates/nub-cli/src/compile/known_imports.rs#Pattern]] holds the limits:

- It starts with `./` or `../`, or with the name of a package, and names a folder, or the start of a file name, before the first value. `` `./${name}.js` `` would take in every script beside the module, and `` `pkg/${name}.js` `` all of a package.
- It ends in a fixed extension, which `import()` needs anyway and which keeps a folder's other files out. `.node` is excluded, because one addon per platform is on disk and only one can ship.
- A `require` can leave the extension out, as in `require("./locales/" + lang)`. The table then holds the scripts and JSON files the name could load, and a lookup tries the endings in Node's order. A folder counts too when its `package.json` has a `main`, and its name then loads that file.
- A `require` in the entry's folder stays as written when all the files it can load ship by `--include` with what they import, and one of them would fail in a bundle as a started script does.
- `path.normalize` and `path.join` around the name of a `require` are read through, as in ``require(path.normalize(`../fonts/${font}.json`))``. The call stays, and what it returns is looked up.
- A value that follows a `/` can contain a `/`, so files in subfolders match. Any other value stays within one name. `node_modules`, names starting with a dot, linked directories and `.d.ts` files never match.

A name that starts with a package, as `require("dayjs/locale/" + lang)` does, is looked up in the `node_modules` folder where the importing file finds that package. A package without `exports` is searched like a folder of the program. One with `exports` [[crates/nub-cli/src/compile/known_imports.rs#Pattern#exported|gives the names itself]]: a file that `exports` has no key for is left out, a name can have another file for `import()` than for `require`, and no ending is added to it, so `` import(`pkg/locale/${lang}`) `` needs no extension where `exports` has none. A package that ships as files gets the same table, and each name in it loads the shipped file.

A fixed name called through `createRequire(import.meta.url)`, directly or through a variable, is resolved as a plain `require` of it is. That includes `(() => createRequire(import.meta.url))()`, which Rolldown writes into the packages it builds. So is one called through a `createRequire` that is given any other form of the module's address, or a place beside it, since `createRequire` goes by the folder alone. A place that a caller can give, such as a parameter that is `__filename` when nothing is passed, doesn't count: the package found from there can be another version. tsup, Rollup and Rolldown each write a form of their own for `import.meta.url` in a CommonJS build, such as ``typeof document === "undefined" ? new URL(`file:${__filename}`).href : …``. [[crates/nub-cli/src/compile/own_path.rs#Names]] reads them all, for this and for the files a module looks for beside itself.

When every use of the function was such a call, the call to `createRequire` and its import are taken out as well, because a module that still names it counts as one that can load anything by name, and that rules out the single-executable shape. One that resolves to nothing stays refused, and so does a relative call through any other local function named `require`. The native-addon transform separately removes the narrow generated-loader rebinding it can prove safe to remove.

A function that does nothing but `import()` its one parameter, as in `const load = (name) => import(name)`, is written to keep a bundler for browsers away from what it loads. When the function stays inside its module and every use of it is a call with a fixed name, each call becomes the `import()` it stands for. A use that passes it a value, exports it or hands it on leaves it computed, and so does a name that leads nowhere. [[crates/nub-cli/src/compile/known_imports.rs#Wrapper]] is the shape.

A variable that only ever holds the `require` of a CommonJS module counts as that `require`, and so does what a function returns that does nothing but return it. A fixed name called through one is bundled like that of a plain `require`.

In the program's own source, a `require` of a path from the module's folder leads to the bundle as well, as in `require(path.join(__dirname, "state"))` and `require(path.join(__dirname, "../routes", file))`. Loaded from its file, the module would be a second copy beside the one in the bundle, with a state of its own and without the packages it imports. A name that the source gives in full becomes a plain `require`. Any other gets the same kind of table, which is asked for the path from the module's folder, and falls back to the ordinary `require`. The files still ship when the program lists the folder, asks whether a file is there, or gives the path to `require.resolve`.

[[crates/nub-cli/src/compile/known_imports.rs#Pattern#reached_by_place]] tells what such a table holds. JSON and other data stay files, and so do tests and what can hold a secret. So does a module that no bundle runs the same: one that asks for the path of a file beside it, or gives a value to a variable that nothing declares. A module that names `require.cache` wants a file read again, so its calls stay as written. With nothing fixed after the module's folder, as in `require(path.join(__dirname, file))`, only files that `--include` ships count. Where a module of the program is still loaded from its file, [[crates/nub-cli/src/compile/own_folder.rs#twice]] finds what that loads again, and the build names it.

A computed name brings in files that nobody asked for one by one, and one of them can hold a password under an ordinary name. So the build [[crates/nub-cli/src/compile/known_imports.rs#KnownImports#list|lists them]], a line per folder and pattern, as it does for the files that ship. A file that ships has its line there. Files of a package and names that the source gives in full get none.

A computed `require`, and a `createRequire` function under another name, are not refused as written, so following them must not fail a build. If the files they lead to do not bundle, the build runs again and leaves the calls as written, to be resolved where the program runs. Calls that name a file by its place are left first, then those in installed packages, and the others in the program's own source only if that isn't enough.

In an installed package, a call whose name says it is a file of that package makes the package ship as files instead: see [[design/compiled-executables#Compiled executables#What manifests cannot see#Modules a package loads by a name it builds]]. The program's own source has no such way out, so the build [[crates/nub-cli/src/compile/known_imports.rs#KnownImports#report|names the call]], its folder and the file that does not bundle. `--include` of that folder makes the call work, because a call that is left looks from where its own module would be in the extracted files. For a folder of a package it is `--unbundled` with the package.

CommonJS and ESM modules can participate in immediate and lazy cycles in the bundled output.

## Implementation invariants

Properties the pipeline holds that are not obvious from any one stage, and that a change to a stage can break from a distance. Most are about ordering, or about failing loudly where the compiler can prove something will not work at runtime.

- The `CjsPathGlobals` transform runs after scanners that need authored source locations. It provides bundled CommonJS modules with `__dirname` and `__filename` without emitting a new `createRequire` binding. It goes by scope: a parameter of either name stays the function's own, and so does a UMD factory's `require`, which the transform calls at the top level. A JavaScript module that declares a `require` of its own there is put into a function below that call, so its names don't meet the transform's. A TypeScript module that does gets neither name.
- The [[crates/nub-cli/src/compile/names.rs#ReservedNames]] transform renames a module's own names when they could meet the ones Rolldown generates. Rolldown prints a CommonJS module inside a wrapper named `require_<file>`, reaches an ES module through `init_<file>`, `<file>_exports` and the helpers `__toCommonJS` and `__toESM`, and makes a top-level name unique by adding `$1`, `$2` and so on. It does not compare all of these with the names inside a module, and published packages that were already bundled use the same forms. The transform changes only a name that can hide a load beneath it or be given to a sibling, because function and class names are visible at run time. Both the program's bundle and the chunks built for packages that ship unbundled use it.
- `require` of an ES module gives what it gives in Node: the same object each time, `__esModule` only where the module has a default export, and the value of an export named `module.exports` alone. TypeScript and Babel compile `import x from "./file"` to code that reads `__esModule`. Rolldown's own helper sets it on every module and makes a new object for each call, so [[crates/nub-cli/src/compile/required_modules.rs#RequiredModules]] writes another into the runtime module.
- A CommonJS file that throws while it loads runs again at the next `require`, as in Node, where a module that failed is taken out of the cache. A program can so ask for a file again when a setting it needs is there. While the file runs, a file it loads that asks for it gets what it has exported so far. Rolldown's own helper keeps the unfinished exports after a failure and gives them to every later `require`. The same transform replaces it.
- The bundler drops a call whose result nothing uses when it takes the function for pure, and it takes `decodeURIComponent` and its three relatives for that. Such a call can be a check, because each of them throws on a malformed string. The [[crates/nub-cli/src/compile/uri_checks.rs#UriChecks]] transform calls them through `globalThis`, which the bundler and the minifier keep.
- Code keeps its lines, expressions and names unless `--minify` asks for less. Node prints the whole line that threw, and Node 26 takes the text of a failed `assert(ok)` from it: it reads on from the column of the call and splits what follows into tokens. In a program on one long line, the message is the rest of that program, or an error of Node's own parser. [[crates/nub-cli/src/compile/bundle.rs#CodeForm]] is the one place that decides it, for the program's bundle and for the chunks built for packages that ship unbundled.
- Of the comments only a license stays, in every form. Rolldown would also head each module with a `//#region` line, and that names it by its path from the building machine's folders.
- `--drop` is a [[crates/nub-cli/src/compile/dropped.rs#Dropped]] transform of each module, ahead of every other pass. Oxc's minifier can drop calls too, but it writes the rest of the code anew for that. The transform leaves everything else in its place, and what only a dropped call used is unused when the bundler looks for that.
- Dead code goes in every form. A branch on `process.env.NODE_ENV` is cut from each module when it is parsed, before its imports are followed, so the development files of a package never enter the bundle.
- Names stay as written under `--minify` too. Programs read them at run time. NestJS and TypeORM find a class by its `name`, and awilix reads a function's parameters from its source text to decide what to pass. There a shortened name gives no error in the build, only a missing argument in the program. `--no-keep-names` shortens them all and turns `--minify` on. The bundler still adds `$1` to a parameter when its function also uses an import that has that name in the module it comes from, and to one named `module` or `exports` in a CommonJS file.
- A chunk that runs from memory is a `data:` URL on a Node without module hooks, and Node gives such a module no `import.meta.dirname` or `import.meta.filename`. A chunk that uses either sets both first, from the `import.meta.url` it is given.
- Every chunk Nub bundles passes the parser and then the scope analysis that reports a duplicate declaration. A chunk that Node would refuse to load fails the build with the chunk's name, line and column.
- Worker and asset scans clean query suffixes before choosing a parser source type. A TypeScript module must not silently fall back to JavaScript parsing and lose its sites.
- The same program compiles to the same bytes. The bundler resolves imports in parallel, and a module keeps what the first answer said about its side effects. A plugin that passes on what the bundler found therefore has to say the same as the bundler does, which [[crates/nub-cli/src/compile/bundle.rs#answer_with]] does for all of them. If one answer is different, an unused `import "node:path"` is in one build and not in the next, and with it the chunk's hash and every name made from it change.
- Emitted chunks are excluded from entry detection even when Rolldown marks them as entries.
- Unsupported executable code paths fail the build when the compiler can identify them. A JavaScript or TypeScript file embedded deliberately as data produces a warning instead because the compiler cannot infer whether the bytes are meant to execute.
- End-to-end verification runs the produced binary from a foreign working directory with the source tree unavailable and asserts which runtime file answered.
