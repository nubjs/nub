//! The no-extract payload shape: a compiled artifact that unpacks none of its app.
//!
//! An ordinary compiled binary extracts its app files to `~/.cache/nub/compile-app/…`
//! on first run, because Node has to be handed a `--require` preload and an entry
//! by PATH. A payload that reduces to generated JavaScript needs neither: the
//! launcher passes the bootstrap as `-e` and the bootstrap serves each chunk to
//! `import()` straight out of the executable, through module hooks or, on a Node
//! without them, as a `data:` URL.
//!
//! That removes the APP's write, which is the only one this module can remove. The
//! DEFAULT shape still extracts its embedded Node to the cache to exec it, so an
//! inline payload alone does not survive a read-only `HOME` — measured, both shapes
//! failing identically on the same fixture. It is `--smol` plus an inline payload
//! that needs no folder to write to: with a Node on the machine it runs under a
//! read-only `HOME` and `TMPDIR` where every other shape refuses to start. Where it
//! can write, it keeps what later starts can use, such as a Node it downloaded.
//!
//! Everything here runs AFTER bundling, on the emitted chunks. That is the design
//! constraint, not an implementation detail: whether a payload qualifies is not
//! knowable until the bundler has reported its worker roots, its native islands and
//! its chunk graph, and a build that turns out not to qualify must not pay for a
//! second bundle. So the bundler is configured identically either way and this
//! module rewrites what came out — or declines, and the payload extracts exactly as
//! it always has.

use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};

use super::AppFiles;
use super::bundle;

/// The virtual directory every inline chunk reports as its own location, matching
/// the string the runtime loader publishes. A `file:` URL rather than a private
/// scheme because the bundled preamble calls `fileURLToPath(import.meta.url)`,
/// which throws on a scheme it does not know. Bun publishes `/$bunfs/root` for the
/// same reason.
///
/// The DRIVE LETTER is what makes it portable, and it is not decoration: Node's
/// `fileURLToPath` has a separate Windows implementation that rejects any path
/// whose second character is not a drive letter followed by `:`, so the obvious
/// `file:///$nub/` threw `ERR_INVALID_FILE_URL_PATH` on Windows — and every
/// payload hits it, because the emitted entry and the CommonJS interop chunk both
/// open with `createRequire(import.meta.url)`, which converts before it does
/// anything else. Measured: every inline fixture died at startup on both Windows
/// legs while the two that decline inline passed. `/N:/$nub/` is an ordinary
/// absolute path on POSIX — a colon is a legal filename character there — so one
/// string satisfies both conversions and the two implementations of this shape
/// cannot drift apart on a platform only one of them was tested on. Bun instead
/// carries a second root (`B:\~BUN\root`) for Windows; the single string is chosen
/// here because a divergence is exactly what shipped this bug.
///
/// Nothing is read through it, so a machine that really has an `N:` drive is
/// unaffected: the loader answers for the chunks itself and this string is only an
/// identity.
const VIRTUAL_ROOT: &str = "file:///N:/$nub/";

/// The specifier an inline chunk carries in place of a relative import of another
/// chunk. The loader resolves it, or on a Node without module hooks replaces it with
/// that chunk's `data:` URL before importing.
/// It stays a syntactically valid specifier so a payload the loader somehow failed
/// to rewrite fails as a plain module-not-found rather than a parse error.
const CHUNK_SPECIFIER_PREFIX: &str = "nub-inline:";

/// The placeholder `compile-inline-loader.cjs` carries for the entry chunk's name.
const ENTRY_PLACEHOLDER: &str = "__NUB_INLINE_ENTRY__";

/// The placeholder for where the program's compiled code is kept.
const COMPILE_CACHE_PLACEHOLDER: &str = "__NUB_INLINE_COMPILE_CACHE__";

/// Node's `-e` publishes the CommonJS wrapper's five names as GLOBALS, so a
/// compiled program's authored ESM would see `typeof require === "function"` where
/// plain Node — and the extracted shape — give `undefined`. That is not cosmetic:
/// `typeof require !== "undefined"` and `typeof module !== "undefined"` are the two
/// most common CommonJS/ESM feature detections in published packages, and both
/// would take the wrong branch.
///
/// It has to run from inside a MODULE rather than from the `-e` script, because
/// Node re-publishes a lazy global `module` while it brings the ESM loader up — a
/// delete before the first `import()` is undone. Every chunk carries it and the
/// first one evaluated does the work; the rest are five failed lookups.
///
/// `-e` also publishes every BUILTIN MODULE NAME as a lazy global — `fs`, `http`,
/// `node:sqlite`, 46 of them on Node 26 — which a plain script does not have. That
/// is the larger half of the divergence and the one `a-global-parity` catches:
/// measured, an inline artifact carried 44 globals the same file run through
/// `nub <file>` did not.
///
/// The DESCRIPTOR is what identifies an injected name, and it is chosen over
/// comparing the global against the module it would load. `addBuiltinLibsToObject`
/// installs a lazy ACCESSOR and skips any name globalThis already owns, so a
/// preload that assigned its own `globalThis.fs` leaves a DATA property, which is
/// kept. Reading the value instead would be correct too, and was measured to cost
/// far more than it is worth: it instantiates every builtin at startup, and
/// touching the deprecated ones emits four `DeprecationWarning`s — DEP0192 twice,
/// DEP0040 and DEP0025 — on stderr of every artifact that starts.
///
/// `crypto` is the one name a descriptor cannot settle, because it is an accessor
/// either way: Node 18 has no WebCrypto global, so `-e` injects the MODULE and it
/// must go, while from Node 19 the global is a `Crypto` instance that must stay.
/// Its constructor name separates them, and reading that one value loads nothing
/// that warns. `process` and `console` are accessors too and are simply named —
/// both are real globals on every supported version.
///
/// Measured exact on three majors, nothing over-deleted and nothing left behind:
/// 113 = 113 on Node 18, 135 = 135 on Node 24, 141 = 141 on Node 26.
///
/// The name list comes from the bootstrap's own builtin accessor rather than the
/// `module` global, because that global is itself one of the injected names — it
/// is the `node:module` NAMESPACE, not a CJS module instance, so the
/// `module.constructor.builtinModules` that works in a real `-e` script reads
/// `undefined` here. The accessor also survives the deletions below, which take
/// `module` with them.
///
/// One line, so the source-map shift stays exactly one generated line.
const EVAL_GLOBAL_CLEANUP: &str = "{const L=process[Symbol.for(\"nub.compile.bootstrap\")]?.getBuiltin(\"node:module\")?.builtinModules;for(const k of[\"require\",\"module\",\"exports\",\"__filename\",\"__dirname\"])delete globalThis[k];if(L)for(const k of L){if(k===\"process\"||k===\"console\")continue;const d=Object.getOwnPropertyDescriptor(globalThis,k);if(!d||!d.get)continue;if(k===\"crypto\"&&globalThis.crypto?.constructor?.name===\"Crypto\")continue;delete globalThis[k];}}";

