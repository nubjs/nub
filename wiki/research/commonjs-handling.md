# Research: CommonJS handling — what stance Nub should take

**Status:** 2026-05-18.

## Contents

Section links, in reading order — the live question, Node's current resolution rules, the measured breakage, how other runners behave, five candidate stances, and the recommendation.

- [Why this question is live](#why-this-question-is-live)
- [State of play in Node](#state-of-play-in-node)
- [Quantified ecosystem breakage](#quantified-ecosystem-breakage)
- [How the neighbors handle it](#how-the-neighbors-handle-it)
- [Five candidate stances for Nub](#five-candidate-stances-for-nub)
- [Recommendation](#recommendation)
- [Sources](#sources)

## Why this question is live

Nub is a Rust orchestrator over the user's installed Node — the soft-fork direction was abandoned 2026-05-18 — so every Nub behavior is mechanically a wrapper around what Node already does.

The wrapper is installed via `registerHooks`, `--import`, `--require`, env, or N-API. **Anything Nub does about module format must be expressible through the surface Node already exposes**, and anything that changes interpretation of an existing file risks breaking the trust contract ("code that runs on Node also runs on Nub").

CommonJS-vs-ESM is where the cheapest quality-of-life wins live for a TS-first runner, and also where a runtime that gets too clever does the most ecosystem damage.

## State of play in Node

Node has already taken every load-bearing decision here: an explicit `"type"` wins, syntax detection covers the typeless case, an ESM-by-default mode is not coming, and `require(esm)` is stable.

### `package.json` `"type"` is still authoritative — by design

Node 24's resolution for a `.js` file is, in order:

1. Extension wins (`.mjs` → ESM, `.cjs` → CJS).
2. Otherwise, walk to nearest ancestor `package.json`.
3. If `"type": "module"` → ESM; `"type": "commonjs"` → CJS.
4. If the field is absent → run **syntax detection** (default-on since v22.7.0); pick ESM iff ESM-only syntax is found, else CJS.

The third branch — explicit `"type"` — is non-negotiable, even in the face of contradictory syntax. A `.js` script with `import` syntax under an ancestor `"type": "commonjs"` parses as CJS and crashes with `Cannot use import statement outside a module`. That is the behavior Nub's planned wedge over vanilla Node targets, for **files Nub owns the load of** (`.ts`, `.tsx`, `.jsx`, plus transformed `.js`).

### `--experimental-detect-module` (Node 22.7+, default on)

Specifically scoped: applies only to files with `.js` or no extension **when** the nearest controlling `package.json` either does not exist or lacks a `"type"` field.

It does not override an explicit `"type"` and it does not touch `.cjs` / `.mjs` / `.ts`. Node parses the source, and if it sees any of the following, runs the file as ESM:

- `import` declarations (not dynamic `import()`)
- `export` declarations
- `import.meta` references
- Top-level `await`
- Lexical redeclarations of CJS wrapper bindings (`require`, `module`, `exports`, `__dirname`, `__filename`)

Nub asks the same question of a `.ts`, `.tsx` or `.jsx` file whose package does not say, with the same list, after dropping the imports and exports that only name types (`crates/nub-phantom-core/src/module_syntax.rs`). An `import type` beside a top-level `await` is an ES module, as it is on Node.

Stability marker is **1.2 (Release Candidate)** as of Node 24+. Maintainers explicitly removed the parallel `--experimental-default-type` flag in [PR #56092][pr-56092] (Nov 2024 Dublin collaborator summit), with the reasoning: *"Node.js will not be flipping the default module system anytime soon, if ever, now that the use case of 'run ESM syntax without needing to opt in' has been satisfied by syntax detection."* **Detect-module is the official answer; an ESM-by-default mode is not coming.**

### The ESM-by-default proposal — open, but stalled

[Issue #49432][issue-49432] ("New 'ESM by default' mode", filed by Geoffrey Booth, a Node maintainer rather than a community contributor) is still technically open but has effectively been retired.

The follow-on issue [#49494][issue-49494] (how to handle typeless `package.json`s under an ESM-first mode) catalogued the breakage paths — auto-patching deps' `package.json`, special-casing `node_modules`, applying the flip only to the entry-point package scope — and reached no consensus. The corresponding `--experimental-default-type` flag was implemented, then removed.

[Issue #50043][issue-50043] proposed the detect-module heuristic as a narrower alternative; that one **did** ship (as `--experimental-detect-module`, now default-on). It is the only component of the ESM-first vision that survived contact with the TSC: **detection over flipping**.

### `require(esm)` — stable, ships before Nub

[PR #51977][pr-51977] (407 reactions, the highest-reaction closed PR in the repo) added synchronous `require()` of ESM modules without top-level await.

Stabilized [end of 2025][joyee-blog] in v20.19.0 and v22.12.0, default behavior in v23+. Tracking issue [#52697][issue-52697] is closed.

Interaction with detect-module is clean: the format of the importing file and the format of the imported file are independent classifications. A CJS file can `require()` an ESM file detected by syntax; an ESM file can `import` a CJS file. The only remaining failure mode is `ERR_REQUIRE_ASYNC_MODULE` when the ESM target has top-level await — affecting ~0.02% of high-impact packages per Joyee Cheung's analysis.

**The dual-package hazard is largely gone in Node 24+**: users no longer need the old "compile to CJS for require, ship dual" workaround for libraries, which is the single biggest reason CJS-vs-ESM is less of a footgun in 2026 than it was in 2023.

## Quantified ecosystem breakage

The cleanest numbers come from [wooorm/npm-esm-vs-cjs][npm-esm-cjs], a continuously-updated crawl of high-impact npm packages (those most depended-upon, sourced from ecosyste.ms). **As of 2025-12-04, on 14,159 popular packages:**

| Bucket | Count | Share |
|---|---:|---:|
| CJS-only | 7,911 | 55.9% |
| Dual (ESM + CJS) | 2,947 | 20.8% |
| ESM-only | 1,779 | 12.6% |
| "Faux ESM" (claims ESM, ships CJS) | 1,522 | 10.7% |

The dataset is biased toward high-impact packages — small/abandoned packages skew even more CJS. Bun's blog cites 73.6% CJS share against a broader baseline; the wooorm dataset's 55.9% reflects faster migration in the heavily-used tail.

### What does that mean for Nub?

The relevant question is not what share of packages are CJS — Node 24 already runs them fine — but **how many real packages break if Nub treats `.js` files in typeless packages as ESM**. Estimating from the wooorm data:

- The 7,911 CJS-only packages are split between those that declare `"type": "commonjs"` and those that omit `"type"` entirely. Spot-checks of top-100 CJS packages (express, lodash, react, chalk@4) show the **vast majority omit `"type"`** — making them "typeless CJS." Express, the canonical example, has no `type` field; its `.js` files are CJS purely by Node's default.
- Conservatively, ~80% of the CJS-only bucket is typeless CJS: ~6,330 packages out of 14,159, or **~44.7% of high-impact packages**.
- If Nub unilaterally flipped to "typeless = ESM" for `.js` files inside `node_modules`, every one of those packages would break on the first `require` or top-level `module.exports` assignment in a file that lacks ESM-detectable syntax.

**That is ~45% of the dependency surface area.**

Applying a flip only outside `node_modules` drops the breakage dramatically — most application code there is either explicitly typed or new enough to be ESM — but it creates a confusing two-rule mental model (your own code follows one rule, deps another), and Node already covers that half via syntax detection.

**Outside the typeless-defaults question, the behavioral surface where Nub can be opinionated without ecosystem damage is small** — Node has already taken the load-bearing decision.

## How the neighbors handle it

Four other runners, and the axis that separates them: whether source syntax is allowed to override `package.json` `"type"`.

### Bun

Bun is ESM-first in spirit but CJS-respecting in practice; per [Bun's 2024 blog post "CommonJS is not going away"][bun-cjs-blog], its explicit position is that CJS is a first-class format, not a legacy to be phased out. Detection heuristic for `.js`:

- `.cjs` / `.mjs` extension wins.
- `package.json` `"type"` consulted next.
- For typeless ambiguous files: scans source for CJS markers (`module.exports`, `exports.foo =`, `require()` calls, free references to `__dirname`/`__filename`). Also added in 1.2: a `"use strict"` directive at top of file is treated as a CJS hint (because ESM is always strict-mode, the directive is redundant in ESM and ubiquitous in compiled CJS).
- ESM markers (`import`/`export`/`import.meta`) classify as ESM.
- Falls back to ESM when truly ambiguous.

Bun ignores `"type"` when source syntax is unambiguous — the same rule Nub plans for owned files, and the same divergence from Node.

### Deno

Deno is the most ESM-pure of the field. Native code is ESM-only; `.js` files imported by URL or local path are always ESM.

Deno 2.0+ added CJS support for npm packages specifically — Deno detects the package as CJS via `package.json` and runs it through a CJS loader internally, but **the loader is hidden from user code**. You don't write `require()` in your own `.ts` files; you `import` from `npm:express` and Deno does the right thing under the hood.

The `.cjs` extension also works for explicit CJS in user code as of Deno 2.1. Deno's static analysis of CJS modules was improved in 2.1 to not require `--allow-read` for many CJS packages.

The stance is the most opinionated possible: **your code is ESM, even when its deps aren't.** It works because Deno controls its own resolver and module graph, with npm interop a bolted-on compatibility layer whose complexity it absorbs. Nub is Node, with `node_modules` as a peer rather than a quarantined sub-graph.

### tsx

tsx uses `es-module-lexer` to detect ESM vs CJS for ambiguous files.

It records the result as `module-typescript` vs `commonjs-typescript` format strings to Node's loader. In a package with no `"type"`, tsx 4.23 runs a `.ts` file as CommonJS and compiles its `import` statements to `require()`, so `__dirname` works whatever the tsconfig says. Under `"type": "module"`, a CommonJS-syntax `.ts` file fails under tsx, while Bun and Deno run it.

### ts-node

ts-node defers entirely to `tsconfig.json` (`module`/`target` plus `module: NodeNext`/`Node16`) and `package.json` `"type"`.

It does no source-syntax detection, making it the most "Node-faithful" of the TS runners and the one most prone to the "explicit `type: commonjs` crashes a syntactically-ESM file" trap.

### Summary table

Six rows against three axes. Nub's syntax override is the only one scoped to the files it transforms; Bun's applies everywhere, and tsx's only where no explicit `"type"` exists.

| Runtime | Typeless `.js` default | Source-syntax override `"type"`? | Typeless `.ts` default |
|---|---|---|---|
| Node 22.7+ | Syntax detection (default ESM only if ESM markers) | No | CJS (no detection for `.ts`) |
| Bun 1.2+ | Syntax detection w/ richer heuristics | Yes | ESM unless syntax says CJS |
| Deno 2+ | ESM only | N/A (user code is always ESM) | ESM |
| tsx | ESM bias | Half — only when no explicit `"type"` | CJS, `import` compiled to `require()` |
| ts-node | Defers to tsconfig + `"type"` | No | Per tsconfig (CJS by default) |
| **Nub planned** | Node default for non-owned `.js`; syntax wins for owned files | **Yes** for owned files (`.ts`/`.tsx`/`.jsx`/transformed `.js`) | CJS when the tsconfig sets `module: commonjs`; else syntax wins, ESM fallback |

The TS-file column is the interesting one. Bun, Deno, and Nub treat unbuilt TS as ESM by default, because modern TS is written ESM-shaped. A tsconfig that sets `"module": "commonjs"` is the exception Nub honors, as ts-node does: those files are written for `tsc`'s CommonJS output, so Nub compiles them the same way.

## Five candidate stances for Nub

Each option assumes Nub's existing wedge — source syntax wins for files Nub's hook intercepts (`.ts`, `.tsx`, `.jsx`, plus any `.js` Nub transforms). The question here is about **untransformed `.js` files**, which is where the trust-contract risk lives.

### (a) Match Node's default — do nothing

Node 22.7+ already runs `--experimental-detect-module` by default for typeless `.js`. Nub does no additional work; users get Node's behavior verbatim.

- **Pros:** Zero trust-contract risk. Zero new code. Behaviorally identical to vanilla Node. Future-proof against Node's own changes.
- **Cons:** Zero goodwill from this axis. Nub's TS-runner story doesn't change.
- **Breakage:** 0.

### (b) Inject `--experimental-detect-module` always

Mechanically identical to (a) because the flag is already on by default in Node 22.7+. Would only matter for users on older Node, who should be told to upgrade.

- **Pros:** Same as (a).
- **Cons:** Same as (a), plus the flag is redundant and adds noise to the spawn pipeline.
- **Breakage:** 0.

### (c) ESM-by-default like Deno

Treat all typeless `.js` as ESM, regardless of file contents or location.

- **Pros:** Clean mental model. Strongest "modern runtime" signal.
- **Cons:** Breaks ~45% of the popular-package dependency surface area (the typeless CJS bucket). Direct violation of the trust contract. Even Deno doesn't do this for npm packages — Deno detects CJS in `node_modules` and runs the CJS loader internally.
- **Breakage:** Catastrophic, ~45% of high-impact packages.

### (d) Auto-detect from file contents for all `.js`

Run source-syntax detection on every `.js` file Nub encounters, overriding `package.json` `"type"` when syntax is unambiguous — the same rule Nub already applies to owned TS files, extended to JS.

- **Pros:** Fixes the rare case of a `.js` script with `import` syntax under an ancestor `"type": "commonjs"` (the failure mode Nub fixes for `.ts`). Internally consistent — the owned-files rule applies to everything.
- **Cons:** **Two real risks.** It requires Nub to intercept and parse every `.js` load — a full extra parse pass for the vast majority of `node_modules` files that need no transformation. More importantly, it changes behavior on files that work fine on Node: a `.js` file inside a package with explicit `"type": "commonjs"` whose strings or comments the detector false-positives on (rare, but real), and any `.js` file using both `import` and `require()` (legal in CJS via dynamic-import-inside-CJS), which would become a Nub-side hard error.
- **Breakage:** Small but nonzero, ~0.5–2% of dependencies in tail cases. Hard to bound precisely without a corpus scan.

### (e) Hybrid: detect-module + source-syntax-wins for owned files only

The status quo plan. Detect-module is already on for `.js` (Node does this for free).

Nub's source-syntax-wins rule applies only to files Nub transforms (`.ts`/`.tsx`/`.jsx`/optionally `.js` files inside the project root the user has explicitly opted into transformation for via tsconfig/preprocessing). Inside `node_modules`, Nub touches nothing.

- **Pros:** Maximum trust-contract preservation. The owned-files wedge delivers the real wins (TS scripts ignore explicit-`"type"` traps). Zero behavioral change for `node_modules` contents. Cheap to implement — it is already the plan. Aligns with Node's own direction (detect-module is the TSC's blessed answer).
- **Cons:** The wedge is narrow, bounded to TS-runner ergonomics.
- **Breakage:** 0 outside owned files; the owned-file behavior diverges from Node only in cases Node would have crashed.

## Recommendation

**Pick (e): hybrid, owned-files-only.** It is already the plan and this research confirms it.

The trust contract is the load-bearing constraint: *code that runs on vanilla Node also runs on Nub*, so any change to how a `.js` file inside `node_modules` is interpreted is a violation by definition. Options (c) and (d) violate it; (a) and (b) are non-actions; (e) confines the wedge to files Nub is already responsible for, where it fixes real user pain (the `.ts`-script-under-`type:commonjs` crash).

Node already runs all the JS, so there is no "we run more code than Node" argument to win there. Nub's argument is on TS — drop a `.ts` file anywhere and it just works — where Node's type-stripping support is deliberately scoped narrower than what users want.

### Two adjacent behaviors

Two cheap quality-of-life moves that hold regardless of the stance:

- **Suppress the `MODULE_TYPELESS_PACKAGE_JSON` perf warning** when Nub made the format decision. Node's warning is noise once Nub is in the load path.
- **Diagnostic improvements** on the `Cannot use import statement outside a module` error for `.js` files — point users at the controlling `package.json` and suggest adding `"type": "module"`, since this is the one CJS-vs-ESM error that still fires on Nub even after the owned-files wedge.

Neither requires modifying Node, and neither is a behavioral change beyond "the runtime is more helpful when things go wrong."

### Projects whose tsconfig asks for CommonJS

On Node 22.15 and later, a `.ts` or `.tsx` file whose tsconfig sets `"module": "commonjs"`, under a package.json without `"type": "module"`, compiles to CommonJS as `tsc` emits it. This wins over syntax detection and over `"type": "commonjs"`.

Such a file is written against `tsc`'s CommonJS output, with `__dirname`, `require` and `module` beside `import`, and ts-node and tsx both run it that way. Run as an ES module, it fails at the first `__dirname`. The pass is [[crates/nub-native/src/cjs.rs#to_commonjs]], requested per file by the runtime's format decision.

- **Emit:** one `require()` per import, `exports.<name>` per export, the `__esModule` marker, and `tsc` 5.9's own `__importDefault`, `__importStar` and `__exportStar` helpers, inline, chosen per import as `tsc` chooses them. A write to an exported binding reaches every name it is exported as, destructuring and `var` loop heads included. A `.mts` file stays an ES module, and a `.cts` file is left as it is.
- **Where it follows ES modules over `tsc`:** top-level `this` is `undefined`, an anonymous default export is named `default`, and an export rewritten in a `for … in` or `for … of` head updates, as each does when the same file runs as an ES module. `tsc` gives `module.exports`, `default_1`, and a stale export.
- **Import attributes:** `require()` takes none, so an import with `type: "json"` is a plain `require()`, and any other type goes through a runtime function that reads a `text` import as a string and refuses the rest with Node's own `ERR_IMPORT_ATTRIBUTE_UNSUPPORTED`. Required as code, a `text` import would run the file.
- **Interop:** an explicit `esModuleInterop` wins. When it is unset, the installed TypeScript's major decides: off for 5, on from 6, where `false` is deprecated. With no TypeScript installed it is on.
- **Dynamic import:** `import()` of a CommonJS file is what `tsc` emits for it: `require()` a turn later, through `__importStar` under `esModuleInterop`. It reaches the copy of a package the file's static imports reach, so a dual package loads once, and a CommonJS module comes back as `__importStar` makes it rather than as Node's export scanner names it. What it loads is decided before anything loads, from where the file's own `require()` resolves the specifier and the format `require()` gives that file: Node's rules for JavaScript, and for TypeScript Nub's, where a file compiled to CommonJS is CommonJS and one with top-level `await` or `import.meta` is an ES module. An ES module is a `require()` too, since Nub's `registerHooks` hooks see a `require()` of it and its graph's imports, so nothing async races a `require()` of the same module, which Node refuses with `ERR_REQUIRE_ESM_RACE_CONDITION` (measured on 24.22 and 26.13). One that uses top-level `await` or `import.meta` itself gets a real `import()` of that file, the module a static import's `require()` loads. A YAML, TOML, JSON5 or JSONC file is the `require()`'s module too, and the emit hands its parsed `default` to `__importStar` as it does JSON's `require()` result, so its keys sit beside `default`. Without `esModuleInterop` it returns the module, `default` included. A top-level `await` deeper in its graph throws `ERR_REQUIRE_ASYNC_MODULE` before anything runs, as `tsc`'s output does on plain Node, measured on 20.19 through 26.13. A URL, a relative or absolute path with a `?` or `#` (`./x.mjs?t=1`), and a specifier whose `require()` resolution is refused (`ERR_PACKAGE_PATH_NOT_EXPORTED` or `ERR_PACKAGE_IMPORT_NOT_DEFINED` for a target only `import` names) are imported as Node resolves an import. That path's `?` or `#` starts a URL query or hash, as on plain Node, where `require()` would read the whole string as a path and normalize `./x.mjs?a=b/../y.cjs` to `y.cjs`. A file the URL names resolves as on plain Node, percent-decoded and keyed by its real path unless symlinks are preserved. Nub's extension probing and `.js`-to-`.ts` swap answer only where Node finds nothing, from the decoded path, keyed the same way. Under Yarn PnP too, Node resolves such a path, except a path inside a zip, which Node's resolver can't read: PnP resolves that one with no extension probing, as Yarn's own loader does, so a directory there still follows its `package.json#main`, and the URL keeps the query. Nothing retries after an error. A CommonJS script that an ES module imports runs, before Node 26, from source in Node's ES module loader, whose `require()` loads through that loader and, before 22.23, throws reading `exports` once it has run an ES module. There every file but JSON and addons is imported, which reaches the same modules and hooks, and a file that loader runs as CommonJS comes back as `__importStar` of its namespace's `default`, which is `module.exports` on every supported Node, so its exports read as under `tsc`. An `import()` with attributes stays a real `import()`, and a package or `#` import there resolves with the `require` condition in place of `import`, so it reaches the same copy. Before 22.19 and 24.5, Node's resolver behind a `registerHooks` hook ignores the conditions the hook passes ([nodejs/node#59011](https://github.com/nodejs/node/pull/59011)), so there the `require` side comes from the importer's own `require.resolve`.
- **Packages with only an `import` target:** a static import of one is a `require()` that Node refuses with `ERR_PACKAGE_PATH_NOT_EXPORTED`. The file's resolver then answers with the `import` target, which loads where `require()` loads an ES module.
- **Entry:** a compiled entry gets the facade when Node's ES module loader runs it, which a user `--import` makes it do. Node 24.8 files every module that loader runs in the CommonJS cache under the module's path, the facade included, and `Module._load` loads a file into such an entry without making it the main module, so Nub drops that entry before loading the main module.
- **User hooks:** a file the emit owns still compiles to CommonJS under a user `registerHooks` hook. Handed its raw source instead, Node strips the types, finds `export`, and loads it again as an ES module. Nub never hands the ES module loader a compiled file's CommonJS source. Given CommonJS source from a hook, Node sends that module's `require()` calls through every `module.register()` hook, and import-in-the-middle, which OpenTelemetry and Sentry register, cannot wrap a module that `require()` loads: on Node 20.19 to 24.8 the import fails with "not linked" or "not in cache", and later releases wrap the module's exports in a namespace. So a `module.register()` hook sees neither a compiled file's static imports nor its `import()` calls, as with `tsc`'s output on plain Node. The same goes for a CommonJS `.ts` or `.cts` file an ES module imports: Nub hands it to Node's CommonJS loader with its compile, which Node reads only for export names, so its `require()` has a `require.cache` and loads a file once. Run from source in the ES module loader, the same file's `require()` has no `.cache` on Node 22, 24.12 and earlier, and 25, and, on 22.15, answers a file another import already loaded with an empty `module.exports` (measured; 22.20 and later load it correctly). `registerHooks` hooks see both. From Node 24.12 and 25.2, an import of a project file reaches the user's `module.register()` hooks first, as on plain Node: Nub's hooks run beneath theirs in Node's hook thread, resolve what Node can't, and compile the file with the main thread's CommonJS setting, so the user's hooks see the specifier as written and Nub's output, as `module` or `commonjs` rather than Node's `module-typescript`, and what they return runs. A hook that returns no source leaves the file to Nub's compile. Beneath a user's `registerHooks` hooks, Nub's load hook hands an import of a compiled file its CommonJS, and a hook Nub keeps registered above every user registration turns what the user's hooks made of it into the facade, then answers the facade's own `require()` with that source, so a user hook sees each compiled file once, as `tsc`'s output on plain Node.
- **Helpers:** CommonJS output requires its transpile helpers by a name only Nub's resolvers answer, so a project's own `require()` of `@oxc-project/runtime` gets its installed copy.
- **Checked against `tsc`:** [[crates/nub-cli/tests/ts_commonjs_corpus.rs#commonjs_output_observes_what_tsc_emit_observes]] compares what an importer observes for each import and export form with `tsc` 5.9.3's emit, `esModuleInterop` on and off, with the rows above that follow ES modules recorded as an ES module observes them.
- **Checked against the ES module run:** [[crates/nub-cli/tests/ts_commonjs_regressions.rs#programs_that_ran_before_the_commonjs_emit_still_run]] runs programs that ran when these files loaded as ES modules, and expects the output they printed then, or what plain Node prints where the two differ.
- **Beside another loader:** on 22.15 to 24.11 and 25.0 to 25.1, another `--import` or `--loader` puts Nub's hooks in a loader worker, which `require()` doesn't reach. There `require()` takes Nub's classic CommonJS path, which compiles these files, and the worker hands each import of one to Node's CommonJS loader: the facade for a file with `import` or `export`, and otherwise Nub's compile, which Node reads only for export names. None runs from source in the ES module loader, whose `require()` sends its loads back through every `module.register()` hook, and on 22 releases before 22.23 throws once it has run an ES module. A user's `registerHooks` hook sees each compiled file's CommonJS once, and its edits run. One registered before Nub's, by an earlier `--import` beside the standalone runner, sits beneath the compile, as on later Nodes.
- **Left as ES modules:** a file that uses top-level `await` or `import.meta`, neither of which has a CommonJS form. So is every file where Nub's hooks run in a loader worker that no `require()` of Nub's stands beside: below Node 22.15 and 23.5, as before the emit. So is every file where Nub has no `require()` side to load the emit with: under `@nubjs/runner/esm`, under the `--require` loader where `require(esm)` is off or missing, so it cannot load its own entry, and with `require(esm)` turned off on 22.15 and later, where the CLI's main thread cannot load the runtime and the standalone loader's `require()` cannot load an ES module.
- **ES module importers:** a file with neither `import` nor `export` is a CommonJS script already, so its importers get `module.exports` from Node as they always did. For the rest, the importer gets the names cjs-module-lexer, Node's own export scanner, finds in the compiled file and in the CommonJS its re-exports reach, as Node's import of `tsc`'s output gets them, read from `module.exports` once the file has run. That covers CommonJS the file writes itself beside its `import` and `export`: `module.exports = require(…)`, a re-export loop, an `__exportStar` call. A name two `export *` sources share is the first one's, as `__exportStar` keeps it. A star source that is not an ES module loads in the order of the file's own `require()` calls; one that is an ES module loads first, since the file's `require()` of it inside the importer's graph is a cycle Node refuses. The scanner is vendored unmodified as one file of the runtime, `cjs-lexer.cjs`, and transform-core's `scannedNames` follows re-exports with it.
- **Below Node 22.15:** where Nub's hooks run in a loader worker beside its classic `require()`, every import of a CommonJS `.ts` or `.cts` file gets the same facade, a file written in CommonJS included, since those releases have no other way into the CommonJS loader. Run from source in the ES module loader's wrapper, such a file's `require()` had no `require.cache`, an import of a file another import had already required could come back empty, and Node scanned the uncompiled file for names (measured on 20.11, 20.19, 22.13 and 22.14). Beside a user's `module.register()` hook or `--loader`, which would see the facade rather than the CommonJS it may rewrite, the file goes to Node as before.
- **Same as `tsc`:** a default import of a module that sets `__esModule` with no `default` export is `undefined`; an import used before its `require()` line runs throws; a top-level `const` named `require`, `module`, `exports`, `__filename` or `__dirname` is a syntax error, since the CommonJS wrapper declares each; and a stack frame for a call to an imported function or an exported `const` points at the call's parenthesis, where the call compiles to `(0, lib_1.f)()` or `(0, exports.f)()`.
- **Costs of `require()`:** an ES module importer gets a snapshot of the exports, not live bindings; a static import of a file with top-level `await` throws `ERR_REQUIRE_ASYNC_MODULE`; a cycle between an ES module and a compiled file throws `ERR_REQUIRE_CYCLE_MODULE`; an `export =` file gives an ES module importer only `default`; and `__esModule` is not enumerable.
- **Not covered:** `"module": "node16"` and `"nodenext"`, whose files keep the syntax rule.

## Sources

The Node issues and PRs, the npm ecosystem crawl, and the runtime documentation behind every claim above.

- [Node Issue #49432 — Discussion: New "ESM by default" mode][issue-49432]
- [Node Issue #49494 — How to handle typeless package.json under ESM-first][issue-49494]
- [Node Issue #50043 — Proposal: detect-module heuristic][issue-50043]
- [Node PR #56092 — Remove `--experimental-default-type`][pr-56092]
- [Node Issue #53016 — Default detect-module to commonjs in require hooks][issue-53016]
- [Node PR #51977 — require(esm) original implementation][pr-51977]
- [Node Issue #52697 — Tracking issue: require(esm)][issue-52697]
- [Joyee Cheung — require(esm) from experiment to stability (2025-12-30)][joyee-blog]
- [wooorm/npm-esm-vs-cjs — share of ESM vs CJS on npm registry][npm-esm-cjs]
- [Bun blog — CommonJS is not going away][bun-cjs-blog]
- [Node docs — ECMAScript modules: syntax detection](https://nodejs.org/api/packages.html#syntax-detection)
- [Deno docs — Node and npm compatibility](https://docs.deno.com/runtime/fundamentals/node/)

[issue-49432]: https://github.com/nodejs/node/issues/49432
[issue-49494]: https://github.com/nodejs/node/issues/49494
[issue-50043]: https://github.com/nodejs/node/issues/50043
[pr-56092]: https://github.com/nodejs/node/pull/56092
[issue-53016]: https://github.com/nodejs/node/issues/53016
[pr-51977]: https://github.com/nodejs/node/pull/51977
[issue-52697]: https://github.com/nodejs/node/issues/52697
[joyee-blog]: https://joyeecheung.github.io/blog/2025/12/30/require-esm-in-node-js-from-experiment-to-stability/
[npm-esm-cjs]: https://github.com/wooorm/npm-esm-vs-cjs
[bun-cjs-blog]: https://bun.sh/blog/commonjs-is-not-going-away

## Changelog

Every revision to this document, with the date and what changed.

- 2026-07-30 — Initial publication.
- 2026-08-28 — Trimmed to the measured findings and current behavior.
- 2026-11-27 — Added the rule for a tsconfig that sets `"module": "commonjs"`. Corrected tsx's format choice in a package with no `"type"`, measured on tsx 4.23.15.
- 2026-12-01 — `import()` from a compiled file is now `tsc`'s `require()` form, with a real `import()` for an ES module `require()` can't take, a URL, and a specifier `require()` refuses to resolve, a file with top-level `await` or `import.meta` stays an ES module instead of stopping the run, and Nub no longer gives the ES module loader CommonJS source. Added import attributes, packages with only an `import` target, ES modules reached by `require()` on Nodes without `registerHooks`, the rows that follow ES modules over `tsc`, and what stays as in `tsc`.
- 2026-12-01 — A compiled entry also goes back to Node without its source on the loader-thread tier. Added `__filename`, `__dirname` and calls to an exported `const` to the list that matches `tsc`. Files stay ES modules where Nub has no `require()` side; added how ES module importers see scripts and star sources.
- 2026-12-01 — A compiled entry is the main module on Node 24.8 and runs beside a user `--import` on 23.6 to 24.2; a later import of a handed-back entry gets its exports; a user `registerHooks` hook sees each compiled file once. Added the costs of `require()`.
- 2026-12-02 — Where Nub's hooks run in a loader worker, an ES module `.ts` is a `require()` only where `require()` can load its whole static graph, and any other ES module gets a real `import()`. A YAML, TOML, JSON5 or JSONC file's `import()` reads as JSON's does. A relative or absolute path with a `?` or `#` gets a real `import()`, decided before anything resolves, and only a path Node can't find goes through Nub's probing, decoded and realpathed as Node keys a file.
- 2026-12-02 — **REVERSAL:** The CommonJS compile now applies only where Nub's hooks are `registerHooks` hooks: Node 22.15 and later, except beside another loader's `--import` on 22.15 to 24.11 and 25.0 to 25.1. Elsewhere, below 22.15 included, these files run as ES modules again. Removed the loader-worker rules: the graph walk behind `import()`, the entry hand-off, and `.ts` and `.mts` ES modules compiled to CommonJS for `require()`.
- 2026-12-14 — The compile applies again beside another loader's `--import` on 22.15 to 24.11 and 25.0 to 25.1, through the classic `require()` path, not the loader-worker rules the 2026-12-02 reversal removed.
- 2026-12-15 — Beside another loader, an import of a compiled file without `import` or `export` is handed over with Nub's compile rather than no source, and a user's `registerHooks` hook sees and edits compiled files as on later Nodes.
- 2026-12-19 — From Node 24.12 and 25.2, a user's `module.register()` hooks see an import of a project file before Nub's own hooks, which run beneath them in the hook thread. Where Nub has a `require()` side, an import of a CommonJS `.ts` or `.cts` file goes to Node's CommonJS loader, which gives its `require()` a `require.cache` and one copy of each file, below 22.15 too unless a user's `module.register()` hook or `--loader` is present. ES module importers get the names cjs-module-lexer finds in the compiled file, so CommonJS a file writes itself beside `import` and `export` is seen, and a name two `export *` sources share is the first one's.
- 2026-12-22 — Nub's own syntax detection for a file whose package does not say now covers the whole list Node uses: a top-level `await` beside a type-only import, and a top-level `const`, `let` or `class` named after a CommonJS wrapper binding.
