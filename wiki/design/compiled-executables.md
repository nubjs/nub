# Compiled executables

The `nub compile` command turns an entry file into a single executable that runs with no Node installed and no `node_modules` on the target machine.

This document covers how the artifact is put together: what goes inside it, what deliberately stays as ordinary files, and how the two are told apart.

## Self-extracting, not virtual

A Rust launcher carries an embedded payload, extracts real files into a content-addressed cache on first run, and executes the user's Node against them. Subsequent runs find the cache already populated.

The alternative — a virtual filesystem, so nothing touches disk — is not available to Nub. Node's module resolver reaches the filesystem through native bindings rather than the JavaScript `fs` module, so a JavaScript-level patch cannot intercept `require()`. Bun and Deno can intercept beneath JavaScript because they own the runtime; Nub runs the user's stock Node and applies no patches to it. Deno itself shipped a self-extracting mode after several years of maintaining a virtual filesystem.

A virtual filesystem does not reach a native addon in any case, because the platform dynamic loader opens a real path. Measured against Bun 1.3.14 on macOS arm64, which owns its runtime and does have one:

| what the program uses | what reaches disk |
| --- | --- |
| pure JavaScript | nothing — the code is served from a virtual root at `/$bunfs/root`, which does not exist on disk |
| a native addon | the addon is written to the temporary directory, `dlopen`ed, and **unlinked immediately** |

The unlinked file is absent from a directory listing while the process is still running, so only the open-file table shows it, as a mapped region. Two runs produced two different names, so the write repeats rather than caching. Owning the runtime therefore buys a virtual filesystem for code and not for addons — which is the same boundary that makes Nub ship an addon-bearing package as real files.

Two shapes:

- **embed** (default) — carries a compressed Node binary, so the artifact is self-contained.
- **`--smol`** — carries no Node, and discovers or provisions one at run time.

### Which cache directory is trusted

Code is loaded from the cache, so nobody but the user and root may be able to replace an entry on the path to it. [[crates/nub-core/src/private_path.rs]] holds that rule for the launcher and for Nub's own runtime cache.

It checks every directory from the root down, because whoever can write a parent can swap the directory below it. A directory that fails is passed over, and the next candidate is the per-user directory under the system's temporary one.

The last directory has to be the user's own where Nub writes. A compiled program may also read from one that root owns, because an image is built as root and its program then often runs as another user. It takes everything it needs from there or nothing: if a file is missing, it unpacks into the next candidate.

A mode of 775 passes only if the group is the user's own and holds nobody else. Debian and Ubuntu create such a group for every account and set a umask of 002, so there `~/.cache` has that mode whenever an ordinary tool makes it first. The group is looked up in `/etc/passwd` and `/etc/group`: it has to be the user's primary group, carry the user's name, list no other member, and be nobody else's primary group. A file that can't be read, an account missing from it, a NIS line, or an access list on the directory all mean no. macOS puts every account in one group, so the case doesn't arise there.

## The payload goes in a section, not on the end

Every executable format already has somewhere to put arbitrary bytes: a Mach-O section, an ELF section, a Windows resource. The payload goes there, and the launcher reads it back the way the loader would.

The obvious alternative is to append the payload past the end of the file and search backwards for a marker. It is less code and it works — until the binary has to be signed. A signature covers the file, so appending invalidates it, and macOS refuses to execute a binary whose signature does not match. Tools that took that route spent years on the consequences: `pkg` never resolved it, and `nexe` closed the problem as not planned.

A section avoids the whole class. The bytes are part of the image the linker describes, so the artifact can be signed afterwards and stays signed. On macOS Nub signs it, and `codesign -v` passes on a compiled binary and again after re-signing it yourself.