/// Node sets these two only for a module from a `file:` URL, and on a Node without module
/// hooks a chunk is a `data:` one.
const OWN_PATHS: &str = "{const{getBuiltin:b}=process[Symbol.for(\"nub.compile.bootstrap\")];import.meta.filename=b(\"node:url\").fileURLToPath(import.meta.url);import.meta.dirname=b(\"node:path\").dirname(import.meta.filename);}";

/// Why a payload cannot run inline. Reported in the build summary rather than as an
/// error: each of these is a payload that works, just not without extracting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decline {
    /// `--external` or a surviving computed `import()`: the real module loader gets a path
    /// at run time, and an inline payload has no paths.
    UnsealedGraph,
    /// It ships files the bundler didn't write: data files, `--include`s, packages with
    /// native addons. Either of these two makes `Manifest::sealed_module_graph` false.
    ShipsFiles,
    /// A module opens its own file or directory, which only an unpacked payload has.
    OwnPath,
    /// A package looks for the program's `package.json`, which only an unpacked payload has.
    SeeksManifest,
    /// A statically traced `new Worker(...)`. Its chunk is loaded by URL from inside
    /// the program rather than imported by another chunk, and `new Worker` does not
    /// take a `data:` URL.
    ///
    /// [`Mode::Sea`] only: a worker is a fresh realm, and `Module.registerHooks` is
    /// per-thread, so a worker started on a payload URL cannot load it — measured on
    /// 22.20, 24.19 and 26.7 as `ERR_UNSUPPORTED_ESM_URL_SCHEME`. The single-executable
    /// loader closes that by replacing `Worker` with one that starts a payload target
    /// on a generated bootstrap which reinstalls the hooks first. Nothing equivalent
    /// exists for the no-extract launcher, where the container is the `data:` URL this
    /// reason names.
    StaticWorker,
    /// A payload file that is not a generated `.mjs` chunk — a `--sourcemap=linked`
    /// map is the one that occurs in practice, and a linked map cannot be fetched
    /// from a `data:` URL anyway.
    NonChunkFile,
    /// The chunks import each other in a cycle. Nesting one `data:` URL inside
    /// another needs a topological order and a cycle has none. Rolldown's manual
    /// CommonJS boundary makes this reachable rather than theoretical.
    CyclicChunks,
    /// The artifact embeds a Node, so it extracts that to the cache to exec it whatever
    /// this module decides, and a read-only `HOME` stops it either way. Serving the app
    /// from memory would then only add to each start the `-e` script, which no code cache
    /// covers, and the chunks' Brotli decoded in JavaScript.
    EmbeddedNode,
    /// `--node-options` holds one that a single executable can't keep, see
    /// [`super::needs_a_started_node`].
    NodeOption,
    /// The target's Node has no space for the program in its header, see
    /// [`super::sea::has_room`].
    NodeHeader,
    /// The target's Node links a library that the machine may lack. The launcher can bring
    /// one, and an executable that is that Node can't. See [`super::libatomic`].
    NodeLibrary,
    /// The build asked for a source map this container cannot honour. Which maps
    /// those are is per container and per mode, and the answer is measured rather
    /// than argued — the same throwing `app.ts`, compiled six ways on Node 26.8:
    ///
    /// | `--sourcemap=` | extracted (the control) | `Mode::Sea` | `Mode::Inline` |
    /// | --- | --- | --- | --- |
    /// | `inline` | `app.ts:2:13` | `app.ts:2:13` | `app.mjs:3:10743` |
    /// | `linked` | `app.ts:2:13` | needs a file | needs a file |
    /// | `external` | `app.mjs:2:10743` | `app.mjs:2:10743` | `app.mjs:3:10743` |
    ///
    /// `linked` ships a `.map` beside the chunks and names it in a
    /// `sourceMappingURL`, which neither container can resolve; it is caught by
    /// [`Decline::NonChunkFile`] too, and kept here only because this reason reads
    /// better.
    ///
    /// `Mode::Inline` declines EVERY map, and the reason is not that it cannot find
    /// one — it is that no map made by the bundler still describes what that
    /// container runs. [`rewrite_chunk`] edits each chunk AFTER bundling: it
    /// prepends one generated line and rewrites cross-chunk specifiers in place,
    /// which moves every line by one and moves columns on the lines it touches. The
    /// map is made before that. The shift is visible in the table above — the same
    /// frame is line 2 under a container that runs the bundler's bytes and line 3
    /// under the one that rewrites them. An unresolvable map is a missing map, which
    /// a reader notices; a map that resolves to the WRONG line is worse, because
    /// nothing reports it. Composing `rewrite_chunk`'s edit into each map would
    /// admit both `inline` and `external` here, and is what that would take.
    ///
    /// `Mode::Sea` rewrites nothing — it serves the emitted chunk verbatim through
    /// a `registerHooks` `load` hook, where V8 honours the `sourceMappingURL` it
    /// finds (`sea.rs`: "`EVAL_GLOBAL_CLEANUP` has no counterpart here"). So its
    /// maps still describe its code, and only `linked` is out of reach.
    SourceMap,
}

impl Decline {
    /// The clause the build summary prints after "extracts on first run because …".
    pub fn reason(self) -> &'static str {
        match self {
            Self::UnsealedGraph => "it resolves modules at run time",
            Self::ShipsFiles => "it has files to unpack",
            Self::OwnPath => "it opens its own file or directory",
            Self::SeeksManifest => "a package looks for its package.json",
            Self::StaticWorker => "it carries a worker chunk",
            Self::NonChunkFile => "it carries a file that is not a compiled chunk",
            Self::CyclicChunks => "its chunks import each other in a cycle",
            Self::EmbeddedNode => "it extracts its embedded Node anyway",
            Self::NodeOption => "an option in --node-options needs it",
            Self::NodeHeader => "this Node release has no room for a program",
            Self::NodeLibrary => {
                "its Node needs a library that most Linux images don't have; with --target 24 \
                 nothing is unpacked"
            }
            Self::SourceMap => "it was built with source maps",
        }
    }
}

/// What the caller knows about the payload that this module cannot see for itself.
pub struct Inputs<'a> {
    pub resolves_at_run_time: bool,
    pub ships_files: bool,
    pub opens_its_own_path: bool,
    pub seeks_its_manifest: bool,
    /// Statically traced worker roots, plus the public wrappers written for them.
    pub worker_roots: usize,
    pub worker_wrappers: usize,
    /// Which source map the build asked for. The MODE rather than a yes/no,
    /// because the three differ in what has to be reachable at run time and only
    /// one of them is out of reach here — see [`Decline::SourceMap`].
    pub sourcemap: bundle::SourcemapMode,
    /// Whether the artifact carries a Node of its own — everything but `--smol`.
    pub embeds_node: bool,
    /// The entry chunk's payload name.
    pub entry: &'a str,
}

/// Which no-extract container is asking. The eligibility rules are ALMOST the
/// same, and the two differences are both about what a chunk's identity is.
///
/// An inline payload also has to run on a Node without module hooks, where its loader
/// serves each chunk as a `data:` URL. That has no base: a relative specifier cannot
/// resolve against one, so the compiler substitutes every cross-chunk specifier ahead
/// of time and the loader needs a topological order — hence [`Decline::CyclicChunks`].
/// A SEA always serves the same chunks from `module.registerHooks` at ordinary `file:`
/// URLs, where relative specifiers resolve the way they do in the extracted tree and a
/// cycle is just an ESM cycle. And [`Decline::EmbeddedNode`] is the reverse: it exists because an
/// artifact that unpacks a Node to the cache gains nothing from serving its app
/// from memory. A SEA unpacks nothing, so the whole premise is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A loader passed as `-e`, which reads the chunks out of the executable's own tail.
    Inline,
    /// A Node single-executable blob, with the chunks as assets.
    Sea,
}

/// What [`rewrite`] decided. The files come back either way: a declined payload
/// extracts exactly as it always has, so a decline is a report, not a failure.
pub enum Rewritten {
    Inline(AppFiles),
    Extract(AppFiles, Decline),
}

/// The root manifest `assemble_app` synthesizes for the extracted tree. Spelled
/// here rather than shared, because the two uses are independent: that one exists
/// so a walk-up finds a package boundary on disk, and this one drops it again
/// because an inline payload has no disk to walk.
const ROOT_MANIFEST_NAME: &str = "package.json";