Nub uses [libsui](https://github.com/denoland/sui) for this, vendored under `vendor/libsui`, with one change: it wrote a section for arm64 but appended for x86_64, so Intel artifacts carried the fragile shape and Nub's verification did not recognise them at all. Both architectures now take the section path.

## Bundle everything possible, and no more

Startup cost is dominated by file count, not file size. Measured on synthetic trees holding total bytes constant while varying the number of modules:

| what is loaded | cost per file |
| --- | --- |
| a plain relative module | ~60 µs (CommonJS), ~79 µs (ESM) |
| a package in `node_modules` | ~160 µs |

The extra cost of a package is its `package.json` open and parse. The relationship is linear out to a thousand files, and per-byte cost is roughly 18 ns — so splitting a bundle into more files is close to byte-neutral and costs only in file count.

Hence the rule: every module that can be bundled is bundled. A package that cannot be ships **exactly as it sits on disk**, under the `node_modules/` at the top of the program's files, at the path it already occupied there. The bundle finds it from any folder it is in, and so does a file that `--include` ships from another one.

The question is asked of **every package in the ejected package's dependency closure, one at a time**. It used to be asked once, at the root, and the rest of the closure inherited the answer — an inheritance nothing justified. `pdfkit` has to ship as files because it reads its fonts through `__dirname`; `fontkit` never did, and `@swc/helpers` was shipping 438 files so that two of them could be loaded. On a `pdfkit` program the payload goes from **1204 files to 249**, and on `geoip-lite` from **166 to 27**, with byte-identical output.

The packages that come back clean are bundled into chunks written where Node will look for them — `node_modules/fontkit/__nub/0.js`, beside a small `package.json` whose `exports` map names every specifier the closure answers. Two refusals keep that honest, and both give up the whole closure rather than half of it:

- A package that **computes** a specifier gets its closure shipped verbatim. A stub answers the specifiers a static scan found; it cannot answer one it never saw, and the failure would be a clean build that dies on the user's machine.
- A specifier naming something a JavaScript chunk cannot be — a stylesheet, or JSON reached through `import`, which Node validates by the resolved file's extension — does the same.

The scan reads every file the package ships, except in a directory named for tests, documentation or types. [[crates/nub-cli/src/compile/unbundlable.rs#loadable_code|A file in one of those counts]] once the rest of the package loads it: joi keeps half of its code in `lib/types/`. A specifier for a file that the other package doesn't have gets no answer, as it gets none under Node.

A stub answers an importer with what Node would give it. An ES module that imports CommonJS sees `module.exports` as the default and only the names Node's scan of the file finds, and a bundler learns those names only by running the module. So the build runs that same scan, `cjs-module-lexer`, over each CommonJS file an unbundled package imports and the files its re-exports reach, and writes the names into the chunk. This is why a build with such an import needs a Node to run, whichever platform it targets: the one on `PATH`, else the one the project selects, from the store or downloaded. A build that finds none stops. A name missing from the chunk ends the importing package when it is linked, on the machine the program was sent to.

Where two closures share a helper, it moves into a shared chunk at the payload root, and there the file **extension is the only thing that says how to read it**. It must therefore be `.cjs` or `.mjs`, never `.js`: `.js` is the one extension that does not decide, so Node resolves it against the nearest `package.json` — and the payload has none, so the answer comes from whatever directory happens to sit above the extraction cache. Point the cache inside a `"type": "module"` project and every shared chunk is read as ESM, so the first `require` in it throws and the binary dies after a build that reported success.

A file is loaded from one place. Node loads each file once, and programs rely on it: an error class has to be the same class where it is thrown and where it is caught, and a setting made in one package has to be there when another reads it. The bundle, each closure's chunks and the shipped files are separate places, each with its own copy of whatever it holds. So once everything is bundled, Nub looks for [[crates/nub-cli/src/compile/native.rs#NativeAddons#loaded_twice|an installed package that would load from two of them]], and ships that package as files for everyone. In a Nest application whose `@nestjs/core` ships unbundled, `@nestjs/common` does too, and an exception the application throws is one the framework knows.

The question is asked of the modules that shipped, not of the manifests, because two packages can use different files of a third. A package with one file for `import` and another for `require` still has two copies when it is loaded both ways, as it does under Node.

npm can install the same version of a package several times, once below each package that needs it. Where two equal copies would land in the same folder of the program, one of them ships, and [[crates/nub-cli/src/compile/native.rs#NativeAddons#materialise_unbundled|a chunk that imports the other]] loads the one that is there.

An application using express, helmet, morgan, winston, axios, lodash, uuid, ws, jsonwebtoken and bcryptjs installs 122 packages and compiles to **six files, with nothing ejected** — about 330 KB more than a program that only parses a schema. Dependency count is not what a compiled artifact pays for.

Nothing is relocated, flattened, or rewritten for a package that stays. That is the point. A package left in place keeps everything its author relied on:

- `__dirname` resolves where they expected.
- A sibling package it reaches by walking up the tree is still there.
- An addon it locates by building a path at run time is at the end of that path.

Node's ordinary resolution does the rest.

### What travels with a package that ships as files

Its code looks for other packages when it runs, by the names it holds, so whatever it can load has to be in the binary too. [[crates/nub-cli/src/compile/native.rs#NativeAddons#walk_closure|The walk]] takes a package along when it is installed and one of these names it:

- The manifest, in `dependencies`, `optionalDependencies`, `peerDependencies` or `peerDependenciesMeta`. knex and sequelize list their database drivers only in the last one.
- The code an import can reach, in an `import`, a `require` or a `require.resolve` with a literal name. `@prisma/client` loads the client it generated into `node_modules/.prisma/client` that way, and no manifest mentions it.

A bundled package needs neither, because the bundler follows its imports. The exception is one that is told which package to load: sequelize calls `require(moduleName)` with the driver of the chosen database. When its own code holds the name of an optional peer that is installed and nowhere in the binary, [[crates/nub-cli/src/compile/native.rs#NativeAddons#picked_by_name|the peer ships as files]]. The list alone doesn't count: typeorm lists `ts-node`, which a project installs for its build, and never loads it. Ordinary dependencies are not counted there: one that no code names is mostly one the package stopped using, and Express, which also has such a `require`, would lose its single-file executable over it.

The program's own dependencies are looked at the same way when a package, or the program itself, has such a `require`: one that is imported nowhere and [[crates/nub-cli/src/compile/native.rs#NativeAddons#named_by_the_program|named in the program's source]] ships as files. Express finds the engine of `app.set("view engine", "hbs")` like that. [[crates/nub-cli/src/compile/native.rs#NativeAddons#ships_a_loader|A package that ships as files]] counts as well, such as the Express of a NestJS program, and there an `import()` of a computed name does too. The name may be there for another reason, and then the binary holds a package that nothing loads. The program behaves no differently, and the build goes on without the package when it can't ship.

Some modules give their own `require` away and load others through what comes back: `const lazy = require("import-lazy")(require)`, then `lazy("chalk")`. Packages made with `lazy-cache` put that in the place of `require` for a while. [[crates/nub-cli/src/compile/handed_require.rs#Handed|Such a `require`]] gets a table of the modules the source asks for by name, each with a plain `require` the bundler follows, and it is a variable where the module assigns to it. Any other name goes to the `require` of the program. A package that does this and ships as files keeps all it depends on as files too.

### Two install shapes, one of which cannot be copied verbatim

That holds exactly as written for a flat `node_modules`, where every package already sits somewhere its dependents reach by walking up.

An isolated install — what `nub install` itself produces — is shaped differently. `node_modules/sharp` is a symlink, the real package sits at `node_modules/.store/sharp@0.35.3/node_modules/sharp`, and its dependencies sit beside it there rather than hoisted. Node copes because it resolves symlinks: code loaded through the link runs from the real directory and finds its dependencies as neighbours.

A payload cannot reproduce that. It carries files, not symlinks — the launcher treats a symlink in an extracted tree as tampering — so the link would become a copy, and a copy is not where its neighbours are.

So a dependency is placed where its dependent can actually reach it. A flat install already satisfies that and its packages keep the exact paths they occupy on disk. Under an isolated install a dependency nests directly under the package that declared it, which resolves from wherever that package lands.

Something two packages both depend on is placed once, not under each of them. That needs the walk to go breadth-first — a shallower placement is on more dependents' lookup paths, so putting it down first is what lets the deeper one be dropped — and it needs packages identified by their real directory, since a store reaches one package through several symlinks. For sharp this is 18 MB of libvips that no longer lands on disk twice. Two dependents deep in separate branches share no such path below the top, so a package the program has a single install of goes to the top `node_modules` when nesting would copy it.

The distinction is easy to miss because a flat tree hides it: npm hoists transitive dependencies to the top level, which is exactly where a lookup through the symlink would search. A resolver reading the wrong path therefore works on every npm-installed fixture and ships a package with none of its dependencies from an isolated one — a binary that builds clean and fails at run time with `Cannot find module`. The same goes for the questions that decide how a package ships. `pac-proxy-agent` asks where a file of its dependency `quickjs-wasi` is, so that dependency has to ship as files, and the build sees that only if it looks for `quickjs-wasi` from the real directory.

## Telling the two apart

Native addons are loaded by computing a path at run time, so no import graph can see them:

```js
require(path.join(__dirname, 'build', 'Release', 'foo.node'))
require('node-gyp-build')(__dirname)
require('bindings')('foo.node')
```

No bundler in the ecosystem resolves these by static analysis. Vercel's `@vercel/nft` runs a partial evaluator that executes `bindings()` and `nodeGypBuild()` at build time to recover the real path, supported by per-package rewrites, and Next.js still ships a hand-maintained list of packages to leave alone.

Nub asks a cheaper question. A package that calls one of those resolvers **declares it as a dependency**, and a package built with napi-rs **advertises its per-platform binaries as optional dependencies**. Both are ordinary manifest fields, so the decision needs no source analysis and nothing is executed at build time.

| signal | what it means |
| --- | --- |
| depends on `node-gyp-build`, `bindings`, `node-pre-gyp`, `@mapbox/node-pre-gyp`, `prebuild-install`, `require-addon`, `node-addon-api`, or `nan` | the package locates or compiles native code |
| two or more optional dependencies named after itself plus a platform | a napi-rs package with per-platform binaries |
| `gypfile`, a `binary` block, or an install-phase script | the package builds a native artifact on install |

Checked against published manifests, these select `bcrypt`, `sqlite3`, `canvas`, `better-sqlite3`, `cpu-features`, `isolated-vm`, `fsevents`, `sharp`, and `@node-rs/argon2`, and leave `express`, `keyv`, `pino`, and `zod` to be bundled.

Precision matters as much as recall here, and it fails silently: a package ejected for no reason still works, it just loses its tree-shaking and adds files nobody notices. Across a 73-package tree exercising twenty-two ordinary libraries — `lodash`, `date-fns`, `zod`, `ajv`, `handlebars`, `ejs`, `marked`, `validator`, `commander`, `uuid`, `semver`, `qs`, `mime-types` among them — nothing was ejected and the artifact carried six files.

The napi-rs signal earns its place. Such a package is a JavaScript-only wrapper whose per-platform sidecar holds the addon — `sharp` contains no `.node` file of its own — so following dependencies forward from the addon misses the package the application actually imports. Reading the platform list off the wrapper's manifest answers that directly.

A reference to `__dirname` is deliberately **not** treated as a signal. Many published bundles mention it in code paths that never touch disk, and no comparable tool uses it to decide.

## What manifests cannot see

Some packages are pure JavaScript and still cannot be bundled. They declare nothing that sets them apart — the behaviour that defeats bundling only appears at run time:

| package | what it does |
| --- | --- |
| `pino`, `thread-stream` | start a worker from a path built at run time |
| `jsdom` | reads its default stylesheet from a path built at run time |
| `pdfkit` | reads its built-in fonts from a path built at run time |
| `geoip-lite` | reads its address database from a path built at run time |
| `sql.js` | reads its WebAssembly module from a path built at run time |
| `pino-pretty`, `pino-roll` | are named as a string and required inside that worker |
| `keyv` | requires a storage backend chosen from a connection string |
| `config` | requires a dependency it does not declare |
| `import-in-the-middle`, `require-in-the-middle` | patch the module loader, which a bundle has already resolved past |

No rule that reads DECLARATIONS can reach these, so Nub carries a list — but a rule that reads the package TREE reaches some of them, and the four data-file entries below are now detected rather than merely listed (see the next section). A list is where the ecosystem lands when analysis runs out: Next.js still maintains 79 default entries after years of investment in static analysis, in `packages/next/src/lib/server-external-packages.jsonc`, read as `EXTERNAL_PACKAGES` by its webpack config. A list is not where it has to stay, though — the target is one that shrinks as detection improves.

Importing those 79 entries wholesale was measured and rejected. Roughly half are native packages the manifest rules already catch; a third are build tools Next externalizes to keep a dev server's rebuilds fast rather than for correctness; and the list names `express`, which bundles correctly and whose eject cost a compiled server 0.5 MB and its tree-shaking for nothing. An entry that is never imported is free, because the classifier only runs on a package the bundler actually resolved — but an entry that IS imported is not, so entries arrive one at a time with a reproduction.

The list matches exact names. A prefix or substring match would quietly unbundle `pino-http` and `keyv-redis`, which are ordinary packages, and that failure is silent: the package loses its tree-shaking and nothing breaks.

### Files a package reads beside its own source

A package can look for a file it ships: a lookup table, a stylesheet it serves, the script of a worker it starts. It declares none of that. Whether it can be bundled depends on how it names the file, not on what the file is:

| in the package's source | outcome |
| --- | --- |
| `new URL('./table.txt', import.meta.url)` | the file is emitted into the payload and the reference rewritten |
| `path.join(__dirname, 'table.txt')`, and there is a `table.txt` | the package ships as files |
| `path.join(__dirname, name)` | the package ships as files when it has a file that is not code |

The first form is a static reference the bundler resolves. The others are paths the package puts together when it runs, from where its module is. In a bundle that is the bundle's own folder, and the file isn't there. Shipped as files, the package keeps its installed layout and the path leads where its author expected.

[[crates/nub-cli/src/compile/own_files.rs#looks|The second rule]] works the path out from the source, through `join`, `resolve`, `dirname`, `fileURLToPath`, `new URL` and the variables that hold a part of it. A file or folder has to be there, in the package and outside any `node_modules`, because a path that leads nowhere is mostly a file the package writes. When the source tells only the start of the path, as in `path.join(__dirname, 'locales', name)`, something has to be there that starts the same. What kind of file it is makes no difference. shelljs starts `exec-child.js` from such a path, and `swagger-ui-dist` tells the application which folder to serve. Two paths don't count:

- One that is only the module's own folder, or a folder around it, unless the package lists what is in there. It is mostly there to be printed or compared.
- The package's own `package.json`, read inside a `try`. That is a version number the package can do without.

[[crates/nub-cli/src/compile/unbundlable.rs#computed_asset_read|The third rule]] has no file to check, so it needs two facts together: the package builds a path at run time, AND it ships a file that is not code. Either alone is ordinary — plenty of packages mention `__dirname` without reading anything, and every package ships a README — so neither is a signal by itself.

Only files an import of the package can load count as evidence. [[crates/nub-cli/src/compile/unbundlable.rs#reached|The reach]] starts at the manifest's entry points and follows every relative specifier the package writes, so a release script, an unpublished-source copy or an integration test under the package root convicts nobody. A computed specifier reaches everything it could name, and where the entry points cannot be read every file stays in.

A package without `exports` has more ways in than its manifest names: a dependent can import any file it ships. When an unbundled package does that, [[crates/nub-cli/src/compile/unbundlable.rs#subpath_reads_an_asset|the reach starts again]] at the file it names, and a read behind it ships the whole closure as files.

Requiring both facts to meet is what keeps the third rule precise. Measured: `openai` (2710 files, 1210 of them not code) and `rxjs` (2277 / 1022) are bundled untouched, and a three-way control confirms the discrimination — a package that only mentions `__dirname` is left alone, a package that only ships a data file is left alone, and only the one doing both is ejected.

It costs nothing when it is not needed. The manifest rules run first because they are free; the tree is read only for a package no declaration has already settled. The diagnostic names both halves, so a wrong verdict says what convinced it: ``index.js`` builds a path at run time and it ships ``table.dat``, which is not code.

The older reasoning against this — that it would mean the source analysis the manifest rules exist to avoid — measured the wrong thing. Measured against an 83-package tree, six packages mention `__dirname` at all and exactly one reaches the filesystem with it — `pino`, already on the list above.

Four packages found this way — `jsdom` reading its default stylesheet, `pdfkit` its built-in fonts, `geoip-lite` its address database, `sql.js` its WebAssembly module — are also named on the list above. They are kept there deliberately: the list is the belt to the detector's braces while the detector is young, and a name costs nothing to carry.

Run over 473 installed packages, the rule ejects 8 that genuinely read a shipped file and 1 that does not. The 8 include six on no list anywhere — `tiktoken`, `esbuild-wasm`, `web-tree-sitter`, `yoga-wasm-web`, `tesseract.js-core` and `@jimp/plugin-print` — which is the argument for detecting over listing: each of those compiles clean today and dies on first use, and none was going to be found except by someone hitting it. `tiktoken` was confirmed end to end: before, `Error: Missing tiktoken_bg.wasm`; after, output identical to plain Node.

The one false positive was `fontkit`, and closing it is what the scan's reachability rule exists for. Its `src/opentype/shapers/*.js` build paths from `__dirname`, but `main` and every `exports` entry name `dist/`, which inlines those tries — so Node never loads the convicting files. A top-level directory is now skipped when **nothing published names it and no entry file so much as mentions it**; the second condition is what makes this safe, since a package that requires `./src/x` from its `dist/` bundle keeps `src/` scanned. The check is textual on purpose: a mention inside a comment keeps a directory scanned, which is the direction to be wrong in, because over-scanning costs one package's tree-shaking while under-scanning ships a binary that fails on a user's machine. Measured on the case that motivated it, `fontkit` goes from 131 scanned files to 3, while date-fns `_lib`, restructure `src`, iconv-lite `encodings` and better-sqlite3 `prebuilds` are each mentioned and stay in. Across a 200-package tree the set of packages ejected is **identical** before and after: it changes how much of a package ships, never which packages ship.

Three narrowings each removed a package that works fine, and all three are load-bearing. The base expression must be handed to something that BUILDS a path, or `ejs` ejects on the `__filename` token it concatenates into template source it is compiling. A dependency's own `bin/` and `scripts/` are skipped, or `ejs` and `mathjs` eject on a CLI reading its `usage.txt` — which an importing application never loads. And license and notice files are not payload, or one `ThirdPartyNotices.txt` ejects a package that reads nothing.

What it still cannot see is the other half of the list: a package that names another module by a string it computes. `keyv` picking a backend from a connection string, `config` requiring a dependency it never declares, `thread-stream` starting a worker from a path it is handed — none reads a shipped file, so no amount of asset detection reaches them. Those stay curated.

### Modules a package loads by a name it builds

`require("./rules/" + name)` looks beside the module that asks, where a bundle has nothing. A name whose folder is fixed is settled at build time: every file it can load is bundled, and the call becomes a lookup among them (see [[commands/compile-architecture]]).

What is left ships the package as files. That is a name with too little fixed text to tell which files it means, such as `require("./" + name)`, and `require.resolve("./loader")`, which asks for a path rather than for the module. A UMD file is a third: it gives a function its `require`, and a `require("./part")` in there is a plain call to the bundler. [[crates/nub-cli/src/compile/own_files.rs#looks|The rule]] needs both of these:

- The name starts with `./` or `../`, in the call itself, in the variable the call uses, or in what the module gives a function that passes it to `require`.
- It leads to something the package ships, outside any `node_modules`.

An `import()` of a name the package works out ships it whatever the name starts with. The bundler can't follow the call, and in a bundle it would be right from no folder (see [[commands/compile-architecture]]).

For a `require`, a name that starts any other way says nothing about whose file it is. Express calls `require(mod)` with the extension of a view, to find an engine the application chose, and nearly every program that uses Express never gets there. One that does names the engine: see [[design/compiled-executables#Compiled executables#Bundle everything possible, and no more#What travels with a package that ships as files]]. The build stays silent about such a call, because a line about it would appear for programs that work.

The question is asked of the modules that reached the output. A command-line tool that a package ships and the program never imports doesn't count.

### A package that is asked for by path

`require.resolve("font/files/a.woff")` and `import.meta.resolve` give a path. The bundle holds the package and no folder for it, so the lookup fails. What the build does depends on who asks:

- A package that asks while it loads, outside a `try`, ships as files with everything it depends on.
- When a module of the program asks, outside a `try`, the package it asks for ships.
- `try { require.resolve("dep"); … }` only wants to know whether the package is there. When the same module loads that package by its name, the bundle has it, and the lookup succeeds.

Every other lookup of an installed package finds nothing. That is right for a package that then falls back, and for one that never gets there, so the package stays in the bundle and the build names the place, with the `--unbundled` that ships it. [[crates/nub-cli/src/compile/own_files.rs#Ask]] is what is kept of a lookup.

### A tool compiled from `node_modules`

`nub compile node_modules/tool/bin/cli.js` makes an executable of an installed tool. The tool is bundled like any program, and has to work as one: it reads the version from its own `package.json`, or asks whether it was the file that was started.

When a rule here says that its package has to ship as files, the bundle holds nothing but the start. [[crates/nub-cli/src/compile/bundle.rs#compile_start_source]] sets `process.argv[1]` to the tool's file in the payload and hands over to `Module.runMain()`, so `require.main`, `__dirname` and the manifest beside the file are what they are under Node. The start is at the top of the program's files, beside `node_modules`. A file of the package that `--include` ships is in the package's folder there.

Two more things ship a package that holds the entry. They would say too little about any other:

- A file lies beside one of its modules, and that module holds the file's name and asks where it is itself. TypeScript picks the libraries it loads from a table that way.
- It uses a package that works out what it imports. That one can look for the tool, from the file that was started.

A tool with a TypeScript entry is bundled in any case, since Node takes no types off in `node_modules`.

An `import()` can be kept from every compiler: `new Function("name", "return import(name)")`. A call of such a function counts as a `require` of a file of the package's own, and a package with one ships with everything it depends on.

### A dynamic import carrying import attributes

An `import()` that says how its file is read is refused at build time, unless it says `{ with: { type: "json" } }` of a `.json` file, a package or a `#name`.

It is the one case where the bundler does half the job and the half it skips is invisible until the binary runs on another machine. The bundler FOLLOWS the import and emits the module, then leaves the original specifier in the output. The payload gains an orphan chunk nothing names, the call resolves against the extraction directory at run time, and the file is not there — after a build that reported success. The static form of the same import is bundled correctly, which is what the diagnostic points at. `--allow-dynamic-import` keeps it as written, and the binary then resolves it from the directory it is started in.

JSON is the exception because Node takes it in no other form. The call leads to a module of the build's own, whose default export is the file's value and which has no other, as in Node: [[crates/nub-cli/src/compile/import_calls.rs#ImportCalls]].

### Data formats the runtime and the compiler both read

Nub's runtime loads `.jsonc`, `.json5`, `.toml`, `.yaml`, `.yml` and `.txt` as data imports, and the compiler reads the same table rather than restating it.

The five the bundler does not handle natively are parsed at build time and inlined as a JavaScript literal, so no parser reaches the artifact. How that stayed one implementation rather than two is [One parser, not two](#one-parser-not-two).

**Superseded.** These five formerly failed the build, and this section recorded that as an open gap — a program that ran under `nub` could not be compiled.

## When Nub gets it wrong

Two flags override the decision, because no detector reaches every package:

```bash
nub compile app.ts --unbundled some-package   # ship it, but do not bundle it
nub compile app.ts --bundled some-package     # bundle it after all
```

Both name a package, and cover every subpath of it: `--unbundled p` leaves `p/bin/run.js` out of the bundle too. A data file reached by a subpath, such as `p/package.json`, is still inlined.

Use `--unbundled` for a package that loads a file by a path it builds at run time and is not yet recognised. Use `--bundled` for the reverse — a package needlessly ejected, which costs startup and size while failing nothing.

Neither is `--external`, which leaves a package out of the binary entirely, to be resolved on the machine that runs it.

## Cross-compilation

Building for another platform is bounded by one fact: **an installed dependency tree holds the build machine's binaries.**

- A package shipping prebuilt addons for several platforms contributes the one matching the target; the rest are dropped from the artifact.
- A package with no addon for the target fails the build, naming the platform found, the platform wanted, and the install that puts the target's package beside this machine's.

Both halves matter. Rejecting every foreign addon fails ordinary packages, since a package carrying a Windows prebuild beside a macOS one is perfectly healthy. Skipping every foreign addon ships a package with nothing loadable and defers the failure to the user's machine.

The rule is about the whole dependency closure, not one package. Where `better-sqlite3` keeps every platform's prebuild in a single directory, a napi-rs package puts each platform in its own sidecar — so `@img/sharp-linux-arm64` contains only a Linux addon and is simply not the sidecar a macOS build uses. Judging each package alone made the failure exactly backwards: installing the target's sidecars, which is what a cross-build requires, then failed every build including one for the host.

A sidecar that rules the target out is dropped whole rather than merely stripped of its addon, because most of one is the shared library beside the addon. `os`, `cpu` and `libc` are the same fields npm and pnpm read to decide whether to install an optional dependency, so the package states the answer itself: `@img/sharp-darwin-arm64` declares `os: ["darwin"]`, and the musl build adds `libc: ["musl"]`. Absent fields mean it runs anywhere. For sharp this is the difference between 52 MB and 38 MB.

Where pnpm or yarn is the incumbent, its `supportedArchitectures` setting installs a foreign dependency tree. Other projects can name the platforms for one install:

```bash
nub install --os current,linux --cpu current,arm64 --libc current,musl
```

`current` keeps this machine's own packages. An install removes the platforms it isn't told of, and the next build for this machine would then be the one that fails.

If no prebuilt exists for the target, install on that platform, usually in a container.

Verified by building on macOS and running the result on Linux and on Alpine. A package shipping prebuilts for eight platforms contributed only the ones matching each target, and the artifact ran there unmodified. The 122-package application above cross-compiles the same way and runs on a Debian image with no Node installed, and on Alpine.

A glibc build and a musl build of the same addon are indistinguishable from the ELF header, which records machine and operating system but not which C library. Both therefore satisfy a platform check, both travel, and the loader picks whichever it finds first — on Alpine that was the glibc one, which cannot load. Nub tells them apart by the symbols they carry: a glibc build has versioned symbols such as `__cxa_finalize@GLIBC_2.17`, a musl build names `libc.musl-<arch>.so.1`. An addon carrying neither marker still travels, since refusing something merely unclassifiable would reject working packages.

### System libraries on the target

The binary carries its own Node, but Node and native addons link a few system libraries, and a minimal container image can lack them:

| target | typically needed |
| --- | --- |
| Debian, Ubuntu | `libatomic1` for a `--smol` program, from Node 25 on |
| Fedora, RHEL, Amazon Linux | `libatomic` for a `--smol` program, from Node 25 on |
| Alpine | `libgcc`, `libstdc++` |

Node's glibc builds link `libatomic.so.1` since 25.0.0 for one function, `__atomic_compare_exchange`. Compilers ship that library, base images don't. So a program that carries such a Node also carries the function, and starts on a stock Debian, Ubuntu, Fedora or Amazon Linux image:

- **The library.** The launcher has one with that function in it, written from the function's description (`crates/nub-launcher/src/libatomic.c`). [[crates/nub-launcher/src/libatomic.rs#for_node]] puts it beside the Node it unpacks, only where the system's loader finds no `libatomic.so.1`. A native addon can need functions that this one lacks, so a system's own library always goes first. Every start asks the loader again, and a Node with the library beside it has a cache folder of its own.
- **The place to look.** The build gives Node [[crates/nub-cli/src/compile/libatomic.rs#prepare|its own folder as a search path]]: one entry in a table of the file and one string in unused space. The file keeps its length and its code. A variable such as `LD_LIBRARY_PATH` would do the same, and every program started from this one would inherit it.
- **The check.** The build reads which functions Node takes from the library. If a later Node takes another one, Nub changes nothing in it, and the build says what the target needs.

So such a program has a launcher. A single executable is Node itself, and the loader ends it for the missing library before any of its code runs.

Two kinds of program still need the library from the system, and the build says so:

- **One that gives up root's rights.** After `process.setuid()` it can't read what root unpacked, so it could load no further chunk and start no worker or fork. [[crates/nub-cli/src/compile/inline.rs#gives_up_rights|The build looks for such a call]] in the bundled code and then keeps the program a single executable, a file that every user can read.
- **One with a native addon that links `libatomic.so.1` itself.** It can need any function of the library.

A child that a root program forks with a `uid` of its own isn't seen by the build. It can't start the Node that root unpacked, and the program gets `EACCES`. It can in [[compile-architecture#Runtime path#Where no folder can hold Node|an image that holds the unpacked files]] where every user can read them, and with `--target 24`, which keeps the program a single executable.

Nub's own files ask for less than Node does. On both architectures they link only glibc's own libraries and `libgcc_s`, and start on glibc 2.18, where Node's builds need 2.28. The release builds them in a container with an old glibc, because a build on a newer system asks for that system's symbol versions. `scripts/elf-needs.mts` reads both facts out of every glibc file: in the release before anything is published, and for x64 in `compile-native.yml` on a pull request.

On Windows, Nub's own files need nothing that a stock system lacks. Rust loads the Visual C++ runtime from `VCRUNTIME140.dll` by default, and a fresh Windows Server doesn't have it, so every Windows build links that runtime in (`.cargo/config.toml`). The native addon still takes its C library, and with it the heap, from Windows, because it runs inside Node beside other addons. `scripts/pe-imports.mts` reads the DLLs out of every Windows file: in the release before anything is published, and on a pull request.

When the Node a launcher starts cannot run because a library is missing, Nub names the library and the package that provides it rather than passing the loader's message through. [[crates/nub-cli/src/compile/mod.rs#libatomic_warning|The build says it]] where it knows that the target needs `libatomic`, with the command per distribution and the newest Node line that does without. The list is the one the runtime uses for the same question ([[research/node-version-discovery]]), so it ends in one place when Node carries the library itself.

An addon that lacks another library is reported by Node, which names the library but not the package to install — the failure happens inside a process Nub has already handed control to.

## Verification

A compiled artifact is exercised by deleting `node_modules`, running the binary from an unrelated directory, and checking its output:

```console
$ rm -rf node_modules
$ cd /tmp && ./app
ok
```

`sharp` is the demanding case. Its addon lives in one package and the shared library it links against lives in another, so it only works if both are present at the paths they were installed to — which is what shipping packages in place provides. Compiled on macOS for Linux, with the Linux sidecars installed, the artifact runs on a Debian image with no Node present.

Two harnesses under `tests/compile-corpus/` do this continuously. One varies **which package** is compiled, across pure JavaScript, node-gyp, node-pre-gyp and napi-rs packages. The other varies **the shape of the tree** it sits in — a nested duplicate version, a scoped package, a symlinked workspace member, an isolated install, a peer dependency, and a package that reads a data file. The second axis is the one that finds path defects, because it inspects the payload rather than only running the artifact: a tree shape can produce a collision that no ordinary package would, and the binary still exits 0 printing the right answer.

The package corpus requires a successful plain-Node control and compares complete stdout on both cold and warm launches, with source and dependencies hidden. Its SQLite fixture verifies rollback and persistence after reopen; its Express fixture sends an HTTP request to the compiled server.

The Windows native-package and data-package gates keep their fixtures and extraction caches under the runner's user profile. Shared temporary-directory ancestors can fail the launcher's cache-safety checks, causing extraction to fall back to a different cache than the gate inspects.

### Platform coverage

Nub publishes eight targets. Each is verified by building an artifact and running it, rather than inferred from a sibling that shares an operating system or an architecture.

Two gates do this, and they are not the same gate. The table below is the **development loop** — what a macOS host can reach itself. The **release gate** is separate and stricter: `release.yml` compiles and runs a fixture for all eight targets, each on a runner of that architecture, before anything publishes. There is no Rosetta and no cross-built leg in it — `darwin-x64` runs on `macos-15-intel`, `linux-arm64` on `ubuntu-24.04-arm`, and the two musl targets in Alpine containers on the matching host. The fixture loads a real `.node` addon, and the macOS legs assert `Signature=adhoc` through `codesign`.

Between releases, `compile-native.yml` covers five of the eight on every push — `darwin-arm64`, `linux-x64`, `win32-x64`, `win32-arm64`, and `linux-x64-musl` through a container. The remaining three are gated at release only.

| target | how the development loop verifies it |
| --- | --- |
| darwin-arm64 | native, plus the native-islands gate |
| darwin-x64 | cross-built, run under Rosetta, signature checked |
| linux-x64, linux-arm64 | cross-built, run on an image with no Node installed |
| linux-x64-musl, linux-arm64-musl | cross-built, run on Alpine |
| win32-x64 | native on CI, including a renamed host binary, an ejected addon and an ejected data file |
| win32-arm64 | native on a Windows-on-ARM runner |

One of these cannot be reached from a macOS development host, which is why it is on CI rather than in the local loop: a Windows-on-ARM launcher needs a toolchain that host does not have.

The arm64 Windows job asserts the architecture it landed on before it does anything else. A runner labelled for one architecture and provisioned as another would otherwise report a pass for a target that was never exercised, which is the failure this whole section exists to rule out.

### The two shapes, and what `--smol` trades away

Both shapes are exercised across the same four kinds of package — one loading a native addon, one reading a data file, one reading a WebAssembly module, and one pure JavaScript. Each artifact must reproduce the program's output on plain Node.

| what the program uses | embed | `--smol` |
| --- | --- | --- |
| a native addon | 30.6 MB | 3.6 MB |
| a data file | 33.0 MB | 5.9 MB |
| a WebAssembly module | 30.9 MB | 3.9 MB |
| pure JavaScript | 28.1 MB | 1.1 MB |

The difference is the compressed Node, so it is roughly constant and dominates every artifact that is not itself large.

**Those are the sizes of the file you ship, and they are not the size of what the artifact occupies once it runs.** The embedded Node is stripped and compressed at about 5:1, so an embed artifact that is 27.9 MB on disk expands to roughly **102 MB** in the extraction cache on its first run — almost all of it the decompressed Node, and the program itself a rounding error beside it. Quote the two numbers together. A runtime that carries its interpreter uncompressed has a larger artifact and no expansion, and comparing only the shipped file flatters the shape that defers the cost. `--smol` is the shape with no such asterisk: **under 1 MB** shipped, because the Node is neither carried nor expanded — it is the machine's own.

What `--smol` trades away is only visible on a machine that has no Node, which is also the machine the shape exists for. Built on macOS for Linux and run on an image with no Node installed:

- With `curl` or `wget` present it provisions a Node and runs, native addon and all.
- With neither, it refuses and says so, naming the two commands and pointing at the embed shape, which needs no download.

That is the whole trade: a binary an order of magnitude smaller, in exchange for a first run that reaches the network. An embed artifact carries everything and never does.

## Carrying Nub's own augmentations into the artifact

A compiled binary has to reproduce what `nub <file>` does, not merely what `node <file>` does — otherwise compiling a program silently removes the runtime it was written against.

The augmentations reach an artifact through **three** mechanisms, chosen per augmentation by when the information is available.

| kind | examples | how it travels |
| --- | --- | --- |
| **Transform-time** | TypeScript, JSX, decorators + metadata, data-format imports | the bundler applies it; the result is in the payload |
| **Polyfill** | Temporal, URLPattern, float16, browser-shape Worker, navigator + locks, the `abort-controller` clobber | `runtime/compile-preamble.mjs` is bundled in; `__nub_compile_bootstrap.cjs` hands it the builtin accessors it needs, as a `--require` preload when the payload reaches `child_process` or a worker and otherwise from a path the launcher passes in the environment. A polyfill the target has natively is stripped from the bundle; one it lacks (Temporal, URLPattern, Float16Array) is installed as a lazy global whose package evaluates on the first read, never at start. On a target with Node's compile cache (22.1+) the chunk is shaped so the cache holds the runtime's startup functions after the first run, rather than their being compiled from source on every start |
| **Node flag** | `--experimental-sqlite`, `--experimental-websocket`, `--experimental-eventsource`, `--experimental-webstorage`, `--experimental-wasm-modules`, `--enable-source-maps` | **computed at RUN time by the launcher**, through the same `flags::compute_inject_flags` the `nub` CLI uses |

The third row is the one worth stating plainly, because baking it would be the obvious wrong answer. Which flags a Node needs is a function of its VERSION, and for `--smol` the version is not known until the machine that runs the binary is known. So the launcher links `nub-core` and asks the same policy at startup, against the Node it is about to spawn. A build-time snapshot would be wrong for `--smol` and would rot for embed the moment the flag bands moved.

`--node-options` is a separate thing from all of this and is not an alternative to the `NODE_OPTIONS` environment variable. The two serve different people: the variable belongs to whoever RUNS the binary and is already honored at startup; the flag belongs to whoever BUILT it, for a program that cannot work without an option its users cannot be expected to set. All three sets apply, in order — computed, then baked, then the runner's.

### The syntax level travels too

A transform is not only about what the source *is*; it is also about what the target can PARSE. Getting that wrong produced this failure class in its purest form: a green build, and a `SyntaxError` on the user's machine.

`nub <file>` transpiles to `es2022`, which down-levels `using` and `await using` into the `usingCtx` helper because Node 22 cannot parse the declaration at all. The bundler was originally given no syntax target, so it emitted whatever the source used and a Node 22 artifact died — an augmentation the runtime made and the compiler did not.

The target names an **ES year**, not the target's Node version, and that is not the weaker choice — it is the only one that works. Oxc's `EngineTargets::from_target` inserts a default ES engine beside whatever you name, and its feature lookup returns on the ES entry as soon as it encounters one, so a bare `node22.15` parses, is accepted, and lowers nothing.

It is also not gated on the target version. Matching the runtime unconditionally is what makes the guarantee hold in the direction that matters: there is no Node for which the compiler lowers *less* than `nub <file>` would. The cost is one small helper on a target new enough not to have needed it.

### Verified by differential, not by reading

Each augmentation is a fixture run twice — once as `nub <fixture>`, once as the compiled artifact — and the two outputs compared.

Locally it is run against Node 26.5 and again against 22.15, the band where the flag injection is load-bearing rather than redundant. The 22.15 leg needs its own positive control: on plain Node there, `EventSource`, `vm` modules and Web Storage are all absent, which is what makes the artifact reproducing them evidence rather than coincidence.

Continuous integration runs one version, not the band — the harness takes the runner's own Node and writes it into `.node-version`, so the plain-Node control, the reference run and the artifact are the same build with nothing to provision. It runs both shapes there, since `--smol` computes its flag set against a version the build never saw. The two-version sweep therefore remains a manual step, and the lower band is the half that goes unexercised between releases.

Named fixtures can only test what someone thought to name, and `compile-preamble.mjs` is a second implementation of what the run-time preload installs — so the failure to expect is it falling behind quietly, one global at a time. One fixture therefore names nothing: it digests every own property of `globalThis` plus the members of the builtins Nub patches rather than replaces, and the harness compares that digest against the reference run. A polyfill added to the preload and not the preamble fails it without anyone having predicted the polyfill. Measured today the two agree exactly — 22 additions over plain Node on 22.15, 9 on 26.5, none missing and none extra.

### One parser, not two

Data-format imports are transform-time, and the compiler must not grow a second implementation of them. Two parsers behind one syntax would let a document mean different things depending on whether it was run or compiled.

The runtime already parses YAML, TOML, JSON5 and JSONC **in Rust**, through `nub-native`'s `yamlToJs`/`tomlToJs`/`json5ToJs`/`jsoncToJs`, with the JavaScript libraries only as a fallback when the addon is missing.

So the four parsers and their depth and alias-expansion guards move into a small crate both sides depend on: `nub-native` keeps its `#[napi]` wrappers, and the compiler's loader plugin calls the same functions. `nub-native` is its own workspace, but the shared crate is a sibling under `crates/` rather than beneath it, so an ordinary path dependency reaches it from both. The extension table stays the runtime's — the compiler reads it rather than restating it, so the two surfaces cannot disagree about what `.yaml` means.

The crate shares the emitter as well as the parsers. Each parser's result is written out as the JavaScript expression the module's default export is, and `import`, `require()` and the compiled bundle all evaluate that one text. JSON could not be the interchange: it has no form for NaN, -0, an integer past 2^53, a date, or an own `__proto__` key.

## What deliberately does not survive

Erasability is a claim about the program's own behavior, not about every surface the `nub` command has. Four things are absent from an artifact by construction, and naming them is the point — an unlisted absence is indistinguishable from a defect.

**The `nub` command itself.** The package manager, `nub node` version management, `nub upgrade`, `nubx`. An artifact is the user's program, not a copy of the CLI that built it.

**Watch-mode surfaces.** `import.meta.hot` is a committed type-only shape that no Nub run defines. It is `undefined` in an artifact and in an ordinary `nub app.ts` alike, so the artifact matches the reference run exactly and an `if (import.meta.hot)` guard behaves identically either way. This is not a compile-specific gap.

**Configuration read at run time.** Covered in full by strict compilation below: every config surface is honored when the artifact is BUILT and read by nothing when it runs.

**A child process started from a path the compiler was not told is code.** A `Worker` is a second entry point and is treated as one — `new Worker(new URL(…, import.meta.url))` becomes a real chunk behind a generated wrapper, so the worker thread gets its TypeScript transpiled and the preamble installed inside the thread. Verified on Node 22.15, where a raw worker source would not run at all: `enum` erased, `Temporal` and `reportError` both present in the thread. Bun documents the same case as one it does not yet handle.

`child_process.fork(…)` is the shape that does not get this, and the difference is information rather than effort: `new Worker` names its argument as code, while a path handed to `fork` is a string that the compiler cannot distinguish from a path to data. Such a file is embedded as a **data asset** — shipped verbatim, never transpiled, its own imports resolving against an extraction directory with no `node_modules` — so reading it works and executing it does not, and a forked child runs without the augmentations its parent has. The build says so, naming the file and pointing at the `Worker` shape that is bundled properly. Chasing the general case means statically resolving arbitrary spawn arguments, which is unbounded; the warning is the deliberate stopping point.

**Node version selection.** The version is decided at build time — from the project's pin — and an artifact does not reconsider it. That is worth stating for `--smol` specifically, since it is the shape that finds a Node at run time and could plausibly have consulted the ambient project: a `--smol` binary built against 26.5.0 and then run inside a directory pinning 24.18.1 still reports `26.5.0`. The pin is an input to the build, never to the run.

### The self-identification marker is withheld

`process.versions.nub` means "Nub's augmentation is active in this process" — that is the contract the runtime's own tests pin, and it is why `--node` and `NODE_COMPAT` both withhold it. A compiled artifact withholds it too.

That is a genuine fork rather than an oversight, because the artifact's augmentations really are active: the fixtures reproduce 22 polyfilled globals on Node 22. A library feature-gating on the marker therefore takes the plain-Node branch inside a compiled binary and gives up capability that is actually present. The other reading still wins — a compiled artifact is a standalone program running on stock Node, not a `nub` process, and the marker exists to detect the latter. Anything gating on it should feature-detect the capability instead, which gives the same answer either way. A fixture pins the difference so it cannot drift back silently.

### Binary asset imports stay compile-only

The compiler gives twenty-three extensions a default the runtime does not accept, so `import icon from "./icon.png"` runs inside a binary and throws `ERR_UNKNOWN_FILE_EXTENSION` under `nub app.ts`. The asymmetry is deliberate, and looks like a gap.

The twenty-three are `.md` as text, plus twenty-two binary ones — images, fonts, media, wasm, `.zip`/`.bin`/`.pdf` — as a path.

Teaching the runtime the same defaults was considered and declined for three reasons. There is already a portable way to reach these files — `readFile(new URL("./icon.png", import.meta.url))` returns the same bytes under `nub` and inside a compiled binary, verified including with the source tree deleted, because the URL form is what the compiler embeds. Adding an import spelling would be a second mechanism for something that has one. And the two sides are not symmetric in what they owe: a bundler must decide something for every import it meets, so a default beats an error, while a runtime that resolves `./icon.png` to a path string is inventing module semantics no specification describes.

What that leaves is a real cost — the failure lands during development, before anyone reaches a build — so the compile docs say plainly that these extensions are compile-only and point at the URL form. Reversing this is a small change if the ergonomics turn out to matter more than the duplication.

### No public "am I a compiled binary?" API

Bun ships `Bun.isStandaloneExecutable`, and the equivalent was considered and declined. The reason is architectural rather than a matter of taste: what makes a program need to ask is usually a virtual filesystem, and Nub does not have one.

A VFS is where a path that worked in development stops resolving once bundled. Nub extracts real files and sets `process.execPath` to the binary, so the branch a Bun program writes here mostly has nothing to select between.

Anyone who genuinely needs the answer already has it, and the correct form is an identity test rather than a presence check:

```js
const standalone = process.env.__NUB_COMPILED_EXEC_PATH === process.execPath;
```

Presence alone is wrong because the variable is inherited: a `child_process.fork` child of a launcher artifact sees the parent's value while its own `execPath` is the extracted Node, so it would claim to be a standalone executable. Comparing the two is `true` only in a process that runs from the binary's own file. A child of a single executable is one, whatever script it runs. The variable stays underscore-prefixed and undocumented on purpose — it is the launcher's private identity channel, carrying semantics beyond a boolean (an empty string means explicitly-not-compiled, and a `Worker` recovers it from cloned state instead), and publishing it would freeze all of that as a compatibility contract to serve a need nobody has yet reported.

### Strict compilation

The policy in one line: **every configuration surface is honored when the artifact is BUILT, and read by nothing when it runs.** A compiled program's behavior is a property of the binary, not of the directory someone happens to launch it from.

A program takes from the project's `nub.jsonc` what `nub <file>` would run it with: `conditions`, `tsconfig`, `loader`, the JSX and decorator fields, and `nodeOptions` and `v8Flags` as options of its Node. An option on the command line comes before the field. `loader` is for the project's own files, and a file of a package keeps what it is without the field. `--loader` is for both. The global `nub.jsonc` doesn't count, unlike for `nub <file>`: it holds one person's settings, and two people, or a laptop and CI, would build different programs from one project. For the same reason a compile inside a script reads the file itself and doesn't use what the `nub run` around it resolved. The build names what it leaves out: `preload`, and a Node option that reads a file or waits for a debugger, because neither would find on another machine what it finds here. `envFile`, `prefix`, and `nodeExecutable` say how a program is started where `nub` is, and stay there. Under `nodeCompat` nothing is taken, as nothing is under `nub <file>`.

This is worth stating as a policy rather than leaving as an accident, because the obvious alternative is what a neighbouring tool shipped and then regretted. Bun's compiled binaries autoload `.env` and `bunfig.toml` at run time, with `tsconfig.json` and `package.json` behind opt-in flags, and its own documentation says the first two "may also be disabled by default for more deterministic behavior" in a future version. Nub takes that endpoint directly and offers no opt-ins in either direction — a flag that reintroduces run-directory dependence is the thing being avoided, so there is no flag.

Verified by running an artifact in a directory carrying a hostile `.env`, `tsconfig.json`, `package.json`, `nub.jsonc`, `.npmrc` and `.node-version` at once: a `.env` that would inject a variable, a tsconfig that would change the JSX and target settings, a package.json redirecting `main`/`exports`/`imports`, and a Node pin naming a different version. The output is identical to the same binary run in an empty directory. The `nub` CLI in that same directory does read `nub.jsonc` and fails on it, which is what makes the artifact's silence evidence rather than coincidence.

One caveat belongs here, because it is a real way to make a binary fail to start and it is Node's rather than Nub's. An artifact whose payload reaches `child_process` or a worker bootstraps through `--require`, and Node synthesizes that preload's parent module at the current directory — so a **malformed** `package.json` sitting there fails resolution with `ERR_INVALID_PACKAGE_CONFIG` before any user code runs. Plain `node --require <anything>` in the same directory fails identically with no Nub involved, and a *valid* `package.json` of any shape has no effect. Inherited Node behavior with a narrow trigger, not configuration being read. An artifact that bootstraps from the preamble instead has no preload and starts normally there (verified with a `{` for a `package.json`: the `Worker`-mentioning binary dies with that code, the plain one prints its output).

## Startup

Compare a compiled artifact against running the same bundle on an installed Node, rather than against an empty script: an empty script measures Node's floor and charges Nub for work the application would pay under any bundler.

Measured on a hello-world program, warm, taking the minimum of 120 runs:

| | |
| --- | --- |
| `node -e 0` | 31.3 ms |
| a neutral bundle on installed Node | 33.3 ms |
| the same program's bundle on installed Node | 38.0 ms |
| the compiled artifact | 45.3 ms |

The artifact costs 12.0 ms more than the neutral-bundle row, and 7.3 ms more than the same program's own bundle — the launcher's cache verification plus loading the Node image it hands control to. Two costs that used to sit in that gap are gone: on Unix the launcher replaces itself with Node via `exec` instead of starting a second process and forwarding signals to it, and an artifact whose module graph is fully bundled — no `--external`, no retained computed `import()`, no verbatim payload file — skips the V8 syntax flags, which when non-default at startup make Node reject its embedded builtin code cache for every internal module compiled afterwards. (Measured while `--js-defer-import-eval` still rode argv; it has since moved to a runtime flip that a program without the syntax never triggers, so on the run path the cost is gone for such programs too.) Node's own startup accounts for most of the remainder and is not something Nub can reduce: the artifact runs stock Node.

That overhead is close to fixed, so hello-world is the worst case for it. The 122-package application starts in about 88 ms, where the extra work is the application's own modules rather than anything the launcher adds. Read the table as a floor the artifact pays once, not as a proportional cost.

### Build time

Compressing the embedded Node dominates a build. It is done in parts, side by side, and takes about eight seconds for a ~113 MB Node on eight CPUs. Only the first build for a Node version and target pays it.

The compressed bytes are cached under the hash already computed for them, and a cached build produces a byte-identical artifact.

Lowering the compression level is the obvious alternative and is not taken. It would compress several times faster for about a tenth more artifact, and decompression is level-independent so it would cost nothing at run time — but artifact size is what this design is best at, and caching wins the build time without spending any of it.

No cache helps with the program's own files, which change from build to build. They get zstd 18, JavaScript zstd 17, or Brotli 9 when a `--smol` program runs from memory. zstd 19 takes up to a third longer and makes an executable at most 0.6% smaller. zstd 17 makes a `--smol` one with large addons or data files 2% to 14% larger. Brotli 11 makes one at most 1.5% smaller and takes 15 times as long, which for a program with a few large packages was most of the build. A file over 16 MB, such as a large native addon, is compressed in 8 MB parts side by side, as Node is.

For JavaScript, zstd 18 takes a third longer than 17 and saves less than 1%. Code over 4 MB is cut into 2 MB parts where the executable carries a Node: the 8 MB of TypeScript then take a quarter of the time, and the file grows by 0.2%. A `--smol` file would grow by 3%, so there the code stays in one piece.

Preparing the Node costs over a second more: it is hashed, stripped, and started to see that it still works. The result is the same each time, so [[crates/nub-cli/src/compile/kept_node.rs#dir|a build keeps it for the next one]], under a name that covers the version, the target, the kept languages, the installed Node, the strip tool, and the version of Nub. A build checks its hash before using it, and prepares the Node again if it doesn't match.

A package that has to ship as files is sometimes found only once the bundler knows which modules the program uses, and then the bundle is made again without it. [[crates/nub-cli/src/compile/native.rs#Early|That question is asked]] before the bundler finishes its output, and minifies it under `--minify`, so the first bundle is never finished. When the answer is that nothing has to leave, the packages beside the bundle are placed while the bundler goes on.

### The first run is the expensive one

Those figures are warm — the cache is already populated. The first run of an **embed** artifact also decompresses its Node and then executes that freshly written file for the first time.

On Linux the whole first run costs between one and three hundred milliseconds, depending on the number of CPUs; on macOS it is closer to a second, because the system validates a newly written executable before running it. `--smol` carries no Node, so its first run is close to its warm one.

That matters wherever the cache is not reused. A developer pays it once; continuous integration, containers and short-lived serverless instances start from an empty cache every time and pay it on every run. `--smol` is the shape for those, provided a compatible Node is present or can be provisioned.

So in a container the first start is the one that counts. With Node 26, a one-line program takes 115 ms there on eight CPUs and 260 on one, and an Express server 190 and 330. Later starts take 30 and 65. An image whose build ran the program once [[compile-architecture#Runtime path#Where no folder can hold Node|holds the unpacked files]], and its containers have only later starts.

Decompressing the Node takes between 60 and 200 ms of it, because [[compile-architecture#Runtime path#Unpacking Node|up to four CPUs share the work]]. No start [[compile-architecture#Runtime path#Files that never reached the disk|waits for the disk]]. The rest is the first execution of that file, which is paid by whichever code runs it first — so moving work around inside the launcher does not reduce it.

V8 startup snapshots do not help. An empty snapshot measured slower than no snapshot, because Node already applies its own built-in snapshot and the extra blob is another large file to read.