/// Rewrite `files` for inline launch, or say why the payload has to extract.
///
/// On success every `.mjs` chunk has been given its virtual identity and had its
/// cross-chunk specifiers replaced, and the bootstrap entry carries the loader that
/// reads them back out of the executable. The caller compresses the result with
/// brotli and sets `Manifest::inline_app`.
pub fn rewrite(files: AppFiles, inputs: &Inputs<'_>) -> Result<Rewritten> {
    match classify(&files, inputs, Mode::Inline)? {
        Err(decline) => Ok(Rewritten::Extract(files, decline)),
        Ok(chunk_names) => {
            let bootstrap_name = nub_core::compile::COMPILE_BOOTSTRAP_NAME;
            let mut rewritten = files
                .into_iter()
                // Dropped, not rewritten: nothing resolves through it once the
                // payload never lands on disk, and the arm below would otherwise
                // hand its JSON to the chunk rewriter as if it were a module.
                .filter(|file| file.name != ROOT_MANIFEST_NAME)
                .map(|mut file| {
                    if file.name == bootstrap_name {
                        return Ok(file);
                    }
                    let source = String::from_utf8(std::mem::take(&mut file.bytes))
                        .with_context(|| format!("reading the emitted chunk {}", file.name))?;
                    file.bytes = rewrite_chunk(&source, &file.name, &chunk_names).into_bytes();
                    Ok(file)
                })
                .collect::<Result<Vec<_>>>()?;
            let compile_cache = super::sea::compile_cache_key(&super::sha256_of_app(&rewritten));
            let loader = loader_source(inputs.entry, &compile_cache)?;
            for file in &mut rewritten {
                if file.name != bootstrap_name {
                    continue;
                }
                // Wrapped, because this pair is handed to Node as `-e`, where a
                // top-level function declaration becomes a GLOBAL. The bootstrap has
                // several, and they showed up in `a-global-parity`'s diff beside the
                // builtins `EVAL_GLOBAL_CLEANUP` removes. Under `--require`, which is
                // how the extracted shape loads the same file, CJS module scope already
                // contained them, so only this path needs it. Nothing here reads
                // top-level `this` or exports anything; the bootstrap publishes through
                // `process[Symbol.for(…)]`, which an arrow body reaches unchanged.
                let bootstrap = std::str::from_utf8(&file.bytes)
                    .context("the compile bootstrap is not utf-8")?;
                let script = format!("(()=>{{\n{bootstrap}\n{loader}\n}})();\n");
                file.bytes = without_comments(&script)?.into_bytes();
            }
            Ok(Rewritten::Inline(rewritten))
        }
    }
}

/// Whether the program names a function that takes away the rights it started with. What root
/// unpacked is closed to every other user, so from there on such a program could load no
/// chunk and start no worker. In a single executable they are in a file that is open.
pub fn gives_up_rights(files: &AppFiles) -> bool {
    const FUNCTIONS: [&str; 6] = [
        "setuid",
        "setgid",
        "seteuid",
        "setegid",
        "setgroups",
        "initgroups",
    ];
    files.iter().any(|file| {
        FUNCTIONS.iter().any(|name| {
            memchr::memmem::find_iter(&file.bytes, name).any(|at| {
                let before = file.bytes[..at].trim_ascii_end().last();
                let after = file.bytes.get(at + name.len());
                before.is_some_and(|byte| b".{,\"'`".contains(byte))
                    && !after.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            })
        })
    })
}

/// The eligibility half, kept separate so the borrow of `files` ends before the
/// rewrite consumes it. Returns the chunk names on success.
pub fn classify(
    files: &AppFiles,
    inputs: &Inputs<'_>,
    mode: Mode,
) -> Result<Result<BTreeSet<String>, Decline>> {
    if inputs.resolves_at_run_time {
        return Ok(Err(Decline::UnsealedGraph));
    }
    if inputs.ships_files {
        return Ok(Err(Decline::ShipsFiles));
    }
    if inputs.opens_its_own_path {
        return Ok(Err(Decline::OwnPath));
    }
    if inputs.seeks_its_manifest {
        return Ok(Err(Decline::SeeksManifest));
    }
    if mode == Mode::Inline && (inputs.worker_roots != 0 || inputs.worker_wrappers != 0) {
        return Ok(Err(Decline::StaticWorker));
    }
    // `Linked` needs a file no container can reach. Everything else is a question
    // of whether the map still describes the code: `Mode::Inline` rewrites its
    // chunks after the map is made, so none of them does. See
    // [`Decline::SourceMap`].
    if matches!(inputs.sourcemap, bundle::SourcemapMode::Linked)
        || (mode == Mode::Inline && !matches!(inputs.sourcemap, bundle::SourcemapMode::None))
    {
        return Ok(Err(Decline::SourceMap));
    }
    // Cheap and last of the caller-supplied checks, so a payload that could never
    // inline still reports the reason it could never inline rather than this one.
    if mode == Mode::Inline && inputs.embeds_node {
        return Ok(Err(Decline::EmbeddedNode));
    }
    let bootstrap_name = nub_core::compile::COMPILE_BOOTSTRAP_NAME;
    // Every file is the bootstrap, a chunk, or the root manifest `assemble_app`
    // synthesizes. `--include`s, emitted assets and native islands are already
    // excluded by the checks above; what this catches is the compiler's
    // OWN non-chunk output, which today means a `--sourcemap=linked` map travelling
    // beside the bundle.
    //
    // The manifest is exempt because it exists only for a walk-up through the
    // EXTRACTED tree, and an inline payload is never on disk for anything to walk.
    // A user-supplied `package.json` cannot reach here: it arrives via `--include`,
    // which is declined above. So dropping it below loses
    // nothing, and keeping it would decline every build — the manifest is
    // unconditional, so this check rejected 100% of payloads once it landed.
    if files.iter().any(|file| {
        file.name != bootstrap_name
            && file.name != ROOT_MANIFEST_NAME
            && !file.name.ends_with(".mjs")
    }) {
        return Ok(Err(Decline::NonChunkFile));
    }
    let chunk_names: BTreeSet<String> = files
        .iter()
        .filter(|file| file.name.ends_with(".mjs"))
        .map(|file| file.name.clone())
        .collect();
    if !chunk_names.contains(inputs.entry) {
        bail!(
            "the compiled entry {:?} is not among the emitted chunks",
            inputs.entry
        );
    }

    // Only what follows needs the graph, and it takes time for a program of many chunks.
    if mode == Mode::Sea {
        return Ok(Ok(chunk_names));
    }
    // The chunk graph, read the way the loader will read it: a chunk depends on
    // another when it names it in a relative specifier. Textual on both sides on
    // purpose — the loader has no bundler metadata, so a graph derived from anything
    // else would not be the graph it walks.
    let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for file in files.iter().filter(|f| f.name.ends_with(".mjs")) {
        let source = std::str::from_utf8(&file.bytes)
            .with_context(|| format!("reading the emitted chunk {}", file.name))?;
        let deps = chunk_names
            .iter()
            .map(String::as_str)
            .filter(|dep| *dep != file.name && imports_chunk(source, dep))
            .collect();
        edges.insert(file.name.as_str(), deps);
    }
    if has_cycle(&edges) {
        return Ok(Err(Decline::CyclicChunks));
    }
    Ok(Ok(chunk_names))
}

/// Every spelling Rolldown can emit for a sibling chunk's specifier.
///
/// Three, not one, and the third is the one that bites: a STATIC import's specifier
/// must be a string literal, so it keeps its double quotes, but a DYNAMIC
/// `import()` takes an expression and the minifier rewrites its argument to a
/// template literal. A rewrite that only knew the double-quoted form left
/// `import(`./lazy-BPasMaRY.mjs`)` untouched, and the artifact died at run time on
/// `ERR_UNSUPPORTED_RESOLVE_REQUEST` — a relative specifier has nothing to resolve
/// against inside a `data:` URL.
fn relative_specifiers(name: &str) -> [String; 3] {
    [
        format!("\"./{name}\""),
        format!("'./{name}'"),
        format!("`./{name}`"),
    ]
}

/// Whether `source` imports the chunk `name`, in any of those spellings.
fn imports_chunk(source: &str, name: &str) -> bool {
    relative_specifiers(name)
        .iter()
        .any(|spelling| source.contains(spelling))
}

/// Iterative three-colour depth-first search. Iterative rather than recursive
/// because the graph is derived from user code, and a payload has a handful of
/// chunks so nothing here is worth optimizing.
fn has_cycle(edges: &BTreeMap<&str, Vec<&str>>) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Open,
        Done,
    }
    let mut marks: BTreeMap<&str, Mark> = BTreeMap::new();
    for root in edges.keys().copied() {
        if marks.contains_key(root) {
            continue;
        }
        marks.insert(root, Mark::Open);
        let mut stack = vec![(root, 0usize)];
        while let Some((node, index)) = stack.pop() {
            let deps = edges.get(node).map(Vec::as_slice).unwrap_or_default();
            match deps.get(index).copied() {
                Some(dep) => {
                    stack.push((node, index + 1));
                    match marks.get(dep) {
                        Some(Mark::Open) => return true,
                        Some(Mark::Done) => {}
                        None => {
                            marks.insert(dep, Mark::Open);
                            stack.push((dep, 0));
                        }
                    }
                }
                None => {
                    marks.insert(node, Mark::Done);
                }
            }
        }
    }
    false
}

/// Give one chunk its virtual identity and point its cross-chunk imports at the
/// loader's placeholders.
///
/// The `import.meta.url` assignment is what keeps the rest of a compiled artifact
/// working from a `data:` URL: the bundled CommonJS chunk builds its `require` with
/// `createRequire(import.meta.url)`, and the `__filename`/`__dirname` globals
/// spliced into CommonJS modules are derived from it. Left alone, all three would
/// see the base64 blob — `createRequire` throws on one outright.
///
/// Prefixed as a WHOLE LINE, so every column in the chunk stays where the bundler
/// put it. Prefixing without a newline would have been simpler and is wrong:
/// minified output is one long line, so it would displace every column in the
/// program — and the emitted line numbers are what a stack frame reports.
fn rewrite_chunk(source: &str, name: &str, chunks: &BTreeSet<String>) -> String {
    let mut out = String::with_capacity(source.len() + 256);
    out.push_str(EVAL_GLOBAL_CLEANUP);
    out.push_str("import.meta.url = \"");
    out.push_str(VIRTUAL_ROOT);
    out.push_str(name);
    out.push_str("\";");
    if source
        .split("import.meta")
        .skip(1)
        .any(|rest| !rest.starts_with(".url"))
    {
        out.push_str(OWN_PATHS);
    }
    out.push('\n');
    let mut code = source.to_string();
    for dep in chunks.iter().filter(|dep| dep.as_str() != name) {
        // Always DOUBLE-quoted on the way out, whatever it was on the way in, so the
        // loader has one spelling to look for.
        let placeholder = format!("\"{CHUNK_SPECIFIER_PREFIX}{dep}\"");
        for spelling in relative_specifiers(dep) {
            code = code.replace(&spelling, &placeholder);
        }
    }
    out.push_str(&code);
    out
}

/// `script` without its comments. Node gets it as an argument, and on Windows a whole
/// command line, the program's own arguments included, has 32,767 characters.
fn without_comments(script: &str) -> Result<String> {
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, script, SourceType::cjs()).parse();
    if parsed.panicked {
        bail!("the script that starts a program from memory does not parse");
    }
    let mut out = String::with_capacity(script.len());
    let mut kept = 0;
    for comment in &parsed.program.comments {
        out.push_str(script[kept..comment.span.start as usize].trim_end());
        out.push(' ');
        kept = comment.span.end as usize;
    }
    out.push_str(&script[kept..]);
    Ok(out)
}

/// The `-e` script's second half, with the entry chunk's name and the folder for the
/// program's compiled code substituted in.
fn loader_source(entry: &str, compile_cache: &str) -> Result<String> {
    let source = bundle::compile_runtime_file("compile-inline-loader.cjs")?;
    let source = String::from_utf8(source).context("the compile inline loader is not utf-8")?;
    // A payload name is validated against the target's path rules long before this,
    // so it cannot carry a quote or a backslash — but it is substituted into a
    // JavaScript string literal, so it is escaped rather than trusted.
    let escaped = serde_json::to_string(entry).expect("a payload name serializes");
    Ok(source
        .replace(&format!("\"{ENTRY_PLACEHOLDER}\""), &escaped)
        .replace(COMPILE_CACHE_PLACEHOLDER, compile_cache))
}

#[cfg(test)]
mod tests {
    use super::*;
    // `AppFiles` is the alias this module works in; the element type is only named
    // here, to build payloads by hand.
    use nub_core::compile::AppFile;

    fn chunks(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    fn sealed(entry: &str) -> Inputs<'_> {
        Inputs {
            resolves_at_run_time: false,
            ships_files: false,
            opens_its_own_path: false,
            seeks_its_manifest: false,
            worker_roots: 0,
            worker_wrappers: 0,
            sourcemap: bundle::SourcemapMode::None,
            embeds_node: false,
            entry,
        }
    }

    /// Classify a one-chunk payload that is inlinable but for `source` itself.
    fn decline_of(source: &str) -> Option<Decline> {
        let files = vec![
            AppFile::plain(
                nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string(),
                b"// bootstrap\n".to_vec(),
            ),
            AppFile::plain("main.mjs".to_string(), source.as_bytes().to_vec()),
        ];
        match rewrite(files, &sealed("main.mjs")).expect("classification succeeds") {
            Rewritten::Extract(_, why) => Some(why),
            Rewritten::Inline(_) => None,
        }
    }

    #[test]
    fn a_program_that_gives_up_its_rights_is_seen_in_its_code() {
        let gives_up = |code: &str| {
            let file = AppFile::plain("main.mjs".to_string(), code.as_bytes().to_vec());
            gives_up_rights(&vec![file])
        };
        for code in [
            "process.setuid(1)",
            "process?.setgid?.(1)",
            "const { initgroups, setegid: g } = process",
            r#"process["seteuid"](1)"#,
        ] {
            assert!(gives_up(code), "{code}");
        }
        for code in ["process.getuid()", "a.setuidBit = 1", "// a setuid program"] {
            assert!(!gives_up(code), "{code}");
        }
    }

    /// Only the no-extract launcher declines a worker chunk.
    ///
    /// The asymmetry is the whole point and it is easy to revert by accident, so it
    /// is pinned from both sides. The single-executable container serves the worker
    /// through a `Worker` replacement in its loader, which starts a payload target
    /// on a bootstrap that reinstalls the module hooks in the new realm. The
    /// no-extract launcher has no such route: on a Node without module hooks its chunks
    /// live in `data:` URLs, and `new Worker` does not take one.
    ///
    /// Both counters are exercised because a payload can carry either without the
    /// other — `worker_wrappers` is empty when the generated entry collides away,
    /// and a `worker_roots` of zero with a wrapper present is what a shim build
    /// looks like.
    #[test]
    fn only_the_no_extract_launcher_declines_a_worker_chunk() {
        let files = vec![
            AppFile::plain(
                nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string(),
                b"// bootstrap\n".to_vec(),
            ),
            AppFile::plain("main.mjs".to_string(), b"console.log(1);\n".to_vec()),
        ];
        let decline = |roots, wrappers, mode| {
            let mut inputs = sealed("main.mjs");
            inputs.worker_roots = roots;
            inputs.worker_wrappers = wrappers;
            classify(&files, &inputs, mode)
                .expect("classification succeeds")
                .err()
        };

        for (roots, wrappers) in [(1, 1), (1, 0), (0, 1)] {
            assert_eq!(
                decline(roots, wrappers, Mode::Sea),
                None,
                "{roots} worker roots and {wrappers} wrappers in a single-executable: its \
                 loader starts a payload worker on a hook-installing bootstrap"
            );
            assert_eq!(
                decline(roots, wrappers, Mode::Inline),
                Some(Decline::StaticWorker),
                "{roots} worker roots and {wrappers} wrappers in a no-extract launcher: a \
                 worker chunk is loaded by URL and `new Worker` does not take a `data:` URL"
            );
        }
        assert_eq!(
            decline(0, 0, Mode::Inline),
            None,
            "a payload with no worker at all is not what this declines"
        );
    }

    /// Which source maps each container can honour — one cell per measured row of
    /// the table on [`Decline::SourceMap`].
    ///
    /// The two `Inline` cells are the whole point. The same mode is reachable from
    /// the single-executable container and not from the no-extract launcher, so a
    /// test that checked one of them would read as coverage whichever way the code
    /// went.
    ///
    /// `External` is the cell that looks admissible everywhere, because its map is never named by the bundle and its frames come
    /// back unmapped in every shape. But `Mode::Inline` publishes a DETACHED map
    /// made before [`rewrite_chunk`] shifts the code it describes, so admitting it
    /// there hands an error tracker a map that resolves to the wrong line and says
    /// nothing about it.
    #[test]
    fn each_container_declines_only_the_source_maps_it_cannot_honour() {
        use bundle::SourcemapMode::{External, Inline as InlineMap, Linked, None as NoMap};

        let files = vec![
            AppFile::plain(
                nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string(),
                b"// bootstrap\n".to_vec(),
            ),
            AppFile::plain("main.mjs".to_string(), b"console.log(1);\n".to_vec()),
        ];
        let decline = |map, mode| {
            let mut inputs = sealed("main.mjs");
            inputs.sourcemap = map;
            classify(&files, &inputs, mode)
                .expect("classification succeeds")
                .err()
        };

        for (map, sea, inline, why) in [
            (NoMap, None, None, "no map was asked for"),
            (
                InlineMap,
                None,
                Some(Decline::SourceMap),
                "an inline map is honoured through the blob's load hook, and not from a `data:` URL",
            ),
            (
                Linked,
                Some(Decline::SourceMap),
                Some(Decline::SourceMap),
                "a linked map is a file neither container can reach",
            ),
            (
                External,
                None,
                Some(Decline::SourceMap),
                "an external map is published unchanged, so the container that rewrites its \
                 chunks would describe them with a map made before the rewrite",
            ),
        ] {
            assert_eq!(
                decline(map, Mode::Sea),
                sea,
                "{map:?} in a single-executable: {why}"
            );
            assert_eq!(
                decline(map, Mode::Inline),
                inline,
                "{map:?} in a no-extract launcher: {why}"
            );
        }
    }

    /// A child process that runs one of the program's files works from memory, so
    /// neither builtin that starts one decides the shape. A program that opens its
    /// own file still needs that file on disk, and so does one whose package looks for
    /// its `package.json`.
    #[test]
    fn a_program_extracts_for_a_file_it_opens_and_not_for_a_child_it_starts() {
        for source in [
            "import{fork}from\"node:child_process\";fork(\"./w.js\");",
            "import cluster from\"node:cluster\";cluster.fork();",
        ] {
            assert_eq!(decline_of(source), None, "{source}");
        }

        let files = vec![AppFile::plain(
            "main.mjs".to_string(),
            b"console.log(1);\n".to_vec(),
        )];
        let mut own_path = sealed("main.mjs");
        own_path.opens_its_own_path = true;
        let mut manifest = sealed("main.mjs");
        manifest.seeks_its_manifest = true;
        for mode in [Mode::Sea, Mode::Inline] {
            for (inputs, decline) in [
                (&own_path, Decline::OwnPath),
                (&manifest, Decline::SeeksManifest),
            ] {
                assert_eq!(
                    classify(&files, inputs, mode).expect("classification succeeds"),
                    Err(decline),
                    "{mode:?}"
                );
            }
        }
    }

    /// `assemble_app` puts a root `package.json` in EVERY payload, so a decline on
    /// any non-chunk file declines every build — which is exactly what happened, and
    /// silently, because nothing exercised the inline path. The manifest is for a
    /// walk-up through the extracted tree; an inline payload has no tree, so it is
    /// dropped rather than shipped.
    #[test]
    fn the_synthesized_root_manifest_neither_declines_the_payload_nor_rides_in_it() {
        let files = vec![
            AppFile::plain(
                nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string(),
                b"// bootstrap\n".to_vec(),
            ),
            AppFile::plain("main.mjs".to_string(), b"console.log(1);\n".to_vec()),
            AppFile::plain(
                ROOT_MANIFEST_NAME.to_string(),
                b"{\"private\":true}\n".to_vec(),
            ),
        ];

        match rewrite(files, &sealed("main.mjs")).expect("classification succeeds") {
            Rewritten::Extract(_, why) => {
                panic!("the manifest declined an otherwise inlinable payload: {why:?}")
            }
            Rewritten::Inline(out) => {
                assert!(
                    !out.iter().any(|f| f.name == ROOT_MANIFEST_NAME),
                    "the manifest must be dropped: nothing can resolve through it off disk, \
                     and the chunk rewriter would otherwise treat its JSON as a module"
                );
                assert!(
                    out.iter().any(|f| f.name == "main.mjs"),
                    "the chunk still ships"
                );
            }
        }
    }

    /// The script and the program's arguments share one command line, which on Windows
    /// has 32,767 characters.
    #[test]
    fn the_script_in_the_command_line_leaves_room_for_the_programs_arguments() {
        let bootstrap = bundle::compile_runtime_file("compile-bootstrap.cjs")
            .and_then(|bootstrap| bundle::name_node_value_options(&bootstrap))
            .expect("the compile bootstrap ships in the runtime directory");
        let name = nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string();
        let files = vec![
            AppFile::plain(name.clone(), bootstrap),
            AppFile::plain("main.mjs".to_string(), b"console.log(1);\n".to_vec()),
        ];
        let Rewritten::Inline(files) = rewrite(files, &sealed("main.mjs")).unwrap() else {
            panic!("a program of one chunk runs from memory");
        };
        let script = files.into_iter().find(|file| file.name == name).unwrap();
        let script = String::from_utf8(script.bytes).unwrap();
        // Windows takes a quote inside an argument as `\"`.
        let length = script.len() + script.matches('"').count();
        assert!(length < 25_000, "{length} characters");
        assert!(script.contains("installCompiledSelfStart("), "{script}");
    }

    /// The complement, so the exemption above cannot silently widen into "any
    /// non-chunk file is fine" — a `--sourcemap=linked` map must still decline.
    #[test]
    fn a_non_chunk_file_that_is_not_the_manifest_still_declines() {
        let files = vec![
            AppFile::plain(
                nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string(),
                b"// bootstrap\n".to_vec(),
            ),
            AppFile::plain("main.mjs".to_string(), b"console.log(1);\n".to_vec()),
            AppFile::plain("main.mjs.map".to_string(), b"{}\n".to_vec()),
        ];

        match rewrite(files, &sealed("main.mjs")).expect("classification succeeds") {
            Rewritten::Extract(_, why) => assert_eq!(
                why,
                Decline::NonChunkFile,
                "a linked source map declines for being a non-chunk file"
            ),
            Rewritten::Inline(_) => panic!("a linked source map cannot be served from a data: URL"),
        }
    }

    /// An embedding artifact unpacks its Node to the cache to exec it, so inlining
    /// its app removes one write out of two and the binary still needs a writable
    /// cache. Measured, it costs 19% of warm start to remove that one write, so the
    /// shape declines and running from a read-only disk belongs to `--smol` alone.
    #[test]
    fn a_payload_that_embeds_its_own_node_declines_however_inlinable_it_is() {
        let files = vec![AppFile::plain(
            nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string(),
            b"//boot\n".to_vec(),
        )];
        let inputs = Inputs {
            embeds_node: true,
            ..sealed("main.mjs")
        };
        match rewrite(files, &inputs).expect("classification succeeds") {
            Rewritten::Extract(_, why) => assert_eq!(why, Decline::EmbeddedNode),
            Rewritten::Inline(_) => {
                panic!(
                    "an embedding artifact writes its Node out regardless, so inlining is a cost"
                )
            }
        }
    }

    /// The root is a CONTRACT between this file and the runtime loader, and it has
    /// one non-obvious requirement: Node converts it with `fileURLToPath`, whose
    /// Windows implementation rejects anything that is not `<letter>:`. Without the
    /// drive letter every inline artifact died at startup on Windows and nowhere
    /// else, because `createRequire(import.meta.url)` runs before any user code.
    /// Both halves are asserted here — the shape, and that the loader agrees —
    /// since a second implementation drifting silently is what shipped the bug.
    #[test]
    fn the_virtual_root_is_a_windows_convertible_path_the_loader_agrees_on() {
        let path = VIRTUAL_ROOT
            .strip_prefix("file:///")
            .expect("the virtual root is an absolute file URL");
        let drive: Vec<char> = path.chars().take(2).collect();
        assert!(
            drive[0].is_ascii_alphabetic() && drive[1] == ':',
            "a file URL Node can convert on Windows opens with a drive letter, not {path:?}"
        );
        let loader = loader_source("main.mjs", "").expect("the loader source is readable");
        assert!(
            loader.contains(&format!("const ROOT = {VIRTUAL_ROOT:?};")),
            "the loader publishes the same root this bakes into every chunk"
        );
        let bootstrap = bundle::compile_runtime_file("compile-bootstrap.cjs")
            .expect("the bootstrap ships in the runtime directory");
        assert!(
            String::from_utf8_lossy(&bootstrap).contains(&format!("{VIRTUAL_ROOT:?}")),
            "the bootstrap knows the program's own files by the same root"
        );
    }

    #[test]
    fn a_chunk_keeps_every_line_below_the_prefixed_identity() {
        let source = "import{a}from\"./dep-A1.mjs\";\nconsole.log(a);\n";
        let out = rewrite_chunk(source, "main.mjs", &chunks(&["main.mjs", "dep-A1.mjs"]));
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines[0].ends_with("import.meta.url = \"file:///N:/$nub/main.mjs\";"),
            "the identity assignment closes the single prefix line: {}",
            lines[0]
        );
        assert!(
            lines[0].starts_with(EVAL_GLOBAL_CLEANUP),
            "and the `-e` global cleanup opens it: {}",
            lines[0]
        );
        assert_eq!(
            lines[1], "import{a}from\"nub-inline:dep-A1.mjs\";",
            "the cross-chunk specifier becomes the loader's placeholder"
        );
        assert_eq!(
            lines[2], "console.log(a);",
            "code below the imports is untouched, so a map shifted by one line still lands"
        );
    }

    #[test]
    fn a_chunk_cycle_declines_rather_than_producing_an_unbuildable_url() {
        let mut cyclic: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        cyclic.insert("a.mjs", vec!["b.mjs"]);
        cyclic.insert("b.mjs", vec!["a.mjs"]);
        assert!(has_cycle(&cyclic));

        // The shape every ordinary build produces: the entry imports both the
        // CommonJS chunk and the Rolldown runtime, and the CommonJS chunk imports the
        // runtime too. That is a diamond, and a diamond must not read as a cycle.
        let mut diamond: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        diamond.insert("entry.mjs", vec!["cjs.mjs", "rt.mjs"]);
        diamond.insert("cjs.mjs", vec!["rt.mjs"]);
        diamond.insert("rt.mjs", vec![]);
        assert!(!has_cycle(&diamond));
    }
}
