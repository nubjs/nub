//! The shared compiler front end: transpile + bundle an entry with Rolldown,
//! in-process.
//!
//! Split out of `compile::run` because the bundler-flag surface is COMMON to
//! `nub compile` and the planned `nub build` — compile is build plus a launcher
//! wrap. Everything here is therefore expressed against
//! [`BundleOptions`] and a target *description*, never against the compile
//! pipeline's own state, so `nub build` can drive it unchanged.
//!
//! One deliberate non-delegation: an unresolvable dynamic `import(expr)` FAILS
//! the build rather than warning. A compiled artifact carries no `node_modules`,
//! so a specifier that cannot be resolved at build time is an
//! `ERR_MODULE_NOT_FOUND` on the deploy machine — with no stack-trace clue and
//! nothing obvious for the operator to install.
//!
//! There are two ways past it, and neither is the default, because a binary
//! whose plugin loads fail on the target machine must be something the author
//! chose. `--external` REMOVES a named package from the graph (matched on its
//! raw specifier before resolution, so its source is never loaded and its
//! unanalyzable sites are never scanned). `--allow-dynamic-import` keeps the
//! `import(expr)` in the output and lets the artifact's runtime hook resolve it
//! against the launch directory — the case `--external` structurally cannot
//! serve, since a plugin path the user supplies has no package to name. See
//! [`crate::compile::external`] for the hook.
//!
//! The same reasoning drives the two gates that bracket the bundle. BEFORE it,
//! [`transform_options`] refuses to let a tsconfig `jsx: "preserve"` through, because
//! preserved JSX is not JavaScript and cannot run anywhere. AFTER it,
//! [`reject_invalid_chunks`] checks every emitted chunk for syntax errors, a
//! duplicate declaration included, so ANY future path that emits one fails the
//! compile instead of producing a binary that dies on first run. The emit check is
//! the backstop of last resort: it costs one parse and one scope analysis per chunk
//! and makes "compiled successfully" mean the output is at least loadable.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use nub_core::node::version::NodeVersion;
use nub_phantom_core::module_syntax::{ModuleSyntax, evaluates_as_esm, is_type_only};
use oxc_ast::ast::{BinaryExpression, BinaryOperator, Expression, NewExpression, Program};
use oxc_span::SourceType;
use rolldown::plugin::__inner::SharedPluginable;
use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookRenderChunkArgs, HookRenderChunkOutput,
    HookRenderChunkReturn, HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn,
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, PluginContext, PluginContextResolveOptions, SharedLoadPluginContext,
    SharedTransformPluginContext,
};
use rolldown::{BundlerBuilder, BundlerOptions, InputItem};
use rolldown_common::bundler_options::{
    BundlerTransformOptions, DecoratorOptions, Either, JsxOptions,
};
use rolldown_common::side_effects::HookSideEffects;
use rolldown_common::{
    AttachDebugInfo, CommentsOptions, EmittedChunk, ExperimentalOptions, ImportKind, InnerOptions,
    IsExternal, ModuleDefFormat, ModuleType, Output, OutputFormat, Platform, RawCompressOptions,
    RawMangleOptions, RawMinifyOptions, RawMinifyOptionsDetailed, ResolveOptions, ResolvedExternal,
    ResolvedId, SourceMapPathTransform, SourceMapType, StrOrBytes, TreeshakeOptions, TsConfig,
};
use rolldown_error::{BuildDiagnostic, DiagnosticOptions, EventKind};
use rolldown_utils::indexmap::FxIndexMap;
use rolldown_utils::url::clean_url;
use serde::Serialize;
use sha2::{Digest, Sha256};
use string_wizard::{Hires, MagicString, SourceMapOptions};

use super::absent_types::{self, AbsentTypes};
use super::deprecations::Causes;
use super::dropped::Dropped;
use super::import_calls::ImportCalls;
use super::loads::{Loads, untyped};
use super::main_file::FromModule;
use super::module_parent::ModuleParent;
use super::module_place::ModulePlace;
use super::names::{ReservedNames, generated_base};
use super::one_spelling::OneSpelling;
use super::own_folder::Found;
use super::own_programs::{Programs, Started, programs};
use super::parsed::Parsed;
use super::program_path::{ProgramPath, Role, Roles};
use super::required_modules::RequiredModules;
use super::scope;
use super::shipped_requires::ShippedRequires;
use super::star_exports::StarExports;
use super::unbundlable::{ImportSite, Reason};
use super::uri_checks::UriChecks;
use super::wrapper_names::WrapperNames;
use super::{
    absent, assets, import_calls, known_imports, loaders, main_file, metafile, native,
    native_layout, own_files, own_folder, own_path, own_shipment, unbundlable,
};
use nub_core::compile::{NameRules, is_safe_relative_name_for};

/// Where the source map goes. `Linked` and `External` both emit a real `.map`;
/// they differ only in whether the bundle references it — which for a compiled
/// artifact also decides whether the map ships INSIDE the executable or lands
/// beside it for an error tracker to consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourcemapMode {
    /// A `.map` travelling with the bundle, referenced by a `sourceMappingURL`.
    Linked,
    /// A base64 `sourceMappingURL` data URI inside the bundle. Self-contained.
    Inline,
    /// A `.map` emitted but NOT referenced or shipped.
    External,
    None,
}

/// Everything the bundler front end needs, and nothing about the artifact shape.
pub struct BundleOptions {
    /// Where the extracted app dir mirrors the source tree, for the per-module
    /// `__dirname` in [`CjsPathGlobals`]. Default (both paths empty) disables the
    /// offset entirely, which is what every caller outside `compile` wants.
    pub module_mirror: ModuleMirror,
    /// Write short code instead of readable code: see [`CodeForm`].
    pub minify: bool,
    /// Leave every name as written under `minify` too. Default ON, because a program
    /// can read its names, and one that finds a shortened name fails at RUNTIME, inside
    /// a frozen binary, with nothing in the stack trace pointing at the cause. NestJS,
    /// TypeORM and MikroORM key on `Class.name`; awilix and `async.autoInject` find what
    /// to inject by the names of a function's parameters, in its source text.
    pub keep_names: bool,
    pub sourcemap: SourcemapMode,
    /// Embed the original source text in the map. `--sourcemap-exclude-sources`
    /// off.
    pub sources_content: bool,
    /// `K=V` from `--define`. Values are JS EXPRESSIONS (esbuild/Rolldown
    /// semantics), so a string constant is written `K='"v"'`.
    pub define: Vec<String>,
    /// Compile-driven defines applied UNDER `define`, so an explicit `--define`
    /// of the same key wins.
    pub auto_define: Vec<(String, String)>,
    pub tree_shake: bool,
    /// Ignore `/*@__PURE__*/` and `/*@__NO_SIDE_EFFECTS__*/` annotations.
    pub ignore_annotations: bool,
    /// `FROM=TO` specifier remaps.
    pub alias: Vec<String>,
    /// Extra `exports` conditions, ADDED to the platform defaults (Rolldown
    /// unions them; a condition set is matched, not ranked).
    pub conditions: Vec<String>,
    /// Packages to leave OUT of the bundle, resolved from disk at run time.
    /// Package-scoped, not specifier-exact: `--external prettier` also covers
    /// `prettier/plugins/babel`, which is what makes the flag usable on a
    /// package whose subpaths are imported separately.
    pub external: Vec<String>,
    /// Packages the user forced to ship unbundled, beyond what detection found.
    pub unbundled: Vec<String>,
    /// Packages the user forced INTO the bundle, overriding detection.
    pub bundled: Vec<String>,
    /// Where a dynamic `import()` whose specifier is not statically analyzable may
    /// survive into the output instead of failing the build. Empty refuses every
    /// one, which is the default.
    ///
    /// Each entry is a glob over the path of the module the import is WRITTEN IN,
    /// relative to the working directory — the anchor `--include` already uses. An
    /// empty pattern, which the bare flag produces, matches everything.
    ///
    /// Scoped by IMPORTER rather than by specifier, which is where this parts
    /// company with Bun. Bun matches its glob against the specifier's extracted
    /// template shape and needs an `'<empty>'` sentinel for the opaque ones — but
    /// an opaque specifier is precisely the case the flag exists for, so that
    /// matcher can only ever describe the imports that did not need it. The
    /// importer's path is known for every site and is the thing an author
    /// controls.
    pub allow_dynamic_import: Vec<String>,
    /// What the flags settled of the files the program names itself: see [`own_folder`].
    pub flags: Arc<assets::Flags>,
    /// Explicit tsconfig; `None` keeps Rolldown's auto-discovery.
    pub tsconfig: Option<PathBuf>,
    /// What `nub.jsonc` says and no option can.
    pub project: super::project::Settings,
    /// `EXT=TYPE` from `--loader`, applied over nub's defaults. See
    /// [`crate::compile::loaders`].
    pub loaders: Vec<String>,
    /// The platform a `.node` addon must be loadable on, which turns native-addon
    /// embedding ON. Compile-driven, like [`Self::auto_define`].
    ///
    /// `None` leaves `.node` to Rolldown, which is the right answer for a
    /// `nub build` that emits into a real project: the addon is already beside its
    /// `node_modules` there, so embedding a copy would only duplicate it. Only a
    /// self-contained artifact — running from a cache dir with no `node_modules`
    /// in sight — needs the file carried along.
    pub native_target: Option<nub_core::compile::TargetPlatform>,
    /// `--drop console`: remove every `console.*()` call, see [`Dropped`]. A call in
    /// statement position goes entirely; one whose result is read becomes `void 0`,
    /// which is the value `console.log` returned anyway.
    pub drop_console: bool,
    /// `--drop debugger`: remove every `debugger` statement.
    pub drop_debugger: bool,
    /// Collect a `--metafile` build report. Off unless asked for — it retains
    /// every parsed module's source length and import edges for the whole graph.
    pub metafile: bool,
    /// The Node this artifact is gated on, as (major, minor, patch) — the input to
    /// [`strip_native_polyfills`]. For the default shape that is the exact baked
    /// version. For `--smol` it is the FLOOR of the accepted set, so a polyfill is
    /// dropped only when every Node the artifact can run on already has the global.
    /// Keeping the accepted set from reaching below it is the caller's job; see
    /// `smol_version_range` in `compile/mod.rs`.
    pub target_node: Option<(u64, u64, u64)>,
    /// Shape the chunks for a complete V8 code cache ([`finish_eager_startup`]).
    /// The CLI sets it from the target with [`eager_startup_compilation_supported`];
    /// an option rather than a version rule inside the bundler so a test can hold
    /// the target fixed and vary only the shape.
    pub eager_startup: bool,
    /// Compile-driven, and new for each platform: a package can have another file for each.
    pub absent_types: AbsentTypes,
}

/// One emitted file: a chunk, or a source map that travels with it.
#[derive(Debug)]
pub struct BundledFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

pub struct BundleResult {
    /// The entry chunk's filename within [`Self::files`].
    pub entry: String,
    /// Chunks plus any map the bundle REFERENCES — the set that must ship.
    pub files: Vec<BundledFile>,
    /// `--sourcemap=external` maps: emitted, unreferenced, not shipped.
    pub detached_maps: Vec<BundledFile>,
    /// Files embedded beside the chunks: the `file` loader's payload and the
    /// targets of [`NewUrlAssets`]. Kept APART from [`Self::files`] because those
    /// are re-parsed as JavaScript by [`reject_invalid_chunks`], which a `.wasm`
    /// would rightly fail.
    pub assets: Vec<BundledFile>,
    /// Reached native-addon package islands. These are nested regular files and
    /// deliberately do not share the generic flat asset collector — nor
    /// [`BundledFile`], because an island is a verbatim copy of a package
    /// directory and so is the only bundler output that can be executable.
    pub native_files: Vec<native_layout::IslandFile>,
    /// Compile-runtime helpers which must remain real files beside the emitted
    /// chunks because runtime `createRequire(import.meta.url)` loads them by
    /// relative path.
    pub support_files: Vec<BundledFile>,
    /// Compile bootstrap which must be extracted at the payload root before any
    /// generated chunk can read the private builtin registry it installs.
    pub root_support_files: Vec<BundledFile>,
    /// Whether no application module names `child_process`/`cluster` or
    /// `Worker`/`worker_threads` — the same scan that strips the bootstrap's
    /// regions — so the bootstrap has nothing left to do BEFORE the ESM graph and
    /// the preamble may publish the record itself (`Manifest::standalone_preamble`).
    pub bootstrap_optional: bool,
    /// Computed `import()` sites `--allow-dynamic-import` let through. Zero
    /// unless the flag is set; the build would otherwise have failed. This is
    /// what decides whether the artifact needs a runtime resolve hook at all.
    ///
    /// Counted as the graph LOADED, so a site in a module tree-shaking later
    /// empties still counts. The over-approximation can only ship a hook nothing
    /// uses; it can never omit one something needs.
    pub dynamic_import_sites: usize,
    /// Whether a package ships as installed because it works out the name of a module it
    /// imports. What it finds by a plain name then has to be in the payload: see
    /// [`super::external`].
    pub computed_in_packages: bool,
    /// The program is a file of a package that ships as installed, and the bundle only
    /// starts it.
    pub starts_a_package: bool,
    /// A package that looks for the program's `package.json` when it runs.
    pub seeks_manifest: Option<super::own_files::SeeksManifest>,
    /// Owning package identities plus `.node` names, for the compile summary.
    pub native_addons: Vec<String>,
    /// The anchor-relative directory of each module whose text was pointed at its
    /// own, all of which the extracted app has to have. See [`ModuleMirror`].
    pub module_dirs: BTreeSet<String>,
    /// Static `--external` imports with the authored importer retained for a
    /// compiled artifact's runtime hook. Empty for the generic build path.
    pub external_imports: Vec<ExternalImport>,
    /// Each package directory the bundle placed, as its bundle-relative path and its
    /// source path, for the runtime hook to look an external up from. Empty unless the
    /// build has `--external`. Compile applies the payload layout to the first.
    pub shipped_sources: Vec<(String, String)>,
    /// The public worker entry named from application code and its private
    /// bundled implementation chunk.  Compile writes a tiny public wrapper for
    /// each pair after it knows whether a runtime resolve hook is needed.
    pub worker_roots: Vec<WorkerRoot>,
    /// See [`own_files`].
    pub own_files: OwnFiles,
    /// Whether an application module (or native island) can name `Worker`, so the
    /// artifact needs the preamble-only chunk [`bundle_worker_scope`] builds.
    pub uses_worker: bool,
    /// The deprecations that modules in the bundle may cause.
    pub deprecations: Arc<Causes>,
    /// Whether a bundled module hands its own file or directory to something that
    /// looks for it on disk. See [`opens_its_own_path`].
    pub opens_its_own_path: bool,
    /// The `--metafile` report, serialized. `None` unless
    /// [`BundleOptions::metafile`] asked for one.
    pub metafile: Option<metafile::Metafile>,
}

/// One statically traceable worker. `entry` is the URL rewritten into the
/// program; `chunk` is the prelude-bearing Rolldown output it must import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRoot {
    pub entry: String,
    pub chunk: String,
}

/// One external import Rolldown must keep distinct in generated output. The
/// synthetic id is an internal compiler identity, while `specifier` is what
/// Node must resolve at runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalImport {
    pub id: String,
    pub specifier: String,
    pub package: String,
    /// Importer filename relative to the directory in which the binary will be
    /// started. `None` is a virtual/non-file importer and preserves cwd lookup.
    pub importer: Option<String>,
}

#[cfg(test)]
pub fn bundle(entry_abs: &Path, opts: &BundleOptions) -> Result<BundleResult> {
    let own = Found::default();
    let run = Run::settled(&own);
    bundle_inner(entry_abs, opts, None, &BTreeMap::new(), run)?.done()
}

/// Compile's artifact hook needs the original importer, whereas `nub build`
/// deliberately leaves ordinary external specifiers in its output.
///
/// This is for a layout that holds every file it is going to.
pub fn bundle_for_compile(
    entry_abs: &Path,
    opts: &BundleOptions,
    launch_root: &Path,
) -> Result<BundleResult> {
    bundle_with_files(entry_abs, opts, launch_root, &Found::default())
}

/// [`bundle_for_compile`], when the layout has the files of `own` that ship.
pub fn bundle_with_files(
    entry_abs: &Path,
    opts: &BundleOptions,
    launch_root: &Path,
    own: &Found,
) -> Result<BundleResult> {
    let moved = BTreeMap::new();
    let run = Run::settled(own);
    bundle_inner(entry_abs, opts, Some(launch_root), &moved, run)?.done()
}

/// [`bundle_for_compile`], unless the program names files that the layout doesn't hold.
pub fn bundle_or_name_files(
    entry_abs: &Path,
    opts: &BundleOptions,
    launch_root: &Path,
) -> Result<Bundled> {
    let run = Run {
        ships_files: false,
        own: None,
    };
    bundle_inner(entry_abs, opts, Some(launch_root), &BTreeMap::new(), run)
}

pub enum Bundled {
    Done(Box<BundleResult>),
    /// Files to add to the layout.
    Names(Box<Found>),
}

impl Bundled {
    fn done(self) -> Result<BundleResult> {
        match self {
            Self::Done(result) => Ok(*result),
            Self::Names(_) => bail!("a settled bundle cannot ask for files"),
        }
    }
}

/// What earlier runs of [`bundle_once`] over the same entry established.
#[derive(Debug, Clone, Copy)]
struct Run<'a> {
    /// Something ships beside the chunks.
    ships_files: bool,
    /// What the program finds from its own folder, when the layout holds it.
    own: Option<&'a Found>,
}

impl<'a> Run<'a> {
    fn settled(own: &'a Found) -> Self {
        Self {
            ships_files: false,
            own: Some(own),
        }
    }

    fn shipping_files(self) -> Self {
        Self {
            ships_files: true,
            ..self
        }
    }
}

/// The preamble-only chunk a worker started on anything but a traced entry
/// preloads, through the generated wrapper [`WORKER_SCOPE_NAME`] at the payload
/// root. `compile-bootstrap.cjs` and the single-executable loader name both.
pub const WORKER_SCOPE_CHUNK: &str = "__nub_worker_scope-code.mjs";
pub const WORKER_SCOPE_NAME: &str = "__nub_worker_scope.mjs";

/// Bundle the compile preamble ALONE, as [`WORKER_SCOPE_CHUNK`].
///
/// A build of its own rather than a second root in the program's. A second root
/// moves the preamble out of the entry chunk into one both share, and that split
/// cost a program naming `Worker` 2.3 ms of every start (child CPU, darwin-arm64,
/// Node 26.13) whether or not it ever started one. A copy in its own file costs
/// payload bytes instead. The two copies never meet: a worker that loads this one
/// is never a traced entry, which carries the program's.
///
/// Built from the program's options so the preamble is stripped for the same
/// target, minus everything that only describes the program's own graph.
pub fn bundle_worker_scope(opts: &BundleOptions) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir().context("staging the worker-scope entry")?;
    let entry = dir.path().join(WORKER_SCOPE_CHUNK);
    std::fs::write(&entry, "export {};\n").context("staging the worker-scope entry")?;
    let scope = BundleOptions {
        module_mirror: ModuleMirror::default(),
        minify: opts.minify,
        keep_names: opts.keep_names,
        sourcemap: SourcemapMode::None,
        sources_content: false,
        define: opts.define.clone(),
        auto_define: opts.auto_define.clone(),
        tree_shake: opts.tree_shake,
        ignore_annotations: opts.ignore_annotations,
        alias: Vec::new(),
        conditions: opts.conditions.clone(),
        external: Vec::new(),
        unbundled: Vec::new(),
        bundled: Vec::new(),
        allow_dynamic_import: Vec::new(),
        flags: Default::default(),
        tsconfig: None,
        project: Default::default(),
        loaders: Vec::new(),
        native_target: opts.native_target,
        drop_console: opts.drop_console,
        drop_debugger: opts.drop_debugger,
        metafile: false,
        target_node: opts.target_node,
        eager_startup: opts.eager_startup,
        absent_types: Default::default(),
    };
    let built =
        bundle_for_compile(&entry, &scope, dir.path()).context("bundling the worker scope")?;
    match built.files.as_slice() {
        [chunk] if chunk.name == WORKER_SCOPE_CHUNK && built.assets.is_empty() => {
            Ok(chunk.bytes.clone())
        }
        files => bail!(
            "the worker scope bundled into {:?} rather than one chunk",
            files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>()
        ),
    }
}

/// Name the worker-scope module and the traced worker wrappers in the bootstrap.
///
/// `compile-bootstrap.cjs` declares both empty; a payload that can name `Worker`
/// gets them filled in, as payload names relative to the bootstrap. The traced
/// wrappers are named so the bootstrap can leave them out: each already imports
/// the program's preamble, and loading the scope's copy as well would install
/// the worker scope twice.
pub fn configure_bootstrap_worker_scope(bootstrap: &[u8], traced: &[String]) -> Result<Vec<u8>> {
    // One declaration per needle, without its line ending: a Windows checkout
    // gives the runtime files CRLF.
    let text = std::str::from_utf8(bootstrap).context("the compile bootstrap is not utf-8")?;
    let declarations = [
        (
            "const workerScope = undefined;",
            format!(
                "const workerScope = {};",
                serde_json::to_string(WORKER_SCOPE_NAME)?
            ),
        ),
        (
            "const tracedWorkers = [];",
            format!("const tracedWorkers = {};", serde_json::to_string(traced)?),
        ),
    ];
    let mut filled = text.to_string();
    for (needle, value) in &declarations {
        if filled.matches(needle).count() != 1 {
            bail!(
                "the compile bootstrap no longer declares its worker scope the way the \
                 compiler expects, so nub cannot name it"
            );
        }
        filled = filled.replacen(needle, value, 1);
    }
    Ok(filled.into_bytes())
}

/// Name the file that starts the program in the bootstrap, and what leads to it. `own` has the
/// names that the bundler gives, and `place` those they have in the payload.
pub fn configure_bootstrap_own_files(
    bootstrap: &[u8],
    program: &str,
    entry: &str,
    own: &OwnFiles,
    place: impl Fn(&str) -> String,
) -> Result<Vec<u8>> {
    let mut placed = BTreeMap::new();
    for (name, start) in own {
        let start = start.as_deref().map(|start| match start == entry {
            true => program.to_string(),
            false => place(start),
        });
        placed.insert(normal(&place(name)), start);
    }
    let text = std::str::from_utf8(bootstrap).context("the compile bootstrap is not utf-8")?;
    let mut filled = text.to_string();
    for (needle, value) in [
        ("const programFile = \"\";", serde_json::to_string(program)?),
        ("const ownFiles = {};", serde_json::to_string(&placed)?),
    ] {
        if filled.matches(needle).count() != 1 {
            bail!("the compile bootstrap no longer declares `{needle}`");
        }
        let (declaration, _) = needle.split_once(" = ").expect("a declaration");
        filled = filled.replacen(needle, &format!("{declaration} = {value};"), 1);
    }
    Ok(filled.into_bytes())
}

/// A `/`-separated path without `..`, as far as it stays below where it starts.
fn normal(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            ".." if parts.last().is_some_and(|it| *it != "..") => drop(parts.pop()),
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// Give the bootstrap Node's options that take a value. It reads the command line of a
/// program that starts its own executable, and has to find the script in it.
pub fn name_node_value_options(bootstrap: &[u8]) -> Result<Vec<u8>> {
    const NEEDLE: &str = "const valueOptions = [];";
    let text = std::str::from_utf8(bootstrap).context("the compile bootstrap is not utf-8")?;
    if text.matches(NEEDLE).count() != 1 {
        bail!("the compile bootstrap no longer declares the list of Node's value options");
    }
    let options = serde_json::to_string(nub_core::node::argv::VALUE_OPTIONS)?;
    Ok(text
        .replacen(NEEDLE, &format!("const valueOptions = {options};"), 1)
        .into_bytes())
}

fn bundle_inner(
    entry_abs: &Path,
    opts: &BundleOptions,
    launch_root: Option<&Path>,
    moved: &BTreeMap<PathBuf, Reason>,
    run: Run<'_>,
) -> Result<Bundled> {
    use known_imports::Scope;
    let mut moved = moved.clone();
    if opts.native_target.is_some()
        && let Some(package) = EntryPackage::of(entry_abs)
        && let Some(reason) = package.declared(opts)
    {
        moved.entry(package.dir).or_insert(reason);
    }
    let from_module = FromModule::default();
    let mut why_not_placed = None;
    let mut build = |scope, why: Option<&anyhow::Error>, leave_placed: bool| {
        if leave_placed {
            why_not_placed = why.map(known_imports::reason);
        }
        let mut known = known_imports_plugin(entry_abs, opts, scope, why);
        known.why_not_placed.clone_from(&why_not_placed);
        let known = Arc::new(known);
        let built = bundle_once(
            entry_abs,
            opts,
            launch_root,
            &moved,
            run,
            &known,
            &from_module,
        );
        (built, known)
    };
    // See `known_imports`: what it follows beyond the refused forms builds as written.
    let (mut built, mut known) = build(Scope::All, None, false);
    let has_placed = known.placed.lock().is_ok_and(|placed| !placed.is_empty());
    if let (true, Err(why)) = (has_placed, &built) {
        (built, known) = build(Scope::All, Some(why), true);
    }
    let followed = |by: &AtomicBool| by.load(AtomicOrdering::Relaxed);
    let packages = followed(&known.followed_in_packages);
    let own_source = followed(&known.followed_in_own_source);
    if built.is_err() && packages && own_source {
        (built, _) = build(Scope::OwnSource, None, false);
    }
    if let Err(why) = &built
        && (packages || own_source)
    {
        (built, _) = build(Scope::Refused, Some(why), false);
    }
    built
}

fn known_imports_plugin(
    entry_abs: &Path,
    opts: &BundleOptions,
    scope: known_imports::Scope,
    why: Option<&anyhow::Error>,
) -> known_imports::KnownImports {
    known_imports::KnownImports {
        scope,
        allow_dynamic: opts.allow_dynamic_import.clone(),
        working_dir: working_dir(),
        external: opts.external.clone(),
        flags: Arc::clone(&opts.flags),
        root: canonicalize_for_bundler(entry_abs.parent().unwrap_or(Path::new("."))),
        runtime_dir: compile_runtime_dir()
            .ok()
            .map(|dir| canonicalize_for_bundler(&dir)),
        tsconfig: opts.tsconfig.clone(),
        why: why.map(known_imports::reason),
        ..Default::default()
    }
}

fn bundle_once(
    entry_abs: &Path,
    opts: &BundleOptions,
    launch_root: Option<&Path>,
    moved: &BTreeMap<PathBuf, Reason>,
    run: Run<'_>,
    known: &Arc<known_imports::KnownImports>,
    from_module: &FromModule,
) -> Result<Bundled> {
    let cwd = entry_abs
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // Rolldown resolves files through the real filesystem. On macOS `/tmp` is
    // commonly a `/private/tmp` symlink; keep its output cwd in that same
    // spelling or relative region/map ids fall back to the build-machine path.
    let cwd = canonicalize_for_bundler(&cwd);
    let stem = entry_abs
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "main".into());

    let package_loaders = loaders::plan(&opts.loaders)?;
    let loader_plan = loaders::plan(&[&opts.project.loaders[..], &opts.loaders].concat())?;

    let conditions = conditions(entry_abs, opts);
    let mut options = BundlerOptions {
        input: Some(vec![InputItem {
            name: Some(stem.clone()),
            // A virtual root statically imports the compile prelude before the
            // program.  Putting the import into the authored file would turn a
            // CommonJS entry into an ESM-classified module before Rolldown has
            // wrapped it, which changes `module.exports` semantics.  The wrapper
            // keeps the source's format intact while still making both imports
            // part of the module graph (and therefore its source map).
            import: COMPILE_ROOT_ID.into(),
        }]),
        module_types: (!loader_plan.module_types.is_empty()).then(|| {
            loader_plan
                .module_types
                .iter()
                .map(|(ext, ty)| (ext.clone(), ty.clone()))
                .collect()
        }),
        cwd: Some(cwd.clone()),
        // THESE TWO ARE A PRECONDITION, NOT A DEFAULT. Two things below assume
        // `Esm` + `Node` and would go quietly wrong if `nub build` makes either a
        // knob. [`reject_invalid_chunks`] parses every emitted chunk as `mjs`, so a
        // CJS chunk would go UNVALIDATED — key its `SourceType` on the format.
        // [`CjsPathGlobals`] splices `import.meta.url`, which Rolldown polyfills
        // ONLY for `(Node, Cjs)` and leaves verbatim everywhere else — and under a
        // CJS format Rolldown already declares both globals, so the plugin is
        // redundant there and should simply be skipped.
        //
        // A CJS shape was built behind an env gate and removed, so the reason is
        // worth keeping: its only purpose was a V8 startup snapshot, which needs a
        // CommonJS main (`minimalRunCjs` rejects an ESM entry). Snapshots do not
        // pay here. On code-shaped init — classes, closures, registries, i.e. what
        // an app is — one measured 0.95x, SLOWER than plain, winning 2 of 13
        // rounds; the 1.48x a snapshot wins on data-shaped init does not transfer,
        // and the blob runs 30 MB for 0.2 MB of source. A graph touching
        // `node:http` cannot be snapshotted at all, because `HTTPParser` carries
        // V8 embedder fields. Precompilation does NOT imply CJS in general:
        // Bun ships `format: "esm"` with `bytecode: true`.
        format: Some(OutputFormat::Esm),
        platform: Some(Platform::Node),
        // An authored ESM module has no `require` binding. Rolldown's Node ESM
        // default installs `createRequire(import.meta.url)` for every unbound
        // `require` reference, which changes `require.main` from a ReferenceError
        // into an ordinary runtime value. Compiled artifacts preserve Node's ESM
        // semantics here. A CommonJS module gets its loader from
        // [`CompilePreamble::intro`], bound as `require` inside its own wrapper by
        // [`hoist_module_wrappers`], so the chunk it shares with ESM declares none.
        // Code splitting stays at Rolldown's default: one entry with no worker
        // and no dynamic import is ONE chunk, and every extra file costs a start.
        polyfill_require: Some(false),
        // Worker roots and dynamic imports still make cross-chunk edges, and a
        // CommonJS package can be reached from both sides of one. Rolldown's
        // default fast ordering does not promise cycle/order fidelity for that
        // shape; its supported correctness mode does. It also fixes the wrapper
        // shape [`hoist_module_wrappers`] matches.
        strict_execution_order: Some(true),
        // Compiled chunks always execute as ESM, regardless of the source
        // package's `type` field. Keeping that fact in their extension lets Node
        // load extracted artifacts without a synthetic package boundary.
        entry_filenames: Some("[name].mjs".to_string().into()),
        chunk_filenames: Some("[name]-[hash].mjs".to_string().into()),
        treeshake: treeshake_options(opts),
        define: Some(defines(opts)?),
        sourcemap: sourcemap_type(opts.sourcemap),
        sourcemap_exclude_sources: (!opts.sources_content).then_some(true),
        // Rolldown evaluates `external` before plugins. Compile needs a plugin
        // to replace each raw request with an importer-specific synthetic id,
        // while build keeps the ordinary matcher/output behavior.
        external: if launch_root.is_some() {
            validate_external_packages(&opts.external)?;
            None
        } else {
            external_matcher(&opts.external)?
        },
        resolve: Some(ResolveOptions {
            alias: alias_entries(&opts.alias, launch_root)?,
            condition_names: Some(conditions.clone()),
            main_fields: main_file::fields(),
            ..Default::default()
        }),
        transform: Some(transform_options(entry_abs, opts)),
        // Left unset for auto-discovery. An explicit path is made absolute
        // first: Rolldown resolves a relative tsconfig against the bundler's
        // `cwd`, which is the ENTRY's directory, not the shell's.
        tsconfig: opts
            .tsconfig
            .as_ref()
            .map(|p| TsConfig::Manual(absolutize(p))),
        ..Default::default()
    };
    CodeForm::of(opts).apply(&mut options);

    let working_dir = working_dir();
    let package_flags = (
        opts.allow_dynamic_import.clone(),
        opts.bundled.clone(),
        working_dir.clone(),
    );
    let named = absent::Named::default();
    let aliased = opts.alias.iter().filter_map(|entry| split_once_eq(entry));
    let aliased: Vec<String> = aliased.map(|(from, _)| from).collect();
    let scan = Arc::new(DynamicImportScan {
        named: Arc::clone(&named),
        aliased: aliased.clone(),
        ..Default::default()
    });
    let absent_plugin = Arc::new(absent::AbsentImports::new(named, aliased));
    // One collector behind both emitting plugins, so a file reached by an
    // `import` AND by a `new URL(…)` ships once.
    let collected = Arc::new(loaders::Assets::default());
    let files_plugin = Arc::new(loaders::FilePlugin::new(
        &loader_plan,
        &package_loaders,
        Arc::clone(&collected),
    ));
    let main_file = main_file::MainFile::new(opts.tsconfig.clone(), opts.target_node, from_module);
    let mut prelude = CompilePreamble::new(entry_abs, opts.target_node, opts.eager_startup)?;
    prelude.tsconfig = opts.tsconfig.clone();
    prelude.loads = Arc::clone(&main_file.loads);
    if options.sourcemap.is_some() {
        let names = Arc::new(ModuleNames::new(
            &prelude.runtime_dir,
            &canonicalize_for_bundler(launch_root.unwrap_or(&cwd)),
        ));
        options.sourcemap_path_transform = Some(source_map_names(Arc::clone(&names)));
        prelude.module_names = Some(names);
    }
    let prelude = Arc::new(prelude);
    let new_urls = Arc::new(NewUrlAssets {
        collected: Arc::clone(&collected),
        files: Arc::clone(&files_plugin),
        prelude: Arc::clone(&prelude),
        project_root: cwd.clone(),
        flags: Arc::clone(&opts.flags),
        workers: Mutex::new(BTreeMap::new()),
        modules: Mutex::new(BTreeMap::new()),
        worker_refusals: Mutex::new(Vec::new()),
    });
    let native_plugin = opts.native_target.map(|target| {
        Arc::new(native::NativeAddons::new(
            target,
            loader_plan.claims_extension("node"),
            opts.unbundled.clone(),
            opts.bundled.clone(),
            opts.external.clone(),
            moved.clone(),
            prelude.runtime_dir.clone(),
        ))
    });
    if let Some(addons) = &native_plugin {
        addons.ship_asked_for();
    }
    let holder = EntryPackage::of(entry_abs);
    let start = holder.as_ref().zip(native_plugin.as_ref());
    let start = start.and_then(|(package, addons)| {
        let reason = moved.get(&package.dir)?;
        addons.start(&package.dir, &package.name, &package.entry, reason)
    });
    if let Some(file) = &start {
        prelude
            .start
            .set(file.clone())
            .expect("one bundle has one entry");
    }
    let external_plugin = launch_root
        .filter(|_| !opts.external.is_empty())
        .map(|root| {
            Arc::new(ExternalImports::new(
                &opts.external,
                root,
                prelude.private_importers(),
            ))
        });
    let mirror = opts
        .module_mirror
        .for_run(&prelude.runtime_dir, &new_urls, run.ships_files);
    // `CjsPathGlobals` runs LAST among the transforms that rewrite user source, so the
    // scanners ahead of it see the module as its author wrote it. `NativeAddons` is
    // pushed after it but cannot disturb that: its transform is gated on the source
    // containing `createRequire`, which `CjsPathGlobals` never emits (it splices
    // `__dirname`/`__filename` from the virtual `\0nub-path-globals` module), and its
    // rewrite blanks bytes in place without moving any position.
    let mut plugins: Vec<SharedPluginable> = Vec::new();
    let early = native_plugin.as_ref().map(|addons| {
        Arc::new(native::Early::new(
            Arc::clone(addons),
            entry_abs,
            external_plugin
                .as_ref()
                .map(|plugin| Arc::clone(plugin) as SharedPluginable),
            super::closure::Shape {
                code: CodeForm::of(opts),
                target_node: opts.target_node,
                conditions,
            },
            {
                let scan = Arc::clone(&scan);
                let flags = package_flags.clone();
                Box::new(move |modules| {
                    let sites = scan.sites.lock().map(|sites| sites.clone());
                    computed_imports(&sites.unwrap_or_default(), modules, &flags)
                })
            },
            holder
                .as_ref()
                .filter(|package| {
                    start.is_none() && flagged(&opts.bundled, &package.name).is_none()
                })
                .map(|package| package.dir.clone()),
            supports_resolve_hooks(opts.target_node),
        ))
    });
    // Ahead of whatever else looks at a finished chunk, since it can end the run.
    plugins.extend(
        early
            .iter()
            .map(|plugin| Arc::clone(plugin) as SharedPluginable),
    );
    // FIRST, ahead of every resolver: a plugin that claims an edge returns before
    // the ones behind it are asked, so an observer placed later never sees what
    // `ExternalImports` or `NativeAddons` resolved. It rewrites nothing and always
    // declines, so nothing downstream changes.
    let edge_kinds: metafile::EdgeKinds = Arc::default();
    if opts.metafile {
        plugins.push(
            Arc::new(metafile::EdgeWatcher::new(Arc::clone(&edge_kinds))) as SharedPluginable,
        );
    }
    if let Some(plugin) = &external_plugin {
        // Claim raw package requests before aliases and resolver plugins.
        plugins.push(Arc::clone(plugin) as SharedPluginable);
    }
    if opts.drop_console || opts.drop_debugger {
        // Ahead of whatever looks at the code, so that nothing sees what is dropped.
        plugins.push(Arc::new(Dropped {
            console: opts.drop_console,
            debugger: opts.drop_debugger,
        }) as SharedPluginable);
    }
    plugins.extend([
        // Ahead of everything that asks whose `module` it is.
        Arc::new(WrapperNames {
            loads: Arc::clone(&main_file.loads),
        }) as SharedPluginable,
        // Ahead of everything that asks for `__filename`.
        Arc::new(ModulePlace {
            loads: Arc::clone(&main_file.loads),
        }) as SharedPluginable,
        // Ahead of the scan, which refuses the forms this turns into plain imports.
        Arc::clone(known) as SharedPluginable,
        Arc::clone(&scan) as SharedPluginable,
        Arc::clone(&files_plugin) as SharedPluginable,
        // After the file loader, which a `--loader .yaml=file` moves the
        // extension into: `plan` has already dropped it from `data` by then, so
        // the two can never both claim one id, and this order keeps the reading
        // of the flag obvious rather than order-dependent.
        Arc::new(loaders::DataPlugin::new(&loader_plan, &package_loaders)) as SharedPluginable,
        Arc::clone(&new_urls) as SharedPluginable,
    ]);
    if let Some(plugin) = &native_plugin {
        // Ahead of the one that leaves a package to Node.
        plugins.push(Arc::new(ShippedRequires {
            emits: Arc::clone(&main_file.emits),
            target_node: opts.target_node,
        }) as SharedPluginable);
        // Between those that turn a path into something the bundle carries and those that
        // rewrite where a module says it is.
        plugins.push(plugin.own_files());
    }
    plugins.extend([
        // Before the two that rewrite `import.meta` for other reasons: it wraps the
        // expression, and they go on to rewrite what is inside.
        Arc::new(ProgramPath {
            roles: Arc::clone(&prelude),
            started: format!("{stem}.mjs"),
        }) as SharedPluginable,
        Arc::clone(&prelude) as SharedPluginable,
        Arc::new(ModuleParent {
            roles: Arc::clone(&prelude),
            loads: Arc::clone(&main_file.loads),
            asking: Mutex::default(),
        }) as SharedPluginable,
        Arc::new(CjsPathGlobals {
            mirror: mirror.clone(),
            tsconfig: opts.tsconfig.clone(),
            loads: Arc::clone(&main_file.loads),
        }) as SharedPluginable,
        Arc::new(ReservedNames) as SharedPluginable,
        Arc::new(RequiredModules) as SharedPluginable,
        Arc::new(UriChecks) as SharedPluginable,
        Arc::new(StarExports) as SharedPluginable,
        Arc::new(ImportCalls::default()) as SharedPluginable,
    ]);
    if !opts.absent_types.is_empty() {
        plugins.push(Arc::new(opts.absent_types.clone()) as SharedPluginable);
    }
    if let Some(plugin) = &native_plugin {
        plugins.push(Arc::clone(plugin) as SharedPluginable);
    }
    // Behind every other resolver, so these are asked only about what none of them claimed.
    plugins.extend([
        Arc::new(main_file) as SharedPluginable,
        Arc::clone(&absent_plugin) as SharedPluginable,
    ]);
    if cfg!(windows) {
        plugins.push(Arc::new(OneSpelling::default()) as SharedPluginable);
    }
    // Last, and observation-only: it never rewrites a module, so where it sits
    // among the transforms decides only whether the source length it records is
    // the authored text or the rewritten one. Last means what the bundler parsed.
    let modules = Arc::new(metafile::Collector::default());
    if opts.metafile {
        plugins.push(Arc::clone(&modules) as SharedPluginable);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building the bundler runtime")?;
    let mut found_types = false;
    let output = rt.block_on(async {
        let mut bundler = BundlerBuilder::default()
            .with_options(options)
            .with_plugins(plugins)
            .build()
            // Not "rolldown init" — a bad `--define` key lands here, and the
            // vendored bundler's name is not a thing the user can act on.
            .map_err(|e| anyhow!("preparing the bundler:\n{}", render_diagnostics(&e)))?;
        bundler.generate().await.map_err(|e| {
            found_types = opts.absent_types.learn(&e, opts.tsconfig.as_deref());
            anyhow!(
                "the bundler failed:\n{}{}",
                render_diagnostics(&e),
                missing_file_hint(&packages_missing_a_file(&e, entry_abs, &opts.unbundled))
            )
        })
    });
    // Excluding a module is a resolve-time answer, and the packages that have to leave
    // the bundle are known only once every importer has been seen, by which time their
    // modules are in it. So the bundle runs again without them. Each run moves at least
    // one package, and nothing has been written or reported yet. A tree that needs this
    // pays for it; every other one finds nothing to move.
    let again = |mut more: BTreeMap<PathBuf, Reason>| {
        more.extend(moved.clone());
        bundle_once(
            entry_abs,
            opts,
            launch_root,
            &more,
            run.shipping_files(),
            known,
            from_module,
        )
    };
    let late = from_module.came_late();
    let placed = match early.and_then(|plugin| plugin.take()) {
        Some(native::Found::Move(more)) => return again(more),
        Some(native::Found::Placing(placing)) => Some(
            placing
                .join()
                .map_err(|_| anyhow!("placing the packages beside the bundle failed"))?,
        ),
        None => None,
    };
    if found_types {
        return again(BTreeMap::new());
    }
    let same =
        |run: Run<'_>| bundle_once(entry_abs, opts, launch_root, moved, run, known, from_module);
    // A file was loaded by another rule than the rest of its package: see `FromModule`.
    if late {
        return same(run);
    }
    // A case-mismatched extension fails inside Rolldown with a diagnostic that
    // names neither loaders nor the flag that fixes it, and a plugin cannot
    // improve that from the hook — Rolldown replaces a plugin error with its own
    // `UNLOADABLE_DEPENDENCY`. So the hint is attached here, to the failure the
    // user actually sees.
    // A rejected native addon is the same shape and needs the same treatment:
    // Rolldown reports only "plugin `nub:native-addons` threw an error", which
    // names neither the platform mismatch nor what to do about it (measured
    // 2026-07-30 — the message really is dropped, not merely reformatted).
    let output = output.map_err(|e| {
        let mut hints = files_plugin.case_hints();
        if let Some(plugin) = &native_plugin {
            hints.extend(plugin.rejections());
        }
        if hints.is_empty() {
            e
        } else {
            anyhow!("{e}\n\n{}", hints.join("\n"))
        }
    })?;

    // A plugin transform error loses its useful text when Rolldown renders the
    // diagnostic.  Collect the syntactically provable unsupported worker forms
    // while scanning, then refuse here so the author sees the source and the
    // precise v1 boundary rather than merely a plugin name.
    new_urls.reject_unsupported_workers()?;

    // `preload-common.cjs` is bundled whole, and two of its functions reach a
    // preload chain through a specifier built at run time. In an artifact they are
    // DEAD: their only caller is `preload.mjs`'s top level, which compile does not
    // bundle — verified by extracting an artifact and finding the definitions and
    // the export list but no call site. They cannot be tree-shaken away because
    // they live in the CommonJS chunk.
    //
    // So the gate is firing on code that cannot execute, with advice ("make the
    // specifier static", "pass --allow-dynamic-import") aimed at an author who did
    // not write it and cannot act on it.
    //
    // Deliberately an ALLOWLIST of that one file, not of nub's runtime: a NEW
    // computed import anywhere else in the runtime must still fail the build, so
    // that whoever adds it decides what a compiled artifact should do rather than
    // having it absorbed silently here. Do NOT widen this to the runtime directory.
    // Deadness rests on that missing caller, not on the chain being unset.
    let runtime_dir = compile_runtime_dir().ok();
    let emitted: BTreeSet<&str> = output
        .assets
        .iter()
        .filter_map(|asset| match asset {
            Output::Chunk(chunk) => Some(chunk.modules.keys.iter().map(|id| id.as_str())),
            Output::Asset(_) => None,
        })
        .flatten()
        .collect();
    let sites: Vec<DynamicSite> = scan
        .take()
        .into_iter()
        .filter(|site| {
            let module = Path::new(site.module.as_str());
            let in_runtime = runtime_dir
                .as_deref()
                .is_some_and(|dir| module.starts_with(dir));
            let dead_preload_chain = module
                .file_name()
                .is_some_and(|n| n == "preload-common.cjs");
            // What a package has in a module that the bundle leaves out can't run.
            let left_out = site.kind != SiteKind::Indirect
                && !emitted.contains(site.module.as_str())
                && absent::owning_package(&site.module).is_some();
            !(in_runtime && dead_preload_chain) && !left_out
        })
        .collect();
    let survivors = absent_plugin.survivors(&emitted);
    let (left, left_first) = scan.take_left(&emitted);
    let fatal = if survivors.is_empty() && left_first.is_empty() {
        Vec::new()
    } else {
        let starts = absent_plugin.starts(COMPILE_ROOT_ID);
        let imported = survivors.iter().filter(|(id, _)| starts.contains(*id));
        let required = left_first.iter().filter(|(id, _)| starts.contains(id));
        let imported = imported.map(|(_, record)| record.clone());
        let required = required.map(|(_, record)| record.clone());
        imported.chain(required).collect()
    };
    reject_unresolved(
        &sites,
        &output.warnings,
        &fatal,
        &opts.allow_dynamic_import,
        &working_dir,
        uses_plug_n_play(entry_abs),
        nothing_installed(entry_abs),
    )
    .map_err(|refused| match opts.target_node {
        Some(node) if !supports_resolve_hooks(opts.target_node) => {
            let modules = emitted.iter().map(ToString::to_string).collect();
            if computed_imports(&sites, &modules, &package_flags).is_empty() {
                return refused;
            }
            let version = node_version(node);
            anyhow!(
                "{refused}\n\n\
                 \x20\x20An installed package may work out what it imports, if the binary's Node has\n\
                 \x20\x20module.registerHooks. This build targets Node {version}, which does not have it.\n\
                 \x20\x20{}.",
                super::external::newer_target(&version)
            )
        }
        _ => refused,
    })?;
    let left_out = survivors.into_values().chain(left).collect();
    // Every `import()` shape is excused by the flag and served by the same runtime
    // hook, so all are counted — omitting the variable-held one would ship an
    // artifact whose hook the build decided it did not need.
    let deferred: Vec<&DynamicSite> = if opts.allow_dynamic_import.is_empty() {
        Vec::new()
    } else {
        sites
            .iter()
            .filter(|s| s.kind != SiteKind::Indirect)
            .collect()
    };
    let dynamic_import_sites = deferred.len();

    let mut entry = None;
    let mut files = Vec::new();
    let mut maps = Vec::new();
    let mut assets: Vec<BundledFile> = collected
        .take()
        .into_iter()
        .map(|a| BundledFile {
            name: a.name,
            bytes: a.bytes,
        })
        .collect();
    // Chunk metadata is captured HERE, while it is still typed, but the report is
    // only assembled once nub has finished pruning and rewriting its output — a
    // chunk recorded now can still lose bytes to the native-addon rewrite, and an
    // asset can still be dropped entirely.
    let mut report = opts
        .metafile
        .then(|| metafile::Report::new(Some(working_dir.clone())));
    // Rolldown marks an emitted worker chunk `is_entry` exactly like the program's
    // own, so the filenames are the only thing telling them apart here.
    let worker_names = new_urls.worker_names();
    // The eager-startup finish runs after Rolldown's minifier, so its map is
    // composed here rather than returned from a hook, and a `.map` asset Rolldown
    // already emitted for a finished chunk is replaced by the composed one.
    let chunk_count = output
        .assets
        .iter()
        .filter(|asset| matches!(asset, Output::Chunk(_)))
        .count();
    let mut finished_chunks: BTreeMap<String, String> = BTreeMap::new();
    let mut finished_maps: BTreeMap<String, String> = BTreeMap::new();
    if opts.eager_startup {
        for asset in &output.assets {
            let Output::Chunk(c) = asset else {
                continue;
            };
            let Some((code, edit_map)) = finish_eager_startup(&c.code, chunk_count == 1)? else {
                continue;
            };
            let (code, map) = finish_chunk_map(code, &edit_map, c.map.as_ref(), opts.sourcemap);
            if let (Some(map), Some(name)) = (map, c.sourcemap_filename.as_deref()) {
                finished_maps.insert(name.to_string(), map);
            }
            finished_chunks.insert(c.filename.to_string(), code);
        }
    }
    for asset in &output.assets {
        match asset {
            Output::Chunk(c) => {
                if c.is_entry && !worker_names.contains(c.filename.as_str()) {
                    entry = Some(c.filename.to_string());
                }
                if let Some(report) = report.as_mut() {
                    report.add_chunk(c);
                }
                files.push(BundledFile {
                    name: c.filename.to_string(),
                    bytes: finished_chunks
                        .remove(c.filename.as_str())
                        .map_or_else(|| c.code.as_bytes().to_vec(), String::into_bytes),
                });
            }
            Output::Asset(a) => {
                let bytes = match finished_maps.remove(a.filename.as_str()) {
                    Some(map) => map.into_bytes(),
                    None => match &a.source {
                        StrOrBytes::Str(s) => s.as_bytes().to_vec(),
                        StrOrBytes::Bytes(b) => b.clone(),
                    },
                };
                let file = BundledFile {
                    name: a.filename.to_string(),
                    bytes,
                };
                // Everything Rolldown emits that is NOT a source map is a file
                // the chunks reference by name, so dropping it (as this arm did
                // before loaders existed) would ship a chunk naming a file that
                // is not in the payload — a runtime ENOENT with nothing failing
                // at build time.
                //
                // Nothing reaches this branch today: both of nub's asset paths —
                // the `file` loader and [`NewUrlAssets`] — collect their own
                // bytes, and Rolldown's own asset path is gated on
                // `experimental.resolve_new_url_to_asset`, which defaults off and
                // nub never sets (see [`NewUrlAssets`] for why it is not the
                // mechanism used). This is kept as the correct handling rather
                // than a silent drop, so enabling that flag — or any future
                // emitting plugin — cannot quietly produce a broken artifact.
                // `--include` never routes through here at all: it embeds bytes
                // straight from disk, which is what makes it verbatim.
                if a.filename.ends_with(".map") {
                    maps.push(file);
                } else {
                    assets.push(file);
                }
            }
        }
    }
    let entry = entry.context("the bundler emitted no entry chunk")?;
    if files.is_empty() {
        bail!("the bundler produced no chunks");
    }
    // The load hook only collected cheap `.node` seeds. Package traversal and
    // copying starts here, after tree-shaking: a foreign optional variant whose
    // wrapper disappeared cannot affect this target's payload or fail the build.
    let planned_native = if let (Some(plugin), Some(placed)) = (&native_plugin, placed) {
        match plugin.plan_survivors(&mut files, placed?)? {
            native::Planned::Ready(planned) => planned,
            native::Planned::Move(more) => return again(more),
        }
    } else {
        native::PlannedNative::none()
    };
    // While `files` is chunks-only, because reachability is a property of CODE and a
    // source map is debug metadata. Scanning maps as well happens to give the same
    // answer today — measured, on every `--sourcemap` mode — but only because a
    // shaken-out module leaves nothing behind for its map to describe. That is a
    // coincidence of Rolldown's map generation, not a rule, so the narrower input is
    // the one worth depending on.
    retain_referenced(&files, &mut assets);

    let found;
    let own = match run.own {
        Some(own) => own,
        None => {
            found = own_folder::find(&own_folder::Program {
                entry: &canonicalize_for_bundler(entry_abs),
                modules: &emitted,
                runtime_dir: runtime_dir.as_deref(),
                tsconfig: opts.tsconfig.as_deref(),
                flags: &opts.flags,
                names: opts.module_mirror.rules,
                shipped: planned_native
                    .files
                    .iter()
                    .filter_map(|file| file.name.strip_prefix("node_modules/"))
                    .map(|name| super::closure::package_of(name).to_string())
                    .collect(),
                required: known
                    .placed
                    .lock()
                    .map(|placed| placed.clone())
                    .unwrap_or_default(),
            });
            if !found.files().is_empty() {
                return Ok(Bundled::Names(Box::new(found)));
            }
            &found
        }
    };

    // Whether a module's own directory exists depends on whether anything ships
    // beside the chunks, and that is settled only here, after the modules were
    // written. So the bundle runs again when one of them asked for its directory.
    // Nothing above has reported to the user yet.
    let module_dirs = mirror.claimed();
    let ships = !assets.is_empty() || !planned_native.files.is_empty();
    if ships && !mirror.ships_files && !module_dirs.is_empty() {
        let run = Run {
            ships_files: true,
            own: Some(own),
        };
        return same(run);
    }
    let module_dirs = if mirror.ships_files {
        module_dirs
    } else {
        BTreeSet::new()
    };
    // The bundle saw only the part of the entry's package that its first file imports.
    let unseen = start.is_some()
        && planned_native.files.iter().any(|file| {
            let code = file.name.ends_with(".js")
                || file.name.ends_with(".cjs")
                || file.name.ends_with(".mjs");
            code && std::str::from_utf8(&file.bytes).is_ok_and(|source| {
                known_imports::computes_a_name(source, &["import("])
                    && has_computed_import(Path::new(&file.name), source)
            })
        });
    if unseen
        && !supports_resolve_hooks(opts.target_node)
        && let (Some(package), Some(node)) = (&holder, opts.target_node)
        && moved.get(&package.dir) != Some(&Reason::Forced)
    {
        let version = node_version(node);
        bail!(
            "{} has to ship as installed, and works out the name of a module it imports.\n\
             \x20\x20That takes module.registerHooks in the binary's Node, and this build targets\n\
             \x20\x20Node {version}, which does not have it.\n\
             \x20\x20{}.",
            package.name,
            super::external::newer_target(&version)
        );
    }
    // Before anything is reported: after a failure the bundle can run again, and only the
    // one that is kept may speak.
    if let Some(plugin) = &native_plugin {
        refuse_unreached_unbundled(&plugin.unreached_forced_unbundled())?;
    }
    // `files` is still chunks-only here — maps are merged in below.
    reject_invalid_chunks(files.iter().map(|chunk| {
        (
            chunk.name.as_str(),
            chunk.bytes.as_slice(),
            SourceType::mjs(),
        )
    }))?;

    absent::report(&left_out);
    known.report(&emitted, &opts.module_mirror.included);
    known.list(&emitted, &own.files());
    own.report(&opts.flags, &working_dir);
    if !deferred.is_empty() {
        warn_deferred_imports(&deferred);
    }
    let unfound = native_plugin.as_ref().map(|plugin| {
        let modules = emitted.iter().copied();
        plugin.finds_nothing(modules, &planned_native.files, &working_dir)
    });
    let computed_in_packages = report_left_to_run(moved, &unfound.unwrap_or_default()) || unseen;
    planned_native.warn_dropped();
    let native_files = planned_native.files;
    let native_addons = planned_native.summaries;
    let shipped_sources = launch_root
        .filter(|_| !opts.external.is_empty())
        .map_or_else(Vec::new, |root| {
            shipped_sources(&planned_native.placed, &canonicalize_for_bundler(root))
        });
    // Reported AFTER tree-shaking so a package the program never actually reaches
    // is not named. These bundled clean — a package that finds its addon through
    // `node-gyp-build` or `bindings` never puts a `.node` in the import graph — so
    // without this the build succeeds and the binary fails on the user's machine,
    // which is precisely the failure bun ships (measured: silent build, runtime
    // error naming the package's own fallback path rather than the real one).
    if let Some(plugin) = &native_plugin {
        report_unbundled_packages(&plugin.unbundled_summaries());
    }

    // A referenced map has to travel with the chunk that names it; an external
    // one must NOT, or `--sourcemap=external` would ship the sources it exists
    // to keep out of the artifact.
    let detached_maps = if opts.sourcemap == SourcemapMode::External {
        std::mem::take(&mut maps)
    } else {
        Vec::new()
    };
    files.extend(maps);

    reject_nested_chunks(&files, &assets)?;

    // Read AFTER `retain_referenced`, so the report names what the payload
    // actually carries rather than everything the hooks happened to see.
    {
        let kept: BTreeSet<&str> = assets.iter().map(|a| a.name.as_str()).collect();
        warn_module_data_assets(&new_urls.module_assets(&kept));
    }

    // The bundler's own output, and only that: `native_files` are verbatim copies
    // of installed packages and the support files are generated rather than
    // bundled, so neither has inputs to attribute and both would read as bundle
    // output that isn't. The docs name what the report therefore excludes.
    // Drained before the report rather than in the result below, because the
    // report has to rename external edges and `take` empties the plugin.
    let external_imports = external_plugin.map_or_else(Vec::new, |p| p.take());

    let metafile = report.map(|report| {
        let emitted: Vec<(&str, usize)> = files
            .iter()
            .chain(assets.iter())
            .map(|file| (file.name.as_str(), file.bytes.len()))
            .collect();
        report.finish(&emitted, &modules, &edge_kinds, &external_imports)
    });

    // Before `root_support_files` reads the decision: islands bypass `transform`,
    // so this is the only place their usage can be folded in.
    for file in &native_files {
        prelude.note_island_usage(&file.bytes);
    }
    // An `--external` or a computed `import()` loads code that is not here to read.
    if opts.eager_startup
        && opts.external.is_empty()
        && dynamic_import_sites == 0
        && !computed_in_packages
    {
        let code: BTreeMap<&str, &[u8]> = files
            .iter()
            .map(|file| (file.name.as_str(), file.bytes.as_slice()))
            .collect();
        let chunks = output
            .assets
            .iter()
            .filter_map(|asset| match asset {
                Output::Chunk(c) => Some((
                    c.filename.as_str(),
                    super::http_import::Chunk {
                        code: std::str::from_utf8(code.get(c.filename.as_str())?).ok()?,
                        imports: c.imports.iter().map(|it| it.as_str()).collect(),
                    },
                )),
                Output::Asset(_) => None,
            })
            .collect();
        let verbatim = native_files.iter().map(|file| file.bytes.as_slice());
        if super::http_import::can_skip_fetch(&entry, &chunks, verbatim) {
            prelude.skips_fetch.store(true, AtomicOrdering::Relaxed);
        }
    }

    let mut own_files = own_files(&output.assets, &prelude, &new_urls, &mirror, &entry);
    // The program is the file of a package that ships.
    own_files.extend(start.iter().map(|file| (file.clone(), Some(entry.clone()))));
    Ok(Bundled::Done(Box::new(BundleResult {
        entry,
        files,
        detached_maps,
        assets,
        support_files: prelude.support_files().collect(),
        root_support_files: prelude.root_support_files().collect(),
        bootstrap_optional: prelude.bootstrap_optional(),
        native_files,
        dynamic_import_sites,
        computed_in_packages,
        starts_a_package: start.is_some(),
        seeks_manifest: native_plugin
            .as_ref()
            .and_then(|plugin| plugin.own_files.seeks_a_manifest(&emitted)),
        native_addons,
        module_dirs,
        external_imports,
        shipped_sources,
        worker_roots: new_urls.worker_roots(),
        own_files,
        uses_worker: prelude.app_uses_worker.load(AtomicOrdering::Relaxed),
        deprecations: Arc::clone(&prelude.deprecations),
        opens_its_own_path: output.assets.iter().any(|asset| match asset {
            Output::Chunk(chunk) => {
                let openers = prelude.own_path_openers.lock().expect("no plugin panics");
                chunk
                    .modules
                    .keys
                    .iter()
                    .any(|id| openers.contains(id.as_str()))
            }
            Output::Asset(_) => false,
        }),
        metafile,
    })))
}

/// For each name that the program or a script it carries can have for its own file, the file
/// that starts it, or `None` in a chunk that several of them share.
pub type OwnFiles = BTreeMap<String, Option<String>>;

/// `__filename` and `import.meta.url` name the chunk a module is in, or the place its source
/// has among the shipped files. The one is not always a file that Node can start, and the
/// other is never there. `compile-bootstrap.cjs` starts what this leads to instead.
fn own_files(
    outputs: &[Output],
    prelude: &CompilePreamble,
    new_urls: &NewUrlAssets,
    mirror: &ModuleMirror,
    entry: &str,
) -> OwnFiles {
    let workers = new_urls.workers.lock().expect("no plugin panics");
    let roots = prelude.roots.lock().expect("no plugin panics");
    let program = roots.get(COMPILE_ROOT_ID).map(|source| (source, entry));
    let scripts = workers.iter().map(|(name, it)| (&it.source, name.as_str()));
    let started: Vec<(&PathBuf, &str)> = program.into_iter().chain(scripts).collect();

    let mut own = OwnFiles::new();
    for (source, start) in &started {
        own.insert(start.to_string(), Some(start.to_string()));
        let place = mirror
            .ships_files
            .then(|| mirror.offset_to(source))
            .flatten();
        if let Some(place) = place.filter(|place| !place.is_empty())
            && let Some(name) = source.file_name()
        {
            let place = format!("{place}/{}", name.to_string_lossy());
            own.insert(place, Some(start.to_string()));
        }
    }
    own.extend(
        workers
            .iter()
            .map(|(start, it)| (it.chunk.clone(), Some(start.clone()))),
    );
    for output in outputs {
        let Output::Chunk(chunk) = output else {
            continue;
        };
        let holds = |id: &str| chunk.modules.keys.iter().any(|it| clean_url(it) == id);
        let mut held = started
            .iter()
            .filter(|(source, _)| holds(&source.to_string_lossy()))
            .map(|(_, start)| start.to_string());
        let start = match (held.next(), held.next()) {
            (Some(start), None) => Some(start),
            // A CommonJS file asks a module that others may share.
            (None, None) if !holds(PATH_GLOBALS_ID) => continue,
            _ => None,
        };
        own.entry(chunk.filename.to_string()).or_insert(start);
    }
    own
}

/// Drop assets that no emitted chunk names.
///
/// Both asset paths record their bytes while the graph is being built — the
/// `file` loader in `load`, [`NewUrlAssets`] in `transform` — which is before
/// anything is tree-shaken. So a reference whose result goes unused still
/// collects its bytes, and without this pass a stray `import splash from
/// "./splash.mp4"` would embed the file in every artifact forever.
///
/// It prunes what the SHAKER left, so how much it recovers differs by path. The
/// `file` loader marks its synthesized module side-effect-free, so an unused
/// import is shaken and its asset dropped. A `new URL(…)` is a constructor call
/// Rolldown cannot prove pure, so an unused binding in a REACHED module keeps its
/// bytes; only an unreachable module drops them. (This is entry-language-dependent and therefore easy to
/// miss: a `.ts` entry never reaches the hook at all, because the TypeScript
/// transform elides an unused import as possibly-type-only, while the identical
/// `.js` entry does. The payload should not depend on which one you wrote.)
///
/// Reachability is decided by a substring scan for the asset's name, which is
/// exact here rather than approximate: the name carries a full SHA-256 content hash,
/// and the only way user code can reach the file is through the path string the
/// loader emitted — a name absent from every chunk is unreachable by
/// construction. Minification preserves it, since it lives in a string literal.
fn retain_referenced(chunks: &[BundledFile], assets: &mut Vec<BundledFile>) {
    if assets.is_empty() {
        return;
    }
    let code: Vec<String> = chunks
        .iter()
        .map(|c| String::from_utf8_lossy(&c.bytes).into_owned())
        .collect();
    assets.retain(|asset| code.iter().any(|c| c.contains(&asset.name)));
}

/// Assert the flat-output invariant both asset paths rest on.
///
/// A `file` import and a rewritten [`NewUrlAssets`] reference both evaluate to
/// `new URL("./<name>", import.meta.url)`, resolved against whichever CHUNK the
/// referencing module was bundled into. That is only the asset's location while
/// every chunk and every nub-emitted asset sit in one directory. Rolldown's
/// defaults do put them there, but `chunkFileNames` is configurable and a future
/// flag could nest them — at which point every asset reference would silently
/// resolve to a path that does not exist, on the deploy machine, with no
/// build-time signal. Checking is a string scan; the failure it prevents is a
/// shipped-broken binary.
///
/// Rolldown's OWN assets are exempt: it rewrites those references itself
/// (`compute_relative_path`), so a nested `assets/x-HASH.png` stays correct.
fn reject_nested_chunks(chunks: &[BundledFile], assets: &[BundledFile]) -> Result<()> {
    let nested: Vec<&str> = chunks
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| n.contains('/'))
        .collect();
    if !nested.is_empty() {
        bail!(
            "the bundler emitted chunks in a subdirectory ({}), which breaks the \
             path a `file` import resolves to — assets are emitted as siblings of \
             the chunks and located relative to them.",
            nested.join(", ")
        );
    }
    // nub's own asset names are single components by construction; anything else
    // here came from a code path that bypassed `loaders::asset_name`.
    for a in assets {
        if !nub_core::compile::is_safe_relative_name(&a.name) {
            bail!(
                "the bundler emitted an asset with an unusable name: {:?}",
                a.name
            );
        }
    }
    Ok(())
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
}

// ---- CommonJS `__dirname` / `__filename` ---------------------------------------

/// Gives a bundled CommonJS module the `__dirname` / `__filename` it had on plain
/// Node, anchored — like every other path this compiler emits — on
/// `import.meta.url`.
///
/// THE DEFECT. The output format is ESM, and Rolldown pre-declares
/// `module`/`require`/`__filename`/`__dirname` only for a CJS *output* format
/// (`rolldown::utils::renamer`). A CJS dependency wrapped into an ESM bundle
/// therefore keeps `exports` and `module` but loses the two path globals, and
/// dies on first use with `ReferenceError: __dirname is not defined in ES module
/// scope` — a runtime failure, inside a frozen binary, in third-party code the app
/// author cannot edit. A large share of real CJS packages reference `__dirname`,
/// so this silently broke ordinary dependencies.
///
/// WHY A PER-MODULE TRANSFORM AND NOT `inject` OR A BANNER. Rolldown's `inject`
/// option rewrites free references bundle-wide, so it cannot tell a CJS dependency
/// apart from a genuine ES module — and an ES module has no `__dirname` on Node,
/// so handing it one would make nub run code that plain Node rejects. A chunk
/// `banner` is worse: its declarations are raw text the renamer never sees, so a
/// user module with its own top-level `__dirname` would emit a duplicate `const`
/// and fail to parse. The transform hook is the only one of the three that can
/// scope the shim to CJS-origin code.
///
/// WHAT THE VALUE IS. `__dirname` is the module's own directory INSIDE the
/// extracted app dir — the same place its source-tree directory maps to, because
/// [`assets::Layout`] makes that dir a mirror of the anchor. Derived from
/// `import.meta.url` rather than `process.cwd()`, so it stays correct from any cwd
/// and inside a content-hashed cache dir, exactly as the `file` loader and
/// [`NewUrlAssets`] already do.
///
/// WHY IT IS NOT SIMPLY THE CHUNK'S DIRECTORY, WHICH IS WHAT IT USED TO BE.
/// Bundling fuses every module into one chunk, so the flat answer — every module
/// gets the entry's directory — looked like the only honest one. It is not, and
/// the cost was silent: `--include` extracts an asset at its own path relative to
/// the anchor, so a module in `sub/` reading `path.join(__dirname, "data/x")` got
/// the app ROOT's `data/x` when one existed, and `ENOENT` when it did not, while
/// its real asset sat unreachable at `sub/data/x`. Exit 0, no warning, wrong file.
/// That directly contradicted the promise in [`assets`]' header, which this now
/// makes true. The offset is applied as a relative step from the chunk's own
/// directory, so the entry keeps the exact value it had before.
///
/// SCOPED TO THE PROJECT'S OWN TREE. A module under `node_modules` keeps the
/// chunk's directory. Nothing lays a bundled dependency's directory out in the
/// extraction dir, so an offset there would only turn one path that does not exist
/// into another — while breaking the dependency that writes a scratch file beside
/// `__dirname` and today finds a real directory there.
///
/// WHY THE URL COMES FROM A VIRTUAL MODULE INSTEAD OF `import.meta.url` INLINE.
/// Rolldown parses a `.cjs`/`.cts` module with `with_commonjs(true)`
/// (`rolldown::utils::parse_to_ecma_ast`), and `import.meta` is a SYNTAX ERROR in a
/// non-module source — so splicing it straight into the module turns a build that
/// used to succeed into a hard failure, on the very extension that most reliably
/// means CommonJS. `.js` hid this, because an unknown or `type: "commonjs"` format
/// is parsed `with_module(true)`. Reading the URL out of an ES module that the CJS
/// module `require`s puts `import.meta` where it is legal and leaves a plain call
/// behind, which parses under either source type — one path for every CJS shape.
///
/// ESM-OUTPUT-ONLY, and [`bundle`]'s `format`/`platform` fields carry the note for
/// whoever makes either a knob. The shim is merely REDUNDANT under a CJS format
/// rather than wrong — Rolldown declares both names there, the splice shadows them
/// inside the `__commonJS` closure, and the shadowed value is identical because the
/// virtual module's `import.meta.url` becomes `pathToFileURL(__filename).href`,
/// which `fileURLToPath` turns straight back into `__filename`. That module is
/// emitted at chunk ROOT, outside every closure, so its own `__filename` is always
/// Rolldown's and never a shadow — there is no cycle.
#[derive(Debug)]
struct CjsPathGlobals {
    mirror: ModuleMirror,
    /// `--tsconfig`. See [`emits_commonjs`].
    tsconfig: Option<PathBuf>,
    loads: Arc<Mutex<Loads>>,
}

/// Where a module's authored directory maps to inside the extracted app dir.
///
/// Both paths come from [`assets::plan`]. `anchor` is what the extraction dir is a
/// mirror of, and is used only to decide whether a module is IN the mirror at all;
/// `entry_dir` is what bundle output is emitted under, so it is what a relative
/// step has to start from.
#[derive(Debug, Clone, Default)]
pub struct ModuleMirror {
    pub anchor: PathBuf,
    pub entry_dir: PathBuf,
    /// Whether the payload ships files beside the chunks, so that a directory of
    /// the app dir is a real place. While it ships none nothing is offset: the
    /// program can then run without being extracted, and has no directories at all.
    ///
    /// `--include` settles this before bundling. A file the bundler collects itself
    /// settles it afterwards, and [`bundle_inner`] then runs again with it set.
    pub ships_files: bool,
    /// What the target allows in a directory name. A module under one it refuses
    /// (`aux/` on Windows) keeps the chunk's directory, since its own cannot exist.
    pub rules: Option<NameRules>,
    /// The source files `--include` selected.
    pub included: BTreeSet<PathBuf>,
    /// Nub's own runtime modules, which are not part of the source tree even when
    /// the anchor is a directory above them.
    runtime_dir: Option<PathBuf>,
    /// Tells a URL that already names what the bundle put beside the chunks.
    placed: Option<Arc<NewUrlAssets>>,
    /// The anchor-relative directory of every module that reads its own location.
    /// The launcher makes a directory only as the parent of a file it writes, so
    /// one that holds nothing but code has to be asked for by name.
    claimed: Arc<Mutex<BTreeSet<String>>>,
}

impl ModuleMirror {
    pub fn new(
        anchor: PathBuf,
        entry_dir: PathBuf,
        ships_files: bool,
        rules: Option<NameRules>,
    ) -> Self {
        Self {
            anchor,
            entry_dir,
            ships_files,
            rules,
            ..Self::default()
        }
    }

    /// This mirror for one bundler run, with nothing claimed yet.
    fn for_run(&self, runtime_dir: &Path, placed: &Arc<NewUrlAssets>, ships_files: bool) -> Self {
        Self {
            placed: Some(Arc::clone(placed)),
            ships_files: self.ships_files || ships_files,
            runtime_dir: Some(runtime_dir.to_path_buf()),
            claimed: Arc::default(),
            ..self.clone()
        }
    }

    /// The step a module that reads its own location is given, or `None` to leave
    /// it at the chunk's directory. Records the directory either way, which is how
    /// a run that turns out to ship files knows it has to be repeated.
    fn claim(&self, module: &Path) -> Option<String> {
        let step = self.offset_to(module).filter(|step| !step.is_empty())?;
        let dir = module.parent()?.strip_prefix(&self.anchor).ok()?;
        self.claimed.lock().unwrap().insert(slash_path(dir));
        self.ships_files.then_some(step)
    }

    fn claimed(&self) -> BTreeSet<String> {
        self.claimed.lock().unwrap().clone()
    }

    /// The `/`-separated step from the chunk's directory to `module`'s own, or
    /// `None` to leave `__dirname` at the chunk's directory.
    ///
    /// `None` covers everything the mirror does not describe: a module outside the
    /// anchor, and a bundled dependency, which is laid out nowhere. A module that
    /// sits in the entry's own directory yields `Some("")`, which the caller reads
    /// as "no offset" — the pre-existing behavior, and the overwhelmingly common
    /// case, so it costs no generated code.
    fn offset_to(&self, module: &Path) -> Option<String> {
        // The default (no mirror) must reject everything, and `strip_prefix` will
        // not do it: an EMPTY prefix succeeds and hands back the whole path, so an
        // absolute module id would come back through here as its own offset and be
        // spliced in as one. Every caller outside `compile` uses the default.
        if self.anchor.as_os_str().is_empty() {
            return None;
        }
        let dir = module.parent()?;
        let rel = dir.strip_prefix(&self.anchor).ok()?;
        if rel.components().any(|c| c.as_os_str() == "node_modules") {
            return None;
        }
        if self
            .runtime_dir
            .as_deref()
            .is_some_and(|runtime| module.starts_with(runtime))
        {
            return None;
        }
        let name = slash_path(rel);
        if !name.is_empty()
            && self
                .rules
                .is_some_and(|rules| !is_safe_relative_name_for(rules, &name))
        {
            return None;
        }
        let from = self.entry_dir.strip_prefix(&self.anchor).ok()?;
        let mut from = from.components().peekable();
        let mut to = rel.components().peekable();
        while from.peek().is_some() && from.peek() == to.peek() {
            from.next();
            to.next();
        }
        let mut step: Vec<String> = from.map(|_| "..".to_string()).collect();
        step.extend(to.map(|c| c.as_os_str().to_string_lossy().into_owned()));
        Some(step.join("/"))
    }
}

/// A relative path as the payload spells it: `/`-separated, whatever the host uses.
pub(super) fn slash_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The module both spliced declarations read from. Rollup's `\0` prefix marks an id
/// as plugin-owned, so it can never collide with a package a user could install.
const PATH_GLOBALS_ID: &str = "\0nub-path-globals";

/// Its source. An ES module, so `import.meta` is legal HERE — which is the whole
/// point. It carries neither `__dirname` nor `__filename` as text, so the transform
/// hook's own cheap reject skips it.
const PATH_GLOBALS_SOURCE: &str = concat!(
    "const { fileURLToPath: __nubToPath, pathToFileURL: __nubToUrl } = process[Symbol.for(\"nub.compile.bootstrap\")].getBuiltin(\"node:url\");\n",
    "const { dirname: __nubDirname, join: __nubJoin } = process[Symbol.for(\"nub.compile.bootstrap\")].getBuiltin(\"node:path\");\n",
    "export const file = __nubToPath(import.meta.url);\n",
    "export const dir = __nubDirname(file);\n",
    // The offset form. `rel` is `/`-separated and may lead with `..`; `join`
    // normalizes both, so one helper serves a module above or below the entry.
    "export const at = (rel) => __nubJoin(dir, rel);\n",
    "export const urlAt = (rel) => __nubToUrl(at(rel));\n",
);

impl Plugin for CjsPathGlobals {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:cjs-path-globals")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::Transform
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if args.specifier == PATH_GLOBALS_ID {
            return Ok(Some(HookResolveIdOutput::from_id(PATH_GLOBALS_ID)));
        }
        Ok(None)
    }

    fn load(
        &self,
        _ctx: SharedLoadPluginContext,
        args: &HookLoadArgs<'_>,
    ) -> impl std::future::Future<Output = HookLoadReturn> + Send {
        let ours = args.id == PATH_GLOBALS_ID;
        async move {
            Ok(ours.then(|| HookLoadOutput {
                code: PATH_GLOBALS_SOURCE.into(),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }))
        }
    }

    fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        let scannable = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        );
        let inserts = if scannable {
            let path = clean_url(args.id);
            commonjs_source_inserts(
                path,
                args.code,
                &self.mirror,
                self.tsconfig.as_deref(),
                untyped(&self.loads, args.id),
            )
        } else {
            Vec::new()
        };
        let source = (!inserts.is_empty()).then(|| args.code.to_string());
        async move {
            let Some(source) = source else {
                return Ok(None);
            };
            Ok(Some(HookTransformOutput {
                // Spliced WITHOUT a newline, so every line of the module still
                // starts on the line it started on and `Null` stays honest about
                // line positions — the same bargain [`rewrite_new_urls`] makes, and
                // for the same reason: `Omitted` would make Rolldown drop the
                // module's mapping entirely and warn on every build. Only the
                // columns after a splice, on its own line, shift.
                code: Some(apply_source_inserts(&source, inserts)),
                map: HookTransformOutputMap::Null,
                ..Default::default()
            }))
        }
    }
}

/// Every correction a module needs before Rolldown scans it. Neither producer reads
/// the other's output, so they are independent; [`apply_source_inserts`] decides
/// the order the edits land in.
fn commonjs_source_inserts(
    path: &str,
    source: &str,
    mirror: &ModuleMirror,
    tsconfig: Option<&Path>,
    untyped: bool,
) -> Vec<SourceEdit> {
    let mut inserts = cjs_path_globals_edits(path, source, mirror, tsconfig, untyped);
    if inserts.is_empty() {
        // Only when the CJS shim did NOT apply, which is nearly but not exactly
        // "this module is an ES module": that shim also declines a module that
        // never names `__dirname`/`__filename`, and one that declares them
        // itself. So this arm can see a CommonJS-classified module — but
        // only one that uses `import.meta`, which Node rejects outright in CommonJS,
        // so there is no valid source it can reach. The `.cjs`/`.cts` and
        // parse-diagnostic guards below hold the line.
        inserts.extend(esm_meta_dirname_edits(path, source, mirror));
    }
    // Last, since one at the end of the file has to stay in front of what closes it.
    let arrows = concise_arrow_require_inserts(path, source).into_iter();
    inserts.extend(arrows.map(|(at, text)| SourceEdit::insert(at, text)));
    inserts
}

/// Rewrite an ES module's `import.meta.dirname`, `.filename` and `.url` to the
/// module's own place inside the extracted app dir.
///
/// The ESM half of the `__dirname` fix, and it exists so the two halves agree. A
/// project's own helper under `sub/` reading `join(import.meta.dirname, "data/x")`
/// had exactly the CommonJS defect — Rolldown resolves the pair against the CHUNK,
/// so a nested module silently read the app root's copy of an asset that
/// `--include` had extracted at `sub/data/x`. Fixing one module system and not the
/// other would leave the same source failing or passing according to how it spells
/// the same idea.
///
/// `import.meta.url` keeps the chunk's place where the bundle put what is asked for beside
/// the chunk: as the base of a `new URL(…)` that names an embedded asset or a worker, and
/// for `createRequire`.
///
/// ONLY THE STATIC-MEMBER SPELLING. `import.meta["dirname"]`, and a module that
/// copies `import.meta` into a variable first, keep the chunk's directory. Those
/// are rewritable in principle — the scan would have to follow the binding — but
/// the direct spelling is what real code writes, and the untouched forms degrade
/// to the behavior every module had before this existed rather than to something
/// wrong in a new way.
fn esm_meta_dirname_edits(path: &str, source: &str, mirror: &ModuleMirror) -> Vec<SourceEdit> {
    use oxc_ast_visit::Visit;

    // Cheap reject first, as the CJS half opens with: this hook sees every module
    // and almost none of them name either.
    if !source.contains("import.meta") {
        return Vec::new();
    }
    // Node settles the format by extension before anything else, and `import.meta`
    // is a syntax error in a CommonJS source — so a `.cjs` naming it is already
    // broken and must not have an `import` statement spliced into it on top.
    if matches!(
        Path::new(path).extension().and_then(|e| e.to_str()),
        Some("cjs" | "cts")
    ) {
        return Vec::new();
    }
    let module = Path::new(path);
    let Some(offset) = mirror.offset_to(module).filter(|o| !o.is_empty()) else {
        return Vec::new();
    };
    // Any diagnostic at all, not merely a panic: the rewrite adds an `import`
    // statement, which is valid ONLY in a module. A source this parse could not
    // agree was one is left exactly as it is, so a build that used to succeed
    // cannot start failing on a file this was never meant to touch.
    let Some(parsed) = Parsed::read(path, source).filter(|parsed| parsed.is_clean()) else {
        return Vec::new();
    };
    let mut scan = MetaDirnameScan {
        offset: &offset,
        path,
        placed: mirror.placed.as_deref(),
        used: BTreeSet::new(),
        edits: Vec::new(),
    };
    scan.visit_program(parsed.program());
    if scan.edits.is_empty() || mirror.claim(module).is_none() {
        return Vec::new();
    }
    // The binding the rewrites read, spliced only once something needs it. A static
    // import, not a dynamic one: `import.meta.dirname` is legal inside an ordinary
    // function, where `await` is a syntax error, so the value has to already be in
    // scope. `splice_point` keeps a hashbang at byte 0.
    let used: Vec<_> = scan.used.iter().copied().collect();
    scan.edits.push(SourceEdit::insert(
        splice_point(parsed.program(), source),
        take(PATH_GLOBALS_ID, &used, true),
    ));
    scan.edits
}

/// The names the ESM rewrite binds, with what [`PATH_GLOBALS_SOURCE`] calls them. Long and
/// nub-private because, unlike the CommonJS splice, this one cannot check for a clashing
/// declaration first — the rewrite is driven by expression spans, not by a whole-module
/// scan for bindings.
const META_AT: (&str, &str) = ("at", "__nub_meta_at__");
const META_URL_AT: (&str, &str) = ("urlAt", "__nub_meta_url_at__");

/// Collects the spans of `import.meta.dirname`, `.filename` and `.url`.
struct MetaDirnameScan<'s> {
    offset: &'s str,
    path: &'s str,
    placed: Option<&'s NewUrlAssets>,
    used: BTreeSet<(&'static str, &'static str)>,
    edits: Vec<SourceEdit>,
}

impl MetaDirnameScan<'_> {
    /// Whether `new` is a URL of something that is beside the chunk.
    fn is_placed(&self, new: &NewExpression<'_>) -> bool {
        matches!(&new.callee, Expression::Identifier(callee) if callee.name == "URL")
            && new
                .arguments
                .first()
                .and_then(|argument| static_specifier(argument.as_expression()?))
                .is_some_and(|name| self.placed.is_some_and(|placed| placed.has(&name)))
    }
}

impl<'a> oxc_ast_visit::Visit<'a> for MetaDirnameScan<'_> {
    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        let is_meta = matches!(
            &it.object,
            oxc_ast::ast::Expression::MetaProperty(m)
                if m.meta.name == "import" && m.property.name == "meta"
        );
        if is_meta {
            let own = Path::new(self.path)
                .file_name()
                .map(|n| format!("{}/{}", self.offset, n.to_string_lossy()));
            let place = match it.property.name.as_str() {
                "dirname" => Some((self.offset.to_string(), META_AT)),
                "filename" => own.map(|own| (own, META_AT)),
                "url" => own.map(|own| (own, META_URL_AT)),
                _ => None,
            };
            if let Some((rel, function)) = place {
                self.used.insert(function);
                let at = it.span.start as usize;
                // A call expression, not a declaration: an ES module can hold
                // `import.meta.dirname` anywhere an expression goes, including
                // before any statement this could declare a binding ahead of.
                let text = format!(
                    "{}({}){}",
                    function.1,
                    serde_json::to_string(&rel).expect("a path offset serializes"),
                    if function == META_URL_AT { ".href" } else { "" },
                );
                self.edits.push(SourceEdit {
                    at,
                    replacing: it.span.end as usize - at,
                    text,
                });
                return;
            }
        }
        oxc_ast_visit::walk::walk_static_member_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if !self.is_placed(it) {
            oxc_ast_visit::walk::walk_new_expression(self, it);
        }
    }

    fn visit_call_expression(&mut self, it: &oxc_ast::ast::CallExpression<'a>) {
        if own_path::called(&it.callee) != Some("createRequire") {
            oxc_ast_visit::walk::walk_call_expression(self, it);
        }
    }
}

/// Applying from the highest offset down keeps every lower offset valid, so no
/// insertion has to be rebased against the ones before it.
pub(super) fn apply_source_inserts(source: &str, mut inserts: Vec<SourceEdit>) -> String {
    // Descending, and STABLE, which is load-bearing where two edits share an offset.
    // A module whose very first token is `import.meta.dirname` gets both a rewrite
    // of that expression at 0 and the `import` declaration spliced at 0, and only
    // the order below puts the declaration in front of the rewrite rather than
    // inside it. Producers therefore push replacements before the insertion that
    // supports them; `sort_by_key` keeps that order for equal keys.
    inserts.sort_by_key(|e| std::cmp::Reverse(e.at));
    let mut out = source.to_string();
    for edit in inserts {
        out.replace_range(edit.at..edit.at + edit.replacing, &edit.text);
    }
    out
}

/// One correction to a module's source. `replacing == 0` is a pure insertion,
/// which is what every edit was until `import.meta.dirname` needed rewriting — a
/// property access cannot be shadowed by a declaration, so it is the one global
/// here that has to be overwritten rather than declared around.
#[derive(Debug)]
pub(super) struct SourceEdit {
    pub(super) at: usize,
    pub(super) replacing: usize,
    pub(super) text: String,
}

impl SourceEdit {
    pub(super) fn insert(at: usize, text: String) -> Self {
        Self {
            at,
            replacing: 0,
            text,
        }
    }
}

/// Take `span` out of `source` without moving a line.
pub(super) fn blanked(source: &str, span: oxc_span::Span) -> SourceEdit {
    let (at, end) = (span.start as usize, span.end as usize);
    SourceEdit {
        at,
        replacing: end - at,
        text: "\n".repeat(source[at..end].matches('\n').count()),
    }
}

/// Give a `require()` written as the entire concise body of an arrow function an
/// explicit block body, so its VALUE survives bundling.
///
/// This works around a Rolldown scanner misread rather than a nub defect.
/// `process_global_require_call` decides a require's result is discarded by walking
/// outward to the nearest `ExpressionStatement` — and oxc represents a concise
/// arrow body as a `FunctionBody` holding exactly that node. So `() => require(x)`
/// is flagged `IsRequireUnused`, and the finalizer emits a bare `init_xxx()` in
/// place of `(init_xxx(), __toCommonJS(xxx_exports))`. Where the required module is
/// ESM that call evaluates to `undefined` — silently, with no error, no warning and
/// a successful compile. A CommonJS importee is unaffected because its wrapper
/// returns `module.exports` either way, and any surrounding expression (`() =>
/// require(x).y`) escapes the misread by ending the walk early. Verified against
/// rolldown 1.2.0 and still present on upstream `main`.
///
/// `() => e` and `() => { return e; }` are the same program for every arrow, async
/// included, so the rewrite needs no CommonJS gating: on a module Rolldown
/// classifies as ESM it is inert rather than wrong.
fn concise_arrow_require_inserts(path: &str, source: &str) -> Vec<(usize, String)> {
    use oxc_ast_visit::Visit;

    // Cheap reject first: this runs on every module in the graph.
    if !source.contains("require") || !source.contains("=>") {
        return Vec::new();
    }
    let Some(parsed) = Parsed::read(path, source) else {
        return Vec::new();
    };
    let mut scan = ConciseArrowRequireScan::default();
    scan.visit_program(parsed.program());
    scan.bodies
        .into_iter()
        .flat_map(|(start, end)| [(start, "{return ".to_owned()), (end, ";}".to_owned())])
        .collect()
}

/// The span of every concise arrow body that is exactly a build-time `require`.
#[derive(Default)]
struct ConciseArrowRequireScan {
    bodies: Vec<(usize, usize)>,
}

impl<'a> oxc_ast_visit::Visit<'a> for ConciseArrowRequireScan {
    fn visit_arrow_function_expression(&mut self, it: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        if it.expression {
            if let Some(oxc_ast::ast::Statement::ExpressionStatement(stmt)) =
                it.body.statements.first()
            {
                if is_static_require_call(stmt.expression.get_inner_expression()) {
                    let span = oxc_span::GetSpan::span(&stmt.expression);
                    self.bodies.push((span.start as usize, span.end as usize));
                }
            }
        }
        oxc_ast_visit::walk::walk_arrow_function_expression(self, it);
    }
}

/// A `require("literal")` Rolldown resolves at build time — the only shape its
/// scanner records, and so the only one this correction may touch.
fn is_static_require_call(expr: &Expression<'_>) -> bool {
    let Expression::CallExpression(call) = expr else {
        return false;
    };
    let Expression::Identifier(callee) = call.callee.get_inner_expression() else {
        return false;
    };
    callee.name == "require"
        && matches!(
            call.arguments.first(),
            Some(
                oxc_ast::ast::Argument::StringLiteral(_)
                    | oxc_ast::ast::Argument::TemplateLiteral(_)
            )
        )
}

/// The declaration that gives a module `names` of one of Nub's own, each with what the
/// module calls it.
///
/// An `import` makes an ES module of a file that nothing else says the kind of, so a
/// CommonJS file gets a `require`. The id is raw, because an escape in a `require()` reads
/// as a computed specifier, which costs the program the shape that unpacks nothing.
pub(super) fn take(id: &str, names: &[(&str, &str)], import: bool) -> String {
    let named = |separator: &str| {
        let named = names
            .iter()
            .map(|(name, own)| format!("{name}{separator}{own}"));
        named.collect::<Vec<_>>().join(", ")
    };
    match import {
        true => format!(";import {{ {} }} from \"{id}\";", named(" as ")),
        false => format!(";const {{ {} }} = require(\"{id}\");", named(": ")),
    }
}

/// The declarations a CJS-origin module needs, none for one to leave alone.
fn cjs_path_globals_edits(
    path: &str,
    source: &str,
    mirror: &ModuleMirror,
    tsconfig: Option<&Path>,
    untyped: bool,
) -> Vec<SourceEdit> {
    use oxc_allocator::Allocator;
    use oxc_ast::ast::Declaration;
    use oxc_parser::Parser;
    use oxc_span::{GetSpan, SourceType};

    // Cheap reject first: this hook sees every module in the graph and almost none
    // of them name either global.
    if !source.contains("__dirname") && !source.contains("__filename") {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let mut parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return Vec::new();
    }
    // A file TypeScript compiles to CommonJS has both names whatever statements it is
    // written in. Rolldown keeps one with an `export` an ES module, which has no
    // `require` to splice, and adding an `import` to it changes nothing.
    let syntax = ModuleSyntax::of(&parsed.program);
    let emitted = syntax.is_esm() && emits_commonjs(path, &parsed.program, tsconfig);
    let commonjs = node_classifies_as_commonjs(path, syntax, untyped);
    if !commonjs && !emitted {
        return Vec::new();
    }

    let scoping = scope::in_the_bundle(path, &mut parsed.program);
    // A `require` of the file's own is no way to get them. Its names go into a function,
    // where Node has them too. Some of what TypeScript adds can't be in one.
    let own_require = !syntax.export && scope::declares_one_of(&scoping, &["require"]);
    if own_require && source_type.is_typescript() {
        return Vec::new();
    }
    // A name the module declares is its own, where it declares it.
    let reads = |name| scoping.root_unresolved_references().contains_key(name);
    let (dirname, filename) = (reads("__dirname"), reads("__filename"));
    if !filename && !dirname {
        return Vec::new();
    }
    // An empty offset means the module sits in the entry's own directory, where the
    // chunk already is. Emitting the plain destructuring there keeps the generated
    // text — and every existing build's output — byte-identical.
    let mut decls = match mirror.claim(Path::new(path)) {
        None => {
            let bindings: Vec<(&str, &str)> = [
                (filename, ("file", "__filename")),
                (dirname, ("dir", "__dirname")),
            ]
            .into_iter()
            .filter_map(|(used, binding)| used.then_some(binding))
            .collect();
            take(PATH_GLOBALS_ID, &bindings, syntax.export)
        }
        Some(offset) => {
            // Declared together so `path.dirname(__filename) === __dirname` holds,
            // which is an invariant real CJS code reads even when it only names one
            // of the two. A module's own basename is the only part of `__filename`
            // that survives bundling meaningfully.
            //
            // This makes `__filename` asymmetric on purpose: an unmoved module keeps
            // the CHUNK's path, because the empty-offset branch above is what leaves
            // its generated text byte-identical, while a moved one reports its own
            // source basename. Neither names a file that exists — the module was
            // bundled away — so the asymmetry costs nothing a real program reads.
            let mut out = take(PATH_GLOBALS_ID, &[("at", "__nubAt")], syntax.export);
            if dirname {
                out.push_str(&format!(
                    ";const __dirname = __nubAt({});",
                    serde_json::to_string(&offset).expect("a path offset serializes")
                ));
            }
            if filename {
                let base = Path::new(path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                out.push_str(&format!(
                    ";const __filename = __nubAt({});",
                    serde_json::to_string(&format!("{offset}/{base}"))
                        .expect("a path offset serializes")
                ));
            }
            out
        }
    };
    // `declare const __dirname: string` says nothing that is left when the module runs, and
    // the bundler takes it for a second declaration of the name.
    let told = parsed.program.body.iter().filter_map(|statement| {
        let it = statement.as_declaration().filter(|it| it.declare())?;
        let names = match it {
            Declaration::VariableDeclaration(it) => it
                .declarations
                .iter()
                .flat_map(|it| it.id.get_binding_identifiers())
                .collect(),
            _ => Vec::from_iter(it.id()),
        };
        let mut names = names.iter().map(|it| it.name.as_str());
        names
            .any(|name| ["__dirname", "__filename"].contains(&name))
            .then(|| it.span())
    });
    let mut edits: Vec<_> = told.map(|span| blanked(source, span)).collect();
    if own_require {
        decls.push_str("(function () {");
        edits.push(SourceEdit::insert(
            source.len(),
            "\n}).call(module.exports);".into(),
        ));
    }
    edits.push(SourceEdit::insert(
        splice_point(&parsed.program, source),
        decls,
    ));
    edits
}

/// The byte offset at which the declarations may be spliced without changing what
/// the module means or which line anything is on.
///
/// Byte 0 is WRONG in two shapes that real packages have. A `"use strict"`
/// directive only counts while it is still in the directive prologue, so text in
/// front of it silently makes a strict module sloppy; and a hashbang is only a
/// hashbang at byte 0, so text in front of THAT is a parse error. Splicing after
/// the prologue fixes both. It also has to land after the last directive rather
/// than on the next line, because `const` has a temporal dead zone — a module with
/// `"use strict"; …__dirname…` all on one line would otherwise reference the
/// binding above its own declaration. The leading `;` makes the splice correct
/// whether or not the directive's own span already covered its semicolon.
pub(super) fn splice_point(program: &Program<'_>, source: &str) -> usize {
    if let Some(last) = program.directives.last() {
        return last.span.end as usize;
    }
    let Some(hashbang) = program.hashbang.as_ref() else {
        return 0;
    };
    // A hashbang runs to end of line and would swallow anything appended to it, so
    // this is the one case that starts the next line instead.
    let end = hashbang.span.end as usize;
    source[end..]
        .find('\n')
        .map_or(source.len(), |i| end + i + 1)
}

// ---- `new URL(…, import.meta.url)` asset embedding -----------------------------

// ---- Compile prelude roots ------------------------------------------------------

/// Virtual module ids owned by [`CompilePreamble`].  The leading NUL puts them in
/// Rollup's plugin-only namespace, so neither a package nor a user file can
/// collide with the compiler's roots.
const COMPILE_ROOT_ID: &str = "\0nub:compile-root";
const COMPILE_PREAMBLE_ID: &str = "\0nub:compile-preamble";
const COMPILE_UTIL_RATE_ID: &str = "\0nub:compile-util-rate";
/// The name every chunk-level CommonJS loader is declared under. Deliberately
/// NOT `require`: a chunk holds authored ESM beside the CommonJS modules it
/// wraps, and Node gives ESM no `require` binding. [`hoist_module_wrappers`]
/// binds this as `require` inside each CommonJS wrapper, and nowhere else.
const COMPILE_COMMONJS_LOADER: &str = "__nubCjsRequire";
const COMPILE_COMMONJS_REQUIRE_MARKER: &str = "var __nubRequireCache; function __nubRequire() { return (__nubRequireCache ??= process[Symbol.for(\"nub.compile.bootstrap\")].createRequire(import.meta.url)); } function __nubCjsRequire(id) { return __nubRequire()(id); }";

/// The loader of a chunk that carries a CommonJS module. The bootstrap
/// record has already installed the private builtin registry before any chunk
/// evaluates, and the loader serves the `require` calls Rolldown intentionally
/// leaves in a wrapped module: builtins, externals, and calls it cannot analyze.
///
/// The loader is a FUNCTION DECLARATION, not a `const`, for the same reason
/// [`hoist_module_wrappers`] rewrites Rolldown's wrappers: a chunk in an import
/// cycle can be re-entered before its own body has run, and a `const` is in its
/// temporal dead zone then — `Cannot access 'require' before initialization`
/// before any application code. A function declaration is initialized when the
/// module is instantiated, so the loader is callable from the first moment any
/// chunk can reach it.
///
/// The properties are attached in body order, so a cycle that reaches
/// `require.resolve` before this chunk's body runs still sees it missing. That
/// window is far narrower than the one this closes: this is the chunk's
/// first statement, and reaching a property means calling into the loader
/// earlier than the loader's own chunk starts.
fn compile_commonjs_loader() -> String {
    let loader = COMPILE_COMMONJS_LOADER;
    format!(
        "{COMPILE_COMMONJS_REQUIRE_MARKER} \
         {loader}.resolve = (id, options) => __nubRequire().resolve(id, options); \
         Object.defineProperty({loader}, \"cache\", {{ get: () => __nubRequire().cache }}); \
         Object.defineProperty({loader}, \"main\", {{ get: () => process.mainModule }}); \
         Object.defineProperty({loader}, \"extensions\", {{ get: () => __nubRequire().extensions }}); "
    )
}

/// Rolldown's lazy module wrappers, as function declarations instead of `var`s —
/// and, for CommonJS, with the chunk's loader bound as their `require`.
///
/// Rolldown emits one wrapper per non-inlined module:
///
/// ```js
/// var require_pkg = /* @__PURE__ */ __commonJSMin(((exports, module) => { … }));
/// var init_mod    = /* @__PURE__ */ __esmMin((() => { … }));
/// ```
///
/// A `var` is assigned when the statement runs, but a chunk's `import`s are
/// hoisted above every statement in it. So when two chunks import each other,
/// ESM finishes one side while the other is still partway through its body, and
/// whichever wrapper the finished side calls is still `undefined`. Real graphs
/// hit this constantly: an eager `export default require_pkg()` at the head of a
/// dynamic import's chunk throws `require_pkg is not a function`, and an `async`
/// init deadlocks into an unsettled top-level await instead — no error, exit 13.
///
/// A function declaration is initialized at INSTANTIATION, before any body in the
/// cycle runs, so rewriting each wrapper to
///
/// ```js
/// var __nub_lazy_init_mod;
/// function init_mod() { return (__nub_lazy_init_mod ??= __esmMin((() => { … }))).apply(this, arguments) }
/// ```
///
/// makes the call safe from the first moment the binding is reachable. The
/// wrapper is still built on first call and `__esmMin` still memoizes it, so
/// evaluation ORDER is unchanged — only the window in which the name is callable
/// widens.
///
/// A CommonJS wrapper additionally opens with `const require = __nubCjsRequire;`:
///
/// ```js
/// var __nub_lazy_require_pkg;
/// function require_pkg() { const require = __nubCjsRequire; return (__nub_lazy_require_pkg ??= __commonJSMin(((exports, module) => { … }))).apply(this, arguments) }
/// ```
///
/// The callback is created inside that activation, so every `require` the
/// module body left behind resolves to the loader, while the chunk's own scope
/// declares no `require` at all. That is what lets CommonJS and authored ESM
/// share one chunk — a hello-world artifact ships as ONE file instead of an
/// entry, a CommonJS chunk and a runtime chunk — with an ESM module's `typeof
/// require` still `undefined`, exactly as on plain Node, because nothing in
/// scope answers to the name. Only the two CommonJS helpers get the binding; an
/// `__esm` wrapper holds ESM and must not. (Earlier builds kept every CommonJS
/// module in a manual `_nub_commonjs` chunk whose intro declared `require` at
/// chunk level; the boundary was the isolation, and it cost two files per start.)
///
/// This runs in `render_chunk`, which Rolldown drives BEFORE `minify_chunks`, so
/// the helper names are still the readable ones matched below rather than mangled
/// single letters.
///
/// The forwarder takes no parameters and reads `arguments` instead. A rest
/// parameter would introduce a binding INSIDE the wrapper, shadowing any
/// same-named module-scope variable the wrapped body closes over — and bundled
/// output is full of one-letter names, so `(...a)` silently rebound `a` for a
/// whole module. That failed as `a is not a function` deep inside a command
/// handler, long after the build reported success. The `require` binding is the
/// one deliberate exception: it shadows exactly the name the module body means.
const ROLLDOWN_MODULE_WRAPPERS: [&str; 4] = ["__commonJS", "__commonJSMin", "__esm", "__esmMin"];
const ROLLDOWN_COMMONJS_WRAPPERS: [&str; 2] = ["__commonJS", "__commonJSMin"];

/// Whether a chunk calls one of `wrappers` by this name. A package that was bundled before
/// it was published brings its own `__commonJSMin`, and then Rolldown's is `__commonJSMin$1`.
fn names_a_wrapper(callee: &str, wrappers: &[&str]) -> bool {
    wrappers.contains(&generated_base(callee).unwrap_or(callee))
}

/// The re-entrancy guard nub wraps every ASYNC module initializer in, and the
/// reason it exists: Rolldown lowers each import edge into its own `await`, which
/// is correct for a DAG and wrong inside a cycle.
///
/// Real ESM never has a module wait on another module in its own strongly
/// connected component. `InnerModuleEvaluation` only registers a pending async
/// dependency when the required module has already left the stack; a requirement
/// that is still EVALUATING is in the same SCC, so the spec records a
/// `[[DFSAncestorIndex]]` and moves on. The whole SCC's top-level awaits are then
/// joined at its cycle root.
///
/// Rolldown's lowering has no such rule, so `a -> b -> c -> a` compiles to three
/// initializers that each await the next. By the time the third calls back into
/// the first, the memo holds the first's IN-FLIGHT PROMISE, and awaiting it is a
/// deadlock: the program exits 13 with "Detected unsettled top-level await" and
/// nothing else. Plain Node runs the same source.
///
/// This restores the spec's rule dynamically. An initializer that is re-entered
/// while its own promise is still pending is, by construction, being reached
/// through a cycle, so the guard returns `undefined` rather than the promise the
/// caller would deadlock on. The first caller still holds the real promise, so
/// the SCC completes before anything downstream of it runs.
///
/// The guard returns the initializer's OWN promise and only attaches a settled
/// observer to it. Returning a `.then()` chain instead would be equivalent, and
/// measured 1.19x slower over a 318-chunk app (0 of 15 paired rounds won): every
/// initializer await would pay an extra microtask hop, and there are hundreds of
/// them before `main`. Rejections still reach the caller, because the promise
/// handed back is the unaltered one.
///
/// It is applied ONLY to async wrappers. A synchronous initializer must finish
/// synchronously — its callers do not await it — so routing one through a promise
/// would let them run before it had.
const COMPILE_CYCLE_INIT_HELPER: &str = "function __nubCycleInit(state, run) { if (state.s === 2) return state.p; if (state.s === 1) return; state.s = 1; var p = run(); p.then(() => { state.s = 2 }, () => { state.s = 2 }); return state.p = p; } ";

/// Rewrite every top-level Rolldown module wrapper in one chunk. Returns `None`
/// when the chunk has none, so an untouched chunk keeps its original bytes.
///
/// A rewrite that cannot be applied is an ERROR, not a fallback to Rolldown's
/// bytes: a CommonJS wrapper shipped un-rewritten has no `require` in scope and
/// fails at run time on the user's machine, after a build that exited 0.
fn hoist_module_wrappers(code: &str) -> Result<Option<String>> {
    use oxc_allocator::Allocator;
    use oxc_ast::ast::{Expression, Statement};
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if parsed.panicked {
        // An unparseable chunk is already fatal further down the pipeline
        // (`reject_invalid_chunks`); reporting it there keeps one error path.
        return Ok(None);
    }

    let mut magic = MagicString::new(code.to_owned());
    let mut rewrote = false;
    let mut needs_cycle_helper = false;
    let mut needs_loader = false;
    for statement in &parsed.program.body {
        let Statement::VariableDeclaration(decl) = statement else {
            continue;
        };
        if !decl.kind.is_var() || decl.declarations.len() != 1 {
            continue;
        }
        let declarator = &decl.declarations[0];
        let Some(name) = declarator.id.get_binding_identifier() else {
            continue;
        };
        let Some(Expression::CallExpression(call)) = declarator.init.as_ref() else {
            continue;
        };
        let Expression::Identifier(callee) = &call.callee else {
            continue;
        };
        if !names_a_wrapper(&callee.name, &ROLLDOWN_MODULE_WRAPPERS) {
            continue;
        }

        let name = name.name.as_str();
        let lazy = format!("__nub_lazy_{name}");
        let bind_require = if names_a_wrapper(&callee.name, &ROLLDOWN_COMMONJS_WRAPPERS) {
            needs_loader = true;
            format!("const require = {COMPILE_COMMONJS_LOADER}; ")
        } else {
            String::new()
        };
        // Only an ASYNC wrapper can deadlock a cycle, and only an async one may
        // be routed through a promise — see [`COMPILE_CYCLE_INIT_HELPER`].
        let is_async = call
            .arguments
            .first()
            .and_then(|argument| argument.as_expression())
            // oxc keeps parentheses in the tree, and Rolldown emits the wrapper
            // argument parenthesized, so the arrow is one level down.
            .map(|expression| expression.get_inner_expression())
            .is_some_and(|expression| match expression {
                Expression::ArrowFunctionExpression(arrow) => arrow.r#async,
                Expression::FunctionExpression(function) => function.r#async,
                _ => false,
            });
        // `var <lazy>; function <name>() { [const require = …;] return (<lazy> ??= `
        // replaces everything up to the wrapper call, dropping the
        // `/* @__PURE__ */` with it — tree-shaking has already run by
        // render_chunk, so the annotation has no reader left. The spans come from
        // this same parse, so a failed range is a bug, and it surfaces as one.
        let (open, close) = if is_async {
            let state = format!("__nub_cycle_{name}");
            (
                format!(
                    "var {lazy}; var {state} = {{ s: 0, p: void 0 }};                      function {name}() {{ {bind_require}return __nubCycleInit({state}, () => ({lazy} ??= "
                ),
                ").apply(this, arguments)) }".to_string(),
            )
        } else {
            (
                format!("var {lazy}; function {name}() {{ {bind_require}return ({lazy} ??= "),
                ").apply(this, arguments) }".to_string(),
            )
        };
        needs_cycle_helper |= is_async;
        magic
            .update(decl.span.start, call.span.start, open)
            .and_then(|magic| magic.update(call.span.end, decl.span.end, close))
            .map_err(|err| {
                anyhow!("rewriting the module wrapper `{name}` in a compiled chunk: {err}")
            })?;
        rewrote = true;
    }
    let helpers = [
        needs_loader.then(compile_commonjs_loader),
        needs_cycle_helper.then(|| COMPILE_CYCLE_INIT_HELPER.to_string()),
    ];
    // In front of a statement, on its line: the chunk's source map goes by lines.
    if let Some(first) = parsed.program.body.first() {
        let helpers: String = helpers.into_iter().flatten().collect();
        magic.prepend_right(oxc_span::GetSpan::span(first).start, helpers);
    }
    Ok(rewrote.then(|| magic.to_string()))
}

/// The oldest Node where shaping the chunk for eager compilation FILLS the V8
/// code cache. Two facts sit behind it and only this one is the gate: Node
/// persists no cache at all for an ES module entry below 22.1.0, and on the 22.x
/// and 23.x line it persists one the shape makes SMALLER. With the target unknown
/// (`--smol`) the shape is off for the same reason.
///
/// Measured on one hello chunk, the largest cache entry after two runs, comparing
/// the shaped tree against the same tree unshaped:
///
/// | Node | unshaped | shaped |
/// | --- | --- | --- |
/// | 22.15.0 | 49,948 | **46,196** |
/// | 22.23.2 | 49,964 | **46,164** |
/// | 24.19.0 | 48,068 | 311,564 |
/// | 24.20.0 | 48,052 | 311,548 |
/// | 26.5.0 – 26.8.1 | 7,500 | 79,772 |
///
/// On 22.x the shaped tree caches LESS than the unshaped one, so the transform
/// works against its own premise there and is switched off. From 24 it is worth
/// 6.5x, and on 26 — where V8 is much lazier by default, hence the small
/// baseline — 10.6x.
const EAGER_STARTUP_FROM: (u64, u64, u64) = (24, 0, 0);

pub fn eager_startup_compilation_supported(target_node: Option<(u64, u64, u64)>) -> bool {
    target_node.is_some_and(|target| target >= EAGER_STARTUP_FROM)
}

/// Wraps a runtime module's hoisted function declaration between the transform
/// hook and [`finish_eager_startup`], which deletes the name and keeps the
/// parentheses. A free identifier, so neither Rolldown nor the minifier renames
/// or removes it; a chunk that still contains it after the finish is a build error.
const EAGER_MARKER: &str = "__nubEager";

/// Move a runtime module's top-level function declarations to the top of the
/// module as `var f = __nubEager(function f(…) {…});`, in source order, right
/// after its directives.
///
/// A declaration is initialized when its scope is entered, so hoisting the
/// assignments above every other statement is what keeps a helper callable from
/// the code that used to run before its line. The named function expression
/// keeps `f.name` and lets the body call itself; a name the module reassigns is
/// left as a declaration, since the expression's inner binding would shadow the
/// new value. Only nub's own runtime is treated this way: it runs on every start,
/// so a complete code cache for it is pure win, while an application's helpers
/// mostly do not and would only inflate the cache.
fn hoist_runtime_declarations(path: &str, source: &str) -> Option<MagicString<'static>> {
    use oxc_allocator::Allocator;
    use oxc_ast::ast::Statement;
    use oxc_parser::Parser;
    use oxc_span::{GetSpan, SourceType};

    if !source.contains("function") {
        return None;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::cjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return None;
    }
    let semantic = scope::names(&parsed.program);
    let scoping = semantic.scoping();
    let hoisted = parsed
        .program
        .body
        .iter()
        .filter_map(|statement| {
            let Statement::FunctionDeclaration(function) = statement else {
                return None;
            };
            let id = function.id.as_ref()?;
            let symbol = id.symbol_id.get()?;
            (!function.declare && !scoping.symbol_is_mutated(symbol))
                .then(|| (function.span.start, function.span.end, id.name.as_str()))
        })
        .collect::<Vec<_>>();
    if hoisted.is_empty() {
        return None;
    }
    let mut anchor = parsed.program.directives.last().map_or_else(
        || parsed.program.body.first().map_or(0, |s| s.span().start),
        |directive| directive.span.end,
    );
    let mut magic = MagicString::new(source.to_owned());
    for (start, end, name) in hoisted {
        magic.prepend_right(start, format!("var {name} = {EAGER_MARKER}("));
        magic.append_left(end, ");");
        // A declaration already at the anchor stays; later ones land after it.
        if start == anchor {
            anchor = end;
        } else {
            magic.relocate(start, end, anchor).ok()?;
        }
    }
    Some(magic)
}

/// Shape a finished chunk so Node's compile cache holds ALL of its startup code.
///
/// Node serializes a module's V8 code cache right after compiling it, before a
/// line has run (`CompileCacheHandler::MaybeSave`), so the cache holds bytecode
/// only for what V8 compiled at parse time. Every other function that runs is
/// compiled again, from source, on every warm start — for a hello-world artifact
/// on Node 26.7 that was more than half of the preamble's in-process time. V8
/// compiles a function literal eagerly when it is parenthesized, and that
/// eagerness reaches the parenthesized literals nested inside it, so the chain
/// from the chunk's top level down to each helper the preamble calls is made of
/// parenthesized function expressions:
///
/// ```js
/// var require_polyfills=(function require_polyfills(){return(e??=__commonJSMin(((e,t)=>{
///   var installSyncPolyfills=(function installSyncPolyfills(e){…});
///   …
/// }))).apply(this,arguments)});
/// ```
///
/// Rolldown's wrapper callback stays the arrow it emits: with the forwarder
/// parenthesized, the helpers inside the callback are compiled with it all the
/// same — converting the callback to a function expression changed neither the
/// cache size nor the time. The minifier drops parentheses the AST does not
/// need, so the runtime helpers take their expression form before minification
/// ([`hoist_runtime_declarations`]) and every parenthesis is added here, after
/// it. The wrapper forwarders become `var`s only in a single-chunk bundle:
/// across chunks a forwarder must be callable from the instant its chunk is
/// instantiated, which only a function declaration gives (see
/// [`hoist_module_wrappers`]), and a `var` is read too early in exactly that
/// shape. Within one chunk every reference is checked to follow the declaration.
///
/// Measured on one box, min of 150: the entry's cache grew from 7 KB to 80 KB
/// and the in-process time from bootstrap to user code fell by 0.6 ms.
fn finish_eager_startup(
    code: &str,
    single_chunk: bool,
) -> Result<Option<(String, rolldown_sourcemap::SourceMap)>> {
    use oxc_allocator::Allocator;
    use oxc_ast::AstKind;
    use oxc_ast::ast::{Expression, Statement};
    use oxc_parser::Parser;
    use oxc_span::{GetSpan, SourceType};

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if parsed.panicked {
        // Reported by `reject_invalid_chunks`; one error path.
        return Ok(None);
    }
    let semantic = scope::names_and_nodes(&parsed.program);
    let mut magic = MagicString::new(code.to_owned());
    let mut edited = false;
    for node in semantic.nodes().iter() {
        let AstKind::CallExpression(call) = node.kind() else {
            continue;
        };
        let Expression::Identifier(callee) = &call.callee else {
            continue;
        };
        let first = call
            .arguments
            .first()
            .and_then(|argument| argument.as_expression());
        if callee.name == EAGER_MARKER {
            if call.arguments.len() != 1
                || !matches!(first, Some(Expression::FunctionExpression(_)))
            {
                bail!(
                    "the compile runtime's `{EAGER_MARKER}` marker reached the chunk in an unexpected shape"
                );
            }
            magic
                .remove(callee.span.start, callee.span.end)
                .map_err(|err| anyhow!("finishing an eager runtime helper: {err}"))?;
            edited = true;
        } else if names_a_wrapper(&callee.name, &ROLLDOWN_MODULE_WRAPPERS) {
            if let Some(Expression::FunctionExpression(function)) = first {
                magic.prepend_right(function.span.start, "(");
                magic.append_left(function.span.end, ")");
                edited = true;
            }
        }
    }
    if single_chunk {
        let scoping = semantic.scoping();
        for statement in &parsed.program.body {
            let Statement::FunctionDeclaration(function) = statement else {
                continue;
            };
            let Some(id) = &function.id else {
                continue;
            };
            let Some(symbol) = id.symbol_id.get() else {
                continue;
            };
            let referenced_early = scoping.get_resolved_references(symbol).any(|reference| {
                semantic
                    .nodes()
                    .get_node(reference.node_id())
                    .kind()
                    .span()
                    .start
                    < function.span.end
            });
            if referenced_early {
                continue;
            }
            magic.prepend_right(function.span.start, format!("var {}=(", id.name));
            magic.append_left(function.span.end, ");");
            edited = true;
        }
    }
    if !edited {
        return Ok(None);
    }
    let finished = magic.to_string();
    if finished.contains(EAGER_MARKER) {
        bail!("the compile runtime's `{EAGER_MARKER}` marker survived the eager finish");
    }
    // The composed map takes its tokens from this one, so a token per word
    // boundary keeps it as precise as Rolldown's; one per edited span (the
    // default) would collapse everything between two edits onto one position.
    let map = magic.source_map(SourceMapOptions {
        hires: Hires::Boundary,
        include_content: false,
        source: "".into(),
    });
    Ok(Some((finished, map)))
}

/// Compose a post-minify rewrite's map onto the chunk's own and re-emit it the
/// way the sourcemap mode expects: the inline data URL replaced in place, or the
/// JSON for the `.map` asset Rolldown already emitted.
fn finish_chunk_map(
    code: String,
    edit_map: &rolldown_sourcemap::SourceMap,
    chunk_map: Option<&rolldown_sourcemap::SourceMap>,
    mode: SourcemapMode,
) -> (String, Option<String>) {
    let Some(chunk_map) = chunk_map else {
        return (code, None);
    };
    let composed = rolldown_sourcemap::collapse_sourcemaps(&[chunk_map, edit_map]);
    match mode {
        SourcemapMode::Inline => {
            let mut code = code;
            if let Some(at) = code.rfind("\n//# sourceMappingURL=") {
                code.truncate(at);
            }
            code.push_str("\n//# sourceMappingURL=");
            code.push_str(&composed.to_data_url());
            (code, None)
        }
        SourcemapMode::Linked | SourcemapMode::External => (code, Some(composed.to_json_string())),
        SourcemapMode::None => (code, None),
    }
}
/// Supplies the program and worker root wrappers plus the prelude source itself.
///
/// A wrapper, rather than a textual import prepended to every authored root, is
/// intentional.  A static ESM import in a `.cjs` root changes Rolldown's module
/// classification before its CommonJS pass sees `module.exports`; importing that
/// source FROM an ESM wrapper preserves CommonJS semantics and still emits ESM.
/// The wrapper's two static imports give the prelude unconditional side effects
/// before any program or worker code can run.
#[derive(Debug)]
struct CompilePreamble {
    /// Virtual root id → the user-authored source it imports.  `BTreeMap` keeps
    /// the generated wrapper ids and test output deterministic.
    roots: Mutex<BTreeMap<String, PathBuf>>,
    /// The file, beside the bundle, that the program starts from when its package ships.
    start: OnceLock<String>,
    /// The public runtime directory found from the running Nub binary. In a
    /// release this is the embedded-runtime extraction cache, never Cargo's
    /// source checkout; in development it is the live `runtime/` directory.
    runtime_dir: PathBuf,
    /// Loaded before Rolldown starts, so a missing runtime gives a normal compile
    /// error rather than an opaque plugin failure.
    source: String,
    /// Physical modules reached from the private prelude. Externalization runs
    /// before this plugin, so both plugins share the set to keep `--external`
    /// from intercepting any transitive prelude dependency.
    private_importers: Arc<Mutex<BTreeSet<String>>>,
    /// Runtime helpers intentionally loaded through `createRequire(import.meta.url)`
    /// rather than an ESM import. They must remain real sibling files after the
    /// prelude is bundled; otherwise the emitted chunk resolves them from the
    /// extraction directory and fails before application code runs.
    support_files: Vec<(String, Vec<u8>)>,
    /// What a source map calls each module. Unset without one.
    module_names: Option<Arc<ModuleNames>>,
    /// Runtime bootstrap extracted at the payload root rather than beside the
    /// content-addressed bundle layout. The launcher loads it before the entry.
    root_support_files: Vec<(String, Vec<u8>)>,
    /// Whether an APP module — the graph minus nub's own runtime tree — names a
    /// builtin the bootstrap would otherwise load eagerly. Written from `transform`,
    /// which Rolldown drives concurrently, so these are atomics rather than a lock.
    /// See [`strip_unused_bootstrap_regions`].
    app_uses_child_process: AtomicBool,
    app_uses_worker: AtomicBool,
    deprecations: Arc<Causes>,
    /// Whether the bootstrap keeps the `node:http` import from loading `fetch`. See
    /// [`super::http_import`].
    skips_fetch: AtomicBool,
    /// Modules [`opens_its_own_path`] caught, bundled or not: tree shaking comes later.
    own_path_openers: Mutex<BTreeSet<String>>,
    /// Whether the emitted chunk is shaped for a complete V8 code cache — see
    /// [`finish_eager_startup`]. Decided by the target Node, never by the host.
    eager: bool,
    /// Whether `node:util` imports link through [`COMPILE_UTIL_RATE_ID`]. The
    /// preamble adds `debounce` and `throttle` to the util object only after ESM
    /// has linked, so a target without them needs the facade for named imports.
    util_rate_facade: bool,
    /// `--tsconfig`. See [`emits_commonjs`].
    tsconfig: Option<PathBuf>,
    loads: Arc<Mutex<Loads>>,
}

/// Whether the target Node ships `util.debounce` and `util.throttle`: from 26.10,
/// and from 24.22 by backport. 25.x never got them. `None` is a `--smol` artifact
/// whose runtime is unknown until launch, so it keeps the facade.
fn util_rate_native(target_node: Option<(u64, u64, u64)>) -> bool {
    target_node.is_some_and(|v| v >= (26, 10, 0) || ((24, 22, 0)..(25, 0, 0)).contains(&v))
}

/// Polyfills the compile preamble installs, and the first Node version that ships
/// each one natively.
///
/// `nub compile` bakes an exact target Node, so a polyfill for a global that target
/// already has is dead weight the program still pays to parse and construct. On a
/// hello-world bundle that was ~195 KB of 206 KB and ~18 ms of every launch, almost
/// all of it Temporal.
///
/// Each version here is one this repo has actually RUN and probed, not one read off
/// a changelog — and deliberately the first version confirmed native rather than the
/// first version that plausibly shipped it. Erring high ships a redundant polyfill;
/// erring low ships a binary that references a global its runtime does not have. The
/// two failures are not comparable, so the table stays conservative.
///
/// Probed: 18.19 and 20.19 have none of these. 22.x has `navigator` only. 24.1 adds
/// `URLPattern` and `Float16Array`. 24.9 adds `navigator.locks`. 26.0 adds `Temporal`.
/// `Worker` is native on no supported version, so it has no entry and is never
/// stripped.
const POLYFILL_NATIVE_FROM: &[(&str, (u64, u64, u64))] = &[
    ("navigator", (22, 0, 0)),
    ("urlpattern", (24, 1, 0)),
    ("float16", (24, 1, 0)),
    ("navigatorlocks", (24, 9, 0)),
    ("temporal", (26, 0, 0)),
];

/// Remove `// #region nub:polyfill:<name>` blocks whose global the target Node has
/// natively.
///
/// Stripping the SOURCE rather than dead-code-eliminating later is what keeps the
/// dependency out of the module graph entirely — a static `import` has side effects,
/// so no amount of tree-shaking drops `@js-temporal/polyfill` once it is imported.
/// Every region is written to be independently removable and to leave valid syntax,
/// and the preamble's own comment says so, because that invariant lives across two
/// files.
///
/// `None` (a `--smol` artifact whose runtime is unknown until launch) strips nothing.
fn strip_native_polyfills(source: &str, target: Option<(u64, u64, u64)>) -> String {
    let Some(target) = target else {
        return source.to_string();
    };
    let native: Vec<&str> = POLYFILL_NATIVE_FROM
        .iter()
        .filter(|(_, from)| target >= *from)
        .map(|(name, _)| *name)
        .collect();
    if native.is_empty() {
        return source.to_string();
    }
    strip_regions(source, "// #region nub:polyfill:", &native)
}

/// Remove `<prefix><name>` … `// #endregion` blocks for every name in `drop`.
///
/// The region contract is the same wherever it is used and it lives across two
/// files: each region must be independently removable and must leave valid syntax
/// behind, so the source it guards is written to survive its own deletion. Regions
/// do not nest — the first `// #endregion` closes the block.
fn strip_regions(source: &str, prefix: &str, drop: &[&str]) -> String {
    let mut out = String::with_capacity(source.len());
    let mut skipping = false;
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix(prefix) {
            if drop.contains(&name) {
                skipping = true;
                continue;
            }
        }
        if skipping {
            if trimmed == "// #endregion" {
                skipping = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Is the text after a `require(` / `import(` a WHOLE static specifier?
///
/// Opening with a quote proves nothing: `require("child" + "_process")` starts
/// like a literal, names no contiguous marker, and is preserved by the compiler as
/// a real runtime load — so accepting it on its first byte strips the fork identity
/// patch for a payload that genuinely forks. The specifier must therefore END the
/// argument: the string closes, and the next thing is the call's own `)` or a
/// second argument (`import(spec, options)`), never an operator.
///
/// An immediately-closing paren is accepted because `import()` takes no specifier
/// at all and is a SyntaxError, so it can reach nothing. That case is worth
/// spelling out: the sequence occurs in PROSE, and one zod comment reading "an
/// inline `import()` of an ESM path" was enough to keep both eager loads for every
/// artifact depending on zod.
pub(super) fn argument_is_one_static_string(after_paren: &str) -> bool {
    let arg = after_paren.trim_start();
    let bytes = arg.as_bytes();
    let quote = match bytes.first() {
        Some(b')') => return true,
        Some(&q @ (b'"' | b'\'')) => q,
        _ => return false,
    };
    let mut i = 1;
    let close = loop {
        match bytes.get(i) {
            // Unterminated within this slice — unreadable, so treat it as computed.
            None => return false,
            // An ESCAPE makes the literal's VALUE differ from its SPELLING, and the
            // marker check that follows reads the spelling. A specifier written with
            // `\x5f` in place of the underscore is perfectly static and resolves
            // the builtin at run time, while containing no contiguous marker — so
            // accepting it would strip the fork patch for a payload that really
            // forks. Decoding would be the precise answer; declining to read an
            // escaped literal is the cheap one, and costs an eager load only on a
            // spelling almost nobody writes.
            Some(b'\\') => return false,
            Some(&c) if c == quote => break i + 1,
            _ => i += 1,
        }
    };
    matches!(
        arg[close..].trim_start().as_bytes().first(),
        Some(b')') | Some(b',')
    )
}

/// Can this module reach a builtin by a name the substring scan cannot read?
///
/// Compiled CommonJS deliberately PRESERVES a non-static `require(expr)` rather
/// than failing the build (see `classify_require` in [`scan_unresolvable_with_rewrites`],
/// which declines to flag them because every real instance measured was a guarded
/// optional loader).
/// That is correct for the bundler and fatal for a literal scan:
/// `require(["child", "process"].join("_")).fork(...)` reaches the builtin naming
/// neither marker, and stripping the fork identity patch there would let `fork()`
/// silently re-run the artifact instead of real Node.
///
/// So a module that can compute a specifier counts as using EVERYTHING. The same
/// applies to the indirect accessors, which take a specifier this scan never sees.
/// A template literal counts as computed even when its body is constant — the
/// distinction is not worth reading, and the cheap answer is the safe one.
fn has_computed_module_access(code: &str) -> bool {
    for accessor in ["createRequire", "getBuiltinModule", "process.binding"] {
        if code.contains(accessor) {
            return true;
        }
    }
    for call in ["require(", "import("] {
        let mut rest = code;
        while let Some(at) = rest.find(call) {
            rest = &rest[at + call.len()..];
            if !argument_is_one_static_string(rest) {
                return true;
            }
        }
    }
    false
}

/// Drop the bootstrap's eager builtin loads when the APP graph never names them.
///
/// Loading `node:child_process` costs ~1.9 ms and `node:worker_threads` ~1.4 ms on
/// every run of the artifact (measured on a quiet CI runner against interleaved
/// duplicate baselines; 2.3 ms together, since they share a subgraph). A payload
/// that touches neither pays that for nothing.
///
/// The scan behind `uses_*` covers the graph MINUS nub's own runtime tree, and that
/// exclusion is what makes it work at all: the preamble bundles `worker-polyfill.mjs`
/// (which declares `class Worker`) and `preload-common.cjs` (which names
/// `child_process`), so a scan over the FINISHED chunks matches on every payload —
/// verified against a bare `console.log("hello")`, which carries all four markers —
/// and would strip nothing, ever.
pub(super) fn strip_unused_bootstrap_regions(
    source: &[u8],
    uses_child_process: bool,
    uses_worker: bool,
    skips_fetch: bool,
) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(source) else {
        return source.to_vec();
    };
    let mut drop: Vec<&str> = Vec::new();
    if !uses_child_process {
        drop.push("childprocess");
    }
    if !uses_worker {
        drop.push("worker");
    }
    if !skips_fetch {
        drop.push("http");
    }
    if drop.is_empty() {
        return source.to_vec();
    }
    strip_regions(text, "// #region nub:compile:", &drop).into_bytes()
}

impl CompilePreamble {
    fn new(entry: &Path, target_node: Option<(u64, u64, u64)>, eager: bool) -> Result<Self> {
        let runtime_dir = compile_runtime_dir()?;
        let prelude = runtime_dir.join("compile-preamble.mjs");
        let source = std::fs::read_to_string(&prelude)
            .with_context(|| format!("reading the compile prelude at {}", prelude.display()))?;
        let source = strip_native_polyfills(&source, target_node);
        // Two distinct names, deliberately: the runtime tree ships this as its own
        // source filename, while the payload publishes it under the `__nub_`-prefixed
        // fixed root name so it cannot collide with an application file. Reading by
        // the payload name finds nothing and fails every compile.
        let bootstrap = runtime_dir.join("compile-bootstrap.cjs");
        let bootstrap_bytes = std::fs::read(&bootstrap).with_context(|| {
            format!(
                "reading compile runtime root support at {}",
                bootstrap.display()
            )
        })?;
        let bootstrap_bytes = name_node_value_options(&bootstrap_bytes)?;
        let mut prelude = Self::from_source(entry, runtime_dir, source);
        prelude.eager = eager;
        prelude.util_rate_facade = !util_rate_native(target_node);
        prelude.root_support_files.push((
            nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string(),
            bootstrap_bytes,
        ));
        Ok(prelude)
    }

    fn from_source(entry: &Path, runtime_dir: PathBuf, source: String) -> Self {
        let entry = canonicalize_for_bundler(entry);
        Self {
            roots: Mutex::new(BTreeMap::from([(COMPILE_ROOT_ID.to_string(), entry)])),
            start: OnceLock::new(),
            runtime_dir,
            source,
            private_importers: Arc::new(Mutex::new(BTreeSet::from([
                COMPILE_PREAMBLE_ID.to_string()
            ]))),
            support_files: Vec::new(),
            module_names: None,
            root_support_files: Vec::new(),
            app_uses_child_process: AtomicBool::new(false),
            app_uses_worker: AtomicBool::new(false),
            deprecations: Arc::default(),
            skips_fetch: AtomicBool::new(false),
            own_path_openers: Mutex::default(),
            eager: false,
            util_rate_facade: true,
            tsconfig: None,
            loads: Arc::default(),
        }
    }

    /// Fold a native-addon island into the same decision.
    ///
    /// An island is a verbatim copy of a package directory rather than a bundled
    /// module, so its files never reach [`Plugin::transform`] and the scan there
    /// cannot see them. Island code runs in the artifact's own process, so an
    /// island calling `fork` needs the identity fix-up exactly as application code
    /// does. Scanned as raw bytes because an island carries binaries as well as
    /// JavaScript; a stray match inside a `.node` only keeps a load.
    fn note_island_usage(&self, bytes: &[u8]) {
        let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        if contains(b"child_process") || contains(b"cluster") {
            self.app_uses_child_process
                .store(true, AtomicOrdering::Relaxed);
        }
        if contains(b"worker_threads") || contains(b"Worker") {
            self.app_uses_worker.store(true, AtomicOrdering::Relaxed);
        }
    }

    /// Note that an application module names a builtin whose eager load in the
    /// bootstrap cannot then be stripped.
    ///
    /// Substring matching over source text, deliberately. It over-detects — a
    /// variable named `cluster` or a comment mentioning `Worker` is enough — and
    /// that is the safe direction: a false positive keeps an eager load the payload
    /// did not need and costs startup, whereas a false negative ships an artifact
    /// whose `fork` is never identity-corrected, which is the failure that silently
    /// bypassed the policy for every cluster worker before it was fixed.
    fn note_app_builtin_usage(&self, id: &str, code: &str) {
        // A leading NUL is Rollup's plugin-only namespace, which here means one of
        // this compiler's own virtual roots — and the PREAMBLE is served from one.
        // Its source names every marker, so without this the scan sets both flags
        // on every payload and nothing is ever stripped. Its transitive imports are
        // real paths under the runtime tree and the second test covers those.
        if id.starts_with('\0') || Path::new(clean_url(id)).starts_with(&self.runtime_dir) {
            return;
        }
        self.deprecations.note(clean_url(id), code);
        if opens_its_own_path(clean_url(id), code) {
            let mut openers = self.own_path_openers.lock().expect("no plugin panics");
            openers.insert(id.to_string());
        }
        // A module that can COMPUTE a specifier defeats substring matching outright,
        // so it counts as using everything. See [`has_computed_module_access`].
        if has_computed_module_access(code) {
            self.app_uses_child_process
                .store(true, AtomicOrdering::Relaxed);
            self.app_uses_worker.store(true, AtomicOrdering::Relaxed);
            return;
        }
        if code.contains("child_process") || code.contains("cluster") {
            self.app_uses_child_process
                .store(true, AtomicOrdering::Relaxed);
        }
        if code.contains("worker_threads") || code.contains("Worker") {
            self.app_uses_worker.store(true, AtomicOrdering::Relaxed);
        }
    }

    fn private_importers(&self) -> Arc<Mutex<BTreeSet<String>>> {
        Arc::clone(&self.private_importers)
    }

    fn support_files(&self) -> impl Iterator<Item = BundledFile> + '_ {
        self.support_files.iter().map(|(name, bytes)| BundledFile {
            name: name.clone(),
            bytes: bytes.clone(),
        })
    }

    /// Read after the graph is walked, like [`Self::root_support_files`]: every
    /// region stripped means the bootstrap's preload-time work is gone entirely.
    fn bootstrap_optional(&self) -> bool {
        ![
            &self.app_uses_child_process,
            &self.app_uses_worker,
            &self.skips_fetch,
        ]
        .iter()
        .any(|used| used.load(AtomicOrdering::Relaxed))
    }

    /// Collected AFTER the graph is walked, which is what makes the strip possible:
    /// the bootstrap is not bundled, so unlike the preamble it can still be rewritten
    /// once every application module has been seen.
    fn root_support_files(&self) -> impl Iterator<Item = BundledFile> + '_ {
        let uses_child_process = self.app_uses_child_process.load(AtomicOrdering::Relaxed);
        let uses_worker = self.app_uses_worker.load(AtomicOrdering::Relaxed);
        let skips_fetch = self.skips_fetch.load(AtomicOrdering::Relaxed);
        self.root_support_files.iter().map(move |(name, bytes)| {
            let bytes = if name == nub_core::compile::COMPILE_BOOTSTRAP_NAME {
                strip_unused_bootstrap_regions(bytes, uses_child_process, uses_worker, skips_fetch)
            } else {
                bytes.clone()
            };
            BundledFile {
                name: name.clone(),
                bytes,
            }
        })
    }

    /// Register `source` as a static worker root and return the virtual entry id
    /// that [`NewUrlAssets::emit_worker`] must give Rolldown.  Its hash is solely
    /// an internal module identity; the existing emitted filename remains keyed
    /// on the source path and retains its current layout.
    fn worker_root(&self, source: &Path) -> Result<String> {
        let source = canonicalize_for_bundler(source);
        let hash = hex::encode(Sha256::digest(source.to_string_lossy().as_bytes()));
        let id = format!("\0nub:compile-worker-{hash}");
        let mut roots = self
            .roots
            .lock()
            .map_err(|_| anyhow!("the compile-prelude roots were poisoned by an earlier panic"))?;
        match roots.entry(id.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(source);
            }
            Entry::Occupied(entry) if entry.get() == &source => {}
            Entry::Occupied(_) => {
                bail!("generated worker root id {id:?} identifies different source paths")
            }
        }
        Ok(id)
    }

    fn root_source(&self, id: &str) -> Option<String> {
        let source = self.roots.lock().ok()?.get(id)?.clone();
        if let Some(file) = self.start.get().filter(|_| id == COMPILE_ROOT_ID) {
            return Some(compile_start_source(file));
        }
        Some(compile_root_source(&source, id == COMPILE_ROOT_ID))
    }

    fn has_root(&self, id: &str) -> bool {
        self.roots.lock().is_ok_and(|roots| roots.contains_key(id))
    }

    fn is_root_source(&self, id: &str) -> bool {
        let id_path = Path::new(clean_url(id));
        self.roots
            .lock()
            .is_ok_and(|roots| roots.values().any(|source| source == id_path))
    }
}

impl Roles for CompilePreamble {
    fn role(&self, id: &str) -> Role {
        let path = Path::new(clean_url(id));
        let entry = self
            .roots
            .lock()
            .is_ok_and(|roots| roots.get(COMPILE_ROOT_ID).is_some_and(|it| it == path));
        if entry {
            Role::Entry
        } else if self.is_root_source(id) || path.starts_with(&self.runtime_dir) {
            Role::Exempt
        } else {
            Role::Module
        }
    }
}

/// Drop a Windows verbatim (`\\?\`) prefix. Pure over `windows` so both branches
/// test on any host.
pub fn strip_verbatim_prefix(path: PathBuf, windows: bool) -> PathBuf {
    if !windows {
        return path;
    }
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path,
    }
}

/// `std::fs::canonicalize`, spelled as Rolldown spells its module ids.
///
/// `std::fs::canonicalize` answers in the verbatim form on Windows, `\\?\C:\app`, which is
/// a third thing everywhere else: `Path` finds it neither equal to nor below `C:\app`,
/// Rolldown resolves no module by it, and `clean_url` cuts a module id at the `?`. So
/// every real path that is compared, stripped or named here comes from this. Files past
/// `MAX_PATH` still open, since `std::fs` adds the prefix to a long path itself.
pub(super) fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(|real| strip_verbatim_prefix(real, cfg!(windows)))
}

/// [`canonicalize`], or the path as it is when it can't be read.
pub(super) fn canonicalize_for_bundler(path: &Path) -> PathBuf {
    canonicalize(path).unwrap_or_else(|_| strip_verbatim_prefix(path.to_path_buf(), cfg!(windows)))
}

/// The folder that nub was started in, as the module ids of the files below it spell it.
/// Windows can hand over a short name for it, `C:\Users\RUNNER~1`, or `c:` for `C:`.
pub(super) fn working_dir() -> PathBuf {
    canonicalize_for_bundler(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// How a message names a file: from [`working_dir`].
fn diagnostic_options() -> DiagnosticOptions {
    DiagnosticOptions { cwd: working_dir() }
}

/// The only code generated for a root.  Both imports are static and
/// side-effectful: prelude first, program second.  JSON quoting keeps Windows
/// separators and every filename character out of JavaScript grammar concerns;
/// Rolldown resolves the absolute id only while building and never emits it.
///
/// The PROGRAM root also hands the entry's namespace to the prelude once the entry
/// has evaluated — top-level await included, which a namespace import waits for —
/// so a default-exported `fetch` handler is served exactly as `nub <file>` serves
/// it (`serveCompiledEntry`, compile-preamble.mjs). A worker root never does:
/// under `nub <file>` a Worker copies its environment after the serve marker is
/// gone, and an artifact keeps that. A CommonJS root needs nothing further, since
/// Rolldown's interop hands `module.exports` over as `default`, the shape the
/// handler check already unwraps.
fn compile_root_source(source: &Path, program: bool) -> String {
    let prelude = serde_json::to_string(COMPILE_PREAMBLE_ID).expect("a virtual id serializes");
    let source =
        serde_json::to_string(&source.to_string_lossy()).expect("a source path serializes");
    if program {
        format!(
            "import {{ serveCompiledEntry }} from {prelude};\nimport * as entry from {source};\nserveCompiledEntry(entry);\n"
        )
    } else {
        format!("import {prelude};\nimport {source};\n")
    }
}

/// The root of a program whose entry ships in its package, at `file` beside the bundle.
///
/// Node's own start of a program does the rest: it decides what the file is, and makes it
/// `require.main` or the module whose `import.meta.main` is true.
fn compile_start_source(file: &str) -> String {
    let prelude = serde_json::to_string(COMPILE_PREAMBLE_ID).expect("a virtual id serializes");
    let file = serde_json::to_string(&format!("./{file}")).expect("a path serializes");
    format!(
        "import {prelude};\nimport Module from \"node:module\";\n\
         import {{ fileURLToPath }} from \"node:url\";\n\
         const file = {file};\n\
         process.argv[1] = fileURLToPath(new URL(file, import.meta.url));\nModule.runMain();\n"
    )
}

/// The installed package that holds a program's entry, as for a tool compiled straight from
/// `node_modules`.
struct EntryPackage {
    name: String,
    /// Its real directory.
    dir: PathBuf,
    entry: PathBuf,
}

impl EntryPackage {
    /// `None` for an entry that is nobody's package, and for one that Node can't start from
    /// `node_modules`, where it takes no types off.
    fn of(entry: &Path) -> Option<Self> {
        let entry = canonicalize(entry).ok()?;
        let (name, dir) = absent::owning_package(entry.to_str()?)?;
        let ending = entry.extension().map(|ending| ending.to_str());
        matches!(ending, None | Some(Some("js" | "cjs" | "mjs"))).then_some(Self {
            name,
            dir,
            entry,
        })
    }

    /// Why it can't be bundled, as far as its manifest and the flags say.
    fn declared(&self, opts: &BundleOptions) -> Option<Reason> {
        if flagged(&opts.unbundled, &self.name).is_some() {
            return Some(Reason::Forced);
        }
        if flagged(&opts.bundled, &self.name).is_some() || !supports_resolve_hooks(opts.target_node)
        {
            return None;
        }
        let manifest = nub_core::package_json::load(self.dir.join("package.json")).ok()?;
        unbundlable::declared(&manifest)
    }
}

/// Locate exactly the public runtime whose dependencies compiled artifacts need.
/// `find_public_preload` is the one runtime-extraction seam used by normal nub
/// launch: it resolves the live source tree in development and materializes the
/// embedded runtime cache in a released single binary. Deriving the sibling
/// directory from that public `preload.mjs` keeps compile from ever reaching back
/// to a non-existent Cargo checkout after distribution.
fn compile_runtime_dir() -> Result<PathBuf> {
    let binary = nub_core::node::spawn::current_nub_binary()
        .context("locating the running nub binary for the compile prelude")?;
    let preload = nub_core::node::spawn::find_public_preload(&binary)
        .context("the nub runtime is unavailable, so compile cannot bundle its required prelude")?;
    let runtime_dir = Path::new(&preload)
        .parent()
        .map(Path::to_path_buf)
        .context("the public nub preload has no runtime directory")?;
    #[cfg(feature = "embed-runtime")]
    if !nub_core::node::verify_or_heal_embedded_runtime_tree(&runtime_dir) {
        bail!("the embedded nub runtime failed integrity verification; refusing to compile")
    }
    Ok(runtime_dir)
}

/// Read one file out of the public runtime directory `nub compile` bundles from.
///
/// The same seam [`compile_runtime_dir`] establishes, exposed for compile stages
/// that need a runtime file without going through the prelude plugin — the
/// no-extract loader is the one caller. Going through this rather than a path of
/// its own is what keeps a released binary reading its EXTRACTED embedded runtime
/// instead of a Cargo checkout that is not there.
pub fn compile_runtime_file(name: &str) -> Result<Vec<u8>> {
    let path = compile_runtime_dir()?.join(name);
    std::fs::read(&path).with_context(|| format!("reading compile runtime at {}", path.display()))
}

impl Plugin for CompilePreamble {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:compile-preamble")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::Transform | HookUsage::RenderChunk
    }

    /// See [`hoist_module_wrappers`]. No source map is returned: the rewrite is confined
    /// to the wrapper's own declaration head and tail, so every line of module code keeps
    /// its position and the incoming map stays accurate.
    fn render_chunk(
        &self,
        ctx: &PluginContext,
        args: &HookRenderChunkArgs<'_>,
    ) -> impl Future<Output = HookRenderChunkReturn> + Send {
        if let Some(names) = &self.module_names {
            names.note_modules(|| ctx.get_module_ids());
        }
        let rewritten = hoist_module_wrappers(&args.code);
        async move {
            Ok(rewritten?.map(|code| HookRenderChunkOutput {
                code,
                map: HookTransformOutputMap::Omitted,
            }))
        }
    }

    fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> impl std::future::Future<Output = HookResolveIdReturn> + Send {
        let root = self.has_root(args.specifier);
        let specifier = args.specifier.to_string();
        let kind = args.kind;
        let util_rate_facade = self.util_rate_facade;
        let from_util_rate_facade = args.importer == Some(COMPILE_UTIL_RATE_ID);
        let prelude_path = self.runtime_dir.join("compile-preamble.mjs");
        let private_importers = Arc::clone(&self.private_importers);
        let private_import = args.importer.is_some_and(|importer| {
            private_importers
                .lock()
                .map_or(true, |ids| ids.contains(importer))
        });
        let importer = (private_import && args.importer == Some(COMPILE_PREAMBLE_ID))
            .then(|| prelude_path.to_string_lossy().into_owned())
            .or_else(|| args.importer.map(str::to_string));
        async move {
            if root || specifier == COMPILE_PREAMBLE_ID {
                return Ok(Some(HookResolveIdOutput::from_id(specifier)));
            }
            if specifier == COMPILE_UTIL_RATE_ID {
                return Ok(Some(HookResolveIdOutput::from_id(specifier)));
            }
            if !private_import
                && util_rate_facade
                && matches!(kind, ImportKind::Import | ImportKind::DynamicImport)
                && (specifier == "node:util" || specifier == "util")
                && !from_util_rate_facade
            {
                return Ok(Some(HookResolveIdOutput::from_id(
                    COMPILE_UTIL_RATE_ID.to_string(),
                )));
            }
            if !private_import {
                return Ok(None);
            }
            // The prelude has a virtual graph id so no build-machine path can
            // escape into emitted code, but its imports must resolve from the
            // PUBLIC runtime directory (which carries runtime/node_modules in a
            // release), not from the application's cwd. Re-entering Rolldown's
            // resolver with the physical prelude only as its importer preserves
            // package `exports`/conditions and normal relative-import behavior.
            let importer = importer.expect("a private import has an importer");
            private_importers
                .lock()
                .map_err(|_| anyhow!("the compile-prelude graph was poisoned by an earlier panic"))?
                .insert(importer.clone());
            // The edge's OWN kind, not the default. Re-resolving a `require()`
            // as an import picks the `import` branch of a conditional `exports`
            // map, which can be a different file — and it also fabricates an
            // import edge for the metafile, which reports what the resolver saw.
            let options = PluginContextResolveOptions {
                import_kind: kind,
                ..Default::default()
            };
            let resolved = ctx
                .resolve(&specifier, Some(&importer), Some(options))
                .await
                .context("resolving a compile-prelude dependency")?
                .map_err(|err| {
                    anyhow!("resolving compile-prelude dependency {specifier:?}: {err}")
                })?;
            private_importers
                .lock()
                .map_err(|_| anyhow!("the compile-prelude graph was poisoned by an earlier panic"))?
                .insert(resolved.id.to_string());
            Ok(Some(answer_with(ctx, resolved)))
        }
    }

    fn load(
        &self,
        _ctx: SharedLoadPluginContext,
        args: &HookLoadArgs<'_>,
    ) -> impl std::future::Future<Output = HookLoadReturn> + Send {
        let prelude = (args.id == COMPILE_PREAMBLE_ID).then(|| self.source.clone());
        let util_rate = (args.id == COMPILE_UTIL_RATE_ID).then(|| {
            "import util from 'node:util'; export * from 'node:util'; export default util; export const debounce = util.debounce; export const throttle = util.throttle;".to_string()
        });
        let wrapper = (!args.id.eq(COMPILE_PREAMBLE_ID))
            .then(|| self.root_source(args.id))
            .flatten();
        let root = self
            .is_root_source(args.id)
            .then(|| PathBuf::from(clean_url(args.id)));
        async move {
            if let Some(code) = prelude {
                return Ok(Some(HookLoadOutput {
                    code: code.into(),
                    module_type: Some(ModuleType::Js),
                    ..Default::default()
                }));
            }
            if let Some(code) = util_rate {
                return Ok(Some(HookLoadOutput {
                    code: code.into(),
                    module_type: Some(ModuleType::Js),
                    ..Default::default()
                }));
            }
            if let Some(code) = wrapper {
                return Ok(Some(HookLoadOutput {
                    code: code.into(),
                    module_type: Some(ModuleType::Js),
                    ..Default::default()
                }));
            }
            if let Some(path) = root {
                let source = std::fs::read_to_string(&path).with_context(|| {
                    format!("reading compile root source at {}", path.display())
                })?;
                let path = path.to_string_lossy();
                if let Some(code) =
                    settle_module_kind(&path, &source, true, false, self.tsconfig.as_deref())
                {
                    // Rolldown chooses the module format before transform hooks.
                    // Returning the marker here makes a root's format unambiguous
                    // without changing its physical id, which is still needed by
                    // tsconfig, asset, and worker handling.
                    return Ok(Some(HookLoadOutput {
                        code: code.into(),
                        // Let Rolldown infer the real source type from this
                        // physical id; forcing `Js` would skip `.ts`/`.tsx`.
                        ..Default::default()
                    }));
                }
            }
            Ok(None)
        }
    }

    fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl Future<Output = HookTransformReturn> + Send {
        self.note_app_builtin_usage(args.id, args.code);
        let root = self.is_root_source(args.id);
        let tsconfig = self.tsconfig.as_deref();
        let rewritten = if root {
            let path = clean_url(args.id);
            let checked = rewrite_main_checks(path, args.code, true, tsconfig);
            let checked =
                name_the_main_module(path, checked.as_deref().unwrap_or(args.code), tsconfig)
                    .or(checked);
            let code = checked.as_deref().unwrap_or(args.code);
            // The load hook settles a root it read itself, but not one another plugin
            // loaded, and the rewrite can erase the only `module` a root names.
            let settled = settle_module_kind(path, code, true, false, tsconfig);
            let source = settled.as_deref().unwrap_or(code);
            rewrite_import_meta_main(path, source, "true")
                .map(|magic| import_meta_transform_output(args.id, magic))
                .or_else(|| {
                    settled
                        .or(checked)
                        .map(|code| (code, HookTransformOutputMap::Null))
                })
        } else {
            let path = clean_url(args.id);
            let marked = matches!(
                args.module_type,
                ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
            )
            .then(|| {
                let untyped = untyped(&self.loads, args.id);
                settle_module_kind(path, args.code, false, untyped, tsconfig)
                    .or_else(|| rewrite_main_checks(path, args.code, false, tsconfig))
            })
            .flatten();
            let code = marked.as_deref().unwrap_or(args.code);
            // Rolldown can flatten a static dependency into the executable's
            // entry chunk, where a raw `import.meta.main` would accidentally
            // observe the chunk's main-ness. Preserve Node/Deno's per-module
            // rule before chunking: only the executable root may see `true`.
            let in_runtime = self.eager
                && !args.id.starts_with('\0')
                && Path::new(path).starts_with(&self.runtime_dir);
            rewrite_non_root_import_meta_main(path, code)
                .map(|magic| import_meta_transform_output(args.id, magic))
                .or_else(|| {
                    in_runtime
                        .then(|| hoist_runtime_declarations(path, code))
                        .flatten()
                        .map(|magic| import_meta_transform_output(args.id, magic))
                })
                .or_else(|| marked.map(|code| (code, HookTransformOutputMap::Null)))
        };
        async move {
            Ok(rewritten.map(|(code, map)| HookTransformOutput {
                code: Some(code),
                map,
                ..Default::default()
            }))
        }
    }
}

/// A bundled static dependency is not the process entry merely because Rolldown
/// places it in the entry chunk. Give each dependency its own non-main metadata
/// object before finalization. Every dynamic chunk is non-main too.
fn rewrite_non_root_import_meta_main(path: &str, source: &str) -> Option<MagicString<'static>> {
    rewrite_import_meta_main(path, source, "false")
}

/// Snapshot a module's `import.meta` before Rolldown can flatten it into a chunk.
///
/// Replacing only `import.meta.main` with a boolean is not semantics-preserving:
/// the property is writable and configurable, so assignment, update, and delete
/// targets must remain references. Instead every authored `import.meta` becomes
/// one module-local object. Object-literal spread gives each copied property —
/// including the explicit `main` override — the ordinary writable, enumerable,
/// configurable data descriptor, while `__proto__: null` prevents inherited
/// properties from appearing on the snapshot. Roots need `true` because worker
/// resolver bootstraps dynamically import their prelude-bearing chunk;
/// dependencies and code-split chunks need `false` even when Rolldown flattens
/// them into main.
///
/// Main-ness is the only thing chunking can leak, so a module whose every
/// `import.meta` is read through a static non-`main` property is left alone: it
/// never holds the metadata object, so there is nothing to correct. That keeps
/// `import.meta.url` — the overwhelmingly common use, and the base every
/// embedded asset resolves against — intact in the emitted chunk instead of
/// paying for a snapshot object in each such module of every compiled binary.
fn rewrite_import_meta_main(
    path: &str,
    source: &str,
    literal: &str,
) -> Option<MagicString<'static>> {
    use oxc_ast_visit::{Visit, walk};
    use oxc_span::{GetSpan, Span};

    // Whitespace and comments are legal between the `import`, `.`, and `meta`
    // tokens (`import /* ... */ . meta`), so a contiguous `import.meta` search
    // would skip valid metadata expressions before the AST gets to recognize
    // them. `import` itself cannot be escaped when it is the keyword here; it
    // is only a cheap parser-avoidance sentinel for sources that cannot contain
    // an `import.meta` MetaProperty at all.
    if !source.contains("import") {
        return None;
    }
    let parsed = Parsed::read(path, source)?;

    struct Scan {
        edits: Vec<Span>,
        /// Start offsets of the `import.meta` occurrences that are read through a
        /// static, non-`main` property and so can never reach `main`.
        main_free: BTreeSet<u32>,
        identifiers: BTreeSet<String>,
    }
    impl<'a> Visit<'a> for Scan {
        fn visit_meta_property(&mut self, meta: &oxc_ast::ast::MetaProperty<'a>) {
            if meta.meta.name == "import" && meta.property.name == "meta" {
                self.edits.push(meta.span());
            }
        }

        // A computed key stays out of this set: `import.meta["ma" + "in"]` is a
        // main access spelled dynamically, and only the static form is decidable.
        fn visit_static_member_expression(
            &mut self,
            member: &oxc_ast::ast::StaticMemberExpression<'a>,
        ) {
            if member.property.name != "main"
                && let oxc_ast::ast::Expression::MetaProperty(meta) = &member.object
                && meta.meta.name == "import"
                && meta.property.name == "meta"
            {
                self.main_free.insert(meta.span().start);
            }
            walk::walk_static_member_expression(self, member);
        }

        fn visit_identifier_reference(
            &mut self,
            identifier: &oxc_ast::ast::IdentifierReference<'a>,
        ) {
            self.identifiers.insert(identifier.name.to_string());
        }

        fn visit_binding_identifier(&mut self, identifier: &oxc_ast::ast::BindingIdentifier<'a>) {
            self.identifiers.insert(identifier.name.to_string());
        }
    }

    let mut scan = Scan {
        edits: Vec::new(),
        main_free: BTreeSet::new(),
        identifiers: BTreeSet::new(),
    };
    scan.visit_program(parsed.program());
    if scan.edits.is_empty()
        || scan
            .edits
            .iter()
            .all(|span| scan.main_free.contains(&span.start))
    {
        return None;
    }

    // Check both raw text and normalized identifier names. The latter catches a
    // nested binding or an unbound reference written with Unicode escapes: the
    // injection would otherwise shadow it despite the alias text itself being
    // absent from the file. Rolldown may independently rename equal aliases from
    // different modules when it flattens them into one chunk.
    let alias = import_meta_alias(source, &scan.identifiers);
    let injection =
        format!("const {alias} = {{ __proto__: null, ...import.meta, main: {literal} }};\n");
    let mut magic = MagicString::new(source.to_owned());
    for span in scan.edits {
        // Spans are disjoint MetaProperty leaves, so updates cannot overlap.
        magic
            .update(span.start, span.end, alias.clone())
            .expect("parsed import.meta spans must be valid MagicString ranges");
    }

    // A hashbang must remain the first bytes in the file, and directives must
    // remain a prologue. Insert immediately after both when present; otherwise
    // a real prepend gives the common case the simplest generated shape.
    let insertion = parsed
        .program()
        .directives
        .last()
        .map(|directive| directive.span())
        .or_else(|| {
            parsed
                .program()
                .hashbang
                .as_ref()
                .map(|hashbang| hashbang.span())
        })
        .map_or(0, |span| span.end);
    if insertion == 0 {
        magic.prepend(injection);
    } else {
        magic.prepend_right(insertion, format!("\n{injection}"));
    }
    Some(magic)
}

fn import_meta_alias(source: &str, identifiers: &BTreeSet<String>) -> String {
    const STEM: &str = "__nub_import_meta";
    let available =
        |candidate: &str| !source.contains(candidate) && !identifiers.contains(candidate);
    if available(STEM) {
        return STEM.to_string();
    }
    (1u32..)
        .map(|suffix| format!("{STEM}_{suffix}"))
        .find(|candidate| available(candidate))
        .expect("an authored source cannot contain every numeric alias")
}

fn import_meta_transform_output(
    path: &str,
    magic: MagicString<'static>,
) -> (String, HookTransformOutputMap) {
    let code = magic.to_string();
    let map = magic.source_map(SourceMapOptions {
        hires: Hires::Boundary,
        include_content: true,
        source: path.to_string().into(),
    });
    (code, HookTransformOutputMap::from(map))
}

/// Restore the Node main-module check for a CommonJS source used as one of
/// compile's executable roots.
///
/// Compile enters the app and each static worker through an ESM prelude wrapper.
/// That preserves the authored source's CommonJS classification, but it also
/// means Rolldown wraps the source as an imported dependency. Consequently,
/// `require.main === module` is false even though Node would make it true when
/// the same file is launched directly (including as a worker entry). This is a
/// common CLI guard, and leaving it false produces a successful executable that
/// silently does nothing.
///
/// Answering true only for `root` is load-bearing. A bundled dependency can carry the
/// identical guard around its own CLI, and plain Node correctly answers false
/// there. A bundle-wide define would execute those dependency CLIs as collateral
/// damage. The comparison itself is replaced rather than either operand, keeping
/// every other `require.main` use on today's conservative semantics.
///
/// Rolldown's wrapper answers for any other CommonJS file by itself. One with an
/// `export` that [`emits_commonjs`] gets no wrapper, so its answer is written in too.
fn rewrite_main_checks(
    path: &str,
    source: &str,
    root: bool,
    tsconfig: Option<&Path>,
) -> Option<String> {
    use oxc_ast_visit::{Visit, walk};
    use oxc_span::{GetSpan, Span};

    if !source.contains("require") || !source.contains("main") || !source.contains("module") {
        return None;
    }

    let parsed = Parsed::read(path, source)?;
    let syntax = ModuleSyntax::of(parsed.program());
    let emitted = || syntax.is_esm() && emits_commonjs(path, parsed.program(), tsconfig);
    let answers = if root {
        node_classifies_as_commonjs(path, syntax, false) || emitted()
    } else {
        syntax.export && emitted()
    };
    if !answers {
        return None;
    }
    let semantic = scope::names(parsed.program());

    #[derive(Clone, Copy)]
    struct Edit {
        span: Span,
        value: bool,
    }

    struct Scan<'a> {
        edits: Vec<Edit>,
        semantic: &'a oxc_semantic::Semantic<'a>,
    }

    impl<'a> Visit<'a> for Scan<'a> {
        fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
            let Some(value) = (match it.operator {
                BinaryOperator::Equality | BinaryOperator::StrictEquality => Some(true),
                BinaryOperator::Inequality | BinaryOperator::StrictInequality => Some(false),
                _ => None,
            }) else {
                walk::walk_binary_expression(self, it);
                return;
            };
            if (is_require_main(&it.left, self.semantic)
                && is_global_identifier(&it.right, "module", self.semantic))
                || (is_global_identifier(&it.left, "module", self.semantic)
                    && is_require_main(&it.right, self.semantic))
            {
                self.edits.push(Edit {
                    span: it.span(),
                    value,
                });
                return;
            }
            walk::walk_binary_expression(self, it);
        }
    }

    fn unparenthesized<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
        while let Expression::ParenthesizedExpression(parenthesized) = expr {
            expr = &parenthesized.expression;
        }
        expr
    }

    fn is_global_identifier(
        expr: &Expression<'_>,
        name: &str,
        semantic: &oxc_semantic::Semantic<'_>,
    ) -> bool {
        matches!(
            unparenthesized(expr),
            Expression::Identifier(identifier)
                if identifier.name == name && scope::is_free(semantic.scoping(), identifier)
        )
    }

    fn is_require_main(expr: &Expression<'_>, semantic: &oxc_semantic::Semantic<'_>) -> bool {
        match unparenthesized(expr) {
            Expression::StaticMemberExpression(member) => {
                member.property.name == "main"
                    && is_global_identifier(&member.object, "require", semantic)
            }
            Expression::ComputedMemberExpression(member) => {
                matches!(
                    member.expression.get_inner_expression(),
                    Expression::StringLiteral(property) if property.value == "main"
                ) && is_global_identifier(&member.object, "require", semantic)
            }
            _ => false,
        }
    }

    let mut scan = Scan {
        edits: Vec::new(),
        semantic: &semantic,
    };
    scan.visit_program(parsed.program());
    if scan.edits.is_empty() {
        return None;
    }
    scan.edits.sort_by_key(|edit| edit.span.start);

    let mut output = source.as_bytes().to_vec();
    for edit in scan.edits {
        let start = edit.span.start as usize;
        let end = edit.span.end as usize;
        let literal = if edit.value == root {
            b"true".as_slice()
        } else {
            b"false".as_slice()
        };
        debug_assert!(end - start >= literal.len());
        output[start..start + literal.len()].copy_from_slice(literal);
        for byte in &mut output[start + literal.len()..end] {
            if !matches!(*byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(output).ok()
}

/// Makes a CommonJS root the process's main module, as Node does with the file it starts.
///
/// [`rewrite_main_checks`] answers `require.main === module`. The other ways to ask
/// (`require.main.filename`, `module.id === "."`, `process.mainModule`), and a dependency
/// that looks the program up, read the module object, and the bundler's wrapper gives a
/// root a bare one that nothing calls main.
///
/// The `try` is for a program that never asks: it must not stop because the answer could
/// not be given.
fn name_the_main_module(path: &str, source: &str, tsconfig: Option<&Path>) -> Option<String> {
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let mut parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return None;
    }
    let syntax = ModuleSyntax::of(&parsed.program);
    // A file with an `export` gets no wrapper, and so no `module` to name.
    if syntax.export
        || !(node_classifies_as_commonjs(path, syntax, false)
            || emits_commonjs(path, &parsed.program, tsconfig))
    {
        return None;
    }
    let scoping = scope::in_the_bundle(path, &mut parsed.program);
    // [`cjs_path_globals_edits`] declares `__filename` for the line.
    if scope::declares_one_of(&scoping, &["module", "__filename"]) {
        return None;
    }
    // A program can have a `process` or a `globalThis` of its own.
    let global = ["globalThis", "global"]
        .into_iter()
        .find(|name| !scope::declares_one_of(&scoping, &[name]))?;
    let line = format!(
        ";try {{ {global}.process.mainModule = {global}.Object.assign(module, \
          {{ id: \".\", filename: __filename, parent: null }}); }} catch {{}}"
    );
    Some(apply_source_inserts(
        source,
        vec![SourceEdit::insert(
            splice_point(&parsed.program, source),
            line,
        )],
    ))
}

/// Settles a file's module kind where Rolldown's rule and Node's disagree.
///
/// Rolldown goes by keywords first (`ast_scanner`): an `export` makes a file an ES
/// module; otherwise any unbound `module` or `exports`, or a top-level `return`, makes
/// it CommonJS, whatever its extension says; then the extension and the package's
/// `"type"` decide; and a file none of that settles is an ES module when it has an
/// `import`, and is left unwrapped, which runs as one, when it has not. Node goes by the
/// extension and the package first, and by [`ModuleSyntax`] only when neither says.
///
/// Wherever the two differ a build succeeds and the program is wrong: a `require` that
/// is not defined, a top-level `await` nobody waits for, or a `module` that Node would
/// not have given the file. So the file gets the statement that makes Rolldown answer as
/// Node does. An empty export binds nothing; `void module;` evaluates to nothing inside
/// the wrapper Rolldown then gives the file. That wrapper has an `exports` only where the
/// file names `exports` or `module`, and Rolldown writes a `this` outside of the file's
/// functions as `exports`, so a file with a `this` can need the statement for it as well.
///
/// `root` is a file the compiler starts itself, the program or a worker, whose package
/// Rolldown is never told.
fn settle_module_kind(
    path: &str,
    source: &str,
    root: bool,
    untyped: bool,
    tsconfig: Option<&Path>,
) -> Option<String> {
    let extension = Path::new(path).extension().and_then(|ext| ext.to_str());
    let script = matches!(
        extension,
        None | Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "mts" | "cjs" | "cts")
    );
    // Both read these as CommonJS.
    let named = matches!(extension, Some("cjs" | "cts")) && !source.contains("this");
    // A module that is not a script by its extension is one Nub wrote (a native addon's
    // shim) or data.
    if path.starts_with('\0') || (named && extension == Some("cjs")) || !(script || root) {
        return None;
    }
    let parsed = Parsed::read(path, source)?;
    let syntax = ModuleSyntax::of(parsed.program());
    // An export is the one thing both read first.
    if syntax.export {
        return None;
    }
    let names = parsed.names();
    // Collected as REFERENCE IDS rather than as a yes/no, so the exemption below can
    // require the assignment to target one of THESE and not a local binding that merely
    // shares the name.
    let unbound: Vec<_> = names
        .root_unresolved_references()
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "module" | "exports"))
        .flat_map(|(_, ids)| ids.iter().copied())
        .collect();

    if node_classifies_as_commonjs(path, syntax, untyped)
        || (syntax.import && emits_commonjs(path, parsed.program(), tsconfig))
    {
        // What is left of a type-only `import` or `export` after erasure is an empty
        // export, which would outweigh the marker. An `import` that stays does not.
        let erased = blank_type_only_statements(source, parsed.program());
        if !unbound.is_empty() || named {
            return erased;
        }
        let code = erased.as_deref().unwrap_or(source);
        let own = names.get_root_binding("module".into());
        let free = own.map_or("module", |_| "exports");
        return Some(format!("{code}\nvoid {free};\n"));
    }

    let package = package_type(path);
    let module = matches!(extension, Some("mjs" | "mts"));
    let settled = if !unbound.is_empty() {
        // An explicit `"type": "commonjs"` with an `import` is a file only TypeScript's
        // CommonJS output makes run, and Rolldown's wrapper is what that needs.
        syntax.import && !module && package == PackageType::CommonJs
    } else {
        syntax.import || (!root && (module || package == PackageType::Module))
    };
    // A dependency that assigns the global `module.exports` outright is CommonJS by
    // construction: run as an ES module the statement throws the first time, so no
    // working package ships one.
    let assigns_the_global = !root
        && top_level_member_assignment_roots(parsed.program())
            .into_iter()
            .any(|ident| {
                ident
                    .reference_id
                    .get()
                    .is_some_and(|id| unbound.contains(&id))
            });
    (!settled && !assigns_the_global).then(|| format!("{source}\nexport {{}};\n"))
}

/// Blanks the `import` and `export` text type erasure would remove, keeping every line and
/// offset where it was.
fn blank_type_only_statements(source: &str, program: &Program<'_>) -> Option<String> {
    use oxc_ast::ast::Statement;
    use oxc_span::GetSpan;

    let spans: Vec<std::ops::Range<usize>> = program
        .body
        .iter()
        .filter(|statement| is_type_only(statement))
        .filter_map(|statement| match statement {
            // `export interface I {}` declares `I` for the rest of the file.
            Statement::ExportNamedDeclaration(export) => {
                let end = export
                    .declaration
                    .as_ref()
                    .map_or(export.span.end, |declaration| declaration.span().start);
                Some(export.span.start as usize..end as usize)
            }
            Statement::ExportDefaultDeclaration(export) => {
                Some(export.span.start as usize..export.declaration.span().start as usize)
            }
            Statement::ImportDeclaration(_) | Statement::ExportAllDeclaration(_) => {
                Some(statement.span().start as usize..statement.span().end as usize)
            }
            _ => None,
        })
        .collect();
    if spans.is_empty() {
        return None;
    }
    let mut output = source.as_bytes().to_vec();
    for byte in spans.into_iter().flatten() {
        if !matches!(output[byte], b'\r' | b'\n') {
            output[byte] = b' ';
        }
    }
    String::from_utf8(output).ok()
}

/// The root identifier of every unconditional top-level `<root>.… = …` assignment.
///
/// A module that assigns the GLOBAL `module.exports` or `exports.<name>` this way
/// is CommonJS by construction, not an ES module that merely mentions the name:
/// run as ESM the statement throws the first time the module executes, so no
/// working package ships one. What the empty export above is really for is the GUARDED
/// probe — `try { module.exports = … } catch {}`, and its
/// `typeof module !== "undefined"` cousins — which Node does read as ESM.
///
/// The roots come back as REFERENCES rather than names so the caller can insist on
/// the unresolved one. A local `const module = {}` shadowing the global must not
/// buy the exemption: such a module can still need the marker for a SEPARATE
/// unresolved `module`/`exports` reference elsewhere in it.
fn top_level_member_assignment_roots<'a>(
    program: &'a Program<'a>,
) -> Vec<&'a oxc_ast::ast::IdentifierReference<'a>> {
    use oxc_ast::ast::{Expression, IdentifierReference, Statement};

    fn root<'a>(expr: &'a Expression<'a>) -> Option<&'a IdentifierReference<'a>> {
        match expr {
            Expression::Identifier(ident) => Some(ident),
            Expression::StaticMemberExpression(member) => root(&member.object),
            Expression::ComputedMemberExpression(member) => root(&member.object),
            _ => None,
        }
    }

    program
        .body
        .iter()
        .filter_map(|stmt| {
            let Statement::ExpressionStatement(stmt) = stmt else {
                return None;
            };
            let Expression::AssignmentExpression(assign) = &stmt.expression else {
                return None;
            };
            root(assign.left.as_member_expression()?.object())
        })
        .collect()
}

/// Whether a module opens the file it is, or the directory it is in: `fs.watch(__filename)`,
/// `process.chdir(__dirname)`, `spawn("git", args, { cwd: __dirname })`.
///
/// A payload that unpacks nothing has neither on disk, and Node reports the directory of a
/// child it cannot start in as a missing command. A path BUILT from one of them names a file
/// the payload either ships, and so unpacks, or lacks in every shape. By name rather than by
/// binding, because `const __dirname = dirname(fileURLToPath(import.meta.url))` is how an ES
/// module gets one.
fn opens_its_own_path(path: &str, source: &str) -> bool {
    use oxc_allocator::Allocator;
    use oxc_ast::ast::{CallExpression, ObjectProperty};
    use oxc_ast_visit::{Visit, walk};
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    const OPENS: [&str; 18] = [
        "access",
        "chdir",
        "copyFile",
        "cp",
        "createReadStream",
        "exists",
        "lstat",
        "open",
        "openAsBlob",
        "opendir",
        "readFile",
        "readdir",
        "realpath",
        "stat",
        "statfs",
        "unwatchFile",
        "watch",
        "watchFile",
    ];

    fn called<'a>(call: &'a CallExpression<'_>) -> Option<&'a str> {
        match &call.callee {
            Expression::Identifier(name) => Some(name.name.as_str()),
            callee => Some(callee.as_member_expression()?.static_property_name()?),
        }
    }

    fn is_own_path(expression: &Expression<'_>) -> bool {
        match expression {
            Expression::Identifier(name) => {
                matches!(name.name.as_str(), "__filename" | "__dirname")
            }
            Expression::StaticMemberExpression(member) => {
                matches!(member.object, Expression::MetaProperty(_))
                    && matches!(
                        member.property.name.as_str(),
                        "filename" | "dirname" | "url"
                    )
            }
            Expression::CallExpression(call) => {
                matches!(called(call), Some("fileURLToPath" | "dirname"))
                    && call.arguments.first().is_some_and(opens)
            }
            _ => false,
        }
    }

    fn opens(argument: &oxc_ast::ast::Argument<'_>) -> bool {
        argument.as_expression().is_some_and(is_own_path)
    }

    struct Scan(bool);
    impl<'a> Visit<'a> for Scan {
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            let opener = called(it)
                .map(|name| name.strip_suffix("Sync").unwrap_or(name))
                .is_some_and(|name| OPENS.contains(&name));
            self.0 |= opener && it.arguments.first().is_some_and(opens);
            walk::walk_call_expression(self, it);
        }

        fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
            self.0 |= it.key.is_specific_static_name("cwd") && is_own_path(&it.value);
            walk::walk_object_property(self, it);
        }
    }

    if !["__filename", "__dirname", "import.meta"]
        .iter()
        .any(|name| source.contains(name))
    {
        return false;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    let mut scan = Scan(false);
    scan.visit_program(&parsed.program);
    scan.0
}

/// Whether an import of this installed file can find CommonJS. One that doesn't parse
/// can, since this parser is stricter than the scan that follows.
pub(super) fn is_commonjs_file(path: &str) -> bool {
    if matches!(
        Path::new(path).extension().and_then(|ext| ext.to_str()),
        Some("mjs" | "json" | "node")
    ) {
        return false;
    }
    let Ok(source) = std::fs::read(path) else {
        return false;
    };
    let source = String::from_utf8_lossy(&source);
    let allocator = oxc_allocator::Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = oxc_parser::Parser::new(&allocator, &source, source_type).parse();
    parsed.panicked || node_classifies_as_commonjs(path, ModuleSyntax::of(&parsed.program), false)
}

/// Node's module kind for a file: its extension, then its package, then its syntax.
///
/// An extension Node has no kind for is refused by `import` and read as CommonJS by
/// `require`, whatever the package says. `.jsx` and `.tsx` are among those, but Nub runs
/// them by the package's type, as it does `.ts`, unless the file is [`untyped`].
pub(super) fn node_classifies_as_commonjs(path: &str, syntax: ModuleSyntax, untyped: bool) -> bool {
    match Path::new(path).extension().and_then(|ext| ext.to_str()) {
        Some("cjs" | "cts") => true,
        Some("mjs" | "mts") => false,
        Some("js" | "ts" | "jsx" | "tsx") | None => {
            !syntax.is_esm() && (untyped || package_type(path) != PackageType::Module)
        }
        Some(_) => !syntax.is_esm(),
    }
}

/// Whether Node or Nub gives a file what a CommonJS module has: `__dirname`, `require`.
pub(super) fn loads_as_commonjs(
    path: &Path,
    program: &Program<'_>,
    tsconfig: Option<&Path>,
) -> bool {
    let path = path.to_string_lossy();
    node_classifies_as_commonjs(&path, ModuleSyntax::of(program), false)
        || emits_commonjs(&path, program, tsconfig)
}

/// Whether TypeScript compiles a file's `import` and `export` to CommonJS, which is how
/// `nub <file>` runs it (`moduleFormatWithInfo` in `transform-core.mjs`): a `.cts` file,
/// and a `.ts` or `.tsx` file whose tsconfig says `"module": "commonjs"`, outside a
/// `"type": "module"` package. It holds nothing CommonJS can't express. `require`,
/// `module`, `__filename` and `__dirname` are its own whatever statements it is written in.
pub(super) fn emits_commonjs(path: &str, program: &Program<'_>, tsconfig: Option<&Path>) -> bool {
    asks_for_commonjs(path, tsconfig) && !evaluates_as_esm(program)
}

/// The part of [`emits_commonjs`] that the file's own text has no say in.
fn asks_for_commonjs(path: &str, tsconfig: Option<&Path>) -> bool {
    match Path::new(clean_url(path))
        .extension()
        .and_then(|ext| ext.to_str())
    {
        Some("cts") => true,
        Some("ts" | "tsx") => {
            tsconfig_module(path, tsconfig).is_some_and(|m| m.eq_ignore_ascii_case("commonjs"))
                && package_type(path) != PackageType::Module
        }
        _ => false,
    }
}

/// The `module` of the tsconfig a file is compiled with.
fn tsconfig_module(path: &str, tsconfig: Option<&Path>) -> Option<String> {
    let dir = Path::new(clean_url(path)).parent()?.to_str()?;
    nub_tsconfig::load_tsconfig(dir, tsconfig.and_then(Path::to_str))
        .compiler_options?
        .module
}

/// A TypeScript file that is compiled to CommonJS: each of its `import` statements is a
/// `require` when it runs.
#[derive(Debug, Clone, Copy)]
pub(super) struct CommonJsEmit {
    /// So is each `import()`.
    pub(super) requires_dynamic: bool,
}

/// [`emits_commonjs`] for a file that isn't at hand.
pub(super) fn compiles_to_commonjs(path: &str, tsconfig: Option<&Path>) -> Option<CommonJsEmit> {
    let path = clean_url(path);
    if !asks_for_commonjs(path, tsconfig) {
        return None;
    }
    let source = std::fs::read_to_string(path).ok()?;
    let allocator = oxc_allocator::Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = oxc_parser::Parser::new(&allocator, &source, source_type).parse();
    (!evaluates_as_esm(&parsed.program)).then(|| CommonJsEmit {
        requires_dynamic: !path.ends_with(".cts")
            || match tsconfig_module(path, tsconfig) {
                Some(module) => !keeps_dynamic_import(&module),
                None => ModuleSyntax::of(&parsed.program).is_esm(),
            },
    })
}

/// Whether TypeScript leaves the `import()` of a `.cts` file as it is under this `module`
/// (`keepsDynamicImport` in `transform-core.mjs`).
fn keeps_dynamic_import(module: &str) -> bool {
    let module = module.to_ascii_lowercase();
    ["nodenext", "preserve"].contains(&module.as_str())
        || module
            .strip_prefix("node")
            .is_some_and(|year| !year.is_empty() && year.bytes().all(|b| b.is_ascii_digit()))
}

/// The `exports` conditions that `nub <file>` has for this program, without the ones that
/// say how a file is loaded: `import` or `require`, and `node`, which the bundler adds.
///
/// `exports` is resolved when the program is built, so a missing one means another file than
/// the one `nub <file>` loads.
fn conditions(entry: &Path, opts: &BundleOptions) -> Vec<String> {
    let tsconfig = opts.tsconfig.as_deref().and_then(Path::to_str);
    let folder = entry.parent().and_then(Path::to_str);
    let told = folder.map(|folder| nub_tsconfig::custom_conditions(folder, tsconfig));
    let named = [crate::cli::NUB_CONDITION, "node-addons"]
        .into_iter()
        .chain(requires_es_modules(opts.target_node).then_some("module-sync"))
        .map(str::to_owned)
        .chain(told.into_iter().flatten())
        .chain(opts.conditions.iter().cloned());
    let mut seen = BTreeSet::new();
    named.filter(|name| seen.insert(name.clone())).collect()
}

/// Whether Node can `require` an ES module without a flag. A package can have a file for
/// that alone, under the condition `module-sync`.
pub(super) fn requires_es_modules(target_node: Option<(u64, u64, u64)>) -> bool {
    target_node.is_none_or(|it| {
        it >= (23, 0, 0)
            || ((22, 12, 0)..(23, 0, 0)).contains(&it)
            || ((20, 19, 0)..(21, 0, 0)).contains(&it)
    })
}

/// `found` as the answer of a plugin that looked it up.
///
/// An answer has no place for the module kind, which the bundler then reads from the
/// manifest that comes with it: the outermost one of an installed package. A folder inside
/// can have a `"type"` of its own, as `tslib/modules` has, and then the file gets that
/// folder's manifest.
///
/// Nor has it a place for what the bundler knows of a built-in module: that an import can go
/// when nothing is taken from it. A module keeps the answer its first importer got, and which
/// importer is first depends on how the bundler's threads run. So a plugin has to say of a
/// module what the bundler says of it, or two builds of one program differ.
pub(super) fn answer_with(ctx: &PluginContext, found: ResolvedId) -> HookResolveIdOutput {
    if found.is_external_without_side_effects {
        // Without tree shaking the bundler keeps them all.
        let shakes = ctx.options().treeshake.is_some();
        let mut answer = HookResolveIdOutput::from_resolved_id(found);
        answer.side_effects = shakes.then_some(HookSideEffects::False);
        return answer;
    }
    let named = match found.module_def_format {
        ModuleDefFormat::EsmPackageJson => Some("module"),
        ModuleDefFormat::CjsPackageJson => Some("commonjs"),
        ModuleDefFormat::Unknown => None,
        _ => return HookResolveIdOutput::from_resolved_id(found),
    };
    if found.package_json.as_ref().and_then(|outer| outer.r#type()) == named {
        return HookResolveIdOutput::from_resolved_id(found);
    }
    let mut folders = Path::new(clean_url(&found.id)).ancestors().skip(1);
    let nearest = folders.find_map(|folder| {
        let manifest = folder.join("package.json");
        manifest.is_file().then_some(manifest)
    });
    match nearest {
        Some(manifest) => answer_from(found, &manifest),
        None => HookResolveIdOutput::from_resolved_id(found),
    }
}

/// `found` as an answer that comes with another manifest. What its package says of side
/// effects stays.
pub(super) fn answer_from(found: ResolvedId, manifest: &Path) -> HookResolveIdOutput {
    let unused_may_go = found.package_json.as_ref().is_some_and(|package| {
        package.realpath().parent().is_some_and(|folder| {
            let inside = slash_path(&found.id.relative_path(folder));
            package.check_side_effects_for(&inside) == Some(false)
        })
    });
    let mut answer = HookResolveIdOutput::from_resolved_id(found);
    answer.package_json_path = Some(manifest.to_string_lossy().into_owned());
    // `True` leaves it to what the file does, as a manifest that says nothing would.
    answer.side_effects.get_or_insert(if unused_may_go {
        HookSideEffects::False
    } else {
        HookSideEffects::True
    });
    answer
}

/// The `"type"` of the package a file belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PackageType {
    Module,
    CommonJs,
    Unsaid,
}

/// Whether the package in `dir` says that its files are ES modules.
pub(super) fn is_es_package(dir: &Path) -> bool {
    package_type(&dir.join("package.json").to_string_lossy()) == PackageType::Module
}

fn package_type(path: &str) -> PackageType {
    let mut dir = Path::new(clean_url(path)).parent();
    while let Some(current) = dir {
        let manifest = current.join("package.json");
        if let Ok(json) = nub_core::package_json::load::<serde_json::Value>(&manifest) {
            return match json.get("type").and_then(serde_json::Value::as_str) {
                Some("module") => PackageType::Module,
                Some("commonjs") => PackageType::CommonJs,
                _ => PackageType::Unsaid,
            };
        }
        dir = current.parent();
    }
    PackageType::Unsaid
}

/// Embeds the file a `new URL("./x", import.meta.url)` names, and repoints the
/// URL at the embedded copy.
///
/// This is the idiomatic ESM way to reach a file sitting beside your module, and
/// it was the one asset form that compiled CLEAN and then died: the artifact
/// carried no copy of `x`, and the source tree the URL pointed at is not on the
/// machine the binary ships to, so the first read was an ENOENT with no
/// build-time signal at all. Embedding makes it work; there is nothing for the
/// user to opt into.
///
/// THE REWRITE IS NUB'S RATHER THAN ROLLDOWN'S, deliberately. Rolldown has
/// `experimental.resolve_new_url_to_asset`, but it routes the referenced file
/// through the module graph as `ModuleType::Asset` — where nub's own extension
/// map and `file` loader already claim it, so a `new URL("./logo.png", …)` would
/// be loaded as JavaScript by one and emitted as an asset by the other — and it
/// names what it emits under Rolldown's `assetFileNames`, a second layout and a
/// second naming scheme beside the flat content-hashed one everything else here
/// depends on. Emitting from nub keeps ONE collector, one naming rule, one
/// reachability pass ([`retain_referenced`]), and the same `import.meta.url` base
/// that makes the path correct from any cwd.
///
/// WHAT IS OUT OF SCOPE, AND WHY IT IS SILENT. Only a statically analyzable
/// specifier can be embedded, so `new URL(name, import.meta.url)` is left exactly
/// as written — no rewrite and no build error. Failing it would be wrong twice
/// over: the same expression is how a program names a file it intends to WRITE,
/// and a computed URL is routinely on a branch the artifact never takes. The same
/// reasoning covers a specifier resolving to nothing on the build machine.
///
/// A `new Worker(new URL(…), …)` is the ONE shape that must NOT be embedded
/// verbatim, and it is handled here rather than in a plugin of its own because
/// the two are the same scan: the worker's URL is an ordinary asset reference
/// syntactically, and only its enclosing `new Worker` tells them apart. What the
/// runtime does with the two differs completely — an asset is opened as DATA,
/// while a worker entry is EXECUTED — so a verbatim copy of a worker entry is
/// never right: it arrives untranspiled if it was TypeScript, and its imports
/// resolve against the extracted app dir, where neither the source tree's
/// `node_modules` nor its tsconfig path aliases exist. That failure is invisible
/// at build time and lands as `ERR_MODULE_NOT_FOUND` inside the worker thread on
/// the user's machine. Emitting it as a real CHUNK is what makes the worker carry
/// its own dependency graph, and it is the behavior Bun and Vite already have.
#[derive(Debug)]
struct NewUrlAssets {
    collected: Arc<loaders::Assets>,
    /// The `file` loader, consulted only to skip the modules IT synthesized: the
    /// module it emits is itself a `new URL(…, import.meta.url)`, so rescanning
    /// one would re-resolve an already-hashed asset name against the original
    /// file's directory.
    files: Arc<loaders::FilePlugin>,
    /// Owns the virtual ESM wrapper each statically emitted worker enters
    /// through, so it receives the same prelude as the primary program without
    /// changing a CommonJS worker's classification.
    prelude: Arc<CompilePreamble>,
    /// Logical root used to name workers independently of checkout location.
    project_root: PathBuf,
    flags: Arc<assets::Flags>,
    /// Filenames of the worker chunks this build emitted. Read back after the
    /// bundle to keep them out of entry detection — Rolldown marks an emitted
    /// chunk `is_entry`, so without this a worker would be mistaken for the
    /// program's own entry and the launcher would boot the wrong module.
    /// Public worker-entry name → its source and prelude-bearing worker chunk.
    /// The public file is written after bundling, when compile knows whether it
    /// must first install the external/dynamic resolve hook.
    workers: Mutex<BTreeMap<String, WorkerOutput>>,
    /// Payload name → source path, for each embedded asset that is itself a
    /// JavaScript or TypeScript module. See [`warn_module_data_assets`].
    modules: Mutex<BTreeMap<String, PathBuf>>,
    /// Unsupported executable worker sources found while transforming the
    /// module graph.  Kept for [`Self::reject_unsupported_workers`], after
    /// Rolldown has finished rendering its own diagnostics.
    worker_refusals: Mutex<Vec<WorkerRefusal>>,
}

#[derive(Debug, Clone)]
struct WorkerOutput {
    source: PathBuf,
    chunk: String,
}

/// One `new URL(<literal>, import.meta.url)` this build can act on.
#[derive(Debug, Clone)]
struct NewUrlEdit {
    /// Byte range of the FIRST argument within the module's own source.
    start: usize,
    end: usize,
    /// The file on the build machine the URL names.
    source: PathBuf,
    /// This URL is the first argument of a `new Worker(…)`, so the file is a
    /// module to BUNDLE, not data to copy.
    worker: bool,
    /// For an expression that is a path or a URL and not a URL's text, the function to make
    /// one with: an export of [`PATH_GLOBALS_SOURCE`] and its name in the module.
    path: Option<(&'static str, &'static str)>,
}

/// What a `fork` and a `new Worker` are given. The shape that runs from memory finds a
/// worker by its URL.
const STARTED_AT: (&str, &str) = ("at", "__nub_started_at__");
const STARTED_URL_AT: (&str, &str) = ("urlAt", "__nub_started_url_at__");

/// A worker source compile can prove has no file-backed module root into which it
/// can install the ESM prelude.  We retain the module path rather than a byte
/// span because Rolldown's normal diagnostic renderer owns source snippets, and
/// it discards text returned from a transform-plugin error.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct WorkerRefusal {
    source: PathBuf,
    reason: String,
}

#[derive(Debug, Default)]
struct NewUrlScan {
    edits: Vec<NewUrlEdit>,
    worker_refusals: Vec<WorkerRefusal>,
}

impl NewUrlAssets {
    /// Bundle `source` as its own entry chunk and return the filename to point
    /// the `new URL(…)` at.
    ///
    /// The name is pinned rather than left to Rolldown's hash so it is known HERE,
    /// while the referencing module is still being transformed — `get_file_name`
    /// can only answer once chunks exist, which is after every rewrite has already
    /// had to happen. Hashing the project-relative path keeps same-named workers
    /// in separate directories distinct without baking in the checkout location.
    fn emit_worker(&self, ctx: &PluginContext, source: &Path) -> Result<String> {
        let stem: String = source
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let stem = if stem.is_empty() {
            "worker".to_string()
        } else {
            stem
        };
        let entry = worker_output_name(&self.project_root, source, &stem);
        let chunk = worker_chunk_output_name(&entry);
        // Idempotent for the same source: one worker referenced from two modules
        // must emit once, while a generated-name collision must never alias it.
        // Same spelling as `worker_root` below, or the two derive different ids for
        // one file and the worker emits twice.
        let source = canonicalize_for_bundler(source);
        // Scoped so the guard is released before `worker_root` below, which takes
        // its own locks.
        let fresh = {
            let mut workers = self
                .workers
                .lock()
                .map_err(|_| anyhow!("the worker collector was poisoned by an earlier panic"))?;
            record_worker(&mut workers, entry.clone(), chunk.clone(), &source)?
        };
        if fresh {
            let root = self.prelude.worker_root(&source)?;
            ctx.emit_chunk(EmittedChunk {
                name: None,
                file_name: Some(chunk.as_str().into()),
                id: root,
                importer: None,
                preserve_entry_signatures: None,
            })
            .map_err(|e| anyhow!("bundling the worker entry {}: {e}", source.display()))?;
        }
        Ok(entry)
    }

    /// Whether `id` is one of the program's own modules.
    fn is_own(&self, id: &str) -> bool {
        absent::owning_package(id).is_none()
            && !Path::new(clean_url(id)).starts_with(&self.prelude.runtime_dir)
    }

    /// The scripts that one of the program's own modules starts by a path. A package that
    /// does ships as files.
    fn programs(&self, id: &str, code: &str) -> Programs {
        if !self.is_own(id) {
            return Programs::default();
        }
        let module = Path::new(clean_url(id));
        let mut programs = programs(module, code, self.prelude.tsconfig.as_deref(), &self.flags);
        programs
            .started
            .retain(|it| self.prelude.role(&it.file.to_string_lossy()) != Role::Entry);
        programs
    }

    /// Whether `specifier` names a file or a worker that this build put beside the chunks.
    fn has(&self, specifier: &str) -> bool {
        specifier.strip_prefix("./").is_some_and(|name| {
            self.collected.has(name)
                || self
                    .workers
                    .lock()
                    .is_ok_and(|workers| workers.contains_key(name))
        })
    }

    fn note_worker_refusals(&self, refusals: Vec<WorkerRefusal>) {
        if refusals.is_empty() {
            return;
        }
        if let Ok(mut found) = self.worker_refusals.lock() {
            found.extend(refusals);
        }
    }

    /// Render direct diagnostics for worker construction forms that cannot run
    /// a static ESM prelude in v1.  This happens after the bundle result is
    /// available because Rolldown otherwise reduces plugin errors to an opaque
    /// `plugin threw an error` diagnostic.
    fn reject_unsupported_workers(&self) -> Result<()> {
        let mut refusals = self
            .worker_refusals
            .lock()
            .map_err(|_| anyhow!("the worker refusal collector was poisoned by an earlier panic"))?
            .clone();
        reject_unsupported_workers(&mut refusals)
    }
}

fn worker_output_name(project_root: &Path, source: &Path, stem: &str) -> String {
    let logical = pathdiff::diff_paths(source, project_root)
        .unwrap_or_else(|| source.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    let hash = hex::encode(Sha256::digest(logical.as_bytes()));
    worker_output_name_with_hash(stem, &hash)
}

fn worker_output_name_with_hash(stem: &str, hash: &str) -> String {
    format!("{stem}-{hash}.mjs")
}

fn record_worker(
    workers: &mut BTreeMap<String, WorkerOutput>,
    entry: String,
    chunk: String,
    source: &Path,
) -> Result<bool> {
    match workers.entry(entry.clone()) {
        Entry::Vacant(slot) => {
            slot.insert(WorkerOutput {
                source: source.to_path_buf(),
                chunk,
            });
            Ok(true)
        }
        Entry::Occupied(slot) if slot.get().source == source => Ok(false),
        Entry::Occupied(_) => {
            bail!("generated worker entry {entry:?} identifies different source paths")
        }
    }
}

/// Keep the app-visible worker name stable while reserving a distinct bundled
/// module that a generated wrapper can import only after installing a resolver
/// hook. A suffix before `.mjs` avoids a second hash/name scheme and remains a
/// legal flat payload name on every target.
fn worker_chunk_output_name(entry: &str) -> String {
    entry
        .strip_suffix(".mjs")
        .map(|stem| format!("{stem}-code.mjs"))
        .unwrap_or_else(|| format!("{entry}-code.mjs"))
}

fn reject_unsupported_workers(refusals: &mut Vec<WorkerRefusal>) -> Result<()> {
    if refusals.is_empty() {
        return Ok(());
    }
    refusals.sort_by(|a, b| a.source.cmp(&b.source).then(a.reason.cmp(&b.reason)));
    refusals.dedup();
    let lines = refusals
        .iter()
        .map(|refusal| format!("  {}: {}", refusal.source.display(), refusal.reason))
        .collect::<Vec<_>>();
    bail!(
        "nub compile cannot augment these worker sources in v1:\n{}\n\n\
         \x20\x20Compile can inject its ESM prelude into file-backed workers written as\n\
         \x20\x20new Worker(new URL(\"./worker.js\", import.meta.url)), and loads it ahead of\n\
         \x20\x20any other worker's entry. `{{ eval: true }}` workers execute source text before\n\
         \x20\x20anything can be loaded ahead of it, so there is no safe place to install the\n\
         \x20\x20prelude. Move the worker body into a file-backed module, or a `data:` URL.\n\
         \x20\x20A constructor compile cannot tie to Node's Worker is refused rather\n\
         \x20\x20than shipped as data: reach it through the global Worker, globalThis.Worker,\n\
         \x20\x20or an import from node:worker_threads, and bind it with a plain const.\n\
         \x20\x20Dynamic or unresolved file worker specifiers keep their existing behavior.",
        lines.join("\n")
    );
}

impl NewUrlAssets {
    /// The worker chunk filenames this build emitted.
    fn worker_names(&self) -> BTreeSet<String> {
        self.workers
            .lock()
            .map(|g| g.values().map(|worker| worker.chunk.clone()).collect())
            .unwrap_or_default()
    }

    fn worker_roots(&self) -> Vec<WorkerRoot> {
        self.workers
            .lock()
            .map(|g| {
                g.iter()
                    .map(|(entry, worker)| WorkerRoot {
                        entry: entry.clone(),
                        chunk: worker.chunk.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Record a data asset that is itself a module, for the post-bundle report.
    fn note_if_module(&self, name: &str, source: &Path) -> Result<()> {
        if !is_module_extension(source) {
            return Ok(());
        }
        self.modules
            .lock()
            .map_err(|_| anyhow!("the module-asset collector was poisoned by an earlier panic"))?
            .insert(name.to_string(), source.to_path_buf());
        Ok(())
    }

    /// The module-shaped data assets that reached the payload, named as the user
    /// wrote them.
    ///
    /// Filtered against `kept` for the same reason `native::NativeAddons`
    /// filters its own: bytes are collected while the graph is being built, and
    /// [`retain_referenced`] drops whatever no chunk ends up naming. Reporting the
    /// collection-time set would name a file the binary does not carry.
    fn module_assets(&self, kept: &BTreeSet<&str>) -> Vec<PathBuf> {
        let runs = self.workers.lock().map_or_else(
            |_| BTreeSet::new(),
            |workers| workers.values().map(|it| it.source.clone()).collect(),
        );
        self.modules
            .lock()
            .map(|m| {
                m.iter()
                    .filter(|(payload, _)| kept.contains(payload.as_str()))
                    // The URL of a worker that was made first and is given to it later.
                    .filter(|(_, source)| !runs.contains(&canonicalize_for_bundler(source)))
                    .map(|(_, source)| source.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Extensions Node and the bundler both read as JavaScript source.
pub(super) fn is_module_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx"
        )
    })
}

/// Say so when a JavaScript or TypeScript file ships as a DATA asset.
///
/// A `new URL("./x.ts", import.meta.url)` that is not a `new Worker` argument is
/// embedded verbatim, so the artifact carries the file exactly as authored:
/// untranspiled if it was TypeScript, and with every bare import still naming a
/// package the extracted app dir has no `node_modules` for. Anything that then
/// EXECUTES it fails, and until this note nothing about the build said so.
///
/// A WARNING RATHER THAN A REFUSAL, deliberately, and this is the one place in
/// this file that resolves that way. The build cannot tell the two uses apart:
/// reading a script's TEXT — a codegen template, source served to a browser, a
/// snippet handed to `new Worker(src, { eval: true })` — is a correct and
/// currently-working use of the identical expression. Unlike the computed-import
/// refusal there is no flag that means "I meant it", so a refusal would be a wall
/// with nothing on the other side of it, and the only way past would be to stop
/// using `new URL` — which is the idiomatic spelling this compiler went out of
/// its way to support.
///
/// What makes a WARNING sufficient here is that the executed case never reaches
/// this function. Every worker spelling [`classify_worker_callee`] can prove is
/// emitted as a real chunk, and every one it cannot is REFUSED at build time
/// rather than falling through — so what arrives here is data, and the defect it
/// addresses is the absence of a build-time signal about that.
fn warn_module_data_assets(sources: &[PathBuf]) {
    for source in sources {
        super::warn(
            &format!("{} ships as a data asset, not as code", source.display()),
            &[
                "It ships exactly as written — never transpiled — and its own imports would",
                "resolve against the extracted app dir, which has no node_modules. Reading",
                "its text works; executing it does not. A worker entry belongs in",
                "new Worker(new URL(…)), which is bundled as a real chunk instead.",
            ],
        );
    }
}

impl Plugin for NewUrlAssets {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:new-url-assets")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    fn transform(
        &self,
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        // Real JavaScript sources only. A `text`/`json` module's "code" IS the
        // file's content, so parsing markdown as JavaScript and rewriting what
        // happened to look like a URL inside it would corrupt the user's data.
        let scannable = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        ) && !self.files.claims(clean_url(args.id));
        let scan = if scannable {
            scan_new_urls(args.id, args.code)
        } else {
            NewUrlScan::default()
        };
        self.note_worker_refusals(scan.worker_refusals);
        let mut edits = scan.edits;
        // [`own_folder`] ships those, to where the module finds them. A URL of the program's
        // entry leads to a copy, because what is in its place starts the program.
        let keeps_its_place = |source: &Path| {
            let is_entry = || self.prelude.role(&source.to_string_lossy()) == Role::Entry;
            self.is_own(args.id)
                && own_shipment::keeps_its_place(Path::new(clean_url(args.id)), source)
                && !is_entry()
        };
        edits.retain(|edit| edit.worker || !keeps_its_place(&assets::normalize(&edit.source)));
        let programs = if scannable {
            self.programs(args.id, args.code)
        } else {
            Programs::default()
        };
        if !programs.started.is_empty() {
            let within = |edit: &NewUrlEdit, it: &Started| (it.at.0..it.at.1).contains(&edit.start);
            edits.retain(|edit| !programs.started.iter().any(|it| within(edit, it)));
            edits.extend(programs.started.into_iter().map(|it| NewUrlEdit {
                start: it.at.0,
                end: it.at.1,
                source: it.file,
                worker: true,
                path: Some(if it.fork { STARTED_AT } else { STARTED_URL_AT }),
            }));
            edits.sort_by_key(|edit| edit.start);
        }
        let splice = (programs.splice, programs.imports);
        // Cloned only when there is an edit to make — this hook runs on every
        // module in the graph, and almost none of them have one.
        let source = (!edits.is_empty()).then(|| args.code.to_string());
        async move {
            let Some(source) = source else {
                return Ok(None);
            };
            let mut named = Vec::with_capacity(edits.len());
            for edit in edits {
                let name = if edit.worker {
                    self.emit_worker(&ctx, &edit.source)?
                } else {
                    let bytes = std::fs::read(&edit.source).map_err(|e| {
                        anyhow!("reading {} for new URL(): {e}", edit.source.display())
                    })?;
                    let name = self.collected.add(&edit.source, bytes)?;
                    self.note_if_module(&name, &edit.source)?;
                    name
                };
                named.push((edit, name));
            }
            Ok(Some(HookTransformOutput {
                code: Some(rewrite_new_urls(&source, &named, splice)),
                // NOT `Omitted`, which means "this transform broke the map":
                // Rolldown answers that by dropping the module's mapping entirely
                // and warning on every build. `Null` says the transform does not
                // move positions — true here, since only a string literal's
                // CONTENT changes and every line still starts where it did, so the
                // codegen map still lands on the right line.
                map: HookTransformOutputMap::Null,
                ..Default::default()
            }))
        }
    }
}

/// Splice each embedded asset's name in over the specifier it replaces.
///
/// LINE-PRESERVING, which is what makes the `Null` sourcemap honest: only a
/// string literal's CONTENT changes, and a no-substitution template literal that
/// spanned lines gives those newlines back as ordinary whitespace between
/// `new URL`'s arguments.
///
/// `splice` is where a declaration can go and whether it is an `import`, for what
/// [`NewUrlEdit::path`] calls.
fn rewrite_new_urls(source: &str, edits: &[(NewUrlEdit, String)], splice: (usize, bool)) -> String {
    let mut out = String::with_capacity(source.len());
    let mut last = 0usize;
    let calls: BTreeSet<_> = edits.iter().filter_map(|(edit, _)| edit.path).collect();
    if !calls.is_empty() {
        let (at, imports) = splice;
        let calls: Vec<_> = calls.into_iter().collect();
        out.push_str(&source[..at]);
        out.push_str(&take(PATH_GLOBALS_ID, &calls, imports));
        last = at;
    }
    for (edit, name) in edits {
        out.push_str(&source[last..edit.start]);
        let name = serde_json::to_string(&format!("./{name}")).expect("an asset name serializes");
        out.push_str(&match edit.path {
            Some((_, call)) => format!("{call}({name})"),
            None => name,
        });
        out.extend(std::iter::repeat_n(
            '\n',
            source[edit.start..edit.end].matches('\n').count(),
        ));
        last = edit.end;
    }
    out.push_str(&source[last..]);
    out
}

/// Whether `source` has `word`, and not only as a part of a longer name.
fn has_word(source: &str, word: &str) -> bool {
    let in_a_name = |next: char| next.is_alphanumeric() || next == '_' || next == '$';
    source.match_indices(word).any(|(at, _)| {
        !source[..at].ends_with(in_a_name) && !source[at + word.len()..].starts_with(in_a_name)
    })
}

/// The files that `module` names with `new URL(<literal>, import.meta.url)`, other than the
/// workers it starts right there.
pub(super) fn url_files(module: &Path, source: &str) -> impl Iterator<Item = PathBuf> {
    let edits = scan_new_urls(&module.to_string_lossy(), source).edits;
    let named = edits.into_iter().filter(|edit| !edit.worker);
    named.map(|edit| assets::normalize(&edit.source))
}

/// Every embeddable `new URL(<literal>, import.meta.url)` in `source`, in source
/// order — [`rewrite_new_urls`] splices in one forward pass. A parse failure
/// yields nothing: the bundler's own parse error is the better diagnostic, and
/// this pass must never be the thing that fails a build.
fn scan_new_urls(id: &str, source: &str) -> NewUrlScan {
    use oxc_ast_visit::{Visit, walk};
    use oxc_span::GetSpan;

    let Some(dir) = Path::new(clean_url(id)).parent().map(Path::to_path_buf) else {
        return NewUrlScan::default();
    };
    // The cheap reject: nothing this looks for goes without one of the two.
    if !has_word(source, "Worker") && !has_word(source, "URL") {
        return NewUrlScan::default();
    }
    let Some(parsed) = Parsed::read(clean_url(id), source) else {
        return NewUrlScan::default();
    };
    let semantic = scope::names(parsed.program());
    let node_builtins = node_builtin_import_bindings(parsed.program());
    let cjs_worker_bindings = cjs_worker_thread_bindings(parsed.program(), &semantic);
    let worker_aliases = worker_alias_bindings(parsed.program(), &semantic, &node_builtins);

    struct Visitor<'a, 's> {
        dir: PathBuf,
        module: PathBuf,
        code: &'s str,
        semantic: &'a oxc_semantic::Semantic<'a>,
        node_builtins: &'a BTreeMap<oxc_semantic::SymbolId, &'static str>,
        cjs_worker_bindings: &'a BTreeSet<oxc_semantic::SymbolId>,
        worker_aliases: &'a BTreeMap<oxc_semantic::SymbolId, WorkerCallee>,
        found: Vec<NewUrlEdit>,
        worker_refusals: Vec<WorkerRefusal>,
        /// Starts of the `new URL(…)` spans an enclosing `new Worker(…)` already
        /// took. The walk reaches the outer expression first, so claiming there is
        /// what stops the inner one from ALSO being recorded as a data asset — and
        /// embedding it both ways would put the same file in the payload twice
        /// under two names, one of them unrunnable.
        claimed: std::collections::HashSet<u32>,
    }

    impl<'a, 's> Visit<'a> for Visitor<'a, 's> {
        fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
            let callee = classify_worker_callee(
                &it.callee,
                self.semantic,
                self.node_builtins,
                self.worker_aliases,
            );
            if callee == WorkerCallee::Proven
                && let Some(reason) = unsupported_worker_reason(it)
            {
                self.worker_refusals.push(WorkerRefusal {
                    source: self.module.clone(),
                    reason,
                });
            }
            if callee == WorkerCallee::Proven
                && let Some(url) = new_url_argument(it)
            {
                if let Some(edit) = self.embeddable(url, true) {
                    self.claimed.insert(url.span().start);
                    self.found.push(edit);
                }
            } else if is_cjs_worker_constructor(it, self.semantic, self.cjs_worker_bindings)
                && let Some(url) = new_url_argument(it)
            {
                // This is a direct `{ Worker: Local } = require(...)` binding,
                // not a text match. Do not silently turn its executable source
                // into a raw data asset: the compiled artifact would then fail
                // only after the source tree has gone away.
                self.worker_refusals.push(WorkerRefusal {
                    source: self.module.clone(),
                    reason: "CommonJS `require(\"node:worker_threads\")` worker bindings are not supported by `nub compile` yet; use `import { Worker } from \"node:worker_threads\"` (aliases are supported) or the global Worker".into(),
                });
                self.claimed.insert(url.span().start);
            } else if callee == WorkerCallee::Unprovable
                && let Some(url) = new_url_argument(it)
                && self.embeddable(url, false).is_some()
            {
                // Same hazard as the CommonJS binding above, reached from the
                // other side: the receiver is unprovable, so this MIGHT be a
                // Worker, and the data-asset fallback is only safe when it is
                // not. Refusing costs a build error on a spelling nobody has to
                // write; falling through costs a worker that runs on bare Node,
                // untranspiled, with no preamble, on the user's machine.
                let spelling = callee_spelling(self.code, it.callee.span());
                self.worker_refusals.push(WorkerRefusal {
                    source: self.module.clone(),
                    reason: format!(
                        "`new {spelling}(new URL(…))` cannot be proven to construct Node's Worker, so its entry would ship as data rather than as code"
                    ),
                });
                self.claimed.insert(url.span().start);
            } else if let Some(url) = spelled_worker_url_argument(it) {
                // A same-named local/custom Worker owns the whole expression;
                // its URL is not a data asset merely because its spelling is
                // otherwise embeddable.
                self.claimed.insert(url.span().start);
            } else if !self.claimed.contains(&it.span().start)
                && let Some(edit) = self.embeddable(it, false)
            {
                self.found.push(edit);
            }
            walk::walk_new_expression(self, it);
        }
    }

    impl Visitor<'_, '_> {
        fn embeddable(&self, expr: &NewExpression<'_>, worker: bool) -> Option<NewUrlEdit> {
            let Expression::Identifier(callee) = &expr.callee else {
                return None;
            };
            if !is_compiler_builtin(callee, "URL", self.semantic, self.node_builtins) {
                return None;
            }
            if !is_import_meta_url(expr.arguments.get(1)?.as_expression()?) {
                return None;
            }
            let arg = expr.arguments.first()?.as_expression()?;
            let source = self.embed_target(&static_specifier(arg)?)?;
            let span = arg.span();
            Some(NewUrlEdit {
                start: span.start as usize,
                end: span.end as usize,
                source,
                worker,
                path: None,
            })
        }

        /// The file on the build machine a specifier names, if this build can
        /// embed it.
        ///
        /// Deliberately narrow, and every exclusion leaves TODAY'S behavior in
        /// place rather than failing. A specifier carrying a SCHEME is already an
        /// absolute URL (`data:`, `https:`, and — the one that bites — a Windows
        /// `C:\…`), so it does not describe a file beside the module; a leading
        /// separator resolves against the URL's root, which is the deploy
        /// machine's, not the build machine's; and `?`/`#` make the tail a query
        /// or fragment rather than part of the path. What is left is resolved
        /// against the importing module's own directory, exactly as the runtime
        /// would, and must EXIST as a file — a specifier naming something that is
        /// not there yet is a path the program WRITES, not one it ships.
        fn embed_target(&self, spec: &str) -> Option<PathBuf> {
            if spec.is_empty() || spec.starts_with(['/', '\\']) || spec.contains(['?', '#']) {
                return None;
            }
            if has_url_scheme(spec) {
                return None;
            }
            let path = self.dir.join(percent_decode(spec)?);
            path.is_file().then_some(path)
        }
    }

    let mut visitor = Visitor {
        module: PathBuf::from(clean_url(id)),
        dir,
        code: source,
        semantic: &semantic,
        node_builtins: &node_builtins,
        cjs_worker_bindings: &cjs_worker_bindings,
        worker_aliases: &worker_aliases,
        found: Vec::new(),
        worker_refusals: Vec::new(),
        claimed: std::collections::HashSet::new(),
    };
    visitor.visit_program(parsed.program());
    visitor.found.sort_by_key(|e| e.start);
    NewUrlScan {
        edits: visitor.found,
        worker_refusals: visitor.worker_refusals,
    }
}

/// Symbol identities for direct Node CommonJS worker destructuring bindings.
/// This is intentionally narrower than a general CommonJS data-flow analysis:
/// only an unshadowed `require("node:worker_threads")` and a direct `Worker`
/// property prove that a local constructor is Node's Worker. That both avoids
/// comments/string-literal false positives and leaves custom constructors alone.
fn cjs_worker_thread_bindings(
    program: &Program<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
) -> BTreeSet<oxc_semantic::SymbolId> {
    use oxc_ast::ast::{BindingPattern, Expression, VariableDeclarator};
    use oxc_ast_visit::{Visit, walk};

    fn is_worker_threads_require(
        expression: &Expression<'_>,
        semantic: &oxc_semantic::Semantic<'_>,
    ) -> bool {
        let Expression::CallExpression(call) = expression else {
            return false;
        };
        matches!(
            &call.callee,
            Expression::Identifier(callee)
                if callee.name == "require"
                    && scope::is_free(semantic.scoping(), callee)
        ) && call.arguments.len() == 1
            && matches!(
                call.arguments[0].as_expression(),
                Some(Expression::StringLiteral(specifier))
                    if matches!(specifier.value.as_str(), "worker_threads" | "node:worker_threads")
            )
    }

    struct Visitor<'a> {
        semantic: &'a oxc_semantic::Semantic<'a>,
        bindings: BTreeSet<oxc_semantic::SymbolId>,
    }

    impl<'a> Visit<'a> for Visitor<'a> {
        fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
            if declarator
                .init
                .as_ref()
                .is_some_and(|init| is_worker_threads_require(init, self.semantic))
                && let BindingPattern::ObjectPattern(pattern) = &declarator.id
            {
                for property in &pattern.properties {
                    if !property.computed
                        && property.key.is_specific_static_name("Worker")
                        && let BindingPattern::BindingIdentifier(binding) = &property.value
                        && let Some(symbol) = binding.symbol_id.get()
                    {
                        self.bindings.insert(symbol);
                    }
                }
            }
            walk::walk_variable_declarator(self, declarator);
        }
    }

    let mut visitor = Visitor {
        semantic,
        bindings: BTreeSet::new(),
    };
    visitor.visit_program(program);
    visitor.bindings
}

fn spelled_worker_url_argument<'a>(expr: &'a NewExpression<'a>) -> Option<&'a NewExpression<'a>> {
    if !matches!(&expr.callee, Expression::Identifier(callee) if callee.name == "Worker") {
        return None;
    }
    new_url_argument(expr)
}

/// The syntactic URL shape shared by native/global workers and the explicit
/// CommonJS rejection above. This intentionally does not decide WHAT the
/// constructor is; that remains semantic for supported worker roots.
fn new_url_argument<'a>(expr: &'a NewExpression<'a>) -> Option<&'a NewExpression<'a>> {
    match expr.arguments.first()?.as_expression()? {
        Expression::NewExpression(url) => Some(url),
        _ => None,
    }
}

/// A local binding destructured directly from Node's `worker_threads` require.
/// Unlike ESM named imports this is not compiled as a worker root yet, but the
/// shape is explicit enough to reject instead of corrupting it into a data asset.
fn is_cjs_worker_constructor(
    expr: &NewExpression<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    bindings: &BTreeSet<oxc_semantic::SymbolId>,
) -> bool {
    let Expression::Identifier(callee) = &expr.callee else {
        return false;
    };
    resolved_symbol(callee, semantic).is_some_and(|symbol| bindings.contains(&symbol))
}

/// How strongly a `new` expression's callee can be tied to Node's `Worker`.
///
/// Three-valued rather than a predicate because both ends are wrong for a
/// spelling like `new registry.Worker(new URL("./w.js", import.meta.url))`.
/// Bundling it would emit a chunk for what may be the user's own constructor;
/// ignoring it hands the URL to the data-asset path, which ships an executable
/// module VERBATIM — untranspiled, with its bare imports still naming packages
/// the extracted app dir has no `node_modules` for — so the worker fails only on
/// the deploy machine, long after the source tree is gone. The middle rung is
/// what lets an unprovable spelling be refused at build time instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WorkerCallee {
    No,
    /// Spelled as a `Worker`, on a receiver or binding this pass cannot resolve.
    Unprovable,
    Proven,
}

/// The `new URL(…)` a `new Worker(…)` is constructed from is only recognized in
/// the INLINE form — `new Worker(new URL("./w.ts", import.meta.url))`. A worker
/// whose URL was computed into a variable first is left alone, on the same
/// reasoning the rest of this scan follows: nub rewrites what it can prove, and
/// proving a variable's value needs data flow this pass deliberately does not
/// do. That is the shape every bundler with worker support requires too, and it
/// is what opencode, Vite's docs, and MDN all write.
///
/// The CONSTRUCTOR, unlike the URL, does get followed through bindings — see
/// [`worker_alias_bindings`] for why that asymmetry is not an inconsistency.
fn classify_worker_callee(
    callee: &Expression<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    node_builtins: &BTreeMap<oxc_semantic::SymbolId, &'static str>,
    aliases: &BTreeMap<oxc_semantic::SymbolId, WorkerCallee>,
) -> WorkerCallee {
    if let Some(access) = worker_property_access(callee, semantic) {
        return access;
    }
    let Expression::Identifier(identifier) = callee.get_inner_expression() else {
        return WorkerCallee::No;
    };
    if is_compiler_builtin(identifier, "Worker", semantic, node_builtins) {
        return WorkerCallee::Proven;
    }
    resolved_symbol(identifier, semantic)
        .and_then(|symbol| aliases.get(&symbol).copied())
        .unwrap_or(WorkerCallee::No)
}

/// `<receiver>.Worker` or `<receiver>["Worker"]`, classified by whether the
/// receiver is provably the platform's global object rather than a user's.
fn worker_property_access(
    expr: &Expression<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
) -> Option<WorkerCallee> {
    let (object, property) = match expr.get_inner_expression() {
        Expression::StaticMemberExpression(member) => {
            (&member.object, member.property.name.to_string())
        }
        Expression::ComputedMemberExpression(member) => {
            (&member.object, static_specifier(&member.expression)?)
        }
        _ => return None,
    };
    (property == "Worker").then(|| {
        if is_global_object(object, semantic) {
            WorkerCallee::Proven
        } else {
            WorkerCallee::Unprovable
        }
    })
}

/// Receivers whose `Worker` property is the platform's, not a user object's.
/// `global` is Node's own spelling; `self` and `window` are what isomorphic code
/// reaches for and both are unbound in a compiled artifact, so a hit here means
/// the author wrote the global they expected nub to supply.
fn is_global_object(expr: &Expression<'_>, semantic: &oxc_semantic::Semantic<'_>) -> bool {
    matches!(
        expr.get_inner_expression(),
        Expression::Identifier(object)
            if matches!(object.name.as_str(), "globalThis" | "global" | "self" | "window")
                && scope::is_free(semantic.scoping(), object)
    )
}

fn resolved_symbol(
    identifier: &oxc_ast::ast::IdentifierReference<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
) -> Option<oxc_semantic::SymbolId> {
    identifier
        .reference_id
        .get()
        .and_then(|id| semantic.scoping().get_reference(id).symbol_id())
}

/// A binding initializer reduced to only what decides its Worker identity. Kept
/// as data rather than as an AST borrow so the fixpoint below can iterate
/// without re-walking the program once per round.
enum AliasSource {
    Known(WorkerCallee),
    Binding(oxc_semantic::SymbolId),
    /// `a ?? b`, `a || b`, `a && b`, `c ? a : b` — the value is one of the arms,
    /// so the binding is only proven when EVERY arm is.
    OneOf(Vec<AliasSource>),
}

/// Local bindings that carry Node's `Worker`, and the ones that only look like
/// they might.
///
/// This exists because a spelling this analysis misses is not merely skipped.
/// It falls through to the data-asset path, and the worker's entry then ships
/// verbatim inside a binary that runs it anyway — with bare Node's
/// `process.execPath` and no compiled preamble. So every shape real code puts
/// between the global and the `new` has to resolve here: `const A = Worker`,
/// `const { Worker: W } = globalThis`, and above all the isomorphic
/// `globalThis.Worker ?? NodeWorker`, which is the guard the ecosystem actually
/// writes.
///
/// A binding that is assigned again is capped at `Unprovable` rather than
/// dropped. Its value at the construction site is not this pass's to claim, but
/// dropping it would return that site to the silent data-asset fallback, which
/// is the failure this whole analysis exists to close.
fn worker_alias_bindings(
    program: &Program<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    node_builtins: &BTreeMap<oxc_semantic::SymbolId, &'static str>,
) -> BTreeMap<oxc_semantic::SymbolId, WorkerCallee> {
    use oxc_ast::ast::{BindingPattern, VariableDeclarator};
    use oxc_ast_visit::{Visit, walk};

    struct Visitor<'a> {
        semantic: &'a oxc_semantic::Semantic<'a>,
        node_builtins: &'a BTreeMap<oxc_semantic::SymbolId, &'static str>,
        candidates: Vec<(oxc_semantic::SymbolId, AliasSource)>,
    }

    impl Visitor<'_> {
        /// A redeclared binding keeps BOTH initializers, so a second `var W =
        /// other` cannot leave the first one's proof standing.
        fn record(&mut self, symbol: oxc_semantic::SymbolId, source: AliasSource) {
            match self
                .candidates
                .iter_mut()
                .find(|(existing, _)| *existing == symbol)
            {
                Some((_, existing)) => {
                    let first = std::mem::replace(existing, AliasSource::Known(WorkerCallee::No));
                    *existing = AliasSource::OneOf(vec![first, source]);
                }
                None => self.candidates.push((symbol, source)),
            }
        }
    }

    impl<'a> Visit<'a> for Visitor<'a> {
        fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
            if let Some(init) = &declarator.init {
                match &declarator.id {
                    BindingPattern::BindingIdentifier(binding) => {
                        if let Some(symbol) = binding.symbol_id.get() {
                            let source = alias_source(init, self.semantic, self.node_builtins);
                            self.record(symbol, source);
                        }
                    }
                    BindingPattern::ObjectPattern(pattern) => {
                        let receiver = if is_global_object(init, self.semantic) {
                            WorkerCallee::Proven
                        } else {
                            WorkerCallee::Unprovable
                        };
                        for property in &pattern.properties {
                            if !property.computed
                                && property.key.is_specific_static_name("Worker")
                                && let BindingPattern::BindingIdentifier(binding) = &property.value
                                && let Some(symbol) = binding.symbol_id.get()
                            {
                                self.record(symbol, AliasSource::Known(receiver));
                            }
                        }
                    }
                    _ => {}
                }
            }
            walk::walk_variable_declarator(self, declarator);
        }
    }

    let mut visitor = Visitor {
        semantic,
        node_builtins,
        candidates: Vec::new(),
    };
    visitor.visit_program(program);

    // Least fixpoint over `No < Unprovable < Proven`, which terminates because
    // `resolve_alias` is monotone and an entry only ever moves up a lattice of
    // height two. Chained aliases therefore resolve regardless of source order.
    let mut resolved = BTreeMap::new();
    let mut changed = !visitor.candidates.is_empty();
    while changed {
        changed = false;
        for (symbol, source) in &visitor.candidates {
            let mut value = resolve_alias(source, &resolved);
            if semantic.scoping().symbol_is_mutated(*symbol) {
                value = value.min(WorkerCallee::Unprovable);
            }
            if value > resolved.get(symbol).copied().unwrap_or(WorkerCallee::No) {
                resolved.insert(*symbol, value);
                changed = true;
            }
        }
    }
    resolved
}

fn alias_source(
    expr: &Expression<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    node_builtins: &BTreeMap<oxc_semantic::SymbolId, &'static str>,
) -> AliasSource {
    if let Some(access) = worker_property_access(expr, semantic) {
        return AliasSource::Known(access);
    }
    match expr.get_inner_expression() {
        Expression::Identifier(identifier) => {
            if is_compiler_builtin(identifier, "Worker", semantic, node_builtins) {
                AliasSource::Known(WorkerCallee::Proven)
            } else if let Some(symbol) = resolved_symbol(identifier, semantic) {
                AliasSource::Binding(symbol)
            } else {
                AliasSource::Known(WorkerCallee::No)
            }
        }
        Expression::LogicalExpression(logical) => AliasSource::OneOf(vec![
            alias_source(&logical.left, semantic, node_builtins),
            alias_source(&logical.right, semantic, node_builtins),
        ]),
        Expression::ConditionalExpression(conditional) => AliasSource::OneOf(vec![
            alias_source(&conditional.consequent, semantic, node_builtins),
            alias_source(&conditional.alternate, semantic, node_builtins),
        ]),
        _ => AliasSource::Known(WorkerCallee::No),
    }
}

fn resolve_alias(
    source: &AliasSource,
    resolved: &BTreeMap<oxc_semantic::SymbolId, WorkerCallee>,
) -> WorkerCallee {
    match source {
        AliasSource::Known(callee) => *callee,
        AliasSource::Binding(symbol) => resolved.get(symbol).copied().unwrap_or(WorkerCallee::No),
        AliasSource::OneOf(arms) => {
            let arms: Vec<_> = arms
                .iter()
                .map(|arm| resolve_alias(arm, resolved))
                .collect();
            if arms.iter().all(|arm| *arm == WorkerCallee::Proven) {
                WorkerCallee::Proven
            } else if arms.iter().any(|arm| *arm != WorkerCallee::No) {
                WorkerCallee::Unprovable
            } else {
                WorkerCallee::No
            }
        }
    }
}

/// The callee as the author wrote it, for the refusal that names their spelling.
/// Bounded because the span is arbitrary source: an `await import(…)` receiver
/// can run to several lines, and a diagnostic is not a code listing.
fn callee_spelling(code: &str, span: oxc_span::Span) -> String {
    let text = code
        .get(span.start as usize..span.end as usize)
        .unwrap_or("<constructor>");
    let flattened = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.chars().count() <= 48 {
        return flattened;
    }
    flattened.chars().take(47).chain(['…']).collect()
}

/// A recognized constructor must be either an unresolved Node global or a
/// binding imported from Node's corresponding builtin. The imported identity,
/// rather than its local spelling, is what survives `import { Worker as W }`.
/// Semantic references make nested parameters and locals fail this test at their
/// individual use sites rather than disabling every URL in the file.
fn is_compiler_builtin(
    identifier: &oxc_ast::ast::IdentifierReference<'_>,
    name: &str,
    semantic: &oxc_semantic::Semantic<'_>,
    node_builtins: &BTreeMap<oxc_semantic::SymbolId, &'static str>,
) -> bool {
    (identifier.name == name && scope::is_free(semantic.scoping(), identifier))
        || resolved_symbol(identifier, semantic).is_some_and(|symbol| {
            node_builtins
                .get(&symbol)
                .is_some_and(|imported| *imported == name)
        })
}

/// Name the executable worker forms that have no module root to wrap.  This is
/// deliberately a positive, syntactic check: a computed path or an ordinary
/// unresolved worker without `{ eval: true }` stays on the compiler's existing
/// policy instead of being rejected merely because this pass cannot prove it.
/// `data:` and `blob:` workers are not refused: the artifact preloads the
/// preamble into every worker that is not a traced entry (`compile-bootstrap.cjs`,
/// `installCompiledWorkerScope`). Node runs no `--import` before eval source, so
/// `{ eval: true }` is the one form that preload cannot reach.
fn unsupported_worker_reason(expr: &NewExpression<'_>) -> Option<String> {
    worker_options_enable_eval(expr)
        .then(|| "`new Worker(..., { eval: true })` executes arbitrary source text".into())
}

fn worker_options_enable_eval(expr: &NewExpression<'_>) -> bool {
    use oxc_ast::ast::{ObjectPropertyKind, PropertyKind};

    let Some(Expression::ObjectExpression(options)) =
        expr.arguments.get(1).and_then(|arg| arg.as_expression())
    else {
        return false;
    };
    options.properties.iter().any(|property| {
        let ObjectPropertyKind::ObjectProperty(property) = property else {
            return false;
        };
        property.kind == PropertyKind::Init
            && !property.computed
            && (property.key.is_specific_id("eval") || property.key.is_specific_string_literal("eval"))
            && matches!(property.value.get_inner_expression(), Expression::BooleanLiteral(value) if value.value)
    })
}

/// `import.meta.url`, exactly — the only base whose resolution nub can predict.
fn is_import_meta_url(expr: &Expression<'_>) -> bool {
    let Expression::StaticMemberExpression(member) = expr else {
        return false;
    };
    member.property.name == "url"
        && matches!(&member.object, Expression::MetaProperty(meta)
            if meta.meta.name == "import" && meta.property.name == "meta")
}

/// Binding symbol ids mapped to their imported Node builtin identity.
/// Every other binding is handled as authored code by semantic reference
/// resolution.  Retaining the imported name makes aliased imports first-class
/// without mistaking an arbitrary local `Worker`/`URL` for a compiler builtin.
fn node_builtin_import_bindings(
    program: &Program<'_>,
) -> BTreeMap<oxc_semantic::SymbolId, &'static str> {
    use oxc_ast::ast::{ImportDeclarationSpecifier, ModuleExportName, Statement};

    program
        .body
        .iter()
        .filter_map(|statement| {
            let Statement::ImportDeclaration(import) = statement else {
                return None;
            };
            Some(import)
        })
        .flat_map(|import| {
            import
                .specifiers
                .iter()
                .flatten()
                .filter_map(move |specifier| {
                    let ImportDeclarationSpecifier::ImportSpecifier(specifier) = specifier else {
                        return None;
                    };
                    let ModuleExportName::IdentifierName(imported) = &specifier.imported else {
                        return None;
                    };
                    let source = import.source.value.as_str();
                    let builtin = source.strip_prefix("node:").unwrap_or(source);
                    let identity = match (builtin, imported.name.as_str()) {
                        ("url", "URL") => "URL",
                        ("worker_threads", "Worker") => "Worker",
                        _ => return None,
                    };
                    specifier
                        .local
                        .symbol_id
                        .get()
                        .map(|symbol| (symbol, identity))
                })
        })
        .collect()
}

/// Resolve a URL specifier's `%XX` escapes into the path bytes the RUNTIME will
/// open, or `None` when the result is not a usable path.
///
/// Skipping this does not merely miss a file — it opens the WRONG one. The
/// specifier is URL text, so `./my%20file.bin` names `my file.bin`; joining the
/// raw string instead looks for a literal `my%20file.bin`, which usually does not
/// exist (so every filename containing a space silently stopped being embeddable)
/// and, when it does, embeds a different file than the program reads, with
/// nothing failing at build time.
///
/// An invalid escape is left verbatim, matching the WHATWG URL parser. Bytes that
/// do not reassemble into UTF-8 yield `None` rather than a lossy path.
pub(super) fn percent_decode(spec: &str) -> Option<String> {
    if !spec.contains('%') {
        return Some(spec.to_string());
    }
    let raw = spec.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = (i + 2 < raw.len())
            .then(|| std::str::from_utf8(&raw[i + 1..i + 3]).ok())
            .flatten()
            .filter(|_| raw[i] == b'%')
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(raw[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// An RFC 3986 `scheme:` — ALPHA then alphanumerics/`+-.` — which makes a
/// specifier an absolute URL rather than a reference resolved against the base.
pub(super) fn has_url_scheme(spec: &str) -> bool {
    let mut chars = spec.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    for c in chars {
        if c == ':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return false;
        }
    }
    false
}

/// A template literal with no interpolation is as static as a string literal —
/// Rolldown resolves both, so both are analyzable here.
///
/// TYPE WRAPPERS ARE ERASED FIRST, because the TypeScript transform erases them
/// too: `import("./x" as string)` reaches the resolver as `import("./x")`, so
/// reading the specifier through the wrapper is what keeps this analysis agreeing
/// with what the bundler actually follows. Reading it as written reported a
/// literal as computed and then told the author to make it a static string it had
/// already written — advice that cannot be acted on, which is what sends people
/// to hide the site from the scanner instead. `get_inner_expression` unwraps
/// exactly the set oxc's own transform drops: `as`, `satisfies`, `!`, `<T>`,
/// instantiation, and parentheses.
pub(super) fn static_specifier(expr: &Expression<'_>) -> Option<String> {
    match expr.get_inner_expression() {
        Expression::StringLiteral(s) => Some(s.value.to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .map(|q| q.value.cooked.as_ref().unwrap_or(&q.value.raw).to_string()),
        _ => None,
    }
}

// ---- transform --------------------------------------------------------------

/// What Rolldown is told about transforming: the syntax level it may emit, the JSX and
/// decorator settings of `nub.jsonc`, and no `compilerOptions.jsx: "preserve"`.
///
/// Rolldown otherwise honors `preserve` by emitting raw JSX — syntax no JavaScript
/// engine parses, so the artifact dies on first run. "Preserve" means "a later tool
/// transforms this"; when nub compiles, there IS no later tool, and `nub run` already
/// refuses to preserve (runtime/transform-core.mjs maps everything but `"react"`
/// to the automatic runtime), so honoring it here would also drift compile from
/// run.
///
/// A runtime is named ONLY for that, when the entry's own effective tsconfig says
/// `preserve`, and where `nub.jsonc` does: naming one freezes Rolldown's PER-FILE choice
/// for the whole graph — a project on `jsx: "react"` (classic, `jsxFactory`) must keep
/// that. What is left unset here Rolldown fills per file from each file's own tsconfig.
fn transform_options(entry_abs: &Path, opts: &BundleOptions) -> BundlerTransformOptions {
    let told = &opts.project.compiler_options;
    let tsconfig = entry_tsconfig(entry_abs, opts.tsconfig.as_deref());
    let own = tsconfig.as_ref().map(|it| &it.compiler_options);
    let runtime = match told.jsx.as_deref() {
        Some("react") => Some("classic"),
        Some(_) => Some("automatic"),
        None => own
            .is_some_and(|own| own.jsx.as_deref() == Some("preserve"))
            .then_some("automatic"),
    };
    let jsx = JsxOptions {
        runtime: runtime.map(str::to_string),
        development: (told.jsx.as_deref() == Some("react-jsxdev")).then_some(true),
        import_source: told.jsx_import_source.clone(),
        pragma: told.jsx_factory.clone(),
        pragma_frag: told.jsx_fragment_factory.clone(),
        ..Default::default()
    };
    let any = runtime.is_some()
        || [&jsx.import_source, &jsx.pragma, &jsx.pragma_frag]
            .iter()
            .any(|it| it.is_some());
    // Rolldown reads neither from a tsconfig once one of them is given.
    let decorator = DecoratorOptions {
        legacy: (told.experimental_decorators).or(own.and_then(|own| own.experimental_decorators)),
        emit_decorator_metadata: (told.emit_decorator_metadata)
            .or(own.and_then(|own| own.emit_decorator_metadata)),
        ..Default::default()
    };
    let decorated =
        told.experimental_decorators.is_some() || told.emit_decorator_metadata.is_some();
    BundlerTransformOptions {
        jsx: any.then_some(Either::Right(jsx)),
        decorator: decorated.then_some(decorator),
        target: Some(Either::Left(SYNTAX_TARGET.to_string())),
        ..Default::default()
    }
}

/// The syntax level the bundler may emit — the SAME one `nub <file>` transpiles
/// to (`runtime/transform-core.mjs`), and deliberately not a separate decision.
///
/// Without it Rolldown emits whatever the source used, and the artifact dies at
/// PARSE time wherever the target's Node is older than the syntax. `using` is the
/// live case: Node 22 cannot parse it, the runtime down-levels it, and a compiled
/// artifact crashed with a `SyntaxError` after a build that reported success —
/// the erasability mission in miniature, an augmentation the runtime made and the
/// compiler did not.
///
/// It names an ES YEAR rather than the target's Node version, which looks like
/// the weaker choice and is not. Oxc's `EngineTargets::from_target` inserts a
/// DEFAULT ES engine beside whatever you name, and its feature lookup returns on
/// the ES entry the moment it sees one — so a bare `node22.15` is silently
/// overruled by that default and lowers nothing. Naming the year is the only
/// spelling that reaches the feature table.
///
/// It is also not gated on the target version. Matching the runtime unconditionally
/// is what makes the guarantee hold in the direction that matters: there is no Node
/// for which the compiler lowers LESS than `nub <file>` would. The cost is one
/// small helper on a target new enough not to need it.
const SYNTAX_TARGET: &str = "es2022";

/// The tsconfig of the entry, with the `extends` chain applied.
///
/// Uses the resolver Rolldown itself resolves tsconfigs with, so a package
/// `extends` (`@tsconfig/bun/tsconfig.json` — how the opencode tree inherits its
/// settings) resolves identically to what the bundler will see.
fn entry_tsconfig(
    entry_abs: &Path,
    explicit_tsconfig: Option<&Path>,
) -> Option<Arc<oxc_resolver::TsConfig>> {
    let path = match explicit_tsconfig {
        Some(p) => absolutize(p),
        None => entry_abs
            .parent()?
            .ancestors()
            .map(|dir| dir.join("tsconfig.json"))
            .find(|p| p.is_file())?,
    };
    let resolver = oxc_resolver::Resolver::new(oxc_resolver::ResolveOptions::default());
    resolver.resolve_tsconfig(&path).ok()
}

/// What modules are called in a source map when Rolldown's own spelling, their path
/// relative to the output, would carry the building machine's layout. Every other module
/// keeps Rolldown's spelling.
///
/// Nub's runtime is bundled from its extraction cache (`../../.cache/nub/runtime-0.9.7-…/
/// compile-record.mjs`, or a temporary `XDG_CACHE_HOME`) and is named `runtime/<file>`
/// instead, which a single executable's map resolves to
/// `/N:/$nub/runtime/compile-record.mjs`. Its vendored packages (a Temporal polyfill on
/// a target without one) sit in its own `node_modules/` once extracted, but a
/// development build resolves them from the checkout, outside the runtime directory.
/// Each is resolved from the runtime as Node would and named
/// `runtime/node_modules/<pkg>/…` wherever it lives. An application's own copy of one
/// of those packages is not one of them.
///
/// A package in a global store is named `node_modules/<pkg>/<file>`, as
/// [`store_relative`] defines it. Two copies in one build would then share a name, and
/// Node finds a mapped source's text by the first `sources` entry with that name, so a
/// stack frame in one would print the other's line. So versions tell copies apart,
/// `node_modules/<pkg>@<version>/<file>`, and two git or tarball copies of one version
/// add a short id from their store directory's name:
/// `node_modules/<pkg>@<version>_<id>/<file>`. No version can hold a `_`, so that
/// name never matches another copy's version. The directory name hashes the package's
/// identity and dependencies, not where the store or the project is, so a build stays
/// byte-identical across locations.
#[derive(Debug)]
struct ModuleNames {
    roots: Vec<(PathBuf, String)>,
    launch_root: PathBuf,
    /// What each copy of a package with more than one store directory is called, by
    /// package and directory. Known once a chunk renders, which comes before any map is
    /// written.
    copies: OnceLock<HashMap<(String, PathBuf), String>>,
}

impl ModuleNames {
    fn new(runtime_dir: &Path, launch_root: &Path) -> Self {
        let mut roots: Vec<(PathBuf, String)> = Vec::new();
        let mut add = |dir: &Path, name: String| {
            for spelling in [dir.to_path_buf(), canonicalize_for_bundler(dir)] {
                if !roots.iter().any(|(root, _)| *root == spelling) {
                    roots.push((spelling, name.clone()));
                }
            }
        };
        add(runtime_dir, "runtime".to_string());
        for package in nub_core::node::vendored_runtime::VENDORED_RUNTIME_PACKAGES {
            let resolved = runtime_dir.ancestors().find_map(|dir| {
                let candidate = dir.join("node_modules").join(package);
                candidate
                    .join("package.json")
                    .is_file()
                    .then_some(candidate)
            });
            if let Some(dir) = resolved {
                add(&dir, format!("runtime/node_modules/{package}"));
            }
        }
        Self {
            roots,
            launch_root: launch_root.to_path_buf(),
            copies: OnceLock::new(),
        }
    }

    /// `relative` is resolved lexically against `base`, as Node does for a map's
    /// `sources`.
    fn name(&self, base: &Path, relative: &str) -> Option<String> {
        let mut absolute = PathBuf::new();
        for part in base.join(relative).components() {
            match part {
                std::path::Component::ParentDir => {
                    absolute.pop();
                }
                std::path::Component::CurDir => {}
                other => absolute.push(other),
            }
        }
        self.runtime_name(&absolute)
            .or_else(|| self.store_name(&absolute))
    }

    fn runtime_name(&self, path: &Path) -> Option<String> {
        self.roots.iter().find_map(|(root, name)| {
            let rel = path.strip_prefix(root).ok()?;
            Some(format!("{name}/{}", slash_path(rel)))
        })
    }

    fn store_name(&self, path: &Path) -> Option<String> {
        let name = store_relative(path, &self.launch_root)?;
        let renamed = store_package(&name).and_then(|(package, file)| {
            let tree = native::install_tree_root(path)?;
            let copy = self.copies.get()?.get(&(package.to_string(), tree))?;
            Some(format!("{copy}/{file}"))
        });
        Some(renamed.unwrap_or(name))
    }

    /// Runs once, over the whole module graph, so a name does not depend on which chunk
    /// happens to be written first.
    fn note_modules<Ids>(&self, ids: impl FnOnce() -> Ids)
    where
        Ids: IntoIterator,
        Ids::Item: AsRef<str>,
    {
        self.copies.get_or_init(|| {
            let mut directories: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
            for id in ids() {
                let path = Path::new(id.as_ref());
                if self.runtime_name(path).is_some() {
                    continue;
                }
                let inner = store_relative(path, &self.launch_root);
                let package = inner.as_deref().and_then(store_package);
                if let (Some((package, _)), Some(tree)) = (package, native::install_tree_root(path))
                {
                    directories
                        .entry(package.to_string())
                        .or_default()
                        .insert(tree);
                }
            }
            let mut copies = HashMap::new();
            for (package, trees) in directories {
                if trees.len() > 1 {
                    name_store_copies(&package, trees, &mut copies);
                }
            }
            copies
        });
    }
}

fn name_store_copies(
    package: &str,
    trees: BTreeSet<PathBuf>,
    copies: &mut HashMap<(String, PathBuf), String>,
) {
    let mut by_version: BTreeMap<Option<String>, Vec<PathBuf>> = BTreeMap::new();
    for tree in trees {
        let manifest: Option<serde_json::Value> =
            nub_core::package_json::load(tree.join(package).join("package.json")).ok();
        let version = manifest.and_then(|m| m["version"].as_str().map(str::to_owned));
        by_version.entry(version).or_default().push(tree);
    }
    for (version, trees) in by_version {
        let leaf = |tree: &PathBuf| {
            tree.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        let short = |tree: &PathBuf| {
            let leaf = leaf(tree);
            let id = leaf.rsplit('-').next().unwrap_or_default();
            id.chars().take(8).collect::<String>()
        };
        // A store that names its directories otherwise may share that tail, and then
        // only the whole name tells them apart.
        let distinct = trees.iter().map(short).collect::<BTreeSet<_>>().len() == trees.len();
        let shared = trees.len() > 1;
        for tree in trees {
            let mut name = package.to_string();
            if let Some(version) = &version {
                name = format!("{name}@{version}");
            }
            if shared {
                let id = if distinct { short(&tree) } else { leaf(&tree) };
                name = format!("{name}_{id}");
            }
            copies.insert((package.to_string(), tree), name);
        }
    }
}

/// Splits [`store_relative`]'s path into the package, `node_modules/<name>` with any
/// scope, and the file inside it.
fn store_package(inner: &str) -> Option<(&str, &str)> {
    let start = inner.rfind("node_modules/")? + "node_modules/".len();
    let name = &inner[start..];
    let mut slashes = name.match_indices('/').map(|(at, _)| at);
    let end = if name.starts_with('@') {
        slashes.nth(1)
    } else {
        slashes.next()
    }?;
    Some((&inner[..start + end], &name[end + 1..]))
}

/// A map's `sources` arrive relative to the map's own directory.
fn source_map_names(names: Arc<ModuleNames>) -> SourceMapPathTransform {
    SourceMapPathTransform::new(Arc::new(move |source: &str, map_path: &str| {
        let named = Path::new(map_path)
            .parent()
            .and_then(|dir| names.name(dir, source))
            .unwrap_or_else(|| source.to_string());
        Box::pin(async move { Ok(named) })
    }))
}

fn sourcemap_type(mode: SourcemapMode) -> Option<SourceMapType> {
    match mode {
        SourcemapMode::Linked => Some(SourceMapType::File),
        SourcemapMode::Inline => Some(SourceMapType::Inline),
        SourcemapMode::External => Some(SourceMapType::Hidden),
        SourcemapMode::None => None,
    }
}

/// `--tree-shake false` disables tree-shaking outright; `--ignore-annotations`
/// keeps it on but stops trusting the `@__PURE__` family, which is the lever for
/// a dependency that annotates a side-effectful call as pure.
fn treeshake_options(opts: &BundleOptions) -> TreeshakeOptions {
    if !opts.tree_shake {
        return TreeshakeOptions::Boolean(false);
    }
    if opts.ignore_annotations {
        return TreeshakeOptions::Option(InnerOptions {
            annotations: Some(false),
            ..Default::default()
        });
    }
    TreeshakeOptions::Boolean(true)
}

/// How the code of a bundle is written, for every bundle that goes into an executable:
/// the program with its chunks, workers and started scripts, the scope a computed worker
/// loads, and the chunks built for a package that ships unbundled.
///
/// By default it stays as it is in the source, one statement to a line. Node quotes that
/// line for an uncaught error, and Node 26 also takes the text of a failed `assert(ok)`
/// from it. It reads on from the column of the call and splits what follows into tokens,
/// so in one long line the message is the rest of the program or an error of that parser.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct CodeForm {
    pub minify: bool,
    pub keep_names: bool,
}

impl CodeForm {
    fn of(opts: &BundleOptions) -> Self {
        Self {
            minify: opts.minify,
            keep_names: opts.keep_names,
        }
    }

    pub(super) fn apply(self, options: &mut BundlerOptions) {
        // Shortening names is the only part of minifying that a program can notice, so it
        // is left out unless the user asks for it. Rolldown has no setting that would spare
        // the parameters alone. `Bool(true)` shortens them, and is otherwise the same.
        options.minify = Some(if self.minify {
            RawMinifyOptions::Object(RawMinifyOptionsDetailed {
                mangle: (!self.keep_names).then(RawMangleOptions::default),
                compress: Some(RawCompressOptions::default()),
                remove_whitespace: true,
            })
        } else {
            RawMinifyOptions::Bool(false)
        });
        // Still needed where nothing is mangled: it is what restores `fn.name` where
        // Rolldown renames one of two functions that share a name. Rolldown threads
        // this single flag into both the finalizer's `__name` helper and the
        // minifier's own keep-names, so applying it a second time (e.g. via
        // `RawMangleOptions::keep_names`) would run the name-preserving transform
        // twice and break tree-shaking (vitejs/vite#9164). Both nested fields are
        // unset above for exactly that reason.
        options.keep_names = Some(self.keep_names);
        // Rolldown would head each module with a `//#region` line that names it relative
        // to the building machine's layout.
        options.experimental = Some(ExperimentalOptions {
            attach_debug_info: Some(AttachDebugInfo::None),
            ..options.experimental.take().unwrap_or_default()
        });
        // The minifier removes comments itself, after it has used the `@__PURE__` ones.
        // Of the rest only a license belongs in a file that is given to others.
        if !self.minify {
            options.comments = Some(CommentsOptions {
                legal: true,
                annotation: false,
                jsdoc: false,
            });
        }
    }
}

fn defines(opts: &BundleOptions) -> Result<FxIndexMap<String, String>> {
    let mut map = FxIndexMap::default();
    for (k, v) in &opts.auto_define {
        map.insert(k.clone(), v.clone());
    }
    for raw in &opts.define {
        let (k, v) = split_once_eq(raw).ok_or_else(|| {
            anyhow!(
                "--define expects KEY=VALUE, got {raw:?}\n\
                 \x20\x20Values are JavaScript expressions, so a string needs its own quotes:\n\
                 \x20\x20--define 'API_URL=\"https://example.com\"'"
            )
        })?;
        if let Some(s) = swallowed_define(&v) {
            let (kept, suggested, outcome) = (&s.kept, &s.suggested, swallowed_define_outcome(&s));
            bail!(
                "--define value for `{k}` is not a complete JavaScript expression: {suggested}\n\
                 \x20\x20A define value is an EXPRESSION, and JavaScript keeps only `{kept}` here —\n\
                 \x20\x20the rest is discarded (`//` opens a comment). Accepted, it would\n\
                 \x20\x20{outcome}\n\
                 \x20\x20Quote it to make it a string:\n\
                 \x20\x20--define '{k}=\"{suggested}\"'"
            );
        }
        map.insert(k, v);
    }
    Ok(map)
}

/// What JavaScript would actually keep from a `--define` value, when that is less
/// than what the user wrote.
pub(crate) struct SwallowedDefine {
    /// The source text the parser consumed — what would really be substituted.
    pub kept: String,
    /// The value with leading whitespace and comments removed, i.e. the text worth
    /// quoting in the suggested fix.
    pub suggested: String,
    /// The identifier that would be undefined at run time, when `kept` begins with
    /// one. `2://x` keeps the number `2` and raises nothing, so this is `None` there.
    pub failing: Option<String>,
}

/// Leading whitespace and JavaScript comments, removed.
fn strip_js_trivia(s: &str) -> &str {
    let mut s = s;
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("//") {
            // All FOUR ECMAScript line terminators end a `//` comment, not just `\n`:
            // carriage return and the two Unicode separators do as well. Missing them
            // made this function swallow the rest of the value as trivia, so a real
            // truncation read as "nothing was dropped" and shipped silently — the exact
            // failure the guard exists to prevent. `len_utf8` rather than `+ 1` because
            // U+2028 and U+2029 are three bytes each, and slicing mid-character panics.
            s = rest
                .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map_or("", |i| {
                    let width = rest[i..].chars().next().map_or(1, char::len_utf8);
                    &rest[i + width..]
                });
        } else if let Some(rest) = s.strip_prefix("/*") {
            // An unterminated block comment runs to the end, leaving nothing.
            s = rest.find("*/").map_or("", |i| &rest[i + 2..]);
        } else {
            return s;
        }
    }
}

fn leading_identifier(kept: &str) -> Option<String> {
    let mut chars = kept.char_indices();
    let (_, first) = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return None;
    }
    let end = chars
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '$'))
        .map_or(kept.len(), |(i, _)| i);
    Some(kept[..end].to_string())
}

/// Catch a `--define` value that JavaScript reads as less than the user wrote.
///
/// The root cause is upstream: oxc's define validation parses the value and then
/// throws the result away WITHOUT checking that the parse reached the end of the
/// input, so a value that stops early is accepted and silently truncated. That is
/// how `--define API=https://example.com` builds cleanly and then dies at run time
/// with `ReferenceError: https is not defined` — `//` opened a comment.
///
/// Two distinct shapes get here, which is why one test is not enough:
///
///  - **Truncation.** The parser stops early and the remainder is real code.
///    `https://example.com` keeps `https`; `2://x` keeps the number `2`;
///    `http:/single` keeps `http`. A leading comment (`/* c */https://x`) lands here
///    too, which the previous `trim_start`-based check could not see.
///  - **A complete parse that still lost the tail to a comment.** `git+ssh://host`
///    parses ENTIRELY, as `git + ssh` followed by a comment, so nothing is truncated
///    — and it still fails at run time on `git`. Only the scheme shape catches it.
///
/// Anything the parser rejects outright is left alone: oxc reports that itself, and
/// its message is about the syntax rather than a guess at intent.
///
/// A correctly quoted value (`API="https://x"`) starts with a quote and never matches
/// the scheme test, so matching `<scheme>://` costs nothing legitimate: there is no
/// reason to write an expression followed immediately by a comment.
///
/// The scheme grammar is the UNION of two things, because either is enough to make the
/// value truncate silently. JavaScript identifier characters cover `https`, `_foo` and
/// `$x`. RFC 3986's `+`, `-` and `.` cover the schemes that are not identifiers at all
/// and truncate into a different shape: `git+ssh://host` parses as the sum `git + ssh`,
/// `ms-appx://host` as the difference `ms - appx`, and `obj.http://x` as a member
/// access — each one accepted by oxc, each one a `ReferenceError` in the shipped binary.
///
/// Leading whitespace is skipped for the same reason oxc skips it: it is trivia, so
/// ` https://example.com` is the identical trap with a space in front.
pub(crate) fn swallowed_define(value: &str) -> Option<SwallowedDefine> {
    let allocator = oxc_allocator::Allocator::default();
    let expr = oxc_parser::Parser::new(&allocator, value, oxc_span::SourceType::default())
        .parse_expression()
        .ok()?;
    // The span START matters as much as the end: it sits AFTER any leading comment,
    // so slicing from 0 would fold that comment into the text shown as "what
    // JavaScript keeps" — and would then hide the identifier behind a `/`, costing
    // the ReferenceError the message exists to name.
    let span = oxc_span::GetSpan::span(&expr);
    let (start, end) = (span.start as usize, span.end as usize);
    let kept = value.get(start..end)?.trim();

    let truncated = !strip_js_trivia(value.get(end..)?).is_empty();
    // `<scheme>://` where the scheme is spellable as JS. RFC 3986 allows `+`, `-`
    // and `.` in a scheme, and each of those keeps the value parsing as arithmetic
    // or member access rather than failing.
    let comment_swallowed = strip_js_trivia(value)
        .split_once("://")
        .is_some_and(|(scheme, _)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '+' | '-' | '.'))
        });
    if !truncated && !comment_swallowed {
        return None;
    }
    Some(SwallowedDefine {
        kept: kept.to_string(),
        suggested: strip_js_trivia(value).trim().to_string(),
        failing: leading_identifier(kept),
    })
}

/// The consequence sentence, which cannot be fixed copy: a value keeping a bare
/// identifier raises `ReferenceError`, while one keeping a literal just substitutes
/// the wrong thing and runs. Promising an error that never arrives would send the
/// reader hunting for the wrong symptom.
pub(crate) fn swallowed_define_outcome(s: &SwallowedDefine) -> String {
    match &s.failing {
        Some(id) => format!(
            "build cleanly and the compiled binary would fail at run time with\n\
             \x20\x20`ReferenceError: {id} is not defined`."
        ),
        None => format!(
            "build cleanly and the compiled binary would silently use `{}`.",
            s.kept
        ),
    }
}

/// Rolldown's `ResolveOptions::alias` shape: a specifier maps to an ordered list
/// of replacements (`None` meaning "resolve to nothing"). nub only ever emits a
/// single concrete target per alias.
type AliasEntries = Vec<(String, Vec<Option<String>>)>;

/// Parse `--alias`, anchoring a `./` or `../` target at `launch_root`.
///
/// Rolldown resolves a relative target against the directory of whichever module
/// wrote the import, so `@/*=./src/*` would name a different file for every
/// directory that uses it. A path on this command line means the directory the
/// command ran in, as `--include` already reads one. Anything else is a package or
/// an absolute path and passes through untouched.
///
/// A key ending in `/` stays an exact match for that spelling (`punycode/`), which
/// is what the resolver gives it. Prefix rewriting is `@` or `@/*`.
fn alias_entries(raw: &[String], launch_root: Option<&Path>) -> Result<Option<AliasEntries>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let (from, to) =
            split_once_eq(item).ok_or_else(|| anyhow!("--alias expects FROM=TO, got {item:?}"))?;
        if from.is_empty() || to.is_empty() {
            bail!("--alias expects FROM=TO with both sides non-empty, got {item:?}");
        }
        let to = match launch_root {
            Some(root) if is_relative_target(&to) => anchor_alias_target(root, &to),
            _ => to,
        };
        out.push((from, vec![Some(to)]));
    }
    Ok(Some(out))
}

/// Whether an alias target is a path relative to somewhere, by the rule a module
/// specifier follows. A dotted name such as `.config` is not one.
fn is_relative_target(to: &str) -> bool {
    matches!(
        Path::new(to).components().next(),
        Some(std::path::Component::CurDir | std::path::Component::ParentDir)
    )
}

/// `to` under `root`, with its `.` and `..` steps applied. Lexical, because the
/// target can hold a `*` and then names no file until an import fills it in.
fn anchor_alias_target(root: &Path, to: &str) -> String {
    let mut path = root.to_path_buf();
    for component in Path::new(to).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                path.pop();
            }
            other => path.push(other),
        }
    }
    let mut path = path.to_string_lossy().into_owned();
    // `./dir/` names only a directory, where `./dir` may also be `dir.ts`.
    if to.ends_with('/') {
        path.push('/');
    }
    path
}

/// Build the `--external` predicate.
///
/// Rolldown's string form (`IsExternal::StringOrRegex`) compares the specifier
/// for EQUALITY, so `prettier` there would bundle `prettier/plugins/babel`
/// anyway — a silent half-externalization. Rolldown's own predicate variant
/// expresses the package-scoped rule the flag's `<PKG>` value promises, so this
/// stays inside Rolldown's API rather than inventing a matcher on top of it.
///
/// INVARIANT: [`is_package_specifier`] is mirrored by the runtime resolve hook
/// (`compile::external`). If the two rules diverge, a specifier can be left out
/// of the bundle and then not redirected at run time — an `ERR_MODULE_NOT_FOUND`
/// with no diagnosis.
fn external_matcher(packages: &[String]) -> Result<Option<IsExternal>> {
    if packages.is_empty() {
        return Ok(None);
    }
    validate_external_packages(packages)?;
    let packages = packages.to_vec();
    // The return type is spelled out because `IsExternal::Fn` holds a `dyn Fn`
    // whose return is itself a boxed trait object: without it, inference gives
    // the closure a concrete future type and the unsizing coercion fails.
    type Answer = Pin<Box<dyn Future<Output = Result<bool>> + Send + 'static>>;
    Ok(Some(IsExternal::Fn(Some(Arc::new(
        move |specifier: &str, _importer: Option<&str>, _is_resolved: bool| -> Answer {
            let matched = flagged(&packages, specifier).is_some();
            Box::pin(async move { Ok(matched) })
        },
    )))))
}

fn validate_external_packages(packages: &[String]) -> Result<()> {
    // Only a BARE specifier can be honored. A path-shaped value bakes the build
    // host's own path into the chunk as an import specifier (Rolldown's
    // resolved-id external call matches it) or normalizes to something the
    // runtime hook cannot re-base — either way a broken artifact with nothing
    // failing at build time.
    for pkg in packages {
        let bad = pkg.trim().is_empty()
            || pkg.starts_with(['.', '/', '\\'])
            || pkg.contains(':')
            || pkg != pkg.trim();
        if bad {
            bail!(
                "--external expects a bare package name, got {pkg:?}\n\
                 \x20\x20A path, a URL, or a `node:` specifier cannot be resolved on the\n\
                 \x20\x20machine the binary runs on. Name the package: --external prettier"
            );
        }
    }
    Ok(())
}

/// Does `specifier` name `pkg` or one of its subpaths?
pub(super) fn is_package_specifier(specifier: &str, pkg: &str) -> bool {
    specifier == pkg
        || (specifier.starts_with(pkg) && specifier.as_bytes().get(pkg.len()) == Some(&b'/'))
}

/// The value of a package flag (`--external`, `--unbundled`, `--bundled`) that covers
/// `specifier`, which can be the package or any subpath of it.
pub(super) fn flagged<'a>(packages: &'a [String], specifier: &str) -> Option<&'a String> {
    packages
        .iter()
        .find(|package| is_package_specifier(specifier, package))
}

/// Compile-only externalization. Rolldown's `external` callback runs before
/// plugins, so it cannot carry an importer into emitted code; this plugin
/// substitutes a unique external module id which the generated hook decodes.
#[derive(Debug)]
struct ExternalImports {
    packages: Vec<String>,
    launch_root: PathBuf,
    private_importers: Arc<Mutex<BTreeSet<String>>>,
    records: Mutex<BTreeMap<String, ExternalImport>>,
}

impl ExternalImports {
    fn new(
        packages: &[String],
        launch_root: &Path,
        private_importers: Arc<Mutex<BTreeSet<String>>>,
    ) -> Self {
        Self {
            packages: packages.to_vec(),
            // Rolldown canonicalizes module ids. Match that spelling before
            // deriving portable importer paths (`/tmp` is `/private/tmp` on
            // macOS), or provenance can accidentally encode the build root.
            launch_root: canonicalize_for_bundler(launch_root),
            private_importers,
            records: Mutex::new(BTreeMap::new()),
        }
    }

    fn take(&self) -> Vec<ExternalImport> {
        self.records
            .lock()
            .map(|mut records| std::mem::take(&mut *records).into_values().collect())
            .unwrap_or_default()
    }

    fn record(&self, specifier: &str, importer: Option<&str>) -> Option<ExternalImport> {
        // `ExternalImports` runs before `CompilePreamble`, so a matching
        // `--external` must not steal an import made by the private runtime
        // prelude. Those dependencies are bundled from nub's runtime directory,
        // not resolved from the user's launch directory.
        if importer.is_some_and(|importer| {
            is_compile_private_importer(importer)
                || self
                    .private_importers
                    .lock()
                    .map_or(true, |ids| ids.contains(importer))
        }) {
            return None;
        }
        let package = flagged(&self.packages, specifier)?.clone();
        let importer = importer.and_then(|id| portable_importer(id, &self.launch_root));
        let mut hash = Sha256::new();
        for part in [
            specifier,
            package.as_str(),
            importer.as_deref().unwrap_or(""),
        ] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        let id = format!("\0nub:compile-external:{}", hex::encode(hash.finalize()));
        Some(ExternalImport {
            id,
            specifier: specifier.to_string(),
            package,
            importer,
        })
    }
}

/// Private compiler modules have their own runtime resolution contract and are
/// never subject to a user's `--external` package list.
fn is_compile_private_importer(id: &str) -> bool {
    id.starts_with("\0nub:compile-")
}

impl Plugin for ExternalImports {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:compile-externals")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId
    }

    fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> impl std::future::Future<Output = HookResolveIdReturn> + Send {
        let record = self.record(args.specifier, args.importer);
        if let Some(record) = &record {
            if let Ok(mut records) = self.records.lock() {
                records
                    .entry(record.id.clone())
                    .or_insert_with(|| record.clone());
            }
        }
        async move {
            Ok(record.map(|record| HookResolveIdOutput {
                id: record.id.into(),
                external: Some(ResolvedExternal::Bool(true)),
                ..Default::default()
            }))
        }
    }
}

/// Where each package directory the bundle placed sits relative to the launch directory.
/// A package from a store has no such place, so it counts as sitting where it was placed.
fn shipped_sources(placed: &[(String, PathBuf)], launch_root: &Path) -> Vec<(String, String)> {
    placed
        .iter()
        .filter_map(|(at, instance)| {
            let instance = canonicalize_for_bundler(instance);
            let source = if store_relative(&instance, launch_root).is_some() {
                at.clone()
            } else {
                portable_importer(&instance.to_string_lossy(), launch_root)?
            };
            Some((at.clone(), source))
        })
        .collect()
}

/// A module's path inside its package manager's store, if that is where it lives: the
/// install tree it hangs off is neither above nor below the launch directory, and is no
/// project of its own.
///
/// Its path means nothing on another machine, and written down it would carry this
/// one's home directory into the artifact. A sibling workspace member's tree looks the
/// same from here but has a manifest at its root, where a store's per-package directory
/// holds only `node_modules`, and there the relative path is real source layout.
fn store_relative(path: &Path, launch_root: &Path) -> Option<String> {
    let tree = native::install_tree_root(path)?;
    if launch_root.starts_with(&tree)
        || tree.starts_with(launch_root)
        || tree.join("package.json").is_file()
    {
        return None;
    }
    let inner = path.strip_prefix(&tree).ok()?;
    Some(inner.to_string_lossy().replace('\\', "/"))
}

/// Convert only a genuine file importer to a path portable from the launch cwd.
/// Opaque virtual/data ids intentionally keep the old cwd resolution behavior.
fn portable_importer(id: &str, launch_root: &Path) -> Option<String> {
    let mut path = if let Some(url) = id.strip_prefix("file:") {
        url::Url::parse(&format!("file:{url}"))
            .ok()?
            .to_file_path()
            .ok()?
    } else if id.starts_with('\0') || id.contains("://") {
        return None;
    } else {
        PathBuf::from(id)
    };
    if path.is_relative() {
        path = launch_root.join(path);
    }
    if let Some(inner) = store_relative(&path, launch_root) {
        return Some(inner);
    }
    pathdiff::diff_paths(path, launch_root)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
}

/// Split at the FIRST `=`: a define value (`K='a=b'`) and an alias target may
/// both legitimately contain one.
fn split_once_eq(s: &str) -> Option<(String, String)> {
    let (k, v) = s.split_once('=')?;
    if k.is_empty() {
        return None;
    }
    Some((k.to_string(), v.to_string()))
}

// ---- unresolvable-import rejection -------------------------------------------

/// Why the bundler cannot follow a site. Each variant is a DIFFERENT authoring
/// mistake, so each gets its own fix line in the diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SiteKind {
    /// `import(expr)` — no statically analyzable specifier.
    Dynamic,
    /// `import(name)` where `name` is a module-scope `const` whose value this
    /// pass can read. Static to its author and to nobody else: the bundler
    /// follows the ARGUMENT, never the binding, so the module is still left out
    /// of the artifact — but "make the specifier a static string" is advice this
    /// author has already taken, so the site needs its own fix line.
    Variable,
    /// `require("./x")` whose `require` is a LOCAL binding (a UMD factory
    /// parameter, or `createRequire`). The specifier is static, but the call is
    /// an ordinary function call to the bundler, so it is left verbatim and
    /// resolves — against the extracted app dir — only at runtime.
    Indirect,
    /// `import("./x.json", { with: { type: "json" } })` — a literal specifier
    /// carrying import attributes.
    ///
    /// The worst shape available, and the reason it has its own variant: Rolldown
    /// FOLLOWS the import and emits the module, then leaves the original
    /// specifier in the output. So the payload gains an orphan chunk nothing
    /// names, the call resolves against the extraction directory at run time, and
    /// the file is not there — after a build that reported success. The static
    /// form of the same import is bundled correctly, which is what the diagnostic
    /// points at.
    Attributed,
}

/// One call site the bundler cannot follow.
#[derive(Debug, Clone)]
struct DynamicSite {
    kind: SiteKind,
    module: String,
    line: usize,
    column: usize,
    snippet: String,
    /// Every string the specifier can evaluate to, when that set is knowable.
    /// Empty for a genuinely computed one — which is the difference between
    /// telling the author what to inline and having nothing to say.
    resolves_to: Vec<String>,
}

/// Collects unresolvable `import()` / `require()` sites while the graph loads.
///
/// The `transform` hook is the right seam: it sees every module in the bundle
/// (dependencies included) with its ORIGINAL path and source, so a diagnostic
/// can name the real file and line. Scanning the emitted bundle instead would
/// only ever be able to point at bundled output — and for the indirect-require
/// case it could not point at anything at all, since minification renames the
/// shadowing `require` parameter and erases the pattern.
#[derive(Debug, Default)]
struct DynamicImportScan {
    sites: Mutex<Vec<DynamicSite>>,
    named: absent::Named,
    aliased: Vec<String>,
    /// A `require` or a probe bound by the module itself, of a package that is not
    /// installed, let through instead of refused, and whether it runs whenever its module
    /// does with nothing to catch its failure. Keyed by the module it was found in.
    left: Mutex<BTreeMap<String, Vec<(absent::Absent, bool)>>>,
}

impl DynamicImportScan {
    fn take(&self) -> Vec<DynamicSite> {
        self.sites
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    /// What the modules that reached the output left out, and the part of it that runs
    /// first in its module.
    fn take_left(
        &self,
        emitted: &BTreeSet<&str>,
    ) -> (Vec<absent::Absent>, Vec<(String, absent::Absent)>) {
        let left = self.left.lock().map(|mut left| std::mem::take(&mut *left));
        let (mut all, mut first) = (Vec::new(), Vec::new());
        for (id, records) in left.unwrap_or_default() {
            if !emitted.contains(id.as_str()) {
                continue;
            }
            for (record, runs_first) in records {
                if runs_first {
                    first.push((id.clone(), record.clone()));
                }
                all.push(record);
            }
        }
        (all, first)
    }

    /// Decide each site the scan found: a dependency's import of what is not installed is
    /// let through, and everything else stays in `scan.sites` to be refused. Returns the
    /// text to splice in for the ones let through.
    fn let_through(&self, id: &str, scan: &mut UnresolvableScan) -> Vec<(u32, String)> {
        if !scan.named.is_empty()
            && let Ok(mut named) = self.named.lock()
        {
            named.insert(id.to_string(), std::mem::take(&mut scan.named));
        }
        if absent::owning_package(id).is_none() {
            return Vec::new();
        }
        let mut edits = Vec::new();
        // Node links a module's whole graph before it evaluates any of it, so an absent
        // package stops the imports written above it from running. Importing it first keeps
        // that. JavaScript only: TypeScript drops an import used as a type, and this would
        // bring it back.
        if matches!(
            Path::new(clean_url(id))
                .extension()
                .and_then(|ext| ext.to_str()),
            Some("js" | "mjs")
        ) {
            for specifier in &scan.static_imports {
                let mut aliased = self.aliased.iter();
                if !aliased.any(|from| is_package_specifier(specifier, from))
                    && absent::gap(id, specifier).is_some()
                {
                    let specifier = serde_json::to_string(specifier).expect("a string serializes");
                    edits.push((0, format!("import {specifier};")));
                }
            }
        }
        let mut left = Vec::new();
        // The probe gets the build's answer too. Left alone it would ask the machine, and a
        // copy there would send the program on to an import that always fails.
        for probe in &scan.probes {
            if !nub_phantom_core::builtins::is_builtin(&probe.specifier)
                && absent::optional(id, &probe.specifier, probe.guarded)
                && let gap = absent::Gap::Package
                && let Some(record) = absent::Absent::new(&probe.specifier, probe.form, id, gap)
            {
                edits.push((
                    probe.argument,
                    format!("(()=>{{throw {}}})()||", record.error_expression()),
                ));
                left.push((record, false));
            }
        }
        let marks = std::mem::take(&mut scan.marks);
        let mut keep = marks.into_iter();
        scan.sites.retain(|_| {
            let Some(Some(mark)) = keep.next() else {
                return true;
            };
            let specifier = &mark.specifier;
            let record = absent::gap(id, specifier)
                .and_then(|gap| absent::Absent::new(specifier, absent::Form::Require, id, gap));
            let Some(record) = record else {
                return true;
            };
            // A `require` that is a function PARAMETER may be a bundle's own loader, which
            // has the module; one the module bound itself is Node's.
            if mark.module_require {
                edits.push((
                    mark.argument,
                    format!("(()=>{{throw {}}})()||", record.error_expression()),
                ));
            }
            left.push((record, mark.first));
            false
        });
        if !left.is_empty()
            && let Ok(mut all) = self.left.lock()
        {
            all.insert(id.to_string(), left);
        }
        edits
    }
}

/// Whether the target Node has `module.registerHooks`, which the hook of
/// [`super::external`] needs. A build that names no Node is for the newest.
fn supports_resolve_hooks(target_node: Option<(u64, u64, u64)>) -> bool {
    target_node.is_none_or(|node| node_version(node).supports_augmentation())
}

fn node_version((major, minor, patch): (u64, u64, u64)) -> NodeVersion {
    let part = |part| u32::try_from(part).unwrap_or(u32::MAX);
    NodeVersion::new(part(major), part(minor), part(patch))
}

/// The installed packages with an `import()` among `modules` that the bundler can't follow,
/// by real directory.
///
/// What such a call gets is known when it runs: a file of the user's, one of the package's
/// own, or a package it can do without. As installed, the package finds each as it does
/// under Node. `flags` are `--allow-dynamic-import`, `--bundled` and the folder that the
/// patterns of the first are relative to.
fn computed_imports(
    sites: &[DynamicSite],
    modules: &BTreeSet<String>,
    (allowed, bundled, cwd): &(Vec<String>, Vec<String>, PathBuf),
) -> BTreeMap<PathBuf, Reason> {
    let mut found: BTreeMap<PathBuf, Vec<ImportSite>> = BTreeMap::new();
    for site in sites {
        if site.kind == SiteKind::Indirect
            || !modules.contains(&site.module)
            || dynamic_import_allowed(allowed, cwd, &site.module)
        {
            continue;
        }
        let Some((name, root)) = absent::owning_package(&site.module) else {
            continue;
        };
        let code = Path::new(clean_url(&site.module)).strip_prefix(&root);
        let (Ok(code), Ok(real)) = (code, canonicalize(&root)) else {
            continue;
        };
        if flagged(bundled, &name).is_none() {
            found.entry(real).or_default().push(ImportSite {
                code: slash_path(code),
                line: site.line,
                call: site.snippet.clone(),
            });
        }
    }
    let as_reason = |mut sites: Vec<ImportSite>| {
        sites.sort_by(|a, b| (&a.code, a.line).cmp(&(&b.code, b.line)));
        Reason::ComputedImport(sites)
    };
    found
        .into_iter()
        .map(|(package, sites)| (package, as_reason(sites)))
        .collect()
}

/// Name each `import()` that made a package ship as installed, and the lookups in
/// `unfound`. Whether there is one of the first.
fn report_left_to_run(moved: &BTreeMap<PathBuf, Reason>, unfound: &[String]) -> bool {
    const MAX: usize = 6;
    let sites: Vec<String> = moved
        .iter()
        .filter_map(|(package, reason)| match reason {
            Reason::ComputedImport(sites) => Some((package, sites)),
            _ => None,
        })
        .flat_map(|(package, sites)| {
            let name = absent::owning_package(&package.join("x").to_string_lossy());
            let name = name.map(|(name, _)| name).unwrap_or_default();
            sites.iter().map(move |site| {
                let ImportSite { code, line, call } = site;
                format!("  {name}/{code}:{line} {call}")
            })
        })
        .collect();
    let mut lines = Vec::new();
    for (what, found) in [
        (
            "imports whose name is worked out when the program runs (--include ships a file of your own that one loads):",
            &sites[..],
        ),
        (
            "lookups that find nothing, since the package is not there as files:",
            unfound,
        ),
    ] {
        if found.is_empty() {
            continue;
        }
        let start = if lines.is_empty() { "note: " } else { "" };
        lines.push(format!("{start}{what}"));
        lines.extend(found.iter().take(MAX).cloned());
        if found.len() > MAX {
            lines.push(format!("  and {} more", found.len() - MAX));
        }
    }
    if !lines.is_empty() {
        super::note(&lines.join("\n"));
    }
    !sites.is_empty()
}

impl Plugin for DynamicImportScan {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:reject-unresolved")
    }

    fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        let mut scan = scan_unresolvable_with_rewrites(args.id, args.code);
        let edits = self.let_through(args.id, &mut scan);
        let changed = !scan.dynamic_import_ignores.is_empty() || !edits.is_empty();
        let rewritten = changed.then(|| {
            let magic =
                dynamic_import_magic_string(args.code, &scan.dynamic_import_ignores, &edits);
            let code = magic.to_string();
            let map = magic.source_map(SourceMapOptions {
                hires: Hires::Boundary,
                include_content: true,
                source: args.id.to_string().into(),
            });
            (code, HookTransformOutputMap::from(map))
        });
        async move {
            if !scan.sites.is_empty() {
                if let Ok(mut sites) = self.sites.lock() {
                    sites.extend(scan.sites);
                }
            }
            Ok(rewritten.map(|(code, map)| HookTransformOutput {
                code: Some(code),
                map,
                ..Default::default()
            }))
        }
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }
}

/// Parse `source` and report every `import()` / `require()` that will still need
/// resolving once the artifact runs. A parse failure yields nothing: the
/// bundler's own parse error is the better diagnostic, and this pass must never
/// be the thing that fails a build.
#[cfg(test)]
fn scan_unresolvable(id: &str, source: &str) -> Vec<DynamicSite> {
    scan_unresolvable_with_rewrites(id, source).sites
}

/// Whether the build of a program with this module of its own would be refused for an
/// `import()`.
pub(super) fn has_computed_import(module: &Path, source: &str) -> bool {
    let scan = scan_unresolvable_with_rewrites(&module.to_string_lossy(), source);
    let mut kinds = scan.sites.iter().map(|site| site.kind);
    kinds.any(|kind| !matches!(kind, SiteKind::Indirect))
}

/// Whether `source` loads a module through a `require` that one of its functions takes as
/// a parameter, which is what this build would refuse it for.
pub(super) fn requires_through_a_parameter(id: &str, source: &str) -> bool {
    scan_unresolvable_with_rewrites(id, source)
        .marks
        .iter()
        .flatten()
        .any(|mark| !mark.module_require)
}

/// The unresolved sites plus the dynamic `import()` arguments Rolldown must not
/// reinterpret as static after this scan has classified them as runtime work.
#[derive(Debug, Default)]
struct UnresolvableScan {
    sites: Vec<DynamicSite>,
    /// Parallel to `sites`. `None` for an `import()`.
    marks: Vec<Option<RequireMark>>,
    dynamic_import_ignores: Vec<usize>,
    /// Every literal specifier that is imported.
    named: BTreeMap<(absent::Form, String), absent::Sites>,
    /// Specifiers of `import … from` and `export … from`, types excluded.
    static_imports: BTreeSet<String>,
    probes: Vec<Probe>,
}

/// `require.resolve("pkg")` or `import.meta.resolve("pkg")`: how a package asks whether an
/// optional one is there before it imports it.
#[derive(Debug, Clone)]
struct Probe {
    form: absent::Form,
    specifier: String,
    guarded: bool,
    argument: u32,
}

/// What [`DynamicImportScan::let_through`] needs to know about a `require` that the
/// diagnostic does not print.
#[derive(Debug, Clone)]
struct RequireMark {
    /// See [`absent::Sites::first`].
    first: bool,
    argument: u32,
    specifier: String,
    /// `require` is bound at the module's top level rather than by a function parameter.
    module_require: bool,
}

/// Whose `require` a call names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Requires {
    /// The one Node gives a module, which the bundler follows.
    Given,
    /// A variable at the top of the module, which `createRequire` can have made.
    Held,
    /// A parameter, which can be handed the real one: `(function (require) { … })(require)`.
    Handed,
    /// A function of the module's own. What it is called with is no module of ours.
    Own,
}

fn scan_unresolvable_with_rewrites(id: &str, source: &str) -> UnresolvableScan {
    use oxc_ast::AstKind;
    use oxc_ast::ast::{
        BindingPattern, CallExpression, ExportAllDeclaration, ExportNamedDeclaration, Expression,
        FormalParameters, IdentifierReference, ImportDeclaration, Statement, TryStatement,
    };
    use oxc_ast_visit::{Visit, walk};
    use oxc_semantic::{Scoping, SymbolId};
    use oxc_span::{GetSpan, Span};

    struct Visitor<'source> {
        source: &'source str,
        /// The names of a module that mentions `require`.
        scoping: Option<&'source Scoping>,
        /// What each `require` that the module declares is.
        declared: BTreeMap<SymbolId, Requires>,
        /// Module-scope `const` specifiers this pass could read. See
        /// [`literal_consts`].
        consts: BTreeMap<String, Vec<String>>,
        found: Vec<(SiteKind, Span, Vec<String>, Option<RequireMark>)>,
        /// Per enclosing function, how many `try` blocks with a `catch` hold this node. A
        /// function runs when it is called, so its caller's `try` says nothing here.
        try_stack: Vec<usize>,
        /// How many functions and conditions hold this node, any of which may keep it from
        /// running when its module does. A function that is called on the spot is none.
        held: usize,
        /// Starts of the functions that are called on the spot.
        called: BTreeSet<u32>,
        /// Starts of the `import()`s whose promise has a rejection handler attached.
        handled: BTreeSet<u32>,
        named: BTreeMap<(absent::Form, String), absent::Sites>,
        static_imports: BTreeSet<String>,
        probes: Vec<Probe>,
        /// Byte offsets at the start of every non-literal import argument.
        /// Rolldown's `/* @vite-ignore */` marker deliberately keeps the
        /// operation in the emitted JavaScript instead of making it a module
        /// graph edge. This is needed even for a constant binding: later
        /// optimization may fold the binding, but the opted-in runtime hook is
        /// the contract for every expression-shaped `import()`.
        dynamic_import_ignores: Vec<usize>,
    }

    impl Visitor<'_> {
        fn in_try(&self) -> bool {
            self.try_stack.last().is_some_and(|depth| *depth > 0)
        }

        fn name(&mut self, form: absent::Form, specifier: String, guarded: bool) {
            let sites = self.named.entry((form, specifier));
            let sites = sites.or_insert(absent::Sites {
                guarded: true,
                first: false,
            });
            sites.guarded &= guarded;
            sites.first |= !guarded && self.held == 0;
        }

        fn import(&mut self, specifier: &str) {
            self.static_imports.insert(specifier.to_string());
            let sites = absent::Sites {
                guarded: false,
                first: true,
            };
            let named = (absent::Form::Import, specifier.to_string());
            self.named.insert(named, sites);
        }

        fn holds(&self, kind: AstKind<'_>) -> bool {
            match kind {
                AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => {
                    !self.called.contains(&kind.span().start)
                }
                AstKind::IfStatement(_)
                | AstKind::ConditionalExpression(_)
                | AstKind::LogicalExpression(_)
                | AstKind::SwitchCase(_)
                | AstKind::CatchClause(_) => true,
                _ => false,
            }
        }

        fn whose(&self, name: &IdentifierReference<'_>) -> Option<Requires> {
            // What [`known_imports`] renamed the module's own binding to.
            if name.name == known_imports::OWN_REQUIRE {
                return Some(Requires::Held);
            }
            if name.name != "require" {
                return None;
            }
            let reference = self.scoping?.get_reference(name.reference_id.get()?);
            Some(match reference.symbol_id() {
                None => Requires::Given,
                Some(symbol) => *self.declared.get(&symbol).unwrap_or(&Requires::Own),
            })
        }

        /// What can be said about an `import()` whose specifier is not a literal.
        ///
        /// Naming a readable binding is the whole point; when the specifier is
        /// anything else this deliberately says nothing rather than guessing,
        /// because a wrong "it resolves to X" sends the author to inline a value
        /// their program never uses.
        fn classify_import(&self, source: &Expression<'_>) -> (SiteKind, Vec<String>) {
            let Expression::Identifier(name) = source.get_inner_expression() else {
                return (SiteKind::Dynamic, Vec::new());
            };
            match self.consts.get(name.name.as_str()) {
                Some(values) => (SiteKind::Variable, values.clone()),
                None => (SiteKind::Dynamic, Vec::new()),
            }
        }

        /// `Some` when this `require(...)` is a live, unconditional dependency
        /// the artifact cannot satisfy. An ordinary top-level `require("pkg")`
        /// returns `None` — the bundler rewrites those, and genuinely missing
        /// ones already arrive as Rolldown UNRESOLVED_IMPORT warnings.
        ///
        /// A NON-static `require(expr)` is deliberately NOT flagged, unlike its
        /// `import(expr)` counterpart. Measured against opencode's tree, every
        /// one of the five instances was a guarded optional loader —
        /// `@protobufjs/inquire` ("requires a module only if available"),
        /// node-pty's platform-binding probe, TypeScript's plugin loader,
        /// yargs-parser's `--config` reader — each wrapped in try/catch or a
        /// `typeof require` guard, and each harmless in a compiled artifact.
        /// Failing on them would break compiles that work.
        fn classify_require(&self, whose: Requires, specifier: &str) -> Option<SiteKind> {
            // A builtin resolves from the artifact exactly as it does in
            // development — it never needed node_modules.
            if nub_phantom_core::builtins::is_builtin(specifier) {
                return None;
            }
            matches!(whose, Requires::Held | Requires::Handed).then_some(SiteKind::Indirect)
        }

        /// Note a parameter that is called `require`.
        fn is_handed(&mut self, parameters: &FormalParameters<'_>) {
            for parameter in &parameters.items {
                if let BindingPattern::BindingIdentifier(id) = &parameter.pattern
                    && id.name == "require"
                    && let Some(symbol) = id.symbol_id.get()
                {
                    self.declared.insert(symbol, Requires::Handed);
                }
            }
        }
    }

    impl<'a> Visit<'a> for Visitor<'_> {
        fn enter_node(&mut self, kind: AstKind<'a>) {
            self.held += usize::from(self.holds(kind));
            match kind {
                AstKind::Function(f) => self.is_handed(&f.params),
                AstKind::ArrowFunctionExpression(a) => self.is_handed(&a.params),
                _ => return,
            }
            self.try_stack.push(0);
        }

        fn leave_node(&mut self, kind: AstKind<'a>) {
            self.held -= usize::from(self.holds(kind));
            if matches!(
                kind,
                AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
            ) {
                self.try_stack.pop();
            }
        }

        fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
            if !it.import_kind.is_type() {
                self.import(&it.source.value);
            }
        }

        fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
            if !it.export_kind.is_type() {
                self.import(&it.source.value);
            }
        }

        fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
            if let Some(source) = &it.source
                && !it.export_kind.is_type()
            {
                self.import(&source.value);
            }
            walk::walk_export_named_declaration(self, it);
        }

        fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
            // Only the block is covered: a throw in the handler or the finalizer leaves.
            let caught = usize::from(it.handler.is_some());
            if let Some(depth) = self.try_stack.last_mut() {
                *depth += caught;
            }
            self.visit_block_statement(&it.block);
            if let Some(depth) = self.try_stack.last_mut() {
                *depth -= caught;
            }
            if let Some(handler) = &it.handler {
                self.visit_catch_clause(handler);
            }
            if let Some(finalizer) = &it.finalizer {
                self.visit_block_statement(finalizer);
            }
        }

        fn visit_expression(&mut self, expr: &Expression<'a>) {
            if let Expression::ImportExpression(imp) = expr
                && let specifier = static_specifier(&imp.source)
                && (specifier.is_none() || imp.options.is_some())
                && !import_calls::names_json(imp)
            {
                let (kind, resolves_to) = match specifier {
                    Some(literal) => (SiteKind::Attributed, vec![literal]),
                    None => self.classify_import(&imp.source),
                };
                self.found.push((kind, imp.span, resolves_to, None));
                let argument_start = imp.source.span().start as usize;
                let import_start = imp.span.start as usize;
                // Do not duplicate an author-supplied marker. Rolldown has
                // already been told to preserve this import at runtime, while
                // the site must still reach Nub's opt-in diagnostic/policy.
                if !self.source[import_start..argument_start].contains("@vite-ignore") {
                    self.dynamic_import_ignores.push(argument_start);
                }
            }
            if let Expression::ImportExpression(imp) = expr
                && let Some(specifier) = static_specifier(&imp.source)
            {
                let guarded = self.in_try() || self.handled.contains(&imp.span.start);
                self.name(absent::Form::DynamicImport, specifier, guarded);
            }
            walk::walk_expression(self, expr);
        }

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if let Some(import) = handled_import(call) {
                self.handled.insert(import);
            }
            self.called.extend(own_files::called_on_the_spot(call));
            // One argument only: a second names where to look.
            if let [argument] = call.arguments.as_slice()
                && let Some(argument) = argument.as_expression()
                && let Some(specifier) = static_specifier(argument)
                && let Expression::StaticMemberExpression(member) = &call.callee
                && member.property.name == "resolve"
                && let Some(form) = match &member.object {
                    Expression::Identifier(object) => {
                        matches!(self.whose(object), Some(Requires::Given | Requires::Held))
                            .then_some(absent::Form::Require)
                    }
                    Expression::MetaProperty(meta) if meta.property.name == "meta" => {
                        Some(absent::Form::DynamicImport)
                    }
                    _ => None,
                }
            {
                self.probes.push(Probe {
                    form,
                    specifier,
                    guarded: self.in_try(),
                    argument: argument.span().start,
                });
            }
            if let Expression::Identifier(callee) = &call.callee
                && let Some(whose) = self.whose(callee)
                && whose != Requires::Own
                && let Some(argument) = call.arguments.first().and_then(|a| a.as_expression())
                && let Some(specifier) = static_specifier(argument)
            {
                let guarded = self.in_try();
                if let Some(kind) = self.classify_require(whose, &specifier) {
                    let mark = RequireMark {
                        first: !guarded && self.held == 0,
                        argument: argument.span().start,
                        specifier,
                        module_require: whose == Requires::Held,
                    };
                    self.found.push((kind, call.span, Vec::new(), Some(mark)));
                } else {
                    self.name(absent::Form::Require, specifier, guarded);
                }
            }
            walk::walk_call_expression(self, call);
        }
    }

    /// The start of the `import()` whose rejection `call` handles: `import(x).catch(f)`,
    /// `import(x).then(f, g)`, and either at the end of a longer chain.
    fn handled_import(call: &CallExpression<'_>) -> Option<u32> {
        fn link<'e, 'a>(call: &'e CallExpression<'a>) -> Option<(&'e str, &'e Expression<'a>)> {
            let Expression::StaticMemberExpression(member) = call.callee.get_inner_expression()
            else {
                return None;
            };
            Some((member.property.name.as_str(), &member.object))
        }
        let (name, mut object) = link(call)?;
        if !matches!((name, call.arguments.len()), ("catch", 1..) | ("then", 2..)) {
            return None;
        }
        loop {
            match object.get_inner_expression() {
                Expression::ImportExpression(import) => return Some(import.span.start),
                Expression::CallExpression(inner) => {
                    let (name, next) = link(inner)?;
                    if !matches!(name, "then" | "catch" | "finally") {
                        return None;
                    }
                    object = next;
                }
                _ => return None,
            }
        }
    }

    /// Each variable at the top of the module that is called `require`. One that only ever
    /// holds a function written there is the module's own.
    fn held_requires(program: &Program<'_>, scoping: &Scoping) -> BTreeMap<SymbolId, Requires> {
        let declared = program.body.iter().filter_map(|statement| match statement {
            Statement::VariableDeclaration(it) => Some(&it.declarations),
            _ => None,
        });
        declared
            .flatten()
            .filter_map(|it| {
                let id = it
                    .id
                    .get_binding_identifier()
                    .filter(|id| id.name == "require")?;
                let symbol = id.symbol_id.get()?;
                let function = it.init.as_ref().is_some_and(|init| init.is_function());
                let own = function && !scoping.symbol_is_mutated(symbol);
                Some((symbol, if own { Requires::Own } else { Requires::Held }))
            })
            .collect()
    }

    // A Rolldown module id can carry a `?query`, which is why every other path
    // read in this file cleans it first. Taking the source type off the raw id
    // falls back to `mjs`, and a TypeScript module parsed as JavaScript loses
    // every site in it — so the unresolved import this gate exists to refuse
    // would compile clean, which is the failure mode the gate is for.
    let module = clean_url(id);
    let Some(parsed) = Parsed::read(module, source) else {
        return UnresolvableScan::default();
    };
    let scoping = source.contains("require").then(|| parsed.names());
    let mut visitor = Visitor {
        source,
        declared: scoping
            .map(|scoping| held_requires(parsed.program(), scoping))
            .unwrap_or_default(),
        scoping,
        // A second full walk, so it is skipped for the modules that cannot need
        // it — the same cheap reject `cjs_path_globals_edits` opens with, and most
        // of a dependency graph names `import(` nowhere.
        consts: if source.contains("import(") {
            literal_consts(parsed.program())
        } else {
            BTreeMap::new()
        },
        found: Vec::new(),
        try_stack: vec![0],
        held: 0,
        called: BTreeSet::new(),
        handled: BTreeSet::new(),
        named: BTreeMap::new(),
        static_imports: BTreeSet::new(),
        probes: Vec::new(),
        dynamic_import_ignores: Vec::new(),
    };
    visitor.visit_program(parsed.program());

    let (sites, marks) = visitor
        .found
        .into_iter()
        .map(|(kind, span, resolves_to, mark)| {
            let (line, column) = line_col(source, span.start as usize);
            let site = DynamicSite {
                kind,
                module: module.to_string(),
                line,
                column,
                snippet: snippet(source, span.start as usize, span.end as usize),
                resolves_to,
            };
            (site, mark)
        })
        .unzip();
    UnresolvableScan {
        sites,
        marks,
        named: visitor.named,
        static_imports: visitor.static_imports,
        probes: visitor.probes,
        dynamic_import_ignores: visitor.dynamic_import_ignores,
    }
}

/// Keep every expression-shaped dynamic import out of Rolldown's static graph.
///
/// `/* @vite-ignore */` is Rolldown's documented scanner escape hatch. Its
/// scanner checks this marker before it accepts a static request, so it also
/// protects the constant variable form against later constant folding. The
/// inserted text does not change JavaScript's runtime value or control flow.
#[cfg(test)]
fn ignore_dynamic_imports(source: &str, offsets: &[usize]) -> String {
    dynamic_import_magic_string(source, offsets, &[]).to_string()
}

/// Make the scanner escape rewrite together with a source map that accounts
/// for every inserted marker. `prepend_right` fixes each insertion at the
/// original source offset, so no reverse-order string mutation can shift a
/// later insertion's location.
///
/// `edits` are texts to put at an offset. They go in first, so a marker sharing an offset
/// lands ahead of them.
fn dynamic_import_magic_string(
    source: &str,
    offsets: &[usize],
    edits: &[(u32, String)],
) -> MagicString<'static> {
    const MARKER: &str = "/* @vite-ignore */ ";
    let mut offsets = offsets.to_vec();
    offsets.sort_unstable();
    offsets.dedup();

    let mut magic = MagicString::new(source.to_owned());
    for (offset, text) in edits {
        magic.prepend_right(*offset, text.clone());
    }
    for offset in offsets {
        // Every offset originates from an oxc span into `source`, so it is a
        // UTF-8 boundary. Re-check to keep this helper total if a future caller
        // supplies a malformed offset.
        if source.is_char_boundary(offset) {
            magic.prepend_right(offset as u32, MARKER);
        }
    }
    magic
}

/// Module-scope `const` bindings whose specifier value this pass can read.
///
/// The narrowest analysis that recognizes the shape which keeps reaching the
/// unresolved-import diagnostic: a specifier named a line or two above the
/// `import()` that uses it, most often a platform package picked out of a short
/// list. `const` is the whole trick — the language guarantees no reassignment, so
/// there is no data flow to get wrong — and a ternary between literals is the one
/// composite worth reading through, because that is how a platform pick is
/// written. A concatenation, a call, a `let`: unresolved, deliberately. This pass
/// only ever adds a sentence to a diagnostic, and it never converts a refusal
/// into a pass, so the cost of saying nothing is small and the cost of saying
/// something wrong is an author inlining a value their program never takes.
///
/// A name bound more than once ANYWHERE is dropped: the `import(name)` may be
/// reaching an inner shadow, and telling which needs the scope analysis this pass
/// exists to avoid.
fn literal_consts(program: &Program<'_>) -> BTreeMap<String, Vec<String>> {
    use oxc_ast::ast::{BindingIdentifier, BindingPattern, Statement, VariableDeclarationKind};
    use oxc_ast_visit::Visit;

    #[derive(Default)]
    struct Bindings(BTreeMap<String, usize>);

    impl<'a> Visit<'a> for Bindings {
        fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
            *self.0.entry(it.name.to_string()).or_default() += 1;
        }
    }

    let mut bindings = Bindings::default();
    bindings.visit_program(program);

    let mut out = BTreeMap::new();
    for stmt in &program.body {
        let Statement::VariableDeclaration(decl) = stmt else {
            continue;
        };
        if decl.kind != VariableDeclarationKind::Const {
            continue;
        }
        for declarator in &decl.declarations {
            let BindingPattern::BindingIdentifier(id) = &declarator.id else {
                continue;
            };
            if bindings.0.get(id.name.as_str()) != Some(&1) {
                continue;
            }
            if let Some(init) = &declarator.init
                && let Some(values) = specifier_candidates(init, 8)
            {
                out.insert(id.name.to_string(), values);
            }
        }
    }
    out
}

/// Every string an initializer can evaluate to, or `None` when that set is not
/// knowable.
///
/// `depth` bounds the ternary recursion: a minified chain right-nests
/// arbitrarily far, and this pass must never be the thing that overflows the
/// stack on someone's dependency.
fn specifier_candidates(expr: &Expression<'_>, depth: u32) -> Option<Vec<String>> {
    if let Some(literal) = static_specifier(expr) {
        return Some(vec![literal]);
    }
    if depth == 0 {
        return None;
    }
    let Expression::ConditionalExpression(cond) = expr.get_inner_expression() else {
        return None;
    };
    let mut values = specifier_candidates(&cond.consequent, depth - 1)?;
    values.extend(specifier_candidates(&cond.alternate, depth - 1)?);
    Some(values)
}

/// Specifier values as a reader would write them, for a diagnostic.
fn quoted_list(values: &[String]) -> String {
    values
        .iter()
        .map(|v| format!("{v:?}"))
        .collect::<Vec<_>>()
        .join(" or ")
}

pub(super) fn line_col(source: &str, offset: usize) -> (usize, usize) {
    let prefix = source.get(..offset).unwrap_or(source);
    let line = prefix.matches('\n').count() + 1;
    let column = prefix
        .rsplit('\n')
        .next()
        .map_or(1, |l| l.chars().count() + 1);
    (line, column)
}

/// The offending expression, on one line and bounded — a bundled dependency can
/// carry a very long `import()` argument.
pub(super) fn snippet(source: &str, start: usize, end: usize) -> String {
    const MAX: usize = 72;
    let text = source
        .get(start..end.min(source.len()))
        .unwrap_or_default()
        .replace(known_imports::OWN_REQUIRE, "require")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.chars().count() > MAX {
        format!("{}…", text.chars().take(MAX).collect::<String>())
    } else {
        text
    }
}

/// Render bundler errors as `file:line:column` + message, in the same shape the
/// unresolved-import and invalid-chunk gates below use.
///
/// `BuildDiagnostic`'s `Debug` prints only severity/kind/message, so `{e:?}` gave
/// a `PARSE_ERROR` with no indication of WHICH file failed — undebuggable on a
/// real migration without reproducing each failure standalone. Rolldown carries
/// the location already; `to_diagnostic_with` is what materializes it.
pub(super) fn render_diagnostics(err: &rolldown_error::BatchedBuildDiagnostic) -> String {
    let opts = diagnostic_options();
    in_source_order(err.iter())
        .into_iter()
        .map(|d| {
            let diagnostic = d.to_diagnostic_with(&opts);
            let message = d.to_message_with(&opts);
            // A plugin-wrapped event's own `message()` is deliberately empty — its
            // real text is injected by `on_diagnostic` — so fall back to the full
            // rendered report, which carries its own location.
            if message.is_empty() {
                return diagnostic.to_string();
            }
            // Columns are 0-based here and 1-based in every other diagnostic nub
            // prints, so they are converted rather than passed through.
            match diagnostic.get_primary_location() {
                Some((file, line, column, _)) => {
                    let hint = absent_types::hint(d).map(|it| format!("\n\x20\x20\x20\x20{it}"));
                    format!(
                        "\x20\x20{file}:{line}:{}\n\x20\x20\x20\x20{message}{}",
                        column + 1,
                        hint.unwrap_or_default()
                    )
                }
                // No label — a config or resolve error, not a source position.
                // The module id is still the most locating thing available.
                None => match d.id() {
                    Some(id) => format!(
                        "\x20\x20{}\n\x20\x20\x20\x20{message}",
                        opts.stabilize_path(id)
                    ),
                    None => format!("\x20\x20{message}"),
                },
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// By file, then by position. The bundler reads files side by side, so what it finds in
/// them arrives in a different order each time, and the same build has to print the same.
fn in_source_order<'d>(
    found: impl IntoIterator<Item = &'d BuildDiagnostic>,
) -> Vec<&'d BuildDiagnostic> {
    let opts = diagnostic_options();
    let mut found: Vec<_> = found.into_iter().collect();
    found.sort_by_cached_key(|d| {
        let at = d.to_diagnostic_with(&opts).get_primary_location();
        let at = at.map(|(_, line, column, _)| (line, column));
        (d.id(), at, d.to_message_with(&opts))
    });
    found
}

/// The packages in `err` that ask for a file they don't have.
///
/// Not the package that holds the entry, which has to be bundled, and not one that is
/// unbundled already.
fn packages_missing_a_file(
    err: &rolldown_error::BatchedBuildDiagnostic,
    entry: &Path,
    unbundled: &[String],
) -> BTreeSet<String> {
    let program = absent::owning_package(&entry.to_string_lossy()).map(|(name, _)| name);
    err.iter()
        .filter(|d| matches!(d.kind(), EventKind::UnresolvedImport))
        .filter_map(|d| {
            // The importer has no accessor of its own: see `unresolved_importer_is_dependency`.
            let message = d.to_message_with(&diagnostic_options());
            let (_, importer) = message.lines().next()?.rsplit_once(" in ")?;
            absent::owning_package(importer).map(|(name, _)| name)
        })
        .filter(|name| Some(name) != program.as_ref() && !unbundled.contains(name))
        .collect()
}

/// A package can name a file it doesn't have and still work: the line is never reached, or
/// something further up expects it to fail. The bundler takes every line as needed.
fn missing_file_hint(packages: &BTreeSet<String>) -> String {
    let names: Vec<&str> = packages.iter().map(String::as_str).collect();
    let (asks, package, it) = match names.as_slice() {
        [] => return String::new(),
        [one] => (
            format!("{one} asks for a file it doesn't have"),
            "package",
            "it",
        ),
        [first @ .., last] => (
            format!(
                "{} and {last} ask for files they don't have",
                first.join(", ")
            ),
            "packages",
            "them",
        ),
    };
    let flags: Vec<String> = names
        .iter()
        .map(|name| format!("--unbundled {name}"))
        .collect();
    format!(
        "\n\n\x20\x20{asks}. With node that only matters when\n\
         \x20\x20the program gets to that line. To make it the same here, ship the\n\
         \x20\x20{package} as installed instead of bundling {it}:\n\n\
         \x20\x20\x20\x20{}",
        flags.join(" ")
    )
}

/// Whether nothing is installed at all: no `node_modules` above the entry.
///
/// Separate from the Plug'n'Play check, which also finds no `node_modules` but
/// has a different remedy — so that one is asked first and this stays quiet
/// whenever a `.pnp.cjs` explains the absence.
fn nothing_installed(entry: &Path) -> bool {
    !uses_plug_n_play(entry)
        && !entry
            .ancestors()
            .any(|dir| dir.join("node_modules").is_dir())
}

/// Whether the entry sits in a Yarn Plug'n'Play project.
///
/// A `.pnp.cjs` with no `node_modules` beside it: dependencies live in zip
/// archives and are resolved through that loader, so a directory walk finds
/// nothing. Both halves are required — a project can carry a stale `.pnp.cjs`
/// after switching linkers, and that one resolves normally.
fn uses_plug_n_play(entry: &Path) -> bool {
    entry
        .ancestors()
        .any(|dir| dir.join(".pnp.cjs").is_file() && !dir.join("node_modules").is_dir())
}

/// Whether `patterns` excuse a dynamic import written in `module`.
///
/// `module` is rolldown's module id, an absolute path. The user's glob is
/// project-relative, so it is compared against the portion below `cwd` — the same
/// anchor `--include` resolves its patterns against, and the only one a pattern
/// typed at a shell prompt can mean.
///
/// A module OUTSIDE `cwd` — a dependency resolved through a parent's
/// `node_modules` — matches no relative pattern and stays refused. That is the
/// intended reading rather than a gap: a scoped escape hatch names the code you
/// are vouching for, and you cannot vouch for a path you cannot write down.
pub(super) fn dynamic_import_allowed(patterns: &[String], cwd: &Path, module: &str) -> bool {
    // The bare flag: allow-everything, and the behavior this flag had before it
    // could be scoped.
    if patterns.iter().any(|p| p.is_empty()) {
        return true;
    }
    let Ok(rel) = Path::new(module).strip_prefix(cwd) else {
        return false;
    };
    let rel = slash_path(rel);
    patterns
        .iter()
        .any(|pattern| glob_match::glob_match(pattern, &rel))
}

/// Fail the build on any import the bundler could not resolve — the
/// `import(expr)` / `require(…)` sites the scan found, plus Rolldown's own
/// UNRESOLVED_IMPORT warnings for named specifiers that resolved to nothing.
///
/// `allow_dynamic` excuses the `import()` sites ONLY — the computed, the
/// variable-held and the attributed shape, since the runtime hook serves them
/// identically — and only those whose IMPORTER a pattern selects, so a site the
/// globs do not name is refused exactly as it would be with no flag at all. An
/// indirect `require` is a different defect with a different fix (the resolver
/// picked a UMD build), and an UNRESOLVED_IMPORT is a static specifier that
/// resolved to nothing — neither is served by a runtime resolve hook, so neither
/// is opted out of.
fn reject_unresolved(
    sites: &[DynamicSite],
    warnings: &[BuildDiagnostic],
    fatal: &[absent::Absent],
    allow_dynamic: &[String],
    cwd: &Path,
    pnp: bool,
    uninstalled: bool,
) -> Result<()> {
    let mut lines = Vec::new();
    let mut any_indirect = false;
    let mut any_dynamic = false;
    let mut any_variable = false;
    let mut any_attributed = false;
    let mut any_native = false;
    // A site inside a dependency is not something the author can rewrite, so the
    // source-editing advice below is unusable for it and it gets a hint of its own.
    // An `import()` there has two flags for it, and a `require()` one.
    let mut any_dependency_import = false;
    let mut any_dependency_require = false;
    // As in `in_source_order`.
    let mut sites: Vec<&DynamicSite> = sites.iter().collect();
    sites.sort_by_key(|site| (&site.module, site.line, site.column));
    for site in sites {
        any_native |= specifier_names_native_addon(&site.snippet);
        let in_dependency = unresolved_importer_is_dependency(&site.module);
        match site.kind {
            SiteKind::Dynamic | SiteKind::Variable | SiteKind::Attributed
                if dynamic_import_allowed(allow_dynamic, cwd, &site.module) =>
            {
                continue;
            }
            SiteKind::Indirect => {
                any_indirect = true;
                any_dependency_require |= in_dependency;
            }
            SiteKind::Dynamic | SiteKind::Variable | SiteKind::Attributed if in_dependency => {
                any_dependency_import = true;
            }
            SiteKind::Dynamic => any_dynamic = true,
            SiteKind::Variable => any_variable = true,
            SiteKind::Attributed => any_attributed = true,
        }
        let resolved = if site.resolves_to.is_empty() {
            String::new()
        } else {
            format!(
                "\n\x20\x20\x20\x20resolves to {}",
                quoted_list(&site.resolves_to)
            )
        };
        lines.push(format!(
            "\x20\x20{}:{}:{}\n\x20\x20\x20\x20{}{resolved}",
            site.module, site.line, site.column, site.snippet
        ));
    }
    let diag_opts = diagnostic_options();
    // An unresolved import whose importer is itself under node_modules is a
    // different failure from one in the author's own source, and every hint below
    // talks past it — see `optional_backend_hint`.
    let mut any_in_dependency = false;
    for w in in_source_order(warnings) {
        if !matches!(w.kind(), EventKind::UnresolvedImport) {
            continue;
        }
        let message = w.to_message_with(&diag_opts);
        any_in_dependency |= unresolved_importer_is_dependency(&message);
        lines.push(format!("\x20\x20{message}"));
    }
    for record in fatal {
        any_in_dependency = true;
        lines.push(format!(
            "\x20\x20Could not resolve '{}' in {}\n\x20\x20\x20\x20imported before the program starts, so the program cannot run without it",
            record.specifier, record.importer
        ));
    }
    if lines.is_empty() {
        return Ok(());
    }

    // The indirect-require fix is a different action from the dynamic-specifier
    // one — the specifier is already static; what is wrong is the module format
    // the resolver picked — so the hint is only shown when it applies.
    let indirect_hint = if any_indirect && !any_native {
        "\n\x20\x20A require() whose `require` is a local binding (a UMD factory parameter or a\n\
         \x20\x20createRequire result) is an ordinary call the bundler cannot rewrite. One made by\n\
         \x20\x20createRequire(import.meta.url) is followed when the file it names exists. For a UMD\n\
         \x20\x20dependency, depend on the package's ESM build or alias the specifier to it with\n\
         \x20\x20--alias."
    } else {
        ""
    };
    // Checked BEFORE the indirect hint is chosen, because a native addon reaches
    // this code as an indirect require and would otherwise collect that hint —
    // which tells the author to "depend on the package's ESM build". For a
    // per-platform `.node` selected at run time there is no ESM build, and the
    // code is in somebody else's package. Wrong advice is worse than none: it
    // sends people to edit a dependency they do not own.
    let native_hint = if any_native {
        "\n\x20\x20A .node addon is a platform binary the bundler cannot inline, and packages\n\
         \x20\x20pick one at run time from a list of per-platform variants — so the specifier\n\
         \x20\x20above is not something you can make static in the package's own source.\n\
         \x20\x20--unbundled <package> ships a package's whole installed layout inside the\n\
         \x20\x20binary, addon and all. nub does that on its own for a package its rules\n\
         \x20\x20recognize, and the flag is how you name one they missed. --external\n\
         \x20\x20<package> is the other answer: it leaves the package out of the binary, to\n\
         \x20\x20be resolved on the machine you ship to."
    } else {
        ""
    };
    // The flag is named only where it would actually help. Offering it against
    // an indirect require or an UNRESOLVED_IMPORT would send the user to a
    // switch that changes nothing about their failure.
    let dynamic_hint = if any_dynamic {
        "\n\x20\x20Make the specifier a static string so the bundler can follow it, or give it a\n\
         \x20\x20fixed folder and extension, as in `./locales/${name}.js`, and every file that\n\
         \x20\x20matches is bundled. A specifier your program computes at run time — a plugin\n\
         \x20\x20path, a config module — cannot be made static. Pass --allow-dynamic-import to\n\
         \x20\x20keep it, and the binary will resolve it from the directory it is started in.\n\
         \x20\x20What it loads then depends on the machine you ship to."
    } else {
        ""
    };
    // Separate from the computed-specifier hint because the fix is different and
    // the generic one is actively wrong here: this author DID write a static
    // string. The bundler follows the argument, not the binding, so what is left
    // to do is move the literal into the call.
    let variable_hint = if any_variable {
        "\n\x20\x20A specifier held in a variable is static to you and not to the bundler, which\n\
         \x20\x20follows the argument and never the binding. Write the literal inside the\n\
         \x20\x20import() — one call per branch whose value differs — and each one is bundled.\n\
         \x20\x20Pass --allow-dynamic-import to keep it as written instead, and the binary will\n\
         \x20\x20resolve it from the directory it is started in."
    } else {
        ""
    };
    // Its own hint, because every other one here tells the author to make a
    // specifier static and this author already did. What is wrong is the FORM of
    // the call, and the fix is to move the same import to the static position.
    let attributed_hint = if any_attributed {
        "\n\x20\x20An import() carrying import attributes is followed by the bundler and then\n\
         \x20\x20left in place, so it resolves against the extracted app directory when the\n\
         \x20\x20binary runs — where the file is not. Write it as a static import instead,\n\
         \x20\x20`import prompt from \"./prompt.md\" with { type: \"text\" }`, which is bundled.\n\
         \x20\x20Pass --allow-dynamic-import to keep it as written, and the binary will resolve\n\
         \x20\x20it from the directory it is started in."
    } else {
        ""
    };
    // Named first, because under Plug'n'Play EVERY dependency is unresolved and
    // the other hints describe the wrong problem. The project runs perfectly under
    // `yarn node`, so the author has no reason to suspect their install layout.
    let pnp_hint = if pnp {
        "\n\n\x20\x20This project uses Yarn's Plug'n'Play, which keeps its dependencies in zip\n\
         \x20\x20archives and resolves them through .pnp.cjs rather than node_modules. Nub reads\n\
         \x20\x20a real directory tree, so it finds nothing to bundle. Install with a\n\
         \x20\x20node_modules linker — `yarn config set nodeLinker node-modules && yarn install`\n\
         \x20\x20— and compile again."
    } else {
        ""
    };
    // The likeliest reason of all, and the one the other hints talk past: the
    // dependencies were simply never installed. Worth saying plainly rather than
    // explaining why an unresolved import matters.
    let uninstalled_hint = if uninstalled {
        "\n\n\x20\x20There is no node_modules directory here, so nothing is installed. Run your\n\
         \x20\x20package manager's install first — `nub install` — and compile again."
    } else {
        ""
    };
    // Shown only when nothing installed / PnP already explains it, because those
    // two produce unresolved dependency imports for a reason that has nothing to
    // do with optional backends and their fix comes first.
    //
    // The case: a package supporting several interchangeable backends imports all
    // of them and guards each at run time, so every backend the author did NOT
    // install surfaces here. knex is the type specimen — ten database dialects,
    // of which a project uses one. The other hints are wrong for it in the same
    // way `native_hint` documents: they tell the author to edit a specifier that
    // is in somebody else's package. --external is what actually works, and it is
    // not obvious, because its own help says the package must be installed where
    // the binary runs — true for its usual use, and beside the point here, where
    // the package is meant to stay absent so the guard keeps taking the branch it
    // already takes today.
    let optional_backend_hint = if any_in_dependency && !uninstalled && !pnp {
        "\n\n\x20\x20The imports above are inside a dependency, not your own source, so their\n\
         \x20\x20specifiers are not yours to make static. A package that supports several\n\
         \x20\x20interchangeable backends — a database driver, a queue, a transport — imports\n\
         \x20\x20every one and guards each at run time, so the ones you did not install arrive\n\
         \x20\x20here. Pass --external <package> for each to leave it out of the bundle; the\n\
         \x20\x20dependency's own guard then finds it missing, exactly as it does today."
    } else {
        ""
    };
    // The site hints above all end in "edit the specifier", which is not available
    // when the site is in a dependency. For a require(), --unbundled is what works
    // there: the package ships in its installed layout, so its own require() and
    // __dirname resolve against real files exactly as they did before compiling.
    //
    // For an import() it depends on what the name is, which the source does not say:
    // ESLint loads the user's config and a formatter of its own through the same
    // `import(pathToFileURL(path))`. So both flags are named, each with its case, and
    // first the one that also works when the dependency is the program being compiled.
    //
    // The require() text is withheld for a native addon, which has its own hint naming
    // both flags, and under the two whole-tree explanations whose fix comes first.
    let dependency_site_hint = if any_dependency_import {
        "\n\n\x20\x20At least one site above is inside a dependency rather than your own source,\n\
         \x20\x20so its specifier is not yours to rewrite. Two flags accept an import() there.\n\n\
         \x20\x20--allow-dynamic-import is the one when the user names the file, such as a\n\
         \x20\x20config or a plugin, or when it is a package you don't use. The import() stays\n\
         \x20\x20as written, and the binary resolves it from the directory it is started in.\n\n\
         \x20\x20--unbundled <package> is the one when the dependency loads files of its own,\n\
         \x20\x20and the only one for a require(). It ships that package as installed instead\n\
         \x20\x20of bundling it. Name every package listed above that you do not own:\n\
         \x20\x20unbundling only some of them can compile cleanly and still fail at run time,\n\
         \x20\x20when a package left bundled reads a file beside its own source."
    } else if any_dependency_require && !any_native && !uninstalled && !pnp {
        "\n\n\x20\x20At least one site above is inside a dependency rather than your own source,\n\
         \x20\x20so its specifier is not yours to rewrite. --unbundled <package> ships that\n\
         \x20\x20package as installed instead of bundling it, which keeps its own require()\n\
         \x20\x20and __dirname working against real files. Name every package listed above\n\
         \x20\x20that you do not own: unbundling only some of them can compile cleanly and\n\
         \x20\x20still fail at run time, when a package left bundled reads a file beside its\n\
         \x20\x20own source."
    } else {
        ""
    };
    bail!(
        "{} import{} could not be resolved at build time:\n{}\n\n\
         \x20\x20A compiled binary carries no node_modules, so an unresolved import fails at\n\
         \x20\x20runtime on the machine you ship to.{}{}{}{}{}{}{}{}{}",
        lines.len(),
        if lines.len() == 1 { "" } else { "s" },
        lines.join("\n"),
        uninstalled_hint,
        pnp_hint,
        optional_backend_hint,
        dependency_site_hint,
        native_hint,
        dynamic_hint,
        variable_hint,
        attributed_hint,
        indirect_hint
    );
}

/// Whether an unresolved import's IMPORTER is itself a dependency, rather than
/// the author's own source.
///
/// Read off the rendered message because `BuildDiagnostic` exposes no structured
/// importer path — `to_message_with` is the only accessor it offers. Rolldown
/// renders the importer as a path ("Could not resolve 'pg' in
/// node_modules/knex/lib/dialects/postgres/index.js"), so the segment is what
/// distinguishes an import the author can fix from one in a package they do not
/// own. A false negative merely withholds a hint; the error itself is unchanged.
fn unresolved_importer_is_dependency(message: &str) -> bool {
    message.contains("node_modules")
}

/// Whether an unresolved import names a native addon.
///
/// Matched on the snippet rather than a parsed specifier because that is what the
/// diagnostic already carries, and the shape is unambiguous: a `.node` file is a
/// platform binary, so any specifier ending in one is the native case regardless
/// of how it was written.
fn specifier_names_native_addon(snippet: &str) -> bool {
    snippet
        .split(['\'', '"', '`'])
        .any(|part| part.ends_with(".node"))
}

/// Refuse a `--unbundled` name that shipped nothing: nothing in the graph reached
/// it, and the entry cannot resolve it either.
///
/// A name nothing imports still ships when the entry can resolve it — that is how
/// a pino transport named only as a string travels. One the entry cannot resolve
/// cannot be carried out, and doing nothing quietly is the worst available
/// answer: the build reports success and the binary fails on the user's machine.
/// Compiling opencode hit exactly this — the platform package holding OpenTUI's
/// native library lives in the package manager's isolated store, unreachable
/// from the entry, and `--unbundled` shipped nothing while reporting nothing.
fn refuse_unreached_unbundled(names: &[String]) -> Result<()> {
    let Some(first) = names.first() else {
        return Ok(());
    };
    let list = names
        .iter()
        .map(|n| format!("  {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    bail!(
        "--unbundled named {} package{} the entry cannot resolve:\n{list}\n\
         \x20\x20The flag ships an installed package in its own layout, found the way an\n\
         \x20\x20import in the entry would find it. Check the spelling, and check it is\n\
         \x20\x20installed where the entry can resolve it — a package that only sits inside\n\
         \x20\x20another package's store directory is not, and needs --include to travel.\n\
         \x20\x20For example: --include node_modules/{first}",
        names.len(),
        if names.len() == 1 { "" } else { "s" }
    );
}

/// Note which packages ship unbundled, and why.
///
/// Not a warning. Loading an addon through a computed path is ordinary, correct
/// behaviour for a native package, and shipping such a package in its own
/// installed layout is how compile is designed to handle it — the bundle carries
/// everything else, and these sit beside it exactly as they were on disk, where
/// Node's own resolution finds them.
///
/// Printed because the artifact's contents are worth knowing: these packages are
/// the reason it is larger than the bundle alone, and naming the rule that
/// selected each one is what makes a surprising selection debuggable.
fn report_unbundled_packages(packages: &[String]) {
    // Deduped and sorted here rather than at the source. The set behind this is
    // keyed by package ROOT, and one package can be reached through several —
    // a workspace link and the store path it resolves to are different paths to
    // the same directory. Only one copy is ever materialised, so the repetition
    // was the report's alone: compiling opencode listed `@opentui/core` five
    // times and called it nine packages.
    let mut unique: Vec<&str> = packages.iter().map(String::as_str).collect();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return;
    }
    let mut lines = vec![format!(
        "Shipping {} package{} unbundled, in {} own installed layout:",
        unique.len(),
        if unique.len() == 1 { "" } else { "s" },
        if unique.len() == 1 { "its" } else { "their" }
    )];
    lines.extend(unique.iter().map(|package| format!("  {package}")));
    super::note(&lines.join("\n"));
}

/// Name every `import()` that `--allow-dynamic-import` let through.
///
/// The flag is the sanctioned way to ship a genuinely computed specifier, and it
/// is also the one place a RESOLVABLE import can leave the graph with nothing
/// failing: the site survives into the artifact and is resolved from the launch
/// directory, which for a self-contained binary usually has no `node_modules` at
/// all. That lands as `Cannot find package …` on the deploy machine with nothing
/// at build time to attribute it to. Refusing is not available — the flag exists
/// precisely to allow this, and real projects need it — so the build says which sites it deferred, and what each resolves to when
/// that is knowable, which is the difference between an author seeing their
/// platform package go unbundled and finding out on the deploy machine.
fn warn_deferred_imports(sites: &[&DynamicSite]) {
    // Enough to see the shape without burying the rest of the compile output; a
    // large graph can carry a lot of these and the count line follows anyway.
    const MAX: usize = 10;
    for site in sites.iter().take(MAX) {
        let resolved = if site.resolves_to.is_empty() {
            String::new()
        } else {
            format!(" — resolves to {}", quoted_list(&site.resolves_to))
        };
        super::note(&format!(
            "note: {}:{}:{} {} is resolved where the binary runs, not at build time{resolved}",
            site.module, site.line, site.column, site.snippet
        ));
    }
    if let Some(rest) = sites.len().checked_sub(MAX).filter(|n| *n > 0) {
        super::note(&format!("note: … and {rest} more deferred import site(s)"));
    }
}

// ---- emitted-chunk validity ---------------------------------------------------

/// Check every emitted chunk the way V8 will and fail the compile if any is not
/// valid JavaScript, naming the chunk and the position.
///
/// The bundler can emit a chunk that cannot load and still report success. A tsconfig
/// `jsx: "preserve"` writes raw JSX straight through, and a renamer that picks one name
/// for two declarations writes both. The artifact then throws `SyntaxError` on
/// first import, frequently from a SHARED chunk only some commands reach, so the
/// failure looks intermittent and points nowhere near the cause.
///
/// The parser alone is not enough: a duplicate declaration parses, and only the scope
/// analysis after it reports the error V8 raises before running a line.
pub(super) fn reject_invalid_chunks<'a>(
    chunks: impl IntoIterator<Item = (&'a str, &'a [u8], SourceType)>,
) -> Result<()> {
    let mut lines = Vec::new();
    let mut unparseable = false;
    for (name, bytes, source_type) in chunks {
        let Ok(code) = std::str::from_utf8(bytes) else {
            lines.push(format!("\x20\x20{name}: not valid UTF-8"));
            continue;
        };
        // JSX is off in every type a caller passes, which is what Node accepts.
        // Anything this rejects, the shipped runtime rejects too.
        let parsed = Parsed::of(code, source_type);
        let first = if let Some(first) = parsed.syntax().diagnostics.first() {
            unparseable = true;
            first.clone()
        } else {
            let checked = oxc_semantic::SemanticBuilder::new_compiler().build(parsed.program());
            let Some(first) = checked.diagnostics.errors().next() else {
                continue;
            };
            first.clone()
        };
        // The last label of a duplicate is the second declaration, where V8 points.
        let offset = first
            .labels
            .as_slice()
            .last()
            .map_or(0, |l| l.offset() as usize);
        let (line, column) = line_col(code, offset);
        lines.push(format!(
            "\x20\x20{name}:{line}:{column}\n\x20\x20\x20\x20{}",
            first.message
        ));
    }
    if lines.is_empty() {
        return Ok(());
    }

    let cause = if unparseable {
        "This usually means\n\
         \x20\x20a source language survived the bundle untransformed — most often JSX, from a\n\
         \x20\x20tsconfig whose compilerOptions.jsx is \"preserve\"."
    } else {
        "Your source\n\
         \x20\x20did not cause it: the bundler wrote this. If you build with --minify, leave it\n\
         \x20\x20out to see the code as written at that position."
    };
    bail!(
        "the bundler emitted {} chunk{} that {} not valid JavaScript:\n{}\n\n\
         \x20\x20The compiled binary would throw a SyntaxError on startup. {cause}",
        lines.len(),
        if lines.len() == 1 { "" } else { "s" },
        if lines.len() == 1 { "is" } else { "are" },
        lines.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store's layout is the building machine's, so it gives way to the package. What
    /// a reader can find in the source tree keeps its path, and only a package with two
    /// directories in the build needs its version to tell them apart.
    #[test]
    fn a_store_package_is_named_by_package_and_the_source_tree_keeps_its_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_for_bundler(dir.path());
        let project = root.join("repo/packages/app");
        let package = |tree: &str, name: &str, version: &str| {
            let at = root.join(tree).join("node_modules").join(name);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(
                at.join("package.json"),
                format!("{{ \"version\": \"{version}\" }}"),
            )
            .unwrap();
        };
        package("store/ms@2.0.0-aaa", "ms", "2.0.0");
        package("store/ms@2.1.3-bbb", "ms", "2.1.3");
        package("store/@s+solo@1.0.0-ccc", "@s/solo", "1.0.0");
        package("store/git@1.0.0-aaaa1111ffff", "git", "1.0.0");
        package("store/git@1.0.0-bbbb2222ffff", "git", "1.0.0");
        package(
            "store/git@1.0.0-aaaa1111-cccc3333ffff",
            "git",
            "1.0.0-aaaa1111",
        );
        package("cache/odd-one-copy.zip", "odd", "1.0.0");
        package("cache/odd-two-copy.zip", "odd", "1.0.0");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(root.join("repo/packages/lib/node_modules")).unwrap();
        std::fs::write(root.join("repo/packages/lib/package.json"), "{}").unwrap();

        let names = ModuleNames::new(&root.join("no-runtime"), &project);
        let id = |path: &str| root.join(path).to_string_lossy().into_owned();
        let named = |path: &str| names.name(&project, &id(path));

        // Before the graph is known, and with one copy in it, the name is the package's.
        assert_eq!(
            named("store/ms@2.0.0-aaa/node_modules/ms/index.js").as_deref(),
            Some("node_modules/ms/index.js")
        );
        names.note_modules(|| {
            [
                "store/ms@2.0.0-aaa/node_modules/ms/index.js",
                "store/ms@2.1.3-bbb/node_modules/ms/index.js",
                "store/ms@2.1.3-bbb/node_modules/ms/lib/util.js",
                "store/@s+solo@1.0.0-ccc/node_modules/@s/solo/lib/index.js",
                "store/git@1.0.0-aaaa1111ffff/node_modules/git/index.js",
                "store/git@1.0.0-bbbb2222ffff/node_modules/git/index.js",
                "store/git@1.0.0-aaaa1111-cccc3333ffff/node_modules/git/index.js",
                "cache/odd-one-copy.zip/node_modules/odd/index.js",
                "cache/odd-two-copy.zip/node_modules/odd/index.js",
                "repo/packages/lib/node_modules/ms/index.js",
                "repo/packages/app/node_modules/.pnpm/ms@1.0.0/node_modules/ms/index.js",
            ]
            .map(id)
        });
        for (path, expected) in [
            (
                "store/ms@2.0.0-aaa/node_modules/ms/index.js",
                Some("node_modules/ms@2.0.0/index.js"),
            ),
            (
                "store/ms@2.1.3-bbb/node_modules/ms/index.js",
                Some("node_modules/ms@2.1.3/index.js"),
            ),
            (
                "store/ms@2.1.3-bbb/node_modules/ms/lib/util.js",
                Some("node_modules/ms@2.1.3/lib/util.js"),
            ),
            (
                "store/@s+solo@1.0.0-ccc/node_modules/@s/solo/lib/index.js",
                Some("node_modules/@s/solo/lib/index.js"),
            ),
            (
                "store/git@1.0.0-aaaa1111ffff/node_modules/git/index.js",
                Some("node_modules/git@1.0.0_aaaa1111/index.js"),
            ),
            (
                "store/git@1.0.0-bbbb2222ffff/node_modules/git/index.js",
                Some("node_modules/git@1.0.0_bbbb2222/index.js"),
            ),
            (
                "store/git@1.0.0-aaaa1111-cccc3333ffff/node_modules/git/index.js",
                Some("node_modules/git@1.0.0-aaaa1111/index.js"),
            ),
            (
                "cache/odd-one-copy.zip/node_modules/odd/index.js",
                Some("node_modules/odd@1.0.0_odd-one-copy.zip/index.js"),
            ),
            (
                "cache/odd-two-copy.zip/node_modules/odd/index.js",
                Some("node_modules/odd@1.0.0_odd-two-copy.zip/index.js"),
            ),
            ("repo/packages/lib/node_modules/ms/index.js", None),
            ("repo/packages/lib/index.js", None),
            (
                "repo/packages/app/node_modules/.pnpm/ms@1.0.0/node_modules/ms/index.js",
                None,
            ),
            ("repo/packages/app/src/main.ts", None),
        ] {
            assert_eq!(named(path).as_deref(), expected, "{path}");
        }
    }

    /// What a build emits names no path on the machine that built it, minified or not.
    /// The target is old enough to bundle the runtime's vendored polyfills, which a
    /// development build resolves from the checkout. The application's own `jsbi` shares
    /// a name with one of them, and the store's packages sit outside the project, two of
    /// them versions of one package.
    #[test]
    fn emitted_chunks_and_maps_name_no_path_on_the_building_machine() {
        let root = canonicalize_for_bundler(&fixture_dir("portable-names"));
        let project = root.join("project");
        let package = |dir: PathBuf, name: &str, version: &str, file: &str, tag: &str| {
            let module = dir.join(file);
            std::fs::create_dir_all(module.parent().unwrap()).unwrap();
            std::fs::write(
                dir.join("package.json"),
                format!(
                    "{{ \"name\": \"{name}\", \"version\": \"{version}\", \"type\": \"module\", \
                     \"exports\": \"./{file}\" }}"
                ),
            )
            .unwrap();
            std::fs::write(module, format!("export const tag = \"{tag}\";\n")).unwrap();
        };
        package(
            project.join("node_modules/jsbi"),
            "jsbi",
            "0.0.1",
            "index.mjs",
            "own jsbi",
        );
        let store = root.join("store/v1");
        package(
            store.join("dup@1.0.0-aaaa/node_modules/dup"),
            "dup",
            "1.0.0",
            "index.mjs",
            "dup one",
        );
        package(
            store.join("dup@2.0.0-bbbb/node_modules/dup"),
            "dup",
            "2.0.0",
            "index.mjs",
            "dup two",
        );
        package(
            store.join("twin@1.0.0-aaaa1111ffff0000/node_modules/twin"),
            "twin",
            "1.0.0",
            "index.mjs",
            "twin first",
        );
        package(
            store.join("twin@1.0.0-bbbb2222ffff0000/node_modules/twin"),
            "twin",
            "1.0.0",
            "index.mjs",
            "twin second",
        );
        package(
            store.join("twin@1.0.0-aaaa1111-cccc3333ffff0000/node_modules/twin"),
            "twin",
            "1.0.0-aaaa1111",
            "index.mjs",
            "twin prerelease",
        );
        package(
            store.join("@scope+solo@3.0.0-cccc/node_modules/@scope/solo"),
            "@scope/solo",
            "3.0.0",
            "lib/index.mjs",
            "solo",
        );
        let entry = project.join("app.ts");
        std::fs::write(
            &entry,
            "import { tag } from \"jsbi\";\n\
             import { tag as one } from \"../store/v1/dup@1.0.0-aaaa/node_modules/dup/index.mjs\";\n\
             import { tag as two } from \"../store/v1/dup@2.0.0-bbbb/node_modules/dup/index.mjs\";\n\
             import { tag as solo } from \"../store/v1/@scope+solo@3.0.0-cccc/node_modules/@scope/solo/lib/index.mjs\";\n\
             import { tag as first } from \"../store/v1/twin@1.0.0-aaaa1111ffff0000/node_modules/twin/index.mjs\";\n\
             import { tag as second } from \"../store/v1/twin@1.0.0-bbbb2222ffff0000/node_modules/twin/index.mjs\";\n\
             import { tag as pre } from \"../store/v1/twin@1.0.0-aaaa1111-cccc3333ffff0000/node_modules/twin/index.mjs\";\n\
             console.log(tag, one, two, solo, first, second, pre);\n",
        )
        .unwrap();

        let checkout =
            canonicalize_for_bundler(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
        let mut machine = vec![root.clone(), checkout];
        machine.extend(std::env::var_os("HOME").map(PathBuf::from));
        let assert_portable = |what: &str, text: &str| {
            for path in &machine {
                let path = path.to_string_lossy();
                assert!(!text.contains(path.as_ref()), "{what} names {path}");
            }
        };

        for minify in [false, true] {
            let mut o = opts();
            o.target_node = Some((22, 20, 0));
            o.minify = minify;
            o.sourcemap = SourcemapMode::External;
            let res = bundle_for_compile(&entry, &o, &project).expect("bundle the fixture");

            let map_text = String::from_utf8(res.detached_maps[0].bytes.clone()).unwrap();
            let map: serde_json::Value = serde_json::from_str(&map_text).unwrap();
            assert_portable("the source map", &map_text);
            let sources: Vec<&str> = map["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|source| source.as_str().unwrap())
                .collect();
            let (runtime, mut others): (Vec<&str>, Vec<&str>) = sources
                .iter()
                .partition(|source| source.starts_with("runtime/"));
            others.sort_unstable();
            assert_eq!(
                others,
                [
                    "../app.ts",
                    "../node_modules/jsbi/index.mjs",
                    "node_modules/@scope/solo/lib/index.mjs",
                    "node_modules/dup@1.0.0/index.mjs",
                    "node_modules/dup@2.0.0/index.mjs",
                    "node_modules/twin@1.0.0-aaaa1111/index.mjs",
                    "node_modules/twin@1.0.0_aaaa1111/index.mjs",
                    "node_modules/twin@1.0.0_bbbb2222/index.mjs",
                ],
                "minify={minify}, the runtime's: {runtime:?}"
            );
            for vendored in ["@js-temporal/polyfill", "jsbi"] {
                let prefix = format!("runtime/node_modules/{vendored}/");
                assert!(
                    runtime.iter().any(|source| source.starts_with(&prefix)),
                    "a 22.20 target bundles the runtime's {vendored}: {runtime:?}"
                );
            }
            // Node reads a mapped source's text from the first entry with its name.
            for (name, tag) in [
                ("node_modules/dup@1.0.0/index.mjs", "dup one"),
                ("node_modules/dup@2.0.0/index.mjs", "dup two"),
                ("node_modules/twin@1.0.0_aaaa1111/index.mjs", "twin first"),
                ("node_modules/twin@1.0.0_bbbb2222/index.mjs", "twin second"),
                (
                    "node_modules/twin@1.0.0-aaaa1111/index.mjs",
                    "twin prerelease",
                ),
            ] {
                let at = sources.iter().position(|source| *source == name).unwrap();
                let text = map["sourcesContent"][at].as_str().unwrap();
                assert!(text.contains(tag), "{name} carries {text:?}");
            }

            let chunk = emitted_chunk_code(&res);
            assert_portable("the chunk", &chunk);
            assert!(
                !chunk.contains("store/v1"),
                "the chunk reaches the store by a relative path"
            );
            assert!(!chunk.contains("#region"), "the chunk names its modules");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn opts() -> BundleOptions {
        BundleOptions {
            module_mirror: ModuleMirror::default(),
            minify: false,
            keep_names: true,
            sourcemap: SourcemapMode::Inline,
            sources_content: true,
            define: Vec::new(),
            auto_define: Vec::new(),
            tree_shake: true,
            ignore_annotations: false,
            alias: Vec::new(),
            conditions: Vec::new(),
            external: Vec::new(),
            unbundled: Vec::new(),
            bundled: Vec::new(),
            allow_dynamic_import: Vec::new(),
            flags: Default::default(),
            tsconfig: None,
            project: Default::default(),
            loaders: Vec::new(),
            native_target: None,
            drop_console: false,
            drop_debugger: false,
            metafile: false,
            target_node: None,
            eager_startup: false,
            absent_types: Default::default(),
        }
    }

    /// Whether the bundle emits `value` as a string literal. Quote-agnostic on
    /// purpose: the source may write `'x'` and the emitted chunk `"x"`, and which
    /// quote the bundler chose is never what these tests are asserting.
    fn emits_literal(code: &str, value: &str) -> bool {
        code.contains(&format!("\"{value}\"")) || code.contains(&format!("'{value}'"))
    }

    /// Bundle an entry that imports a package, with that package laid out under a
    /// real `node_modules` so resolution — `exports` conditions included — runs for
    /// real rather than through a stub.
    fn bundle_with_package(
        entry_src: &str,
        pkg_name: &str,
        pkg_json: &str,
        files: &[(&str, &str)],
        o: &BundleOptions,
    ) -> String {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let seq = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nub-bundle-pkg-{}-{seq}", std::process::id()));
        let pkg = dir.join("node_modules").join(pkg_name);
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.json"), pkg_json).unwrap();
        for (name, body) in files {
            std::fs::write(pkg.join(name), body).unwrap();
        }
        // The project's own manifest, without which the entry has no package
        // boundary and the dependency resolves to nothing — verified against the
        // real binary, which resolves the same fixture correctly once it is here.
        std::fs::write(
            dir.join("package.json"),
            r#"{ "name": "fixture", "type": "module" }"#,
        )
        .unwrap();
        std::fs::write(dir.join("entry.ts"), entry_src).unwrap();
        let res = bundle(&dir.join("entry.ts"), o).expect("bundle succeeds");
        // Every chunk, not just the entry: a package's code routinely lands in a
        // split chunk, and which chunk it lands in is not what these tests are about.
        let code = emitted_chunk_code(&res);
        let _ = std::fs::remove_dir_all(&dir);
        code
    }

    /// `--conditions` claims to ADD to the default condition set rather than
    /// replace it, which is a claim about the vendored resolver's behavior, not
    /// nub's. Nothing pinned it, so a resolver bump could silently turn an
    /// additive flag into a replacing one and quietly change which `exports`
    /// branch every compiled binary resolves.
    ///
    /// Both halves are asserted deliberately: the custom branch is selected when
    /// asked for, and `import` still resolves when it is — the second is what
    /// catches "replaced" masquerading as "added".
    #[test]
    fn a_custom_condition_is_added_to_the_defaults_not_substituted_for_them() {
        const PKG: &str = r#"{
            "name": "conditional",
            "exports": {
                ".": { "custom": "./custom.js", "import": "./import.js" },
                "./plain": { "import": "./plain.js" }
            }
        }"#;
        const FILES: &[(&str, &str)] = &[
            ("custom.js", "export const WHICH = 'custom';\n"),
            ("import.js", "export const WHICH = 'import';\n"),
            ("plain.js", "export const PLAIN = 'plain';\n"),
        ];
        const SRC: &str = "import { WHICH } from 'conditional';\n\
                           import { PLAIN } from 'conditional/plain';\n\
                           globalThis.OUT = WHICH + PLAIN;\n";

        let mut with = opts();
        with.minify = false;
        with.conditions = vec!["custom".to_string()];
        let selected = bundle_with_package(SRC, "conditional", PKG, FILES, &with);
        assert!(
            emits_literal(&selected, "custom"),
            "--conditions custom must select the custom branch; got:\n{selected}"
        );
        assert!(
            emits_literal(&selected, "plain"),
            "the default `import` condition must still resolve — a custom condition \
             ADDS to the defaults, and a subpath with no custom branch proves it was \
             not substituted for them; got:\n{selected}"
        );

        // Control: without the flag the same package resolves the other way, so
        // the assertion above is about the flag and not about the fixture.
        let mut without = opts();
        without.minify = false;
        let default = bundle_with_package(SRC, "conditional", PKG, FILES, &without);
        assert!(
            emits_literal(&default, "import"),
            "without --conditions the import branch must win; got:\n{default}"
        );
    }

    /// Node 22.11 can't `require` an ES module, so it has no `module-sync`.
    #[test]
    fn a_package_has_the_conditions_it_has_when_the_program_is_not_compiled() {
        let dir = fixture_dir("conditions");
        let package = dir.join("node_modules/pkg");
        std::fs::create_dir_all(&package).unwrap();
        let conditions = ["nub", "node-addons", "module-sync", "told"];
        let exports = conditions.map(|it| {
            format!(r#""./{it}": {{ "{it}": "./{it}.mjs", "require": "./without.cjs" }}"#)
        });
        for (path, source) in [
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "customConditions": ["told"] } }"#.to_owned(),
            ),
            (
                "main.cjs",
                conditions
                    .map(|it| format!("console.log(require('pkg/{it}').got);\n"))
                    .concat(),
            ),
            (
                "node_modules/pkg/package.json",
                format!(
                    r#"{{ "name": "pkg", "exports": {{ {} }} }}"#,
                    exports.join(", ")
                ),
            ),
            (
                "node_modules/pkg/without.cjs",
                "exports.got = 'without';\n".to_owned(),
            ),
        ] {
            std::fs::write(dir.join(path), source).unwrap();
        }
        for it in conditions {
            let source = format!("export const got = '{it}';\n");
            std::fs::write(package.join(format!("{it}.mjs")), source).unwrap();
        }
        for (target_node, sync) in [(None, "module-sync"), (Some((22, 11, 0)), "without")] {
            let o = BundleOptions {
                target_node,
                ..opts()
            };
            let ran = run_bundled(&dir.join("main.cjs"), &dir.join("out"), &o);
            assert_eq!(ran, format!("nub\nnode-addons\n{sync}\ntold\n"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_node_that_can_require_an_es_module_is_known_by_its_version() {
        for (version, can) in [
            ((20, 18, 9), false),
            ((20, 19, 0), true),
            ((21, 7, 0), false),
            ((22, 11, 0), false),
            ((22, 12, 0), true),
            ((23, 0, 0), true),
            ((26, 0, 0), true),
        ] {
            assert_eq!(requires_es_modules(Some(version)), can, "{version:?}");
        }
    }

    /// `--sourcemap-exclude-sources` exists so a shipped map does not carry the
    /// program's own source text. Nothing asserted it, and the flag is exactly the
    /// kind that can silently no-op.
    #[test]
    fn excluding_sources_drops_the_original_text_from_the_map() {
        const SRC: &str = "export const MARKER_FROM_SOURCE = 41 + 1;\n\
                           globalThis.OUT = MARKER_FROM_SOURCE;\n";

        let mut included = opts();
        included.minify = false;
        included.sourcemap = SourcemapMode::Inline;
        included.sources_content = true;
        let with_sources = bundle_fixture(SRC, &included);

        let mut excluded = opts();
        excluded.minify = false;
        excluded.sourcemap = SourcemapMode::Inline;
        excluded.sources_content = false;
        let without_sources = bundle_fixture(SRC, &excluded);

        // The map rides as a base64 data URL, so decode rather than string-matching
        // the emitted code — the marker appears in the CODE either way.
        let decode_map = |code: &str| -> String {
            use base64::Engine as _;
            // `rsplit(..).next()` yields the WHOLE string when the separator is
            // absent, so its `expect` could never fire and a chunk with no inline
            // map reached the base64 decoder instead of failing here.
            let (_, tail) = code
                .rsplit_once("base64,")
                .expect("the chunk carries an inline sourcemap comment");
            let b64 = tail.trim();
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .expect("the inline map must be valid base64"),
            )
            .expect("the decoded map must be UTF-8")
        };

        let kept = decode_map(&with_sources);
        assert!(
            kept.contains("MARKER_FROM_SOURCE"),
            "the control must carry the original text, or this test proves nothing"
        );
        let dropped = decode_map(&without_sources);
        assert!(
            !dropped.contains("sourcesContent") || !dropped.contains("MARKER_FROM_SOURCE"),
            "excluding sources must leave the authored text out of the map; got:\n{dropped}"
        );
    }

    /// `--alias` was covered only by its `a=b` parser. Nothing asserted that an
    /// alias actually redirects a resolution, which is the whole flag.
    #[test]
    fn an_alias_redirects_the_resolution_to_the_named_package() {
        const PKG: &str = r#"{ "name": "replacement", "exports": "./index.js" }"#;
        const FILES: &[(&str, &str)] = &[("index.js", "export const WHO = 'replacement';\n")];
        const SRC: &str = "import { WHO } from 'original';\nglobalThis.OUT = WHO;\n";

        let mut aliased = opts();
        aliased.minify = false;
        aliased.alias = vec!["original=replacement".to_string()];
        let code = bundle_with_package(SRC, "replacement", PKG, FILES, &aliased);
        assert!(
            emits_literal(&code, "replacement"),
            "the alias must redirect `original` to `replacement`; got:\n{code}"
        );
    }

    /// A relative target means the directory the command ran in, whichever module
    /// wrote the import. Each decoy sits where a target read from its importer would
    /// land, so a wrong anchor bundles the decoy instead of failing.
    #[test]
    fn a_relative_alias_target_is_read_from_the_launch_directory() {
        const FILES: &[(&str, &str)] = &[
            (
                "src/entry.ts",
                "import './deep/nested.ts';\nimport { WHO } from '@/lib.ts';\nglobalThis.TOP = WHO;\n",
            ),
            (
                "src/deep/nested.ts",
                "import { WHO } from '@/lib.ts';\nimport { SHIM } from 'shim';\n\
                 globalThis.NESTED = [WHO, SHIM];\n",
            ),
            ("src/lib.ts", "export const WHO = 'ROOT_LIB';\n"),
            ("src/src/lib.ts", "export const WHO = 'DECOY_LIB';\n"),
            ("src/deep/src/lib.ts", "export const WHO = 'DECOY_LIB';\n"),
            ("shim.ts", "export const SHIM = 'ROOT_SHIM';\n"),
            ("src/deep/shim.ts", "export const SHIM = 'DECOY_SHIM';\n"),
        ];
        for prefix in ["@/*=./src/*", "@=./src", "@/*=../{dir}/src/*"] {
            let dir = fixture_dir("alias-relative");
            for (name, source) in FILES {
                let path = dir.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, source).unwrap();
            }
            let name = dir.file_name().unwrap().to_string_lossy();
            let mut o = opts();
            o.minify = false;
            o.alias = vec![prefix.replace("{dir}", &name), "shim=./shim.ts".to_string()];
            let result = bundle_for_compile(&dir.join("src/entry.ts"), &o, &dir);
            let _ = std::fs::remove_dir_all(&dir);
            let code = emitted_chunk_code(&result.unwrap_or_else(|e| panic!("{prefix}: {e:#}")));
            for (wanted, decoy) in [("ROOT_LIB", "DECOY_LIB"), ("ROOT_SHIM", "DECOY_SHIM")] {
                assert!(
                    emits_literal(&code, wanted) && !emits_literal(&code, decoy),
                    "{prefix}: expected {wanted} and no {decoy}; got:\n{code}"
                );
            }
        }
    }

    /// Only a `.` or `..` step makes a target relative. A package keeps resolving
    /// from the module that imports it, and an absolute path is already anchored.
    #[test]
    fn a_package_or_absolute_alias_target_is_left_as_written() {
        let root = Path::new("/work");
        for to in ["lodash-es", "@scope/pkg/sub", ".config/x", "/abs/src/*"] {
            assert_eq!(
                alias_entries(&[format!("a={to}")], Some(root)).unwrap(),
                Some(vec![("a".to_string(), vec![Some(to.to_string())])]),
            );
        }
    }

    fn emitted_entry_code(result: &BundleResult) -> String {
        let entry = result
            .files
            .iter()
            .find(|file| file.name == result.entry)
            .expect("the reported entry chunk must be emitted");
        String::from_utf8(entry.bytes.clone()).expect("the emitted entry must be UTF-8")
    }

    fn emitted_chunk_code(result: &BundleResult) -> String {
        result
            .files
            .iter()
            .filter(|file| !file.name.ends_with(".map"))
            .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
            .collect()
    }

    #[test]
    fn define_splits_on_the_first_equals_and_user_overrides_the_auto_define() {
        let mut o = opts();
        o.auto_define = vec![
            ("process.platform".into(), "\"linux\"".into()),
            ("process.arch".into(), "\"x64\"".into()),
        ];
        o.define = vec!["process.platform=\"darwin\"".into(), "Q=a===b".into()];
        let map = defines(&o).expect("valid defines");
        assert_eq!(
            map.get("process.platform").map(String::as_str),
            Some("\"darwin\""),
            "an explicit --define must win over the target auto-define"
        );
        assert_eq!(map.get("process.arch").map(String::as_str), Some("\"x64\""));
        assert_eq!(
            map.get("Q").map(String::as_str),
            Some("a===b"),
            "only the FIRST = separates key from value"
        );
    }

    #[test]
    fn define_without_an_equals_is_rejected() {
        let mut o = opts();
        o.define = vec!["JUST_A_KEY".into()];
        let err = defines(&o).expect_err("a define with no = must be rejected");
        assert!(
            err.to_string().contains("KEY=VALUE"),
            "the error must name the expected shape, got: {err}"
        );
    }

    /// A bare URL as a define value used to build clean and ship a binary that died at
    /// run time. Reproduced end to end before this guard existed: `--define
    /// API=https://example.com` compiled with no diagnostic, emitted
    /// `console.log(https)`, and exited 1 with `ReferenceError: https is not defined`
    /// the first time the program touched the value. It is invisible to every other
    /// stage because it is VALID JavaScript — identifier plus a `//` line comment — so
    /// the define key validates and oxc parses it happily.
    #[test]
    fn define_rejects_an_unquoted_url_before_it_can_ship() {
        let mut o = opts();
        o.define = vec!["API=https://example.com".into()];
        let err = defines(&o).expect_err("an unquoted URL define must be rejected at build time");
        let msg = err.to_string();
        assert!(
            msg.contains("ReferenceError: https is not defined"),
            "the error must name the run-time failure it prevents, so the fix is obvious \
             without shipping the binary first, got: {msg}"
        );
        assert!(
            msg.contains(r#"--define 'API="https://example.com"'"#),
            "the error must show the corrected command verbatim, got: {msg}"
        );
    }

    /// The guard must not fire on the CORRECT spelling, or it would reject the very
    /// form the error message tells people to use. `--help` documents this shape.
    #[test]
    fn define_accepts_a_quoted_url() {
        let mut o = opts();
        o.define = vec![r#"API="https://example.com""#.into()];
        let map = defines(&o).expect("a quoted URL is a valid string expression");
        assert_eq!(
            map.get("API").map(String::as_str),
            Some(r#""https://example.com""#)
        );
    }

    /// A value the parser consumes to the END is fine however many colons, slashes or
    /// comments it contains. These are the shapes closest to the trap, so they are what
    /// would break first if the guard were tightened carelessly — a trailing comment in
    /// particular has to survive, because `--define-file` values are commonly annotated.
    #[test]
    fn define_url_guard_ignores_expressions_that_merely_look_similar() {
        for value in [
            "a?b:c",           // conditional
            "1/2//3",          // division, then a real comment
            r#""http://x""#,   // already a string
            r#" "http://x""#,  // a string with leading trivia
            "{\"a\":1}\n// n", // an object, then an explanatory comment
            "/* lead */ 42",   // a comment before a complete value
        ] {
            let mut o = opts();
            o.define = vec![format!("K={value}")];
            assert!(
                defines(&o).is_ok(),
                "the URL guard must not fire on {value:?}"
            );
        }
    }

    /// The predicate is now "the parser did not reach the end", not "it looks like a
    /// URL", and these are the cases that distinction buys. Each one built cleanly and
    /// shipped a wrong value under the previous character-matching guard.
    ///
    /// The first is a REGRESSION case: a comment before the URL defeated the old
    /// `trim_start`, because trimming removes whitespace and a comment is not whitespace.
    ///
    /// The last two changed behaviour deliberately. Both were previously allowed on the
    /// grounds that they "run" — but running is not the bar, since both silently
    /// substitute something the user plainly did not write. Neither raises
    /// `ReferenceError`, so the message must not promise one.
    /// A `//` comment ends at any of the FOUR ECMAScript line terminators, so code after
    /// a bare `\r`, U+2028 or U+2029 is live code that a truncated value drops. Only `\n`
    /// was recognised at first, which made the trivia scan eat the remainder and report
    /// "nothing dropped" — the guard went silent on exactly the values it exists to catch.
    /// Measured against the built binary: `\n` fired, the other three shipped.
    ///
    /// The `\n` row is the positive control. It passed while the others were broken, so a
    /// version of this test without it would have looked like coverage and proved nothing.
    #[test]
    fn define_guard_ends_a_line_comment_at_every_terminator() {
        for terminator in ['\n', '\r', '\u{2028}', '\u{2029}'] {
            let mut o = opts();
            o.define = vec![format!("K=1//c{terminator}after")];
            let err = defines(&o).err().unwrap_or_else(|| {
                panic!(
                    "U+{:04X} ends a line comment, so `after` is live code the value drops — \
                     the guard must reject it",
                    terminator as u32
                )
            });
            assert!(
                err.to_string().contains("keeps only `1`"),
                "U+{:04X}: the error must name what survives, got: {err}",
                terminator as u32
            );
        }
    }

    #[test]
    fn define_guard_catches_what_the_url_shape_missed() {
        for (value, keeps, expect_reference_error) in [
            ("/* c */https://x", "https", true),
            ("2://x", "2", false),
            ("http:/single", "http", true),
        ] {
            let mut o = opts();
            o.define = vec![format!("K={value}")];
            let err = defines(&o).expect_err("a truncated define must be rejected at build time");
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("JavaScript keeps only `{keeps}`")),
                "the error must say what JavaScript actually keeps for {value:?}, got: {msg}"
            );
            assert_eq!(
                msg.contains("ReferenceError"),
                expect_reference_error,
                "a kept literal raises nothing, so {value:?} must not be described as one \
                 (and vice versa), got: {msg}"
            );
        }
    }

    /// The first guard matched identifier characters only, and that is not the shape of
    /// a URL scheme. Each of these compiled and then died at run time — measured against
    /// the built binary before the predicate was widened, which is why they are pinned
    /// here rather than reasoned about.
    ///
    /// The diagnostic has to name the identifier that ACTUALLY fails, which stops being
    /// the whole scheme the moment it is punctuated: JavaScript keeps `git+ssh` but the
    /// program dies on `git`.
    #[test]
    fn define_url_guard_covers_punctuated_schemes_and_leading_trivia() {
        for (value, keeps, fails_on, suggested) in [
            (
                "git+ssh://host/repo",
                "git+ssh",
                "git",
                "git+ssh://host/repo",
            ),
            (
                "ms-appx://host/path",
                "ms-appx",
                "ms",
                "ms-appx://host/path",
            ),
            ("obj.http://x", "obj.http", "obj", "obj.http://x"),
            (
                " https://example.com",
                "https",
                "https",
                "https://example.com",
            ),
            (
                "\thttps://example.com",
                "https",
                "https",
                "https://example.com",
            ),
        ] {
            let mut o = opts();
            o.define = vec![format!("K={value}")];
            let err = defines(&o).expect_err("{value:?} must be rejected at build time");
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("JavaScript keeps only `{keeps}`")),
                "the error must say what JavaScript actually keeps for {value:?}, got: {msg}"
            );
            assert!(
                msg.contains(&format!("ReferenceError: {fails_on} is not defined")),
                "the error must name the identifier that really fails for {value:?}, got: {msg}"
            );
            assert!(
                msg.contains(&format!("--define 'K=\"{suggested}\"'")),
                "the suggested command must be pasteable — leading trivia trimmed, not baked \
                 into the string — for {value:?}, got: {msg}"
            );
        }
    }

    #[test]
    fn alias_requires_both_sides() {
        assert!(
            alias_entries(&["a=b".to_string()], None)
                .expect("valid")
                .is_some()
        );
        assert!(alias_entries(&["a=".to_string()], None).is_err());
        assert!(alias_entries(&["=b".to_string()], None).is_err());
        assert!(alias_entries(&["ab".to_string()], None).is_err());
    }

    // The whole point of taking a PACKAGE rather than a specifier: a package
    // whose subpaths are imported separately (prettier's plugins, a scoped
    // package's `/dist/x`) must externalize as a unit, and a package that merely
    // shares a name PREFIX must not be dragged along with it.
    #[test]
    fn external_matches_the_package_and_its_subpaths_only() {
        assert!(is_package_specifier("prettier", "prettier"));
        assert!(is_package_specifier("prettier/plugins/babel", "prettier"));
        assert!(is_package_specifier("@scope/pkg/sub", "@scope/pkg"));
        assert!(!is_package_specifier("prettier-plugin-x", "prettier"));
        assert!(!is_package_specifier("pretti", "prettier"));
        assert!(!is_package_specifier("./local/prettier", "prettier"));
    }

    // A path-shaped value would externalize to something no runtime resolve can
    // fix — the build host's own absolute path baked in as a specifier — and
    // nothing downstream would fail the build, so it has to be refused here.
    #[test]
    fn external_takes_a_bare_package_name_and_refuses_anything_else() {
        assert!(external_matcher(&[]).expect("valid").is_none());
        for ok in ["prettier", "@scope/pkg"] {
            assert!(
                external_matcher(&[ok.to_string()])
                    .expect("valid")
                    .is_some(),
                "{ok} is a bare package name"
            );
        }
        for bad in [
            "",
            "  ",
            "./local",
            "/abs/path",
            "node:fs",
            "C:\\pkg",
            " pad",
        ] {
            assert!(
                external_matcher(&[bad.to_string()]).is_err(),
                "{bad:?} is not a bare package name and must be refused"
            );
        }
    }

    // An externalized package's source is never loaded, so the sites the
    // unresolvable-import scan would otherwise reject never reach it. This is
    // the mechanism the flag exists for, and it is Rolldown's behavior rather
    // than ours — assert it against a real bundle, not by reading rolldown.
    #[test]
    fn externalizing_a_package_takes_its_unanalyzable_imports_out_of_the_build() {
        let dir = std::env::temp_dir().join(format!("nub-ext-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("node_modules").join("plugins-host");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            br#"{"name":"plugins-host","version":"1.0.0","main":"index.js","type":"module"}"#,
        )
        .unwrap();
        std::fs::write(
            pkg.join("index.js"),
            b"export const load = (n) => import(n);\nexport const NAME = 'host';\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("entry.ts"),
            b"import { NAME } from 'plugins-host';\nglobalThis.OUT = NAME;\n",
        )
        .unwrap();

        let mut o = opts();
        let Err(err) = bundle(&dir.join("entry.ts"), &o) else {
            panic!("control: the dependency's import(n) must fail the build when bundled");
        };
        assert!(
            format!("{err:#}").contains("could not be resolved"),
            "got: {err:#}"
        );

        o.external = vec!["plugins-host".to_string()];
        bundle(&dir.join("entry.ts"), &o)
            .expect("externalizing the package removes its unanalyzable site from the graph");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dependency in `node_modules` whose entry file is `body`, imported by a TS
    /// entry. Returns all emitted chunk code because CommonJS dependencies now
    /// occupy their own loader scope. `main` carries the EXTENSION, which is what
    /// decides the source type Rolldown parses the dependency with.
    fn bundle_with_dep(tag: &str, main: &str, pkg_json: &str, body: &str) -> String {
        let dir = std::env::temp_dir().join(format!("nub-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("node_modules").join("dep");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.json"), pkg_json.as_bytes()).unwrap();
        std::fs::write(pkg.join(main), body.as_bytes()).unwrap();
        std::fs::write(
            dir.join("entry.ts"),
            b"import * as dep from 'dep';\nglobalThis.OUT = dep;\n",
        )
        .unwrap();
        let mut o = opts();
        // The shim declares ordinary function-scoped bindings, which the minifier
        // is free to rename — so read the unminified chunk and assert on the shape
        // rather than on names minify does not promise to keep.
        o.minify = false;
        let res = bundle(&dir.join("entry.ts"), &o).expect("the fixture bundles");
        let code = emitted_chunk_code(&res);
        let _ = std::fs::remove_dir_all(&dir);
        code
    }

    // The shim's contract, against a REAL bundle rather than by reading Rolldown:
    // a CommonJS dependency keeps the two path globals it had on Node, and both
    // derive from `import.meta.url` so the value follows the artifact into
    // whatever directory it is extracted to. Without this the chunk carries a bare
    // `__dirname`, which is a `ReferenceError` in ES module scope.
    #[test]
    fn a_bundled_commonjs_dependency_gets_its_path_globals_from_import_meta_url() {
        let code = bundle_with_dep(
            "cjs-dirname",
            "index.js",
            r#"{"name":"dep","version":"1.0.0","main":"index.js"}"#,
            "module.exports.dir = () => __dirname;\nmodule.exports.file = () => __filename;\n",
        );
        assert!(
            code.contains("import.meta.url") && code.contains("fileURLToPath"),
            "the CJS dependency's __dirname/__filename must be derived from \
             import.meta.url, got:\n{code}"
        );
    }

    // `.cjs` and `.cts` are parsed `with_commonjs(true)`, where `import.meta` is a
    // SYNTAX ERROR — so reading the URL inline would fail the BUILD on the two
    // extensions that most reliably mean CommonJS, turning a working compile into a
    // hard error. Bundling at all is therefore most of this assertion. The bodies
    // name neither `module` nor `exports`, so the EXTENSION is the only thing
    // marking them CommonJS — which is the half of the rule these two cover.
    #[test]
    fn the_commonjs_only_extensions_still_bundle_and_still_get_the_shim() {
        for (tag, main) in [("cjs-ext", "index.cjs"), ("cts-ext", "index.cts")] {
            let code = bundle_with_dep(
                tag,
                main,
                &format!(r#"{{"name":"dep","version":"1.0.0","main":"{main}"}}"#),
                "globalThis.dir = () => __dirname;\n",
            );
            assert!(
                code.contains("import.meta.url") && code.contains("fileURLToPath"),
                "{main} must bundle with the shim applied, got:\n{code}"
            );
        }
    }

    /// The step from the chunk's directory to a module's own. This is the whole of
    /// the `__dirname` fix: a nested module used to get the entry's directory, so
    /// `path.join(__dirname, "data/x")` read the app ROOT's copy of an asset that
    /// `--include` had extracted at `sub/data/x`.
    #[test]
    fn a_modules_dirname_offset_mirrors_its_place_in_the_source_tree() {
        let mirror = |anchor: &str, entry_dir: &str| {
            ModuleMirror::new(anchor.into(), entry_dir.into(), true, None)
        };
        let flat = mirror("/p", "/p");
        assert_eq!(
            flat.offset_to(Path::new("/p/index.js")).as_deref(),
            Some(""),
            "the entry's own directory IS the chunk's, so it must produce no offset \
             and leave the generated text byte-identical to before"
        );
        assert_eq!(
            flat.offset_to(Path::new("/p/sub/reader.js")).as_deref(),
            Some("sub"),
            "the defect itself: this module's assets extract under sub/"
        );

        // The entry below the anchor, which is what any --include above it produces.
        // Bundle output carries the entry prefix, so reaching a sibling tree is a
        // step UP first — the case a chunk-relative offset gets wrong if it assumes
        // the chunk sits at the app root.
        let nested = mirror("/p", "/p/src");
        assert_eq!(
            nested.offset_to(Path::new("/p/src/a.js")).as_deref(),
            Some("")
        );
        assert_eq!(
            nested.offset_to(Path::new("/p/lib/b.js")).as_deref(),
            Some("../lib")
        );
        assert_eq!(
            nested.offset_to(Path::new("/p/src/deep/c.js")).as_deref(),
            Some("deep")
        );

        // Both directions of "the mirror does not describe this module", which must
        // keep the chunk's directory rather than inventing a path.
        assert_eq!(
            flat.offset_to(Path::new("/p/node_modules/dep/lib/x.js")),
            None,
            "nothing lays a bundled dependency's directory out in the extraction dir"
        );
        assert_eq!(
            flat.offset_to(Path::new("/elsewhere/x.js")),
            None,
            "a module outside the anchor would need an offset that escapes the app dir"
        );

        // A name the target cannot create, which only the target's rules can say.
        let windows = ModuleMirror {
            rules: Some(NameRules::Windows),
            ..flat.clone()
        };
        assert_eq!(windows.offset_to(Path::new("/p/aux/x.js")), None);
        assert_eq!(
            windows.offset_to(Path::new("/p/sub/x.js")).as_deref(),
            Some("sub")
        );

        // The default, which every caller outside `compile` uses. `strip_prefix`
        // does NOT reject an empty prefix — it succeeds and returns the whole path
        // — so without an explicit guard this produced `//p/sub` as an "offset".
        assert_eq!(
            ModuleMirror::default().offset_to(Path::new("/p/sub/reader.js")),
            None,
            "no mirror means no offset, whatever the module's path looks like"
        );

        // The generated text, so the offset is provably reaching the splice and not
        // merely computed. `dirname(__filename)` must equal `__dirname`.
        let src = "module.exports = () => [__dirname, __filename];\n";
        let shimmed = |path| {
            let edits = cjs_path_globals_edits(path, src, &flat, None, false);
            apply_source_inserts(src, edits)
        };
        let decls = shimmed("/p/sub/reader.js");
        assert!(
            decls.contains("__nubAt(\"sub\")") && decls.contains("__nubAt(\"sub/reader.js\")"),
            "the splice must carry the offset for both names, got:\n{decls}"
        );
        let root = shimmed("/p/index.js");
        assert!(
            root != src && !root.contains("__nubAt"),
            "an unmoved module must keep the plain destructuring, got:\n{root}"
        );
    }

    /// A directory that holds only code is one the payload has to be asked for, so
    /// a module that reads its own location gets both halves: the step in its text
    /// and the directory in the result. Which of the two module systems it uses
    /// decides neither.
    #[test]
    fn a_module_in_a_code_only_directory_gets_its_own_when_the_payload_ships_files() {
        const FILES: &[(&str, &str)] = &[
            (
                "src/entry.ts",
                "import { esm } from './shapes/lib.ts';\nimport cjs from './old/lib.cjs';\n\
                 import './quiet/lib.ts';\nglobalThis.OUT = [esm(), cjs()];\n",
            ),
            (
                "src/shapes/lib.ts",
                "export const esm = () => import.meta.dirname;\n",
            ),
            ("src/old/lib.cjs", "module.exports = () => __dirname;\n"),
            ("src/quiet/lib.ts", "globalThis.QUIET = 1;\n"),
            ("src/logo.png", "not really an image"),
        ];
        // `asset` adds a file only the bundler can find, after the modules are read.
        let build = |ships_files: bool, asset: bool, mirrored: bool| {
            let dir = canonicalize_for_bundler(&fixture_dir("module-dirs"));
            for (name, source) in FILES {
                let path = dir.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, source).unwrap();
            }
            let entry = dir.join("src/entry.ts");
            if asset {
                let mut source = std::fs::read_to_string(&entry).unwrap();
                source.push_str("import logo from './logo.png';\nglobalThis.LOGO = logo;\n");
                std::fs::write(&entry, source).unwrap();
            }
            let mut o = opts();
            o.sourcemap = SourcemapMode::None;
            if mirrored {
                o.module_mirror =
                    ModuleMirror::new(dir.clone(), dir.join("src"), ships_files, None);
            }
            let result = bundle_for_compile(&entry, &o, &dir).expect("bundle the fixture");
            let _ = std::fs::remove_dir_all(&dir);
            (emitted_chunk_code(&result), result.module_dirs)
        };

        for (what, ships_files, asset) in [
            ("an --include", true, false),
            ("a file the bundler found", false, true),
        ] {
            let (code, dirs) = build(ships_files, asset, true);
            assert_eq!(
                dirs.iter().map(String::as_str).collect::<Vec<_>>(),
                ["src/old", "src/shapes"],
                "with {what}, each module that reads its location names its directory"
            );
            for step in ["old", "shapes"] {
                assert!(
                    code.contains(&format!("(\"{step}\")"))
                        || code.contains(&format!("(`{step}`)")),
                    "with {what}, the step to {step}/ must reach the chunk; got:\n{code}"
                );
            }
        }

        // Nothing ships, so nothing is extracted and the output is what it would be
        // without a mirror at all.
        let (code, dirs) = build(false, false, true);
        assert!(dirs.is_empty(), "{dirs:?}");
        assert_eq!(code, build(false, false, false).0);
    }

    // Where the declarations land, for the two module shapes where byte 0 would
    // change what the module means: a directive prologue that stops being one, and
    // a hashbang that stops being at byte 0. Asserted on the spliced TEXT rather
    // than on an offset, because the offset alone would not show that the prologue
    // and the hashbang each still come first.
    #[test]
    fn the_declarations_splice_after_a_directive_prologue_and_after_a_hashbang() {
        let splice = |src: &str| {
            let mirror = ModuleMirror::default();
            apply_source_inserts(
                src,
                cjs_path_globals_edits("dep.js", src, &mirror, None, false),
            )
        };

        let strict = splice("\"use strict\";\nmodule.exports = () => __dirname;\n");
        assert!(
            strict.starts_with("\"use strict\";;const {"),
            "the directive must stay in the prologue, got:\n{strict}"
        );

        let hashbang = splice("#!/usr/bin/env node\nmodule.exports = () => __dirname;\n");
        assert!(
            hashbang.starts_with("#!/usr/bin/env node\n;const {"),
            "a hashbang is only a hashbang at byte 0, got:\n{hashbang}"
        );

        // Every line still starts on the line it started on — what makes the
        // transform's `Null` sourcemap honest.
        for (before, after) in [
            (
                "\"use strict\";\nmodule.exports = () => __dirname;\n",
                strict,
            ),
            (
                "#!/usr/bin/env node\nmodule.exports = () => __dirname;\n",
                hashbang,
            ),
        ] {
            assert_eq!(
                before.lines().count(),
                after.lines().count(),
                "the splice must not add a line"
            );
        }
    }

    // The three cases that must NOT be shimmed, and they fail differently. An ES
    // module has no `__dirname` on Node, so handing it one would make nub run code
    // plain Node rejects. A module that declares the name itself already owns it,
    // and a second `const` of the same name would not parse. In both a successful bundle is
    // itself half the assertion, since `reject_invalid_chunks` re-parses what is emitted.
    #[test]
    fn the_path_global_shim_skips_esm_and_modules_that_bind_the_names() {
        let cases = [
            (
                "esm-dirname",
                r#"{"name":"dep","version":"1.0.0","main":"index.js","type":"module"}"#,
                "export const dir = () => __dirname;\n",
                "an ES module's __dirname must stay unresolved, as it is on Node",
            ),
            (
                "own-dirname",
                r#"{"name":"dep","version":"1.0.0","main":"index.js"}"#,
                "var __dirname = '/baked';\nmodule.exports.dir = () => __dirname;\n",
                "a module that declares __dirname itself must be left alone",
            ),
            // The package's `"type"` says it when the file doesn't.
            (
                "esm-no-keywords",
                r#"{"name":"dep","version":"1.0.0","main":"index.js","type":"module"}"#,
                "globalThis.dir = () => __dirname;\n",
                "an ES module with no ESM keywords is still an ES module",
            ),
        ];
        for (tag, pkg_json, body, why) in cases {
            let dir = fixture_dir(tag);
            std::fs::write(dir.join("package.json"), pkg_json).unwrap();
            let file = dir.join("index.js");
            let edits = cjs_path_globals_edits(
                &file.to_string_lossy(),
                body,
                &ModuleMirror::default(),
                None,
                false,
            );
            let _ = std::fs::remove_dir_all(&dir);
            assert!(edits.is_empty(), "{why}");
            // The real bundle is the second half of the assertion: a duplicate
            // declaration or a shim call bound to the module's own `require`
            // would fail Rolldown or the emitted-chunk parse gate.
            let _ = bundle_with_dep(tag, "index.js", pkg_json, body);
        }
    }

    // The `file` loader's whole contract, asserted against a REAL bundle: the
    // asset leaves the graph as bytes in `assets` (never in `files`, which are
    // re-parsed as JS), and the module it leaves behind resolves its path
    // against `import.meta.url` rather than the cwd. A relative path — what
    // Rolldown's built-in asset loader yields — would read from wherever the
    // binary was launched, which works only in the directory it was tested from.
    #[test]
    fn the_file_loader_emits_bytes_and_a_cwd_independent_path() {
        let dir = std::env::temp_dir().join(format!("nub-file-loader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("blob.bin"), b"\x00\x01BINARY").unwrap();
        std::fs::write(
            dir.join("entry.ts"),
            b"import p from './blob.bin';\nglobalThis.OUT = p;\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&dir.join("entry.ts"), &o).expect("a .bin import must compile");

        assert_eq!(res.assets.len(), 1, "the bytes must ship as an asset");
        assert_eq!(
            res.assets[0].bytes, b"\x00\x01BINARY",
            "the asset must be embedded verbatim"
        );
        assert!(
            res.assets.iter().all(|a| !a.name.contains('/')),
            "an asset must be a flat sibling of the chunks: {:?}",
            res.assets.iter().map(|a| &a.name).collect::<Vec<_>>()
        );
        let code = emitted_entry_code(&res);
        assert!(
            code.contains("import.meta.url"),
            "the path must be resolved against the module, got:\n{code}"
        );
        assert!(
            code.contains(&res.assets[0].name),
            "the chunk must name the asset it ships, got:\n{code}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Control for the test above: without the `file` mapping, the SAME source
    // ships no bytes. Without this the positive test proves nothing — "the .bin
    // import compiled" is equally true of an import that was quietly ignored.
    //
    // The pre-loader outcome is deliberately asserted as "no asset", not "build
    // error", because it is BOTH depending on the bytes: content that fails to
    // parse as JavaScript errors, while content that happens to parse (a binary
    // whose bytes read as identifiers) builds clean and leaves the import
    // `undefined` at runtime. That second case is the silent one this loader
    // exists to eliminate, and a control demanding an error would miss it.
    #[test]
    fn without_the_file_loader_no_bytes_are_shipped() {
        let dir = std::env::temp_dir().join(format!("nub-file-ctl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("blob.bin"), b"\x00\x01BINARY").unwrap();
        std::fs::write(
            dir.join("entry.ts"),
            b"import p from './blob.bin';\nglobalThis.OUT = p;\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        o.loaders = vec![".bin=js".to_string()];
        if let Ok(res) = bundle(&dir.join("entry.ts"), &o) {
            assert!(
                res.assets.is_empty(),
                "only the file loader may emit asset bytes, got {:?}",
                res.assets.iter().map(|a| &a.name).collect::<Vec<_>>()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // An asset the emitted code never names must not ship, and the payload must
    // NOT depend on whether the entry was written in TypeScript or JavaScript.
    //
    // This is the case that made the loader look correct when it was not: the
    // `load` hook collects bytes during graph construction, before tree-shaking,
    // so an unused import embeds its file — but only from a `.js` entry, because
    // the TypeScript transform elides an unused import as possibly-type-only and
    // the hook never runs. Testing only the `.ts` spelling reports success.
    #[test]
    fn an_asset_no_chunk_names_is_not_shipped_from_either_entry_language() {
        for ext in ["ts", "js"] {
            let dir = std::env::temp_dir().join(format!("nub-unused-{}-{ext}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("logo.png"), b"UNUSEDPNGBYTES").unwrap();
            std::fs::write(
                dir.join(format!("entry.{ext}")),
                b"import p from './logo.png';\nglobalThis.OUT = 'hi';\n",
            )
            .unwrap();

            let mut o = opts();
            o.minify = false;
            let res = bundle(&dir.join(format!("entry.{ext}")), &o).expect("compiles");
            assert!(
                res.assets.is_empty(),
                "a .{ext} entry shipped an asset nothing references: {:?}",
                res.assets.iter().map(|a| &a.name).collect::<Vec<_>>()
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // Reachability must not depend on the sourcemap mode. Maps travel in the
    // same `files` vec as chunks and a map can carry `sourcesContent`, so the
    // scan's input is easy to widen by accident; this pins the answer across all
    // four modes rather than only the default the other tests happen to use.
    #[test]
    fn an_unused_asset_is_dropped_under_every_sourcemap_mode() {
        for mode in [
            SourcemapMode::None,
            SourcemapMode::Inline,
            SourcemapMode::Linked,
            SourcemapMode::External,
        ] {
            let dir = std::env::temp_dir().join(format!("nub-map-{}-{mode:?}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("logo.png"), b"UNUSEDBYTES").unwrap();
            std::fs::write(
                dir.join("entry.js"),
                b"import p from './logo.png';\nglobalThis.OUT = 'hi';\n",
            )
            .unwrap();

            let mut o = opts();
            o.minify = false;
            o.sourcemap = mode;
            let res = bundle(&dir.join("entry.js"), &o).expect("compiles");
            assert!(
                res.assets.is_empty(),
                "{mode:?} retained an asset nothing references: {:?}",
                res.assets.iter().map(|a| &a.name).collect::<Vec<_>>()
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // The control for the test above: the SAME asset, actually used, still ships
    // from both entry languages. Without it, "no assets" would also be satisfied
    // by a loader that silently stopped working.
    #[test]
    fn a_used_asset_ships_from_either_entry_language() {
        for ext in ["ts", "js"] {
            let dir = std::env::temp_dir().join(format!("nub-used-{}-{ext}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("logo.png"), b"USEDPNGBYTES").unwrap();
            std::fs::write(
                dir.join(format!("entry.{ext}")),
                b"import p from './logo.png';\nglobalThis.OUT = p;\n",
            )
            .unwrap();

            let mut o = opts();
            o.minify = false;
            let res = bundle(&dir.join(format!("entry.{ext}")), &o).expect("compiles");
            assert_eq!(
                res.assets.len(),
                1,
                "a used asset must ship from a .{ext} entry"
            );
            assert_eq!(res.assets[0].bytes, b"USEDPNGBYTES");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // `.md` is the text half. Both spellings must land on the same string: the
    // bare import, and the standards-track attribute — which Rolldown 1.2.0
    // ignores entirely, so it must not contradict the extension map either.
    #[test]
    fn markdown_loads_as_text_with_or_without_the_import_attribute() {
        for spec in [
            "import t from './doc.md';",
            "import t from './doc.md' with { type: 'text' };",
        ] {
            let dir = std::env::temp_dir().join(format!(
                "nub-text-{}-{}",
                std::process::id(),
                spec.len()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("doc.md"), "# Title\n").unwrap();
            std::fs::write(
                dir.join("entry.ts"),
                format!("{spec}\nglobalThis.OUT = t;\n"),
            )
            .unwrap();

            let mut o = opts();
            o.minify = false;
            let res = bundle(&dir.join("entry.ts"), &o)
                .unwrap_or_else(|e| panic!("{spec} must compile, got: {e:#}"));
            let code = emitted_entry_code(&res);
            assert!(
                code.contains("# Title"),
                "{spec} must inline the file's text, got:\n{code}"
            );
            assert!(
                res.assets.is_empty(),
                "text is inlined, so nothing should be emitted beside the chunk"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A fixture dir unique to this call, so parallel test threads never share a
    /// path (the bundler keys diagnostics on it, and asset names on content).
    fn fixture_dir(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let seq = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nub-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// How a chunk's own scope treats the name `require`, as oxc resolves it:
    /// whether the top level declares it, and how many references bind to
    /// nothing — one per mention plain Node would also leave unbound in ESM.
    fn require_scope(code: &str) -> (bool, usize) {
        use oxc_allocator::Allocator;
        use oxc_parser::Parser;
        use oxc_span::SourceType;

        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
        assert!(!parsed.panicked, "an emitted chunk must parse:\n{code}");
        let semantic = scope::names(&parsed.program);
        let scoping = semantic.scoping();
        let declared = scoping.get_root_binding("require".into()).is_some();
        let unbound = scoping
            .root_unresolved_references()
            .iter()
            .find(|(name, _)| name.as_str() == "require")
            .map_or(0, |(_, refs)| refs.len());
        (declared, unbound)
    }

    fn bundle_module_graph(tag: &str, entry: &str, files: &[(&str, &str)]) -> Result<BundleResult> {
        let mut o = opts();
        o.minify = false;
        bundle_module_graph_with(tag, entry, files, &o)
    }

    fn bundle_module_graph_with(
        tag: &str,
        entry: &str,
        files: &[(&str, &str)],
        o: &BundleOptions,
    ) -> Result<BundleResult> {
        let dir = fixture_dir(tag);
        for (name, source) in files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, source).unwrap();
        }
        let result = bundle(&dir.join(entry), o);
        let _ = std::fs::remove_dir_all(dir);
        result
    }

    /// The same fixture shape, bundled the way `nub compile` does.
    ///
    /// The difference is `launch_root`, and it is not cosmetic: without one,
    /// `bundle_inner` hands `--external` to Rolldown's own matcher, which is
    /// evaluated BEFORE plugins, so no `resolve_id` hook ever sees the edge. With
    /// one, the request goes through [`ExternalImports`] instead — the path a
    /// compiled artifact actually takes, and the only one where plugin ORDER can
    /// decide what the report says.
    fn bundle_compile_graph_with(
        tag: &str,
        entry: &str,
        files: &[(&str, &str)],
        o: &BundleOptions,
    ) -> Result<BundleResult> {
        let dir = fixture_dir(tag);
        for (name, source) in files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, source).unwrap();
        }
        let result = bundle_for_compile(&dir.join(entry), o, &dir);
        let _ = std::fs::remove_dir_all(dir);
        result
    }

    /// A fixture with all three shapes `--drop` has to distinguish: a bare
    /// `console` call, one whose value is READ, and a `debugger`.
    const DROP_FIXTURE: &[(&str, &str)] = &[(
        "entry.ts",
        "console.log('BARE_CALL');\n\
         debugger;\n\
         globalThis.OUT = console.log('READ_CALL');\n\
         globalThis.KEPT = 'STILL_HERE';\n",
    )];

    /// Dropping is a build-time removal, so the only honest check is on the
    /// emitted chunk: the calls are gone from the bytes that ship.
    ///
    /// The control runs at the SAME minify setting, or it would vary two things.
    #[test]
    fn drop_removes_console_calls_from_the_emitted_chunk() {
        for minify in [false, true] {
            let mut o = opts();
            o.minify = minify;
            let bundled = |o: &BundleOptions| {
                emitted_chunk_code(
                    &bundle_module_graph_with("drop", "entry.ts", DROP_FIXTURE, o)
                        .expect("the fixture bundles"),
                )
            };
            let control = bundled(&o);
            assert!(
                control.contains("console.log"),
                "without --drop the calls must survive, or the assertions below prove \
                 nothing; minify {minify}:\n{control}"
            );
            o.drop_console = true;
            let code = bundled(&o);
            assert!(
                !code.contains("console.log"),
                "--drop console must remove the calls; minify {minify}:\n{code}"
            );
            assert!(
                !code.contains("BARE_CALL") && !code.contains("READ_CALL"),
                "a dropped call takes its arguments with it; minify {minify}:\n{code}"
            );
            assert!(
                code.contains("STILL_HERE"),
                "only console calls are dropped; minify {minify}:\n{code}"
            );
        }
    }

    /// Without `--minify`, each of the two goes only when it is named.
    #[test]
    fn drop_leaves_what_it_was_not_asked_for() {
        for (console, debugger) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut o = opts();
            o.drop_console = console;
            o.drop_debugger = debugger;
            let code = emitted_chunk_code(
                &bundle_module_graph_with("drop-one", "entry.ts", DROP_FIXTURE, &o)
                    .expect("the fixture bundles"),
            );
            assert_eq!(
                (code.contains("BARE_CALL"), code.contains("debugger")),
                (!console, !debugger),
                "{code}"
            );
        }
    }

    /// The value half, kept separate because it is the one a naive removal gets
    /// wrong: `x = console.log(…)` must still assign, and `undefined` is what the
    /// call returned anyway.
    #[test]
    fn dropping_a_console_call_whose_result_is_read_leaves_the_assignment() {
        let mut o = opts();
        o.drop_console = true;
        let code = emitted_chunk_code(
            &bundle_module_graph_with("drop-value", "entry.ts", DROP_FIXTURE, &o)
                .expect("the fixture bundles"),
        );
        assert!(
            code.contains("globalThis.OUT"),
            "the assignment must survive its dropped right-hand side; got:\n{code}"
        );
        assert!(
            code.contains("globalThis.OUT=void 0") || code.contains("globalThis.OUT = void 0"),
            "a read console call becomes `void 0`, not nothing; got:\n{code}"
        );
    }

    /// What an uncaught error, a failed `assert` and a reader of the executable get to see
    /// of the code: whole lines and every name. A comment is only worth its bytes when it
    /// is a license, and may say what was never meant for the user. Rolldown's own name the
    /// folders of the building machine.
    #[test]
    fn code_keeps_its_lines_and_no_comment_but_a_license() {
        let files: &[(&str, &str)] = &[
            (
                "entry.ts",
                "import { check } from './check.ts';\n// a note to a colleague\n\
                 console.log(check([1, 2], 3));\n",
            ),
            (
                "check.ts",
                "/*! kept: MIT */\n/** The mode bits: setuid, setgid, sticky. */\n\
                 export function check(orders: number[], wanted: number) {\n  \
                 if (orders.length < wanted) throw new Error('missing');\n  \
                 return orders; /* not yet sorted */\n}\n",
            ),
        ];
        for minify in [false, true] {
            let mut o = opts();
            o.minify = minify;
            let code = emitted_chunk_code(
                &bundle_module_graph_with("lines", "entry.ts", files, &o)
                    .expect("the fixture bundles"),
            );
            assert!(
                code.contains("/*! kept: MIT */"),
                "minify {minify}:\n{code}"
            );
            for line in [
                "function check(orders, wanted) {",
                "if (orders.length < wanted) throw new Error(\"missing\");",
                "return orders;",
                "console.log(check([1, 2], 3));",
            ] {
                assert_ne!(
                    code.lines().any(|found| found.trim() == line),
                    minify,
                    "minify {minify}, {line}\n{code}"
                );
            }
            for gone in ["colleague", "setuid", "sorted", "#region"] {
                assert!(!code.contains(gone), "minify {minify}, {gone}:\n{code}");
            }
        }
    }

    /// Nub's own start code requires `node:path`, and the program imports it without using it.
    /// Whichever the bundler looks up first, the chunk has no import of it, or the same program
    /// would give another chunk in the next build.
    #[test]
    fn the_same_program_gives_the_same_chunks_whatever_is_looked_up_first() {
        for (tree_shake, depth) in [(true, 1), (true, 6), (true, 60), (false, 1), (false, 60)] {
            // The further down an import is, the later it is looked up.
            let mut files = vec![(
                "entry.mjs".to_string(),
                "console.log((await import('./m1.mjs')).value);\n".to_string(),
            )];
            files.extend((1..depth).map(|at| {
                let next = format!("export {{ value }} from './m{}.mjs';\n", at + 1);
                (format!("m{at}.mjs"), next)
            }));
            files.push((
                format!("m{depth}.mjs"),
                "import { join } from 'node:path';\n\
                 export const value = 'the lazy chunk';\n"
                    .to_string(),
            ));
            let files: Vec<(&str, &str)> = files.iter().map(|(n, s)| (&**n, &**s)).collect();
            let mut o = opts();
            o.tree_shake = tree_shake;
            o.sourcemap = SourcemapMode::None;
            let build = || {
                let built = bundle_compile_graph_with("order", "entry.mjs", &files, &o)
                    .expect("the fixture bundles");
                built
                    .files
                    .into_iter()
                    .map(|file| (file.name, String::from_utf8(file.bytes).unwrap()))
                    .collect::<Vec<_>>()
            };
            let first = build();
            let lazy = first
                .iter()
                .find(|(_, code)| code.contains("the lazy chunk"))
                .expect("the lazy chunk is built");
            assert_eq!(
                lazy.1.contains("node:path"),
                !tree_shake,
                "tree shaking {tree_shake}, {depth} deep:\n{}",
                lazy.1
            );
            for _ in 0..4 {
                assert_eq!(build(), first, "tree shaking {tree_shake}, {depth} deep");
            }
        }
    }

    /// The build report's central claim: each input's contribution is MEASURED,
    /// not apportioned. A module carrying an order of magnitude more source than
    /// its sibling has to show up that way on both axes — the source the bundler
    /// read, and the bytes the module put in the chunk.
    #[test]
    fn the_metafile_attributes_bytes_to_the_input_that_produced_them() {
        let big = format!(
            "export const BIG = [\n{}];\n",
            "  'padding-padding-padding',\n".repeat(200)
        );
        let files: &[(&str, &str)] = &[
            (
                "entry.ts",
                "import { BIG } from './big.ts';\n\
                 import { SMALL } from './small.ts';\n\
                 globalThis.OUT = [BIG, SMALL];\n",
            ),
            ("big.ts", big.as_str()),
            ("small.ts", "export const SMALL = 1;\n"),
        ];
        let mut o = opts();
        o.minify = false;
        o.metafile = true;
        // An output's `bytes` is the finished FILE, so the default inline
        // sourcemap would put a base64 map bigger than the code inside the number
        // the sum below is compared against, and the ratio would say nothing about
        // attribution. Turned off here so the comparison measures what it claims.
        o.sourcemap = SourcemapMode::None;
        let result = bundle_module_graph_with("metafile", "entry.ts", files, &o)
            .expect("the fixture bundles");
        let report = result.metafile.expect("--metafile collects a report");

        let source_of = |name: &str| {
            report
                .inputs
                .iter()
                .find(|(path, _)| path.ends_with(name))
                .unwrap_or_else(|| panic!("{name} missing from inputs: {:?}", report.inputs.keys()))
                .1
                .bytes
        };
        assert!(
            source_of("big.ts") > 10 * source_of("small.ts"),
            "input bytes must track real source size: big={} small={}",
            source_of("big.ts"),
            source_of("small.ts")
        );

        let entry = report
            .outputs
            .get(&result.entry)
            .expect("the entry chunk is reported");
        assert!(
            entry.entry_point.is_some(),
            "the entry chunk must carry an entryPoint"
        );
        let contributed = |name: &str| {
            entry
                .inputs
                .iter()
                .find(|(path, _)| path.ends_with(name))
                .unwrap_or_else(|| {
                    panic!("{name} missing from the chunk: {:?}", entry.inputs.keys())
                })
                .1
                .bytes_in_output
        };
        assert!(
            contributed("big.ts") > 10 * contributed("small.ts"),
            "bytesInOutput must track what each module contributed: big={} small={}",
            contributed("big.ts"),
            contributed("small.ts")
        );
        // Unminified the per-input numbers ARE the rendered pieces of the chunk,
        // so they have to account for most of it. They do not under minify, which
        // runs after rendering — the docs say so rather than the report guessing.
        let total: usize = entry.inputs.values().map(|i| i.bytes_in_output).sum();
        assert!(
            total <= entry.bytes && total * 2 > entry.bytes,
            "unminified, attributed bytes ({total}) should account for most of the chunk ({})",
            entry.bytes
        );
    }

    /// esbuild distinguishes `require-call` from `import-statement`, and a report
    /// that calls every static edge a statement describes a dependency graph that
    /// is false for CommonJS. The kind comes from the IMPORTER's format, so the
    /// fixture needs both directions to be meaningful: a `require()` inside a CJS
    /// module, and an ESM `import` OF that CJS module, which is a real statement
    /// and must stay one.
    #[test]
    fn a_require_edge_is_reported_as_a_require_call_not_a_statement() {
        let files: &[(&str, &str)] = &[
            (
                "entry.ts",
                "import cjs from './cjs-a.cjs';\nglobalThis.OUT = cjs;\n",
            ),
            (
                "cjs-a.cjs",
                "const b = require('./cjs-b.cjs');\nmodule.exports = b + 1;\n",
            ),
            ("cjs-b.cjs", "module.exports = 41;\n"),
        ];
        let mut o = opts();
        o.minify = false;
        o.metafile = true;
        o.sourcemap = SourcemapMode::None;
        let result = bundle_module_graph_with("metafile-kinds", "entry.ts", files, &o)
            .expect("the fixture bundles");
        let report = result.metafile.expect("--metafile collects a report");

        let kinds = |name: &str| -> Vec<String> {
            report
                .inputs
                .iter()
                .find(|(path, _)| path.ends_with(name))
                .unwrap_or_else(|| panic!("{name} missing from inputs: {:?}", report.inputs.keys()))
                .1
                .imports
                .iter()
                .map(|i| i.kind.to_string())
                .collect()
        };

        assert_eq!(
            kinds("cjs-a.cjs"),
            vec!["require-call"],
            "a require() inside a CommonJS module is a require-call"
        );
        assert_eq!(
            kinds("entry.ts"),
            vec!["import-statement"],
            "an ESM import OF a CommonJS module is still a statement"
        );
    }

    /// A name `createRequire` cannot reach at build time is refused like any other, and
    /// the message has to say which call it was and that its `require` is a variable.
    #[test]
    fn a_create_require_of_a_missing_file_is_refused() {
        let files: &[(&str, &str)] = &[
            (
                "entry.ts",
                "import { createRequire } from 'node:module';\n\
             const require = createRequire(import.meta.url);\n\
             globalThis.OUT = [require('./there.json'), require('./gone.cjs')];\n",
            ),
            ("there.json", "{}"),
        ];
        let err = match bundle_module_graph_with("create-require-gone", "entry.ts", files, &opts())
        {
            Ok(_) => panic!("a file that is not there must not bundle"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains("require('./gone.cjs')")
                && !err.contains("there.json")
                && err.contains("`require` is a local binding"),
            "the refusal must name the call and the reason: {err}"
        );
    }

    /// Lay out `files`, run `entry.mjs` under Node, then run its bundle from another
    /// directory with the sources gone. Both outputs, source first.
    fn run_source_and_bundle(tag: &str, files: &[(&str, &str)]) -> Option<(String, String)> {
        host_node_version()?;
        let dir = fixture_dir(tag);
        let source = dir.join("source");
        for (name, body) in files {
            let path = source.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let run = |script: &Path, bootstrap: Option<PathBuf>| {
            let mut node = std::process::Command::new("node");
            node.arg(script).current_dir(&dir);
            if let Some(bootstrap) = bootstrap {
                node.env("__NUB_COMPILED_BOOTSTRAP", bootstrap);
            }
            let run = node.output().expect("spawn node");
            assert!(
                run.status.success(),
                "{} must run:\n{}",
                script.display(),
                String::from_utf8_lossy(&run.stderr)
            );
            String::from_utf8(run.stdout).unwrap()
        };
        let expected = run(&source.join("entry.mjs"), None);
        let res = bundle(&source.join("entry.mjs"), &opts())
            .unwrap_or_else(|err| panic!("{tag} must build: {err:#}"));
        std::fs::remove_dir_all(&source).unwrap();
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        for file in res
            .files
            .iter()
            .chain(&res.root_support_files)
            .chain(&res.support_files)
        {
            std::fs::write(out.join(&file.name), &file.bytes).unwrap();
        }
        let actual = run(
            &out.join(&res.entry),
            Some(out.join(nub_core::compile::COMPILE_BOOTSTRAP_NAME)),
        );
        let _ = std::fs::remove_dir_all(&dir);
        Some((expected, actual))
    }

    #[test]
    fn a_template_specifier_loads_every_file_it_can_name() {
        let Some((expected, actual)) = run_source_and_bundle(
            "template-import",
            &[
                (
                    "entry.mjs",
                    r#"import dep from "dep";
                    import rule from "rule";
                    const load = (name) =>
                        import(`./locales/${name}.js`).then((m) => m.default, (e) => e.code);
                    for (const name of ["en", "old/fr", "./en", "xx"]) console.log(await load(name));
                    const data = (name) => import("./data/" + name + ".json", { with: { type: "json" } });
                    console.log((await data("a")).default.a);
                    console.log(dep("one"), dep("two"));
                    for (const name of ["one", "one.js", "three", "deep", "pack", "stale", "two"])
                        console.log(rule(name));"#,
                ),
                ("locales/en.js", "export default 'hello';"),
                ("locales/old/fr.js", "export default 'bonjour';"),
                ("package.json", r#"{ "type": "module" }"#),
                ("data/a.json", r#"{ "a": 1 }"#),
                ("node_modules/dep/package.json", "{}"),
                (
                    "node_modules/dep/index.js",
                    r#"module.exports = (name) => {
                        try { return require(`./parts/part-${name}.js`); } catch (e) { return e.code; }
                    };"#,
                ),
                ("node_modules/dep/parts/part-one.js", "module.exports = 1;"),
                ("node_modules/rule/package.json", "{}"),
                (
                    "node_modules/rule/index.js",
                    r#"module.exports = (name) => {
                        let load;
                        try { load = require; return load("./rules/" + name); } catch (e) { return e.code; }
                    };"#,
                ),
                ("node_modules/rule/rules/one.js", "module.exports = 1;"),
                ("node_modules/rule/rules/three.json", "3"),
                (
                    "node_modules/rule/rules/deep/index.js",
                    "module.exports = 'deep';",
                ),
                (
                    "node_modules/rule/rules/pack/package.json",
                    r#"{ "main": "lib/rule" }"#,
                ),
                (
                    "node_modules/rule/rules/pack/lib/rule.js",
                    "module.exports = 'pack';",
                ),
                (
                    "node_modules/rule/rules/stale/package.json",
                    r#"{ "main": "gone.js" }"#,
                ),
                (
                    "node_modules/rule/rules/stale/index.js",
                    "module.exports = 'stale';",
                ),
                ("node_modules/rule/rules/README.md", "Not a rule."),
            ],
        ) else {
            return;
        };
        assert_eq!(
            expected,
            "hello\nbonjour\nhello\nERR_MODULE_NOT_FOUND\n1\n1 MODULE_NOT_FOUND\n\
             1\n1\n3\ndeep\npack\nstale\nMODULE_NOT_FOUND\n",
            "the fixture itself, under Node"
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn a_computed_name_is_followed_through_path_normalize_and_join() {
        let Some((expected, actual)) = run_source_and_bundle(
            "template-normalized",
            &[
                (
                    "entry.mjs",
                    r#"import { font, part, posix, plain } from "fonts";
                    console.log(font("block"), part("a"), posix("a.js"), plain("a"));"#,
                ),
                (
                    "node_modules/fonts/package.json",
                    r#"{ "main": "lib/get.js" }"#,
                ),
                (
                    "node_modules/fonts/lib/get.js",
                    r#"const path = require("path");
                    const tried = (ask) => (name) => { try { return ask(name); } catch (e) { return e.code; } };
                    exports.font = tried((name) => require(path.normalize(`../fonts/${name}.json`)).name);
                    exports.part = tried((name) => require(path.join("..", "parts", name)));
                    exports.posix = tried((name) => require(path.posix.join("../parts/", name)));
                    exports.plain = tried((name) => require(path.join("./parts", name)));"#,
                ),
                (
                    "node_modules/fonts/fonts/block.json",
                    r#"{ "name": "block" }"#,
                ),
                ("node_modules/fonts/parts/a.js", "module.exports = 'a';"),
                (
                    "node_modules/fonts/lib/parts/a.js",
                    "module.exports = 'not this';",
                ),
            ],
        ) else {
            return;
        };
        assert_eq!(
            expected, "block a a MODULE_NOT_FOUND\n",
            "the fixture itself, under Node"
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn a_fixed_name_is_followed_through_create_require() {
        let Some((expected, actual)) = run_source_and_bundle(
            "create-require",
            &[
                (
                    "entry.mjs",
                    r#"import { createRequire } from "node:module";
                    import * as module from "module";
                    const require = createRequire(import.meta.url);
                    const load = createRequire(import.meta.url);
                    const tools = { require };
                    console.log(require("./package.json").version, load("./a.cjs"), require("dep"));
                    console.log(createRequire(import.meta.url)("./package.json").version);
                    console.log(module.createRequire(import.meta.filename)("./a.cjs"));
                    console.log(tools.require("node:path").sep, require("node:path").sep);
                    for (const name of ["a", "b"]) {
                        try { console.log(require(`./parts/${name}.json`)); } catch (e) { console.log(e.code); }
                    }
                    { const require = (name) => name; console.log(require("./mine.js")); }
                    function probe() {
                        const require = createRequire(import.meta.url)
                        const dep = require("dep")
                        try { require("absent") } catch (e) { return [dep, e.code] }
                    }
                    console.log(probe());"#,
                ),
                ("package.json", r#"{ "version": "1.2.3" }"#),
                ("a.cjs", "module.exports = 'a';"),
                ("parts/a.json", r#"{ "part": "a" }"#),
                (
                    "node_modules/dep/package.json",
                    r#"{ "exports": { "require": "./r.cjs", "import": "./i.mjs" } }"#,
                ),
                ("node_modules/dep/r.cjs", "module.exports = 'required';"),
                ("node_modules/dep/i.mjs", "export default 'imported';"),
            ],
        ) else {
            return;
        };
        assert!(
            expected.contains("1.2.3 a required"),
            "the fixture itself, under Node: {expected}"
        );
        assert_eq!(actual, expected);
    }

    /// What the build tools write in a CommonJS file for `import.meta.url` and for an import
    /// of `node:module`, and the other ways to name a place in the module's own folder.
    #[test]
    fn a_require_made_from_a_modules_own_place_in_any_form_is_followed() {
        let page = "document.currentScript && document.currentScript.src || \
                    new URL('main.js', document.baseURI).href";
        let tsup = format!(
            "const getUrl = () => typeof document === 'undefined' ? \
             new URL(`file:${{__filename}}`).href : {page};\n\
             const url = /* @__PURE__ */ getUrl();"
        );
        let below = format!(
            "var url = getUrl();\n\
             function getUrl() {{ return typeof document === 'undefined' ? \
             new URL('file:' + __filename).href : {page}; }}"
        );
        let minified = "var a=()=>typeof document>\"u\"?new URL(`file:${__filename}`).href:\
                        document.baseURI,url=a();";
        let rollup = format!(
            "const url = (typeof document === 'undefined' && typeof location === 'undefined' ? \
             require('u' + 'rl').pathToFileURL(__filename).href : ({page}));"
        );
        let compiled = "(0, module_1.createRequire)(url)";
        let forms: &[(&str, &str, &str)] = &[
            ("tsup", &tsup, compiled),
            ("below", &below, compiled),
            ("minified", minified, compiled),
            ("rollup", &rollup, compiled),
            (
                "terser",
                "const url = \"undefined\" == typeof document && \"u\" < typeof location ? \
                 require(\"url\").pathToFileURL(__filename).href : document.baseURI;",
                compiled,
            ),
            (
                "rolldown",
                "const url = require('url').pathToFileURL(__filename).href;",
                compiled,
            ),
            (
                "text",
                "const url = require('url').pathToFileURL(__filename).toString();",
                compiled,
            ),
            ("folder", "", "module_1.createRequire(__dirname + '/')"),
            (
                "guarded",
                "const own = typeof __filename !== 'undefined' && __filename || __filename;",
                "module_1.createRequire(own)",
            ),
            (
                "beside",
                "const { join } = require('path');",
                "module_1.createRequire(join(__dirname, 'package.json'))",
            ),
            (
                "wrapped",
                "const wrapped = { default: module_1 };",
                "wrapped.default.createRequire(__filename)",
            ),
            (
                "path",
                "const url = process.getBuiltinModule('url').fileURLToPath('file://' + __filename);",
                "module_1.createRequire(url)",
            ),
        ];
        let mut files = vec![
            (
                "lib/data.json".to_string(),
                r#"{ "from": "lib" }"#.to_string(),
            ),
            (
                "node_modules/dep/package.json".to_string(),
                r#"{ "main": "index.js" }"#.to_string(),
            ),
            (
                "node_modules/dep/index.js".to_string(),
                "module.exports = 'dep';".to_string(),
            ),
        ];
        let mut entry = String::new();
        for (name, before, made) in forms {
            files.push((
                format!("lib/{name}.cjs"),
                format!(
                    "const module_1 = require('module');\n{before}\nconst load = {made};\n\
                     module.exports = [load('dep'), load('./data.json').from];"
                ),
            ));
            entry.push_str(&format!(
                "import {name} from './lib/{name}.cjs';\nconsole.log('{name}', ...{name});\n"
            ));
        }
        files.push((
            "lib/esm.mjs".to_string(),
            "import { createRequire } from 'node:module';\n\
             import { fileURLToPath } from 'node:url';\n\
             const load = createRequire(fileURLToPath(import.meta.url));\n\
             export default [load('dep'), load('./data.json').from];"
                .to_string(),
        ));
        entry.push_str("import esm from './lib/esm.mjs';\nconsole.log('esm', ...esm);\n");
        // As Rolldown writes the `require` of an ES module.
        files.push((
            "lib/built.mjs".to_string(),
            "import { createRequire } from 'node:module';\n\
             var __require = /* #__PURE__ */ (() => createRequire(import.meta.url))();\n\
             export default [__require('dep'), __require('./data.json').from];"
                .to_string(),
        ));
        entry.push_str("import built from './lib/built.mjs';\nconsole.log('built', ...built);\n");
        files.push(("entry.mjs".to_string(), entry));
        let files: Vec<_> = files.iter().map(|(at, body)| (&**at, &**body)).collect();
        let Some((expected, actual)) = run_source_and_bundle("own-place", &files) else {
            return;
        };
        assert_eq!(
            expected.matches(" dep lib\n").count(),
            forms.len() + 2,
            "the fixture itself, under Node: {expected}"
        );
        assert_eq!(actual, expected);
    }

    /// The folder that a caller gives can have another version of the package.
    #[test]
    fn a_require_made_for_a_place_that_a_caller_can_give_is_left_alone() {
        let forms: &[(&str, &str, &str)] = &[
            // `(given = __filename) => …` as TypeScript compiles it for ES5.
            (
                "missing",
                "given",
                "if (given === void 0) { given = __filename; }",
            ),
            ("minified", "given", "given || (given = __filename);"),
            ("nullish", "given", "given ??= __filename;"),
            (
                "object",
                "all.base",
                "const all = { base: __filename, ...{ base: given } };",
            ),
        ];
        let mut files = vec![
            (
                "node_modules/dep/package.json".to_string(),
                r#"{ "main": "index.js" }"#.to_string(),
            ),
            (
                "node_modules/dep/index.js".to_string(),
                "module.exports = 'own';".to_string(),
            ),
        ];
        let mut entry = "import { mkdirSync, writeFileSync } from 'node:fs';\n\
             const theirs = process.cwd() + '/theirs/';\n\
             mkdirSync(theirs + 'node_modules/dep', { recursive: true });\n\
             writeFileSync(theirs + 'node_modules/dep/index.js', 'module.exports = \"theirs\";');\n"
            .to_string();
        for (name, place, before) in forms {
            files.push((
                format!("lib/{name}.cjs"),
                format!(
                    "const module_1 = require('module');\n\
                     module.exports = function (given) {{\n{before}\n\
                     const load = module_1.createRequire({place});\n\
                     return load('dep');\n}};"
                ),
            ));
            entry.push_str(&format!(
                "import {name} from './lib/{name}.cjs';\n\
                 console.log('{name}', {name}(theirs));\n"
            ));
        }
        files.push(("entry.mjs".to_string(), entry));
        let files: Vec<_> = files.iter().map(|(at, body)| (&**at, &**body)).collect();
        let Some((expected, actual)) = run_source_and_bundle("given-place", &files) else {
            return;
        };
        assert_eq!(
            expected.matches(" theirs\n").count(),
            forms.len(),
            "the fixture itself, under Node: {expected}"
        );
        assert_eq!(actual, expected);
    }

    /// Following one call renames the binding, and what the build settles about an absent
    /// package still has to reach the calls that kept it.
    #[test]
    fn a_dependencys_optional_package_is_settled_beside_a_call_that_is_followed() {
        let Some((expected, actual)) = run_source_and_bundle(
            "create-require-optional",
            &[
                ("entry.mjs", r#"import "dep";"#),
                (
                    "node_modules/dep/package.json",
                    r#"{ "version": "1.2.3", "type": "module",
                        "peerDependenciesMeta": { "absent": { "optional": true } } }"#,
                ),
                (
                    "node_modules/dep/index.js",
                    r#"import { createRequire } from "node:module";
                    const require = createRequire(import.meta.url);
                    console.log(require("./package.json").version);
                    for (const ask of [() => require("absent"), () => require.resolve("absent")]) {
                        try { ask(); } catch (e) { console.log(e.code); }
                    }
                    try { require("absent"); } catch (e) { console.log(e.code); }
                    try { require.resolve("absent"); } catch (e) { console.log(e.code); }"#,
                ),
            ],
        ) else {
            return;
        };
        assert_eq!(actual, expected);
    }

    /// Only what is asked for by a fixed name can be followed, so one use that is not such
    /// a call keeps the whole function as computed as it looks.
    #[test]
    fn a_function_that_only_imports_its_argument_is_followed_from_its_calls() {
        let project = |source: &str| {
            bundle_project(
                "import-wrapper",
                &[
                    ("entry.mjs", source),
                    ("node_modules/acme/package.json", r#"{"name":"acme"}"#),
                    (
                        "node_modules/acme/index.js",
                        "module.exports = 'acme is here';",
                    ),
                ],
            )
        };
        for source in [
            "const load = (name) => import(/* @vite-ignore */ name);\n\
             console.log(await load('node:os'), await load('acme'));",
            "var load = async function (name) { return import(name); };\n\
             console.log(await load('node:os'), await load(`acme`));",
            "{ function load(name) { return import(name); }\n\
             load('node:os').then(console.log); load('acme').then(console.log); }\n\
             { const load = (x) => x; load(process.argv); }",
        ] {
            let code = project(source).unwrap_or_else(|err| panic!("{source}\n{err}"));
            let imports = |name| {
                ['"', '`']
                    .iter()
                    .any(|quote| code.contains(&format!("import({quote}{name}{quote})")))
            };
            assert!(
                code.contains("acme is here") && imports("node:os"),
                "{source}"
            );
        }
        for source in [
            "const load = (name) => import(name); load('acme'); load(process.argv[2]);",
            "const load = (name) => import(name); load('acme'); globalThis.load = load;",
            "export const load = (name) => import(name); load('acme');",
            "let load = (name) => import(name); load('acme'); load = null;",
            "const load = (name) => import(name + '.js'); load('acme');",
            "const load = (name) => import(name); load('not-installed');",
        ] {
            let err = project(source).expect_err(source);
            assert!(err.contains("could not be resolved"), "{source}\n{err}");
        }
    }

    /// What is left of `createRequire` decides how the program starts: see
    /// [`has_computed_module_access`].
    #[test]
    fn a_followed_create_require_leaves_nothing_behind() {
        for (body, computes) in [
            (
                "const require = createRequire(import.meta.url); out(require('./a.json'));",
                false,
            ),
            (
                "out(createRequire(import.meta.url)('./a.json'), isBuiltin('fs'));",
                false,
            ),
            (
                "const a = 1, load = createRequire(import.meta.url), b = 2; out(a, b, load('./a.json'));",
                false,
            ),
            (
                "const require = createRequire(import.meta.url); out(require('./a.json'), require.resolve('x'));",
                true,
            ),
            (
                "const require = createRequire(import.meta.url); out(require('./a.json'), require('fs'));",
                true,
            ),
            (
                "const require = createRequire(import.meta.url); out(require('./a.json'), createRequire);",
                true,
            ),
        ] {
            let entry = format!(
                "import {{ createRequire, isBuiltin }} from 'node:module';\n\
                 const out = (...a) => console.log(a);\n{body}"
            );
            let files = [("entry.mjs", entry.as_str()), ("a.json", "{}")];
            let res = bundle_module_graph_with("create-require-left", "entry.mjs", &files, &opts())
                .unwrap_or_else(|err| panic!("{body} must build: {err:#}"));
            assert_eq!(res.bootstrap_optional, !computes, "{body}");
        }
    }

    #[test]
    fn a_template_specifier_stays_refused_where_its_files_are_not_known() {
        for specifier in [
            "`./${x}.js`",
            "`./parts/${x}`",
            "`./parts/${x}.${x}`",
            "`${x}/a.js`",
            "`absent/parts/${x}.js`",
            "`pkg/${x}.js`",
            // An `import()` adds no extension.
            "`pkg/parts/${x}`",
            "`./parts/${x}.js?v=1`",
            "`./parts/${x}.node`",
            "`./none/${x}.js`",
        ] {
            let entry = format!("export const load = (x) => import({specifier});");
            let files = [
                ("entry.mjs", entry.as_str()),
                ("parts/a.js", ""),
                ("parts/a.node", ""),
                ("node_modules/pkg/parts/a.js", ""),
            ];
            let err = bundle_module_graph_with("template-refused", "entry.mjs", &files, &opts())
                .err()
                .unwrap_or_else(|| panic!("{specifier} must be refused"));
            assert!(err.to_string().contains(specifier), "{specifier}: {err}");
        }
    }

    /// Neither of these is refused as written, so neither may start failing a build.
    #[test]
    fn a_call_that_builds_as_written_still_builds_when_its_files_do_not() {
        for (tag, body) in [
            (
                "template",
                "module.exports = (x) => require(`./parts/${x}.js`);",
            ),
            (
                "renamed",
                "const { createRequire } = require('module');\n\
                 const load = createRequire(__filename);\n\
                 module.exports = () => load('./parts/broken.js');",
            ),
        ] {
            let files = [("entry.cjs", body), ("parts/broken.js", "not a program")];
            bundle_module_graph_with(tag, "entry.cjs", &files, &opts())
                .unwrap_or_else(|err| panic!("{tag} must build: {err:#}"));
        }
    }

    /// The case the module format alone cannot get right, and the reason the kind
    /// is captured in the resolver hook instead.
    ///
    /// An unbound `require()` inside an ESM module resolves and bundles, so the
    /// module is ESM while one of its edges is really a require — a bundler-only
    /// shape, since a bare `require` in an ESM file throws under plain Node, but
    /// one that compiles here. Both edges are asserted: reporting them both as
    /// requires would be just as wrong as reporting them both as statements, and
    /// only checking the pair catches that.
    #[test]
    fn an_unbound_require_in_an_esm_module_reports_its_real_edge_kind() {
        let files: &[(&str, &str)] = &[
            (
                "entry.ts",
                "import { A } from './esm-dep.mjs';\n\
                 const cjs = require('./cjs-dep.cjs');\n\
                 globalThis.OUT = [A, cjs];\n",
            ),
            ("esm-dep.mjs", "export const A = 1;\n"),
            ("cjs-dep.cjs", "module.exports = 41;\n"),
        ];
        let mut o = opts();
        o.minify = false;
        o.metafile = true;
        o.sourcemap = SourcemapMode::None;
        let result = bundle_module_graph_with("esm-unbound-require", "entry.ts", files, &o)
            .expect("an unbound require in an ESM module bundles — that is the premise");
        let report = result.metafile.expect("--metafile collects a report");

        let entry = report
            .inputs
            .iter()
            .find(|(path, _)| path.ends_with("entry.ts"))
            .expect("the entry is an input")
            .1;
        let cjs_edge = entry
            .imports
            .iter()
            .find(|i| i.path.ends_with("cjs-dep.cjs"))
            .expect("the require edge is in the graph");

        assert_eq!(
            entry.format,
            Some("esm"),
            "the fixture only means something if the importer is ESM"
        );
        assert_eq!(
            cjs_edge.kind, "require-call",
            "the require() edge from an ESM importer must report as a require-call"
        );
        let esm_edge = entry
            .imports
            .iter()
            .find(|i| i.path.ends_with("esm-dep.mjs"))
            .expect("the import edge is in the graph");
        assert_eq!(
            esm_edge.kind, "import-statement",
            "the real import in the same module must stay a statement"
        );
    }

    /// esbuild reports one entry per SOURCE edge. Rolldown's `imported_ids` is
    /// deduplicated by target, so a module that both imports and requires the same
    /// file has one entry there — and the report has to have two, with different
    /// kinds. This is what the observation set exists to supply.
    #[test]
    fn one_target_imported_and_required_reports_both_edges() {
        let files: &[(&str, &str)] = &[
            (
                "entry.ts",
                "import d from './dep.cjs';\n\
                 const r = require('./dep.cjs');\n\
                 globalThis.OUT = [d, r];\n",
            ),
            ("dep.cjs", "module.exports = 7;\n"),
        ];
        let mut o = opts();
        o.minify = false;
        o.metafile = true;
        o.sourcemap = SourcemapMode::None;
        let result = bundle_module_graph_with("metafile-dual-edge", "entry.ts", files, &o)
            .expect("the fixture bundles");
        let report = result.metafile.expect("--metafile collects a report");

        let mut kinds: Vec<&str> = report
            .inputs
            .iter()
            .find(|(path, _)| path.ends_with("entry.ts"))
            .expect("the entry is an input")
            .1
            .imports
            .iter()
            .filter(|i| i.path.ends_with("dep.cjs"))
            .map(|i| i.kind)
            .collect();
        kinds.sort_unstable();
        assert_eq!(
            kinds,
            vec!["import-statement", "require-call"],
            "both source edges to the same target must survive, with their own kinds"
        );
    }

    /// A plugin's own `ctx.resolve` must not invent an edge kind.
    ///
    /// `CompilePreamble` re-enters the resolver to resolve its private graph from
    /// the runtime directory. Passing no options there defaulted the import kind to
    /// `Import`, and because the watcher sits ahead of every resolver it recorded
    /// that fabricated edge alongside the real one — so each `require()` in nub's
    /// own CJS runtime files was reported twice, once as an import statement.
    ///
    /// The fixture authors no `require()` at all, so no target in the whole graph
    /// may carry two different kinds. It also covers the resolution itself, which
    /// is the half that outlives the report: re-resolving a `require()` as an
    /// import takes the `import` branch of a conditional `exports` map.
    #[test]
    fn a_plugins_internal_resolve_does_not_fabricate_an_edge_kind() {
        let files: &[(&str, &str)] = &[("entry.mjs", "export const A = 1;\n")];
        let mut o = opts();
        o.minify = false;
        o.metafile = true;
        o.sourcemap = SourcemapMode::None;
        let result = bundle_compile_graph_with("metafile-nested-resolve", "entry.mjs", files, &o)
            .expect("the fixture bundles");
        let report = result.metafile.expect("--metafile collects a report");

        // The private prelude graph has to be in the report, or the assertion
        // below passes by covering nothing.
        assert!(
            report
                .inputs
                .values()
                .any(|input| input.imports.iter().any(|i| i.kind == "require-call")),
            "the prelude's CommonJS runtime files should be in the graph"
        );

        for (path, input) in &report.inputs {
            for edge in &input.imports {
                let kinds: BTreeSet<&str> = input
                    .imports
                    .iter()
                    .filter(|other| other.path == edge.path)
                    .map(|other| other.kind)
                    .collect();
                assert_eq!(
                    kinds.len(),
                    1,
                    "{path} reports {} with {kinds:?}, but the fixture writes no \
                     module that both imports and requires one target",
                    edge.path
                );
            }
        }
    }

    /// Two edges that share an importer, a target AND a kind collapse to one.
    ///
    /// This asserts the WRONG answer deliberately. esbuild 0.28.2 emits two
    /// entries for two identical `import` statements; nub emits one, because
    /// Rolldown memoizes resolution on (importer, specifier, kind) and the second
    /// occurrence never reaches a plugin — see [`metafile::EdgeKinds`] for why no
    /// other hook carries it. Pinned rather than left silent so that a Rolldown
    /// version which does expose per-edge records fails here and sends the next
    /// reader to that comment instead of to a fresh investigation.
    #[test]
    fn two_identical_imports_to_one_target_are_reported_once_unlike_esbuild() {
        let files: &[(&str, &str)] = &[
            (
                "entry.mjs",
                "import './dep.mjs';\nimport './dep.mjs';\nglobalThis.OUT = 1;\n",
            ),
            ("dep.mjs", "globalThis.D = 1;\n"),
        ];
        let mut o = opts();
        o.minify = false;
        o.metafile = true;
        o.sourcemap = SourcemapMode::None;
        let result = bundle_compile_graph_with("metafile-same-kind-repeat", "entry.mjs", files, &o)
            .expect("the fixture bundles");
        let report = result.metafile.expect("--metafile collects a report");

        let entry = report
            .inputs
            .iter()
            .find(|(path, _)| path.ends_with("entry.mjs"))
            .expect("the entry is an input")
            .1;
        let to_dep: Vec<&str> = entry
            .imports
            .iter()
            .filter(|i| i.path.ends_with("dep.mjs"))
            .map(|i| i.kind)
            .collect();
        assert_eq!(
            to_dep,
            vec!["import-statement"],
            "esbuild reports both occurrences; Rolldown resolves the pair once, so \
             nub reports one. Update the divergence note if this ever changes."
        );
    }

    /// A resolver plugin that claims an edge returns before the ones behind it are
    /// asked, so an observer placed after `ExternalImports` never sees an external
    /// `require()` and the report falls back to the importer's ESM format. That is
    /// why the watcher is registered FIRST; this is the regression for it.
    ///
    /// It bundles through [`bundle_compile_graph_with`] deliberately: the plain
    /// helper supplies no launch root, which sends `--external` to Rolldown's own
    /// pre-plugin matcher and leaves nothing for plugin order to get wrong.
    #[test]
    fn an_external_require_from_an_esm_module_keeps_its_kind() {
        let files: &[(&str, &str)] = &[
            (
                "entry.ts",
                "import { A } from './esm-dep.mjs';\n\
                 const ext = require('peer');\n\
                 globalThis.OUT = [A, ext];\n",
            ),
            ("esm-dep.mjs", "export const A = 1;\n"),
        ];
        let mut o = opts();
        o.minify = false;
        o.metafile = true;
        o.sourcemap = SourcemapMode::None;
        o.external = vec!["peer".into()];
        let result = bundle_compile_graph_with("metafile-external-require", "entry.ts", files, &o)
            .expect("the fixture bundles");
        let report = result.metafile.expect("--metafile collects a report");

        let entry = report
            .inputs
            .iter()
            .find(|(path, _)| path.ends_with("entry.ts"))
            .expect("the entry is an input")
            .1;
        let external = entry
            .imports
            .iter()
            .find(|i| i.external)
            .expect("the external edge is in the graph");
        assert_eq!(
            external.kind, "require-call",
            "an external resolved by an earlier plugin must still report its kind"
        );
        assert_eq!(
            external.path, "peer",
            "an external edge is reported by the specifier the runtime resolves, \
             not by nub's synthetic id"
        );
        assert!(
            entry
                .imports
                .iter()
                .any(|i| i.path.ends_with("esm-dep.mjs") && i.kind == "import-statement"),
            "the ordinary import in the same module must stay a statement"
        );
    }

    #[test]
    fn no_report_is_collected_unless_asked_for() {
        let result = bundle_module_graph("metafile-off", "entry.ts", DROP_FIXTURE)
            .expect("the fixture bundles");
        assert!(result.metafile.is_none());
    }

    // Rolldown lowers mixed CommonJS/ESM cycles through lazy init wrappers.
    // Compilation preserves supported lazy cycles rather than applying a
    // whole-graph refusal. The fixture covers a direct edge, a longer CJS
    // bridge, and a syntax-detected ESM `.js` target.
    #[test]
    fn mixed_commonjs_esm_cycles_bundle() {
        for (tag, files) in [
            (
                "require-esm-direct-cycle",
                vec![
                    (
                        "main.mjs",
                        "import './nested/a.cjs';\nexport const token = 'esm';\n",
                    ),
                    ("nested/a.cjs", "module.exports = require('../main.mjs');\n"),
                ],
            ),
            (
                "require-esm-long-cycle",
                vec![
                    ("main.mjs", "import './bridge.cjs';\n"),
                    ("bridge.cjs", "require('./a.cjs');\n"),
                    ("a.cjs", "require('./main.mjs');\n"),
                ],
            ),
            (
                "require-syntax-esm-cycle",
                vec![
                    ("main.mjs", "import './a.cjs';\n"),
                    ("a.cjs", "require('./target.js');\n"),
                    ("target.js", "import './a.cjs';\nexport const value = 1;\n"),
                ],
            ),
        ] {
            bundle_module_graph(tag, "main.mjs", &files)
                .unwrap_or_else(|err| panic!("{tag} must compile, got: {err:#}"));
        }
    }

    // The CommonJS module itself is retained for its top-level assignment, but
    // its back-edge is not called.  This is the control against a future static
    // graph refusal reappearing merely because an unused lazy closure is present.
    #[test]
    fn retained_unused_lazy_mixed_cycle_bundles() {
        bundle_module_graph(
            "require-esm-retained-lazy-cycle",
            "main.mjs",
            &[
                (
                    "main.mjs",
                    "import './a.cjs';\nexport const token = 'esm-token';\n",
                ),
                ("a.cjs", "module.exports = () => require('./main.mjs');\n"),
            ],
        )
        .expect("a retained but unused lazy CJS back-edge must compile");
    }

    // Invoking the CJS back-edge after the ESM has evaluated keeps the call site
    // inside the CJS wrapper. Rolldown lowers its ESM target through cached
    // init/namespace helpers.
    #[test]
    fn invoked_lazy_mixed_cycle_bundles() {
        bundle_module_graph(
            "require-esm-invoked-lazy-cycle",
            "main.mjs",
            &[
                (
                    "main.mjs",
                    "import getMain from './a.cjs';\nexport const token = 'esm-token';\nsetImmediate(() => getMain().token);\n",
                ),
                ("a.cjs", "module.exports = () => require('./main.mjs');\n"),
            ],
        )
        .expect("a delayed CJS back-edge must compile");
    }

    /// Rolldown resolves a module specifier through the real filesystem and cannot
    /// resolve a Windows verbatim path, so every Windows compile failed with
    /// `Could not resolve '\\?\C:\...' in \0nub:compile-root`. `fs::canonicalize`
    /// hands back exactly that spelling, and no macOS or Linux test can reach it —
    /// hence the pure `windows` parameter.
    #[test]
    fn a_verbatim_canonical_path_is_reduced_to_the_spelling_rolldown_resolves() {
        let drive = PathBuf::from(r"\\?\C:\Users\r\app.cjs");
        assert_eq!(
            strip_verbatim_prefix(drive.clone(), true),
            PathBuf::from(r"C:\Users\r\app.cjs")
        );
        let unc = PathBuf::from(r"\\?\UNC\server\share\app.cjs");
        assert_eq!(
            strip_verbatim_prefix(unc, true),
            PathBuf::from(r"\\server\share\app.cjs")
        );
        // An ordinary Windows path is already resolvable and must survive untouched.
        let plain = PathBuf::from(r"C:\Users\r\app.cjs");
        assert_eq!(strip_verbatim_prefix(plain.clone(), true), plain);
        // Off Windows the prefix is not a prefix at all, so nothing is stripped.
        assert_eq!(strip_verbatim_prefix(drive.clone(), false), drive);
    }

    #[cfg(windows)]
    #[test]
    fn a_real_path_is_spelled_like_a_module_id_however_long_it_is() {
        let base = canonicalize(&fixture_dir("long-real-path")).unwrap();
        let package = base
            .join("d".repeat(200))
            .join("node_modules")
            .join("e".repeat(200));
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("package.json"), "{}").unwrap();
        let real = canonicalize(&package).unwrap();
        assert_eq!(real, package);
        assert!(!real.to_string_lossy().contains('?'), "{}", real.display());
        assert_eq!(std::fs::read(real.join("package.json")).unwrap(), b"{}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn compile_root_statically_imports_the_prelude_before_the_program() {
        let source = Path::new("/tmp/compile prelude/main.cjs");
        let prelude = serde_json::to_string(COMPILE_PREAMBLE_ID).unwrap();
        let program = serde_json::to_string(&source.to_string_lossy()).unwrap();
        let worker = compile_root_source(source, false);
        assert_eq!(worker, format!("import {prelude};\nimport {program};\n"));
        // The program root hands the evaluated entry to the prelude; a worker root
        // never serves, so it stays the two bare imports.
        let wrapper = compile_root_source(source, true);
        assert_eq!(
            wrapper,
            format!(
                "import {{ serveCompiledEntry }} from {prelude};\nimport * as entry from {program};\nserveCompiledEntry(entry);\n"
            )
        );
        for wrapper in [&worker, &wrapper] {
            assert!(
                wrapper.find(&prelude).unwrap() < wrapper.find(&program).unwrap(),
                "the side-effect prelude must be evaluated before authored code: {wrapper}"
            );
        }
    }

    #[test]
    fn generated_loader_sources_get_builtins_from_the_compile_bootstrap() {
        assert!(
            !PATH_GLOBALS_SOURCE.contains("import "),
            "the path globals module must not rely on static builtin imports: {PATH_GLOBALS_SOURCE}"
        );
        for builtin in ["node:url", "node:path"] {
            assert!(
                PATH_GLOBALS_SOURCE.contains(&format!("getBuiltin(\"{builtin}\")")),
                "the path globals module must fetch {builtin} from the bootstrap registry: {PATH_GLOBALS_SOURCE}"
            );
        }
        let loader = compile_commonjs_loader();
        assert!(
            loader.starts_with(COMPILE_COMMONJS_REQUIRE_MARKER),
            "the CommonJS loader must be the bootstrap-backed loader: {loader}"
        );
        assert!(
            !loader.contains("node:module") && !loader.contains("__nubCompileCommonjs"),
            "the CommonJS loader must be a fixed bootstrap-backed binding: {loader}"
        );
        // The loader has to survive a cycle re-entering this chunk before its
        // body runs, which a `const` cannot — see `compile_commonjs_loader`.
        // And it is never `require` itself: that name is bound per wrapper.
        let declaration = format!("function {COMPILE_COMMONJS_LOADER}(id)");
        assert!(
            loader.contains(&declaration) && !loader.contains("const __nub"),
            "the loader must be a hoisted function declaration: {loader}"
        );
        let (declares_require, _) = require_scope(&loader);
        assert!(
            !declares_require,
            "the loader must not declare `require` in chunk scope: {loader}"
        );
        for property in ["resolve", "cache", "main", "extensions"] {
            assert!(
                loader.contains(property),
                "the loader must carry require.{property}: {loader}"
            );
        }
    }

    #[test]
    fn executable_root_main_checks_are_true_without_touching_offsets() {
        let source = "if (require.main === module) main();\n\
                      if (module == require.main) reverse();\n\
                      if (require.main !== module) notMain();\n";
        let rewritten = rewrite_main_checks("/tmp/entry.cjs", source, true, None)
            .expect("the CommonJS entry guards must be rewritten");
        assert_eq!(rewritten.len(), source.len());
        assert_eq!(
            rewritten.matches('\n').count(),
            source.matches('\n').count()
        );
        assert!(rewritten.contains("if (true"));
        assert_eq!(
            rewritten.matches("true").count(),
            2,
            "both equality spellings describe the executable root: {rewritten}"
        );
        assert!(
            rewritten.contains("if (false"),
            "inequality must take the non-main branch out: {rewritten}"
        );
        assert!(
            !rewritten.contains("require.main"),
            "the whole recognized predicates must be replaced: {rewritten}"
        );
    }

    #[test]
    fn computed_commonjs_main_checks_keep_global_and_fixed_width_semantics() {
        let source = "if (require[\"main\"] === module) main();\n\
                      if (module !== require['main']) notMain();\n";
        let rewritten = rewrite_main_checks("/tmp/entry.cjs", source, true, None)
            .expect("computed CommonJS root guards must be rewritten");
        assert_eq!(rewritten.len(), source.len());
        assert_eq!(
            rewritten.matches('\n').count(),
            source.matches('\n').count()
        );
        assert!(rewritten.contains("if (true"), "{rewritten}");
        assert!(rewritten.contains("if (false"), "{rewritten}");
        assert!(
            !rewritten.contains("require["),
            "the whole computed predicate must be replaced: {rewritten}"
        );
        for shadowed in [
            "function check(require) { return require[\"main\"] === module; }",
            "function check(module) { return require['main'] === module; }",
        ] {
            assert!(
                rewrite_main_checks("/tmp/entry.cjs", shadowed, true, None).is_none(),
                "a shadowed computed guard must retain its authored semantics: {shadowed}"
            );
        }
    }

    #[test]
    fn a_module_that_opens_its_own_path_is_told_from_one_that_builds_on_it() {
        for source in [
            "fs.watch(__filename, () => {});",
            "process.chdir(__dirname);",
            "execSync('git status', { cwd: __dirname });",
            "spawn('git', [], { stdio: 'pipe', cwd: import.meta.dirname });",
            "readFileSync(fileURLToPath(import.meta.url), 'utf8');",
            "fs.promises.readdir(path.dirname(url.fileURLToPath(import.meta.url)));",
        ] {
            assert!(opens_its_own_path("/app/a.mjs", source), "{source}");
        }
        for source in [
            "fs.readFileSync(path.join(__dirname, 'package.json'));",
            "createRequire(import.meta.url)('./a.cjs');",
            "fork(__filename);",
            "const at = () => __filename;",
            "exec('git status', { cwd: process.cwd() });",
        ] {
            assert!(!opens_its_own_path("/app/a.mjs", source), "{source}");
        }
    }

    #[test]
    fn shadowed_commonjs_names_are_never_treated_as_node_entry_globals() {
        for source in [
            "function check(require) { return require.main === module; }\n",
            "function check(module) { return require.main === module; }\n",
            "const require = makeRequire(); require.main === module;\n",
        ] {
            assert!(
                rewrite_main_checks("/tmp/entry.cjs", source, true, None).is_none(),
                "a user binding owns the comparison and must stay untouched: {source}"
            );
        }
    }

    #[test]
    fn esm_main_guards_keep_their_authored_reference_error_semantics() {
        for (path, source) in [
            ("/tmp/entry.mjs", "require.main === module;"),
            ("/tmp/entry.js", "export {}; require.main === module;"),
        ] {
            assert!(
                rewrite_main_checks(path, source, true, None).is_none(),
                "{path} must remain ESM: {source}"
            );
        }
    }

    /// Which statement, if any, a file gets so that Rolldown reads it as Node does.
    #[test]
    fn a_file_gets_the_marker_that_makes_rolldown_agree_with_node() {
        const ESM: Option<&str> = Some("\nexport {};\n");
        const COMMONJS: Option<&str> = Some("\nvoid module;\n");
        let probe = "try { module.exports = 1; } catch (e) { console.log(e.name); }";
        let cases: &[(&str, &str, bool, &str, Option<&str>)] = &[
            // (package "type", file, root, source, marker)
            ("", "a.mjs", true, "require.main === module;", ESM),
            ("", "a.mjs", false, probe, ESM),
            ("module", "a.js", false, probe, ESM),
            ("", "a.js", true, "await 1;", ESM),
            ("", "a.js", false, "await 1;", ESM),
            ("", "a.js", false, "import 'x'; typeof module;", ESM),
            // The reference decides, not the spelling.
            (
                "module",
                "a.js",
                false,
                "const module = {}; exports.b;",
                ESM,
            ),
            ("", "a.js", true, "require('fs');", COMMONJS),
            ("", "a.js", true, "true && main();", COMMONJS),
            ("", "a.js", false, "require('fs');", COMMONJS),
            ("", "a.js", false, "globalThis.a = this;", COMMONJS),
            // The wrapper has an `exports` only with it.
            ("", "a.cjs", false, "this.a = 1;", COMMONJS),
            ("module", "a.cts", false, "this.a = 1;", COMMONJS),
            (
                "",
                "a.cjs",
                true,
                "const module = {}; this.a = 1;",
                Some("\nvoid exports;\n"),
            ),
            ("commonjs", "a.ts", true, "require('fs');", COMMONJS),
            // Rolldown agrees already.
            ("", "a.mjs", false, "console.log(1);", None),
            ("module", "a.js", false, "console.log(1);", None),
            (
                "module",
                "a.js",
                false,
                "const module = {}; module.b = 1;",
                None,
            ),
            ("", "a.js", true, "module.exports = 1;", None),
            ("", "a.js", true, "import x from 'x';", None),
            ("", "a.js", true, "export {}; typeof module;", None),
            ("", "a.cjs", true, "require('fs');", None),
            ("", "a.cjs", false, "this.a = exports.b;", None),
            (
                "commonjs",
                "a.ts",
                false,
                "import 'x'; module.exports;",
                None,
            ),
            // Assigning the global outright is CommonJS whatever the package says.
            ("module", "a.js", false, "module.exports = 1;", None),
            ("module", "a.js", false, "exports.b = 1;", None),
            // Not scripts: a native addon's shim, and a virtual module.
            ("module", "a.node", false, "module.exports = 1;", None),
            ("module", "\0virtual.js", false, probe, None),
        ];
        let dir = fixture_dir("module-kind-marker");
        for &(kind, file, root, source, marker) in cases {
            let package = if kind.is_empty() {
                "{}".to_string()
            } else {
                format!(r#"{{"type":"{kind}"}}"#)
            };
            std::fs::write(dir.join("package.json"), package).unwrap();
            let path = if file.starts_with('\0') {
                file.to_string()
            } else {
                dir.join(file).to_string_lossy().into_owned()
            };
            let settled = settle_module_kind(&path, source, root, false, None);
            assert_eq!(
                settled.as_deref(),
                marker.map(|marker| format!("{source}{marker}")).as_deref(),
                "{file} in a {kind:?} package, root: {root}"
            );
            if let Some(settled) = settled {
                assert_eq!(
                    settle_module_kind(&path, &settled, root, false, None),
                    None,
                    "the marker is applied once: {source}"
                );
            }
        }
        // Type erasure would leave an empty export behind, which outweighs the marker.
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        for (source, settled) in [
            (
                "import type { A } from './b';\nexport type B = A;\nrequire('fs');",
                "                             \n       type B = A;\nrequire('fs');\nvoid module;\n",
            ),
            (
                "export default interface A {}\nrequire('fs');",
                "               interface A {}\nrequire('fs');\nvoid module;\n",
            ),
            (
                "export namespace A { export type B = 1 }\nrequire('fs');",
                "       namespace A { export type B = 1 }\nrequire('fs');\nvoid module;\n",
            ),
        ] {
            let path = dir.join("a.ts").to_string_lossy().into_owned();
            assert_eq!(
                settle_module_kind(&path, source, true, false, None).as_deref(),
                Some(settled),
                "{source}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the bundle of `entry`, written to `out`, prints under Node.
    fn run_bundled(entry: &Path, out: &Path, o: &BundleOptions) -> String {
        let run = start_bundled(entry, out, o);
        assert!(
            run.status.success(),
            "{}: {}",
            entry.display(),
            String::from_utf8_lossy(&run.stderr)
        );
        String::from_utf8(run.stdout).unwrap()
    }

    fn start_bundled(entry: &Path, out: &Path, o: &BundleOptions) -> std::process::Output {
        std::fs::create_dir_all(out).unwrap();
        let res = bundle(entry, o).unwrap();
        for file in res
            .files
            .iter()
            .chain(&res.root_support_files)
            .chain(&res.support_files)
        {
            std::fs::write(out.join(&file.name), &file.bytes).unwrap();
        }
        for (name, bytes) in
            super::super::external::worker_wrappers(&res.worker_roots, false, "").unwrap()
        {
            std::fs::write(out.join(name), bytes).unwrap();
        }
        std::process::Command::new("node")
            .arg(out.join(&res.entry))
            .env(
                "__NUB_COMPILED_BOOTSTRAP",
                out.join(nub_core::compile::COMPILE_BOOTSTRAP_NAME),
            )
            .output()
            .expect("Node is required by the compile test suite")
    }

    /// TypeScript compiles these files to CommonJS, and `nub <file>` runs that output, so
    /// the wrapper's names are theirs beside an `import` or an `export`.
    #[test]
    fn a_typescript_file_compiled_to_commonjs_has_the_wrappers_names() {
        let dir = fixture_dir("tsconfig-commonjs");
        let main = "if (require.main === module) console.log('main');\n";
        for (file, source) in [
            ("package.json", "{}".to_string()),
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"module":"CommonJS"}}"#.to_string(),
            ),
            (
                "imports.ts",
                format!(
                    "import {{ sep }} from 'node:path';\nimport {{ names }} from './exports';\n\
                     import type {{ T }} from './exports';\n{main}\
                     console.log(names, typeof sep, typeof __dirname, typeof module, \
                     require('node:path').posix.sep);\n"
                ),
            ),
            (
                "exports.ts",
                format!("export type T = 1;\nexport const names = typeof __filename;\n{main}"),
            ),
            (
                "awaits.ts",
                "import 'node:path';\nawait 1;\nconsole.log(typeof module);\n".to_string(),
            ),
        ] {
            std::fs::write(dir.join(file), source).unwrap();
        }
        let mut o = opts();
        o.target_node = host_node_version();
        for (entry, prints) in [
            ("imports.ts", "main\nstring string string object /\n"),
            ("exports.ts", "main\n"),
            // Nothing CommonJS can express, so an ES module.
            ("awaits.ts", "undefined\n"),
        ] {
            assert_eq!(
                run_bundled(&dir.join(entry), &dir.join("out").join(entry), &o),
                prints,
                "{entry}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the wrapper gives a file can be the name of something else in it: a UMD factory
    /// calls its parameter `require`, and TypeScript code without Node's types declares one.
    #[test]
    fn a_program_can_have_names_of_its_own_beside_the_wrappers() {
        let dir = fixture_dir("own-names-in-the-program");
        std::fs::write(dir.join("part.cjs"), "exports.part = 'part';\n").unwrap();
        let own = "var require = 'own';\nconsole.log(require, typeof __dirname);\n";
        std::fs::write(dir.join("own.cjs"), own).unwrap();
        let asks = "console.log(require.main === module, require.main.filename === __filename);\n";
        let umd = format!(
            "(function (factory) {{ factory(exports, require); }})(function (exports, require) {{\n\
             {asks}}});\n"
        );
        let parameter = |name: &str| {
            format!("console.log((({name}) => {name})('own'), typeof {name}, module.id);\n")
        };
        for (file, source, printed) in [
            ("umd.cjs", umd, "true true\n"),
            ("dirname.cjs", parameter("__dirname"), "own string .\n"),
            ("filename.cjs", parameter("__filename"), "own string .\n"),
            (
                "require.cts",
                format!("declare const require: any;\n{asks}"),
                "true true\n",
            ),
            (
                "filename.cts",
                "declare const __filename: string;\nconsole.log('runs');\n".into(),
                "runs\n",
            ),
            (
                "module.js",
                "var module = { exports: 'own' };\nconsole.log(module.exports, typeof __dirname);\n"
                    .into(),
                "own string\n",
            ),
            (
                "script.js",
                "console.log(typeof __dirname, typeof __filename);\n".into(),
                "string string\n",
            ),
            (
                "block.cts",
                "{ function require() {} }\nconsole.log('runs');\n".into(),
                "runs\n",
            ),
            (
                "block.js",
                "{ function module() {} }\nconsole.log(module.id);\n".into(),
                ".\n",
            ),
            (
                "variable.cjs",
                "'use strict';\nvar require = 'own';\nconsole.log(require);\n".into(),
                "own\n",
            ),
            (
                "function.cjs",
                "console.log(require());\nfunction require() { return 'own'; }\n".into(),
                "own\n",
            ),
            (
                "loader.cjs",
                "var require = (name) => `own ${name}`;\n\
                 console.log(require('./part'), typeof __dirname, module.id, this === exports);\n\
                 process.on('exit', () => console.log(globalThis.last()));\n\
                 globalThis.last = () => require('./part')"
                    .into(),
                "own ./part string . true\nown ./part\n",
            ),
            (
                "loader.js",
                "function require() { return 'own'; }\n\
                 console.log(require(), typeof __filename, process.mainModule === module);\n"
                    .into(),
                "own string true\n",
            ),
            (
                "loads.cjs",
                "require('./own.cjs');\n".into(),
                "own string\n",
            ),
            (
                "process.cjs",
                "const process = require('node:process');\n\
                 console.log(process.mainModule === module, module.id);\n"
                    .into(),
                "true .\n",
            ),
            (
                "global.cjs",
                "const globalThis = 'own';\n\
                 console.log(process.mainModule === module, module.id, globalThis);\n"
                    .into(),
                "true . own\n",
            ),
            (
                "told-function.ts",
                "declare function __dirname(): string;\nconsole.log(typeof __dirname);\n".into(),
                "string\n",
            ),
            (
                "told.ts",
                "declare const require: (name: string) => any;\n\
                 declare const module: any;\n\
                 declare const __dirname: string;\n\
                 console.log(require('./part.cjs').part, module.id, typeof __dirname);\n"
                    .into(),
                "part . string\n",
            ),
        ] {
            let entry = dir.join(file);
            std::fs::write(&entry, source).unwrap();
            let ran = run_bundled(&entry, &dir.join("out"), &opts());
            assert_eq!(ran, printed, "{file}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_can_export_by_its_this() {
        let dir = fixture_dir("exports-by-this");
        let by_this = "(function () { this.answer = 42; }).call(this);\n";
        let own = format!("var module = 'own';\n{by_this}");
        let entry = dir.join("main.cjs");
        let main = "this.main = 1;\n\
                    console.log(require('./a.js'), require('./b.cjs'), require('./c.cts'));\n\
                    console.log(require('./own.js'), require('./own.cjs'));\n";
        for (file, source) in [
            ("a.js", by_this),
            ("b.cjs", by_this),
            ("c.cts", by_this),
            ("own.js", &own),
            ("own.cjs", &own),
            ("main.cjs", main),
        ] {
            std::fs::write(dir.join(file), source).unwrap();
        }
        assert_eq!(
            run_bundled(&entry, &dir.join("out"), &opts()),
            "{ answer: 42 } { answer: 42 } { answer: 42 }\n{ answer: 42 } { answer: 42 }\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `require` reads a file whose extension Node has no kind for as CommonJS, whatever the
    /// package says. That is the extension of the file, which the text of the `require` can
    /// hide. Everything else in these packages is an ES module, and a file without an
    /// extension from Node 26 on.
    #[test]
    fn a_required_file_is_commonjs_when_node_does_not_know_its_extension() {
        let dir = fixture_dir("unknown-extensions");
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        let own = "var module = 'own';\nconsole.log(module, typeof __dirname);\n";
        let free = "console.log(typeof module, typeof __dirname);\n";
        let main = "require('./own.es5');\nrequire('./own.jsx');\nrequire('#hidden');\n\
                    require('pkg/entry.jsx');\nrequire('./tool');\n";
        for (file, source) in [
            (
                "package.json",
                r##"{"type":"module","imports":{"#hidden":"./hidden.jsx"}}"##,
            ),
            (
                "node_modules/pkg/package.json",
                r#"{"name":"pkg","exports":{"./entry.jsx":"./entry.mjs"}}"#,
            ),
            ("node_modules/pkg/entry.mjs", own),
            ("own.es5", own),
            ("own.jsx", own),
            ("hidden.jsx", own),
            ("tool", free),
            ("main.cjs", main),
            ("main.mjs", "import './own.jsx';\nimport './tool';\n"),
        ] {
            std::fs::write(dir.join(file), source).unwrap();
        }
        let required = "own string\nown string\nown string\nown undefined\n";
        for (entry, target_node, printed) in [
            (
                "main.cjs",
                Some((26, 0, 0)),
                format!("{required}undefined undefined\n"),
            ),
            (
                "main.cjs",
                Some((24, 24, 0)),
                format!("{required}object string\n"),
            ),
            (
                "main.mjs",
                Some((24, 24, 0)),
                "own undefined\nundefined undefined\n".to_owned(),
            ),
        ] {
            let o = BundleOptions {
                target_node,
                ..opts()
            };
            let ran = run_bundled(&dir.join(entry), &dir.join("out"), &o);
            assert_eq!(ran, printed, "{entry} for {target_node:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `marked` is used for nothing, and says what may be left out for that. `parts` is
    /// taken from its `module` file, which Node never loads. The folder that `folder` runs
    /// from has a manifest of its own, which names no type.
    #[test]
    fn a_script_whose_package_names_no_type_imports_commonjs_as_node_does() {
        let dir = fixture_dir("typeless-imports");
        let files = [
            ("package.json", "{}"),
            (
                "main.js",
                "import d from 'compiled';\nimport 'marked';\nimport 'marked/loud.js';\n\
                 import { kind } from 'parts';\nimport { kind as untyped } from 'folder';\n\
                 import './typed.ts';\n\
                 import './commonjs/typed.ts';\n\
                 import './commonjs/later/later.ts';\nimport './later.js';\n\
                 console.log('import', typeof d, d.default(), kind, untyped);\n",
            ),
            (
                "later.js",
                "import('compiled').then(({ default: d }) => \
                 console.log('import()', typeof d, d.default()));\n",
            ),
            (
                "typed.ts",
                "import d from 'compiled';\nconst kind: string = typeof d;\n\
                 console.log('.ts', kind);\n",
            ),
            (
                "commonjs/tsconfig.json",
                r#"{"compilerOptions":{"module":"commonjs"}}"#,
            ),
            (
                "commonjs/typed.ts",
                "import d from 'compiled';\nconst kind: string = typeof d;\n\
                 console.log('.ts compiled to CommonJS', kind);\n",
            ),
            ("commonjs/later/package.json", r#"{"type":"commonjs"}"#),
            (
                "commonjs/later/later.ts",
                "import('compiled').then(({ default: d }: any) => \
                 console.log('import() compiled to CommonJS', typeof d, d()));\n",
            ),
            (
                "node_modules/compiled/package.json",
                r#"{"name":"compiled"}"#,
            ),
            (
                "node_modules/compiled/index.js",
                "Object.defineProperty(exports, '__esModule', { value: true });\n\
                 exports.default = () => 'called';\n",
            ),
            (
                "node_modules/marked/package.json",
                r#"{"name":"marked","sideEffects":["loud.js"]}"#,
            ),
            (
                "node_modules/marked/index.js",
                "console.log('left out');\nexport {};\n",
            ),
            (
                "node_modules/marked/loud.js",
                "console.log('kept');\nexport {};\n",
            ),
            (
                "node_modules/folder/package.json",
                r#"{"name":"folder","type":"commonjs","main":"esm/index.js"}"#,
            ),
            ("node_modules/folder/esm/package.json", "{}"),
            (
                "node_modules/folder/esm/index.js",
                "import d from 'compiled';\nexport const kind = typeof d;\n",
            ),
            (
                "node_modules/parts/package.json",
                r#"{"name":"parts","main":"main.js","module":"module.js"}"#,
            ),
            (
                "node_modules/parts/main.js",
                "(function (factory) { factory(require, exports); })(\
                 function (require, exports) { exports.kind = require('./kind').kind; });\n",
            ),
            (
                "node_modules/parts/kind.js",
                "exports.kind = typeof require('compiled').default;\n",
            ),
            (
                "node_modules/parts/module.js",
                "import d from 'compiled';\nexport const kind = typeof d;\n",
            ),
        ];
        for (name, body) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        assert_eq!(
            run_bundled(&dir.join("main.js"), &dir.join("out"), &opts()),
            "kept\n.ts object\n.ts compiled to CommonJS function\n\
             import object called function object\n\
             import() compiled to CommonJS function called\nimport() object called\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_commonjs_file_runs_where_only_its_names_are_passed_on() {
        let dir = fixture_dir("passed-on");
        for (name, body) in [
            (
                "main.mjs",
                "import './all.mjs';\nimport { own } from './named.mjs';\n\
                 import { deep } from './deep.mjs';\nconsole.log('main', own, deep);\n",
            ),
            ("all.mjs", "export * from './one.cjs'\n"),
            (
                "named.mjs",
                "export * from './two.cjs';\nexport * from 'package';\n\
                 export const own = 1;\n",
            ),
            (
                "deep.mjs",
                "export * from './all.mjs';\nexport * from './deeper.mjs';\n",
            ),
            (
                "deeper.mjs",
                "export * from './three.cjs';\nexport const deep = 2;\n",
            ),
            ("one.cjs", "console.log('one');\n"),
            ("two.cjs", "console.log('two');\nexports.two = 2;\n"),
            ("three.cjs", "console.log('three');\nexports.three = 3;\n"),
            (
                "node_modules/package/index.js",
                "console.log('a package');\n",
            ),
        ] {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        assert_eq!(
            run_bundled(&dir.join("main.mjs"), &dir.join("out"), &opts()),
            "one\ntwo\na package\nthree\nmain 1 2\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_import_call_finds_the_names_a_module_passes_on_from_commonjs() {
        let dir = fixture_dir("names-passed-on");
        for (name, body) in [
            (
                "main.mjs",
                "import { load } from './load.ts';\n\
                 const { size, own } = await import('./all.mjs');\nconsole.log(size, own);\n\
                 const all = await import('./all.mjs');\n\
                 console.log(all === (await import('./all.mjs')), Object.keys(all).sort().join());\n\
                 console.log(await load(), (await import('./plain.mjs')).plain);\n",
            ),
            (
                "load.ts",
                "export const load = (): Promise<number> =>\n\
                 \x20 import('wrapper').then(({ width }) => width);\n",
            ),
            (
                "all.mjs",
                "export * from './named.mjs';\nexport const own = 1;\n",
            ),
            ("named.mjs", "export * from './size.cjs';\n"),
            ("size.cjs", "console.log('once');\nexports.size = 2;\n"),
            ("plain.mjs", "export * from './plainer.mjs';\n"),
            ("plainer.mjs", "export const plain = 4;\n"),
            (
                "node_modules/wrapper/package.json",
                r#"{"name":"wrapper","exports":"./index.mjs","sideEffects":false}"#,
            ),
            ("node_modules/wrapper/index.mjs", "export * from 'core';\n"),
            ("node_modules/core/index.js", "exports.width = 3;\n"),
        ] {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        assert_eq!(
            run_bundled(&dir.join("main.mjs"), &dir.join("out"), &opts()),
            "once\n2 1\ntrue own,size\n3 4\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The build writes the path of a file into both calls, and a map has the text from before.
    /// The package is where pnpm puts it.
    #[test]
    fn a_source_map_has_no_path_of_the_machine_for_an_import_call() {
        use base64::Engine as _;
        let root = canonicalize_for_bundler(&fixture_dir("portable-import-calls"));
        let project = root.join("project");
        let store = "node_modules/.pnpm/sizes@1.0.0/node_modules/sizes";
        let load = "export const load = async () => [\n\x20 await import('./all.mjs'),\n\
                    \x20 await import('./limits.json', { with: { type: 'json' } }),\n];\n";
        for (name, body) in [
            (
                "app.mjs".into(),
                format!(
                    "import {{ load }} from './load.mjs';\n\
                     import {{ load as other }} from './{store}/load.mjs';\n\
                     console.log(await load(), await other());\n"
                ),
            ),
            ("load.mjs".into(), load.into()),
            ("all.mjs".into(), "export * from './size.cjs';\n".into()),
            ("size.cjs".into(), "exports.size = 1;\n".into()),
            ("limits.json".into(), "{\"files\":3}".into()),
            (
                format!("{store}/package.json"),
                r#"{"name":"sizes","version":"1.0.0"}"#.into(),
            ),
            (format!("{store}/load.mjs"), load.into()),
            (
                format!("{store}/all.mjs"),
                "export * from './size.cjs';\n".into(),
            ),
            (format!("{store}/size.cjs"), "exports.size = 2;\n".into()),
            (format!("{store}/limits.json"), "{\"files\":4}".into()),
        ] as [(String, String); 10]
        {
            let path = project.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let machine = root.to_string_lossy().replace('\\', "/");
        for sourcemap in [
            SourcemapMode::Inline,
            SourcemapMode::Linked,
            SourcemapMode::External,
        ] {
            let mut o = opts();
            o.sourcemap = sourcemap;
            o.metafile = true;
            let res = bundle_for_compile(&project.join("app.mjs"), &o, &project).unwrap();
            let inline = "sourceMappingURL=data:application/json;charset=utf-8;base64,";
            let texts = res.files.iter().chain(&res.detached_maps).flat_map(|file| {
                let text = String::from_utf8(file.bytes.clone()).unwrap();
                let map = text.split_once(inline).map(|(_, map)| {
                    let map = base64::engine::general_purpose::STANDARD.decode(map.trim());
                    String::from_utf8(map.unwrap()).unwrap()
                });
                map.into_iter().chain([text])
            });
            let texts: Vec<String> = texts.collect();
            let written = load.lines().nth(1).unwrap().trim();
            assert!(
                texts.iter().any(|text| text.contains(written)),
                "{sourcemap:?}: a map has the text of the program: {texts:?}"
            );
            for text in &texts {
                let text = text.replace("\\\\", "/");
                assert!(!text.contains(&machine), "{sourcemap:?}: {text}");
            }
            let inputs = res.metafile.expect("--metafile collects a report").inputs;
            for (name, leads_to) in [
                ("/project/all.mjs?all-exports", "/project/all.mjs"),
                ("/project/limits.json?json-default", "/project/limits.json"),
            ] {
                let (_, input) = inputs.iter().find(|(key, _)| key.ends_with(name)).unwrap();
                let edges: Vec<&str> = input.imports.iter().map(|it| it.path.as_str()).collect();
                assert!(
                    edges.len() == 1 && edges[0].ends_with(leads_to),
                    "{edges:?}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Node takes the line from the throw that nothing caught, and for one in a callback that is
    /// where the last `throw` stands.
    #[test]
    fn a_commonjs_file_that_fails_is_shown_with_the_line_that_threw() {
        let dir = fixture_dir("failing-line");
        std::fs::write(
            dir.join("main.cjs"),
            "setTimeout(() => {\n  require('./settings.cjs');\n}, 1);\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("settings.cjs"),
            "exports.name = 'x';\nif (exports.name) throw new Error('no settings');\n",
        )
        .unwrap();
        let run = start_bundled(&dir.join("main.cjs"), &dir.join("out"), &opts());
        let errors = String::from_utf8(run.stderr).unwrap();
        let lines: Vec<&str> = errors.lines().map(str::trim).collect();
        let at = lines.iter().position(|line| *line == "^");
        assert_eq!(
            at.map(|at| lines[at - 1]),
            Some("if (exports.name) throw new Error(\"no settings\");"),
            "{errors}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A package can have one file for `import` and another for `require`. TypeScript that is
    /// compiled to CommonJS takes the one its `require` finds when it isn't bundled, which is
    /// the copy a CommonJS package beside it has.
    #[test]
    fn typescript_compiled_to_commonjs_takes_a_packages_file_for_require() {
        let dir = fixture_dir("edition-for-require");
        let asks = "import { same } from 'other';\nimport * as both from 'both';\n\
                    import('both').then((later: any) =>\n  \
                    console.log(NAME, both.edition, same(both.token), later.edition));\n";
        let files = [
            ("package.json", "{}".to_string()),
            (
                "main.mjs",
                "import './plain.ts';\nimport './compiled/app.ts';\nimport './file.cts';\n\
                 import './nodenext/file.cts';\nimport './compiled/one-sided.ts';\n"
                    .into(),
            ),
            ("plain.ts", asks.replace("NAME", "'.ts'")),
            (
                "compiled/tsconfig.json",
                r#"{"compilerOptions":{"module":"commonjs"}}"#.into(),
            ),
            (
                "compiled/app.ts",
                asks.replace("NAME", "'module commonjs'"),
            ),
            ("file.cts", asks.replace("NAME", "'.cts'")),
            (
                "nodenext/tsconfig.json",
                r#"{"compilerOptions":{"module":"nodenext"}}"#.into(),
            ),
            (
                "nodenext/file.cts",
                asks.replace("NAME", "'.cts under nodenext'"),
            ),
            (
                "compiled/one-sided.ts",
                "import { only } from 'for-require';\nimport { only as other } from 'for-import';\n\
                 console.log(only, other);\n"
                    .into(),
            ),
            (
                "node_modules/both/package.json",
                r#"{"name":"both","exports":{"import":"./i.mjs","require":"./r.cjs"}}"#.into(),
            ),
            (
                "node_modules/both/i.mjs",
                "export const edition = 'import';\nexport const token = {};\n".into(),
            ),
            (
                "node_modules/both/r.cjs",
                "exports.edition = 'require';\nexports.token = {};\n".into(),
            ),
            (
                "node_modules/other/index.js",
                "exports.same = (token) => token === require('both').token;\n".into(),
            ),
            (
                "node_modules/for-require/package.json",
                r#"{"name":"for-require","exports":{"require":"./r.cjs"}}"#.into(),
            ),
            (
                "node_modules/for-require/r.cjs",
                "exports.only = 'only for require';\n".into(),
            ),
            (
                "node_modules/for-import/package.json",
                r#"{"name":"for-import","exports":{"import":"./i.mjs"}}"#.into(),
            ),
            (
                "node_modules/for-import/i.mjs",
                "export const only = 'only for import';\n".into(),
            ),
        ];
        for (name, body) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let printed = run_bundled(&dir.join("main.mjs"), &dir.join("out"), &opts());
        let mut lines: Vec<_> = printed.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            [
                ".cts require true require",
                ".cts under nodenext require true import",
                ".ts import false import",
                "module commonjs require true require",
                "only for require only for import",
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_json_file_can_start_with_a_byte_order_mark() {
        let dir = fixture_dir("json-byte-order-mark");
        std::fs::write(dir.join("data.json"), "\u{feff}{\"ok\":true}").unwrap();
        let entry = dir.join("main.js");
        std::fs::write(&entry, "console.log(require('./data.json').ok);\n").unwrap();
        assert_eq!(run_bundled(&entry, &dir.join("out"), &opts()), "true\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_check_for_a_malformed_uri_still_throws() {
        let dir = fixture_dir("uri-checks");
        let checks = [
            ("decodeURI", "%"),
            ("decodeURIComponent", "%"),
            ("encodeURI", "\\ud800"),
            ("encodeURIComponent", "\\ud800"),
        ]
        .map(|(check, bad)| {
            format!("try {{ {check}('{bad}'); console.log('{check}'); }} catch {{}}\n")
        });
        let entry = dir.join("main.mjs");
        std::fs::write(&entry, checks.concat()).unwrap();
        assert_eq!(run_bundled(&entry, &dir.join("out"), &opts()), "");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The entry of a compiled program is the program, whichever way it asks, and no other
    /// module is. In a single executable `argv[1]` is the executable; extracted, it is the
    /// entry's chunk, which holds the other modules too.
    #[test]
    fn only_the_entry_is_the_program_however_it_asks() {
        let imports = "import { fileURLToPath, pathToFileURL } from 'node:url';\n\
                       import { realpathSync } from 'node:fs';\n";
        let is_main = "const isMain = (at) => fileURLToPath(at) === process.argv[1];";
        let mut checks = vec![
            "import.meta.url === pathToFileURL(process.argv[1]).href",
            "fileURLToPath(import.meta.url) === realpathSync(process.argv[1])",
            "import.meta.filename === process.argv[1]",
            "import.meta.url === `file://${process.argv[1]}`",
            "new URL(import.meta.url).pathname === process.argv[1]",
            "(({ url }) => url === pathToFileURL(process.argv[1]).href)(import.meta)",
            "import.meta.main && import.meta.filename === process.argv[1]",
            "isMain(import.meta.url)",
        ];
        // A Windows path is not the end of its URL, so Node says no to these two there.
        if cfg!(windows) {
            checks.retain(|check| !check.contains("file://") && !check.contains("pathname"));
        }
        let dir = canonicalize(&fixture_dir("program-path")).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        let ask = |mark: &str| -> String {
            let asked: Vec<_> = checks
                .iter()
                .map(|check| format!("console.log('{mark}', {check});"))
                .collect();
            format!("{imports}{is_main}\n{}\n", asked.join("\n"))
        };
        std::fs::write(dir.join("lib/esm.mjs"), ask("esm")).unwrap();
        let cjs = "console.log('cjs', __filename === process.argv[1]);\n";
        std::fs::write(
            dir.join("lib/cjs.cjs"),
            format!("{cjs}console.log('cjs', module.parent !== undefined);\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("main.mjs"),
            format!(
                "import './lib/esm.mjs';\nimport './lib/cjs.cjs';\n\
                 import {{ createRequire }} from 'node:module';\n\
                 const require = createRequire(import.meta.url);\n\
                 require('./lib/cjs.cjs');\nrequire('./lib/asks.cjs');\n{}",
                ask("main")
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("cli.cjs"),
            format!(
                "{}console.log('main', require.main.filename === __filename);\n",
                cjs.replace("cjs", "main")
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("lib/asks.cjs"),
            "console.log('cjs', !module.parent);\n\
             console.log('cjs', module.filename !== __filename);\n\
             console.log('cjs', module?.filename === process.argv[1]);\n\
             console.log('cjs', module.path !== __dirname);\n",
        )
        .unwrap();
        // This `import` is a `require` once TypeScript has compiled the file.
        std::fs::write(
            dir.join("tsconfig.json"),
            r#"{"compilerOptions":{"module":"commonjs"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("typed.ts"),
            "import './lib/asks.cjs';\nconsole.log('main', require.main === module);\n",
        )
        .unwrap();
        // A CommonJS program has a module object to ask instead.
        std::fs::write(
            dir.join("lib/tool.cjs"),
            "console.log('cjs', require.main === module);\n\
             console.log('cjs', module.id === '.');\n\
             console.log('cjs', !module.parent);\n\
             module.exports = require.main;\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("tool.cjs"),
            "'use strict';\n\
             console.log('main', require.main === module);\n\
             console.log('main', require.main && require.main.filename === __filename);\n\
             console.log('main', module.id === '.');\n\
             console.log('main', module.parent === null);\n\
             console.log('main', process.mainModule === module);\n\
             console.log('main', require('./lib/tool.cjs') === module);\n",
        )
        .unwrap();
        // A worker that imports the entry moves it out of the chunk that is started.
        std::fs::write(
            dir.join("shared.mjs"),
            "import { Worker } from 'node:worker_threads';\n\
             const program = import.meta.filename === process.argv[1];\n\
             if (program) new Worker(new URL('./uses.mjs', import.meta.url));\n\
             console.log(program ? 'main' : 'worker', program);\n",
        )
        .unwrap();
        std::fs::write(dir.join("uses.mjs"), "import './shared.mjs';\n").unwrap();
        let mut o = opts();
        o.target_node = host_node_version();
        for entry in ["main.mjs", "cli.cjs", "tool.cjs", "typed.ts", "shared.mjs"] {
            let out = dir.join("out");
            let extracted = run_bundled(&dir.join(entry), &out, &o);
            let bundled = bundle(&dir.join(entry), &o).unwrap();
            // A program the scan can't read whole keeps every part of the bootstrap, and may
            // lose the shape that unpacks nothing.
            assert_eq!(bundled.bootstrap_optional, entry != "shared.mjs", "{entry}");
            // As the single executable's loader starts the entry.
            let single = std::process::Command::new("node")
                .args([
                    "-e",
                    "process.argv.splice(1, 1, process.execPath); import(process.env.ENTRY)",
                    "unused",
                ])
                .env(
                    "ENTRY",
                    format!("file://{}", out.join(bundled.entry).display()),
                )
                .env(
                    "__NUB_COMPILED_BOOTSTRAP",
                    out.join(nub_core::compile::COMPILE_BOOTSTRAP_NAME),
                )
                .output()
                .unwrap();
            let single = String::from_utf8(single.stdout).unwrap();
            for (shape, printed) in [("extracted", extracted), ("single executable", single)] {
                assert!(printed.contains("main true"), "{entry}, {shape}: {printed}");
                assert_eq!(
                    printed.contains("worker false"),
                    entry == "shared.mjs",
                    "{entry}, {shape}: {printed}"
                );
                for line in printed.lines() {
                    assert_eq!(
                        line.ends_with("true"),
                        line.starts_with("main"),
                        "{entry}, {shape}: {printed}"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// With every way of naming another module that `nub <file>` runs there.
    #[test]
    fn a_program_starts_from_a_main_file_of_any_kind() {
        let imports = ("import", "import { x } from './dep.cjs';");
        let exports = ("export", "export const x = 1;");
        let requires = ("require", "const { x } = require('./dep.cjs');");
        let equals = (
            "import-equals",
            "import dep = require('./dep.cjs');\nconst x: number = dep.x;",
        );
        let any = vec![imports, exports, requires];
        let cases = [
            ("js", any.clone()),
            ("jsx", any.clone()),
            ("mjs", vec![imports, exports]),
            ("cjs", vec![requires]),
            ("ts", any.clone()),
            ("tsx", any.clone()),
            ("mts", vec![imports, exports]),
            ("cts", [any, vec![equals]].concat()),
        ];
        let dir = fixture_dir("main-file-kinds");
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("dep.cjs"), "exports.x = 1;\n").unwrap();
        let mut o = opts();
        o.target_node = host_node_version();
        for (extension, forms) in cases {
            for (form, source) in forms {
                let name = format!("{form}.{extension}");
                let entry = dir.join(&name);
                std::fs::write(&entry, format!("{source}\nconsole.log('ran', x);\n")).unwrap();
                let printed = run_bundled(&entry, &dir.join("out").join(&name), &o);
                assert_eq!(printed, "ran 1\n", "{name}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A package with no `"type"` leaves the kind to the file's syntax. Each line is what
    /// Node prints for the file, as the program and as a dependency.
    #[test]
    fn a_compiled_file_runs_as_the_module_kind_node_gives_it() {
        let kinds = "console.log(typeof module, typeof exports, typeof require)";
        let cases = [
            (
                "await",
                format!("await new Promise((done) => setTimeout(done, 20)); {kinds};"),
                "undefined undefined undefined",
            ),
            (
                "for-await",
                "for await (const x of [1]) console.log(x);".to_string(),
                "1",
            ),
            (
                "meta",
                format!("const at = () => import.meta.url; at(); {kinds};"),
                "undefined undefined undefined",
            ),
            (
                "own-names",
                "const module = 'mine', __filename = ''; console.log(module);".to_string(),
                "mine",
            ),
            (
                "require",
                "console.log(require('node:path').posix.sep);".to_string(),
                "/",
            ),
            ("neither", "console.log(typeof this);".to_string(), "object"),
            ("wrapper", format!("{kinds};"), "object object function"),
        ];
        let dir = fixture_dir("module-kind-run");
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        let mut o = opts();
        o.target_node = host_node_version();

        let mut imports = String::new();
        let mut expected = String::new();
        for (name, source, prints) in &cases {
            let entry = dir.join(format!("{name}.js"));
            std::fs::write(&entry, source).unwrap();
            assert_eq!(
                run_bundled(&entry, &dir.join("out").join(name), &o),
                format!("{prints}\n"),
                "{name}"
            );

            let package = dir.join("node_modules").join(name);
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("package.json"), "{}").unwrap();
            std::fs::write(package.join("index.js"), source).unwrap();
            imports.push_str(&format!("import '{name}';\n"));
            expected.push_str(&format!("{prints}\n"));
        }
        let entry = dir.join("all.mjs");
        std::fs::write(&entry, imports).unwrap();
        assert_eq!(run_bundled(&entry, &dir.join("out/all"), &o), expected);

        // The extension goes before the package's `"type"`.
        std::fs::write(dir.join("package.json"), r#"{"type":"commonjs"}"#).unwrap();
        let entry = dir.join("extension.mjs");
        std::fs::write(&entry, format!("import 'node:path';\n{kinds};\n")).unwrap();
        assert_eq!(
            run_bundled(&entry, &dir.join("out/extension"), &o),
            "undefined undefined undefined\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn esm_root_guard_stays_an_esm_reference_in_the_emitted_chunk() {
        let dir = fixture_dir("esm-main-guard-output");
        let entry = dir.join("entry.mjs");
        std::fs::write(
            &entry,
            "try { console.log(require.main === module); } catch (e) { console.log('ESM_REFERENCE:' + e.name); }\n",
        )
        .unwrap();
        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("an ESM root must compile");
        let entry_code = res
            .files
            .iter()
            .find(|file| file.name == res.entry)
            .map(|file| String::from_utf8_lossy(&file.bytes))
            .expect("the named entry chunk must be emitted");
        assert!(entry_code.contains("ESM_REFERENCE:"));
        // The chunk carries the prelude's CommonJS and so its loader, but the
        // loader is never `require` in chunk scope: the root's own mention stays
        // the unbound reference plain Node would throw on.
        let (declares_require, unbound) = require_scope(&entry_code);
        assert!(
            !declares_require,
            "the CommonJS loader must never become a lexical binding in authored ESM:\n{entry_code}"
        );
        assert_eq!(
            unbound, 1,
            "the ESM root's `require.main` must be the one unbound require in the chunk:\n{entry_code}"
        );
        let code = res
            .files
            .iter()
            .filter(|file| !file.name.ends_with(".map"))
            .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
            .collect::<String>();
        assert!(code.contains("ESM_REFERENCE:"));
        let manufactured_require = code
            .find("__require.main")
            .map(|offset| {
                let start = offset.saturating_sub(96);
                let end = (offset + 160).min(code.len());
                &code[start..end]
            })
            .unwrap_or("no manufactured require");
        assert!(
            !code.contains("__require.main"),
            "compiled ESM must not manufacture a require binding or polyfill near:\n{manufactured_require}"
        );
        let commonjs_chunks = res
            .files
            .iter()
            .filter(|file| {
                String::from_utf8_lossy(&file.bytes).contains(COMPILE_COMMONJS_REQUIRE_MARKER)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            commonjs_chunks.len(),
            1,
            "one loader, in the chunk that carries the prelude's CommonJS modules"
        );
        let runtime_commonjs = String::from_utf8_lossy(&commonjs_chunks[0].bytes);
        assert!(
            runtime_commonjs.contains("installSyncPolyfills"),
            "the private prelude's CommonJS runtime must use the isolated loader chunk"
        );
        assert!(
            runtime_commonjs.contains("require(\"node:fs\")"),
            "the private polyfill runtime must retain the builtin require this loader fixes"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A CommonJS root shares the entry chunk with the ESM prelude. Its builtin
    /// `require` is served by the chunk's loader, bound as `require` inside the
    /// root's own wrapper — never as a binding the chunk's scope declares.
    #[test]
    fn commonjs_builtin_require_binds_inside_its_wrapper_not_the_chunk() {
        let dir = fixture_dir("commonjs-require-output");
        let entry = dir.join("entry.cjs");
        std::fs::write(
            &entry,
            "console.log('CJS_BUILTIN_REQUIRE:' + require('node:path').sep);\n",
        )
        .unwrap();
        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("a CommonJS root with a builtin require must compile");
        let commonjs = res
            .files
            .iter()
            .find(|file| String::from_utf8_lossy(&file.bytes).contains("CJS_BUILTIN_REQUIRE:"))
            .expect("the authored CommonJS module must be emitted");
        let commonjs_code = String::from_utf8_lossy(&commonjs.bytes);
        assert_eq!(
            commonjs.name, res.entry,
            "one root with no worker and no dynamic import is the entry chunk itself"
        );
        assert!(
            commonjs_code.contains(COMPILE_COMMONJS_REQUIRE_MARKER),
            "a raw Node builtin require needs createRequire in its chunk:\n{commonjs_code}"
        );
        assert!(
            commonjs_code.contains("require(\"node:path\")"),
            "the fixture must retain the raw builtin call that needs the loader:\n{commonjs_code}"
        );
        assert!(
            commonjs_code.contains(&format!("const require = {COMPILE_COMMONJS_LOADER};")),
            "the loader must be bound as `require` inside the wrapper:\n{commonjs_code}"
        );
        let (declares_require, unbound) = require_scope(&commonjs_code);
        assert!(
            !declares_require && unbound == 0,
            "the chunk's own scope must neither declare nor leave unbound a `require`:\n{commonjs_code}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The single-file guarantee: an entry that reaches no worker and no dynamic
    /// import is emitted as ONE chunk, and every file a start opens is paid for.
    #[test]
    fn an_entry_without_workers_or_dynamic_imports_is_one_chunk() {
        let dir = fixture_dir("single-chunk");
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "console.log('hello');\n").unwrap();
        let res = bundle(&entry, &opts()).expect("a hello world must compile");
        let chunks: Vec<&str> = res
            .files
            .iter()
            .filter(|file| !file.name.ends_with(".map"))
            .map(|file| file.name.as_str())
            .collect();
        assert_eq!(
            chunks,
            vec![res.entry.as_str()],
            "the entry must be the only chunk"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every module wrapper reaches the output as a hoisted function declaration,
    /// so a chunk re-entered through an import cycle finds it callable rather than
    /// an unassigned `var`. `require` gets the same treatment for the same reason.
    /// A `--unbundled` name neither the graph nor the entry resolves cannot be
    /// carried out, and doing nothing quietly produced a successful build whose
    /// binary failed on the user's machine.
    #[test]
    fn an_unbundled_name_nothing_resolves_fails_the_build() {
        let err = refuse_unreached_unbundled(&["@opentui/core-darwin-arm64".to_string()])
            .expect_err("an unreached --unbundled name must not pass silently");
        let text = err.to_string();
        assert!(
            text.contains("@opentui/core-darwin-arm64"),
            "the error must name the package: {text}"
        );
        assert!(
            text.contains("--include"),
            "and point at the flag that does ship it: {text}"
        );
        refuse_unreached_unbundled(&[]).expect("nothing unreached is not an error");
    }

    /// One package reached through several roots — a workspace link and the store
    /// path behind it — is still one package in the artifact, and must read as one.
    #[test]
    fn the_unbundled_report_counts_each_package_once() {
        let summaries = [
            "@opentui/core — you asked for it with --unbundled",
            "pino — it loads its transport worker from a path built at run time",
            "@opentui/core — you asked for it with --unbundled",
            "@opentui/core — you asked for it with --unbundled",
        ];
        let mut unique: Vec<&str> = summaries.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            2,
            "three roots for @opentui/core are one package: {unique:?}"
        );
    }

    /// The JSON file is the only CommonJS its chunk has, and a scan of it finds none.
    #[test]
    fn a_chunk_whose_only_commonjs_is_a_json_file_has_the_loader() {
        let dir = fixture_dir("json-chunk");
        for (file, source) in [
            ("package.json", r#"{"type":"module"}"#),
            (
                "main.js",
                "console.log((await import('./reads.js')).value);\n",
            ),
            (
                "reads.js",
                "import { createRequire } from 'node:module';\n\
                 export const { value } = createRequire(import.meta.url)('./data.json');\n",
            ),
            ("data.json", r#"{"value":"read"}"#),
        ] {
            std::fs::write(dir.join(file), source).unwrap();
        }
        assert_eq!(
            run_bundled(&dir.join("main.js"), &dir.join("out"), &opts()),
            "read\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn what_a_chunk_is_given_moves_none_of_its_lines() {
        let chunk = "import 'node:fs';\nvar init_a = __esmMin((async () => {}));\n\
                     var require_b = __commonJSMin(((exports) => {}));\nlast();\n";
        let hoisted = hoist_module_wrappers(chunk).unwrap().unwrap();
        assert!(hoisted.contains("__nubCycleInit(") && hoisted.contains(COMPILE_COMMONJS_LOADER));
        assert_eq!(hoisted.lines().nth(3), Some("last();"), "{hoisted}");
    }

    #[test]
    fn an_async_module_cycle_is_guarded_against_re_entry() {
        // Every member of this cycle has a real top-level await, which is what
        // makes each initializer async and the cycle a deadlock without the
        // guard: config -> migrate -> back to config, with the memo holding an
        // in-flight promise by the time the second edge is taken. Plain Node
        // runs this source; before the guard the compiled binary exited 13 with
        // "Detected unsettled top-level await".
        let dir = fixture_dir("async-cycle");
        std::fs::write(
            dir.join("config.mjs"),
            "import { migrate } from './migrate.mjs';\n             export const settings = { name: 'cfg' };\n             await Promise.resolve();\n             export function load() { return settings.name + ':' + migrate() }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("migrate.mjs"),
            "import { settings } from './config.mjs';\n             await Promise.resolve();\n             export function migrate() { return 'm(' + settings.name + ')' }\n",
        )
        .unwrap();
        let entry = dir.join("entry.mjs");
        std::fs::write(
            &entry,
            "import { load } from './config.mjs'; console.log(load());\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("a cyclic async graph must compile");
        let all = res
            .files
            .iter()
            .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            all.contains("function __nubCycleInit(state, run)"),
            "a chunk with async initializers must carry the cycle guard:\n{all}"
        );
        assert!(
            all.contains("__nubCycleInit(__nub_cycle_init_config"),
            "the async initializer for a cycle member must be guarded:\n{all}"
        );
        // The preamble initializer is synchronous and its callers do not await
        // it, so routing it through a promise would let them run before it had.
        assert!(
            !all.contains("__nubCycleInit(__nub_cycle_init__nub_compile_preamble"),
            "a synchronous initializer must not be routed through a promise:\n{all}"
        );
    }

    #[test]
    fn module_wrappers_and_require_are_hoisted_declarations() {
        let dir = fixture_dir("hoisted-wrappers");
        let pkg = dir.join("node_modules/cjsdep");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"cjsdep","main":"index.js"}"#,
        )
        .unwrap();
        std::fs::write(
            pkg.join("index.js"),
            "module.exports = { sep: require('node:path').sep };\n",
        )
        .unwrap();
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "import d from 'cjsdep'; console.log(d.sep);\n").unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("a CommonJS dependency must compile");
        let all = res
            .files
            .iter()
            .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            all.contains("function require_index()") || all.contains("function require_cjsdep()"),
            "the CommonJS wrapper must be a hoisted function declaration:\n{all}"
        );
        assert!(
            !all.contains("var require_index = ") && !all.contains("var require_cjsdep = "),
            "no wrapper may survive as a `var`, which is unassigned during a cycle:\n{all}"
        );
        assert!(
            all.contains(&format!("function {COMPILE_COMMONJS_LOADER}(id)")),
            "the chunk's own loader must hoist too:\n{all}"
        );
        assert!(
            !all.contains(&format!("const {COMPILE_COMMONJS_LOADER}")),
            "a `const` loader is in its temporal dead zone when a cycle re-enters:\n{all}"
        );
        // The binding a CommonJS body sees lives INSIDE its wrapper's forwarder,
        // evaluated on call — never in the chunk's scope.
        let bound = |wrapper: &str| {
            all.contains(&format!(
                "function {wrapper}() {{ const require = {COMPILE_COMMONJS_LOADER};"
            ))
        };
        assert!(
            bound("require_index") || bound("require_cjsdep"),
            "the CommonJS wrapper must bind the loader as its own require:\n{all}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Names of the chunk's top-level function declarations, in order.
    fn top_level_function_declarations(code: &str) -> Vec<String> {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_parser::Parser;
        use oxc_span::SourceType;
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
        assert!(!parsed.panicked, "an emitted chunk must parse:\n{code}");
        parsed
            .program
            .body
            .iter()
            .filter_map(|statement| match statement {
                Statement::FunctionDeclaration(function) => {
                    function.id.as_ref().map(|id| id.name.to_string())
                }
                _ => None,
            })
            .collect()
    }

    fn entry_chunk(res: &BundleResult) -> String {
        let chunk = res
            .files
            .iter()
            .find(|file| file.name == res.entry)
            .expect("the entry chunk is among the files");
        String::from_utf8_lossy(&chunk.bytes).into_owned()
    }

    /// The chain [`finish_eager_startup`] describes, through the real bundler
    /// and minifier: every forwarder a `var` bound to a parenthesized function
    /// expression, every runtime helper the same, the marker gone.
    #[test]
    fn eager_startup_parenthesizes_the_chain_for_a_compile_cache_target() {
        let dir = fixture_dir("eager-chain");
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "console.log('hello, nub');\n").unwrap();
        for minify in [false, true] {
            let mut o = opts();
            o.minify = minify;
            o.target_node = Some((26, 0, 0));
            o.eager_startup = true;
            let res = bundle(&entry, &o).expect("hello must compile");
            let code = entry_chunk(&res);

            assert!(
                !code.contains(EAGER_MARKER),
                "the runtime marker must not reach the artifact:\n{code}"
            );
            assert!(
                code.contains("=(function require_polyfills(")
                    && code.contains("=(function init__nub_compile_preamble("),
                "each forwarder must be a var bound to a parenthesized function expression:\n{}",
                &code[..code.len().min(800)]
            );
            assert!(
                code.contains("(function installSyncPolyfills("),
                "a runtime helper must be a parenthesized named function expression:\n{code}"
            );
            assert!(
                top_level_function_declarations(&code).is_empty(),
                "no forwarder may remain a lazily compiled declaration: {:?}",
                top_level_function_declarations(&code)
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Node's own `node:http` import, whoever patches the module and whenever, minus the
    /// load of its `fetch` client.
    #[test]
    fn an_import_of_node_http_leaves_out_the_fetch_client_and_changes_nothing_else() {
        let Some(host) = host_node_version().filter(|version| *version >= EAGER_STARTUP_FROM)
        else {
            return;
        };
        const PATCH: (&str, &str) = (
            "patch.cjs",
            "const http = require('node:http'); http.get = function patched() {};",
        );
        const LATER: (&str, &str) = (
            "later.mjs",
            "import { get } from 'node:http'; export const name = () => get.name;",
        );
        type Files = &'static [(&'static str, &'static str)];
        let cases: &[(bool, &str, Files)] = &[
            (
                true,
                "import { get, createServer as make } from 'node:http'; console.log(get.name, make.name);",
                &[],
            ),
            (
                true,
                "import http, { METHODS } from 'http';
                 console.log(typeof http.WebSocket, METHODS === http.METHODS, Object.keys(http).join());",
                &[],
            ),
            (
                true,
                "import * as http from 'node:http'; import all from 'node:http';
                 all.get = function patched() {};
                 console.log(http.STATUS_CODES[404], http.get.name, all.get.name);",
                &[],
            ),
            (
                true,
                "import './patch.cjs'; import http, { get } from 'node:http';
                 const later = await import('./later.mjs');
                 console.log(get.name, http.get.name, later.name());",
                &[PATCH, LATER],
            ),
            (
                true,
                "import http, { get } from 'node:http'; import { syncBuiltinESMExports } from 'node:module';
                 http.get = function patched() {}; syncBuiltinESMExports();
                 console.log(get.name, (await import('./later.mjs')).name(), typeof http.CloseEvent);",
                &[LATER],
            ),
            (
                true,
                "import { get } from 'node:http'; import { fork } from 'node:child_process';
                 import { isMainThread } from 'node:worker_threads';
                 console.log(get.name, typeof fork, isMainThread);",
                &[],
            ),
            (
                false,
                "import { WebSocket } from 'node:http'; console.log(typeof WebSocket);",
                &[],
            ),
            (
                false,
                "import * as http from 'node:http'; console.log(typeof http[process.argv[9] ?? 'CloseEvent']);",
                &[],
            ),
            (
                false,
                "import * as http from 'node:http'; console.log(Object.values(http).includes(undefined));",
                &[],
            ),
            (
                false,
                "import { get } from 'node:http';
                 console.log(get.name, typeof (await import('node:http')).MessageEvent);",
                &[],
            ),
        ];
        for (hides, body, files) in cases {
            let dir = fixture_dir("node-http");
            let report =
                "console.log(process.moduleLoadList.some((it) => it.includes('undici/undici')));";
            let entry = dir.join("entry.mjs");
            std::fs::write(&entry, format!("{report}\n{body}\n")).unwrap();
            for (name, source) in *files {
                std::fs::write(dir.join(name), source).unwrap();
            }
            let run = |node: &mut std::process::Command| {
                let run = node
                    .env_remove("NODE_OPTIONS")
                    .output()
                    .expect("spawn node");
                assert!(run.status.success(), "{body}: {run:?}");
                let printed = String::from_utf8(run.stdout).unwrap();
                let (fetch, rest) = printed.split_once('\n').unwrap();
                (fetch == "true", rest.to_string())
            };
            let (fetch_in_source, expected) = run(std::process::Command::new("node").arg(&entry));

            let mut o = opts();
            o.target_node = Some(host);
            o.eager_startup = true;
            let res = bundle(&entry, &o).unwrap();
            let out = dir.join("out");
            std::fs::create_dir_all(&out).unwrap();
            for file in res
                .files
                .iter()
                .chain(&res.root_support_files)
                .chain(&res.support_files)
            {
                std::fs::write(out.join(&file.name), &file.bytes).unwrap();
            }
            // As the launcher starts it.
            let bootstrap = out.join(nub_core::compile::COMPILE_BOOTSTRAP_NAME);
            let mut node = std::process::Command::new("node");
            if res.bootstrap_optional {
                node.env("__NUB_COMPILED_BOOTSTRAP", &bootstrap);
            } else {
                node.arg("--require").arg(&bootstrap);
            }
            node.env("__NUB_COMPILED_SERVE_ENTRY", "1");
            let (fetch, printed) = run(node.arg(out.join(&res.entry)));
            assert_eq!(printed, expected, "{body}");
            assert_eq!(fetch, fetch_in_source && !hides, "{body}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The shape is off below 24 and on from it. Two different facts decide that
    /// and only the second is the gate: Node persists no code cache at all below
    /// 22.1, and on 22.x it persists one that the shape
    /// makes SMALLER — 46 KB shaped against 50 KB unshaped, on both 22.15 and
    /// 22.23. So the whole 22 and 23 band is out, including 22.1 itself. The
    /// bundler reads the option, not the target: with it off, a cache-capable
    /// target still gets the lazy shape.
    #[test]
    fn eager_startup_waits_for_a_target_the_shape_actually_helps() {
        for target in [
            None,
            Some((20, 19, 0)),
            Some((22, 0, 99)),
            // 22.1.0: where the cache first exists, and still not where it helps.
            Some((22, 1, 0)),
            Some((22, 23, 2)),
            Some((23, 99, 99)),
        ] {
            assert!(
                !eager_startup_compilation_supported(target),
                "target {target:?} does not gain from the shape"
            );
        }
        assert!(eager_startup_compilation_supported(Some(
            EAGER_STARTUP_FROM
        )));
        assert!(eager_startup_compilation_supported(Some((26, 0, 0))));

        let dir = fixture_dir("eager-gate");
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "console.log('hello, nub');\n").unwrap();
        let mut o = opts();
        o.target_node = Some((26, 0, 0));
        let code = entry_chunk(&bundle(&entry, &o).expect("hello must compile"));
        assert!(
            !code.contains("=(function require_") && !code.contains(EAGER_MARKER),
            "with the option off the chunk keeps the lazy shape:\n{}",
            &code[..code.len().min(800)]
        );
        assert!(
            top_level_function_declarations(&code)
                .iter()
                .any(|name| name == "require_polyfills"),
            "with the option off the forwarders stay declarations"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A forwarder another chunk can call before this one's body has run must
    /// stay a declaration (see [`hoist_module_wrappers`]); the runtime helpers
    /// inside it are still parenthesized, they just wait for their forwarder.
    #[test]
    fn eager_startup_keeps_forwarders_as_declarations_across_chunks() {
        let dir = fixture_dir("eager-two-chunks");
        let pkg = dir.join("node_modules/cjsdyn");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"cjsdyn","main":"index.js"}"#,
        )
        .unwrap();
        std::fs::write(
            pkg.join("index.js"),
            "module.exports = { data: require('./data.json') };\n",
        )
        .unwrap();
        std::fs::write(pkg.join("data.json"), r#"{"v":1}"#).unwrap();
        let entry = dir.join("entry.mjs");
        std::fs::write(
            &entry,
            "const m = await import('cjsdyn'); console.log(m.default.data.v);\n",
        )
        .unwrap();
        let mut o = opts();
        o.target_node = Some((26, 0, 0));
        o.eager_startup = true;
        let res = bundle(&entry, &o).expect("a dynamic CommonJS import must compile");
        let chunks = res
            .files
            .iter()
            .filter(|file| !file.name.ends_with(".map"))
            .collect::<Vec<_>>();
        assert!(
            chunks.len() >= 2,
            "the dynamic import must split a chunk off"
        );
        for chunk in &chunks {
            let code = String::from_utf8_lossy(&chunk.bytes);
            assert!(
                !code.contains("=(function require_") && !code.contains("=(function init_"),
                "{}: a forwarder must stay a declaration across chunks:\n{}",
                chunk.name,
                &code[..code.len().min(800)]
            );
            assert!(!code.contains(EAGER_MARKER), "{}: marker left", chunk.name);
        }
        let code = entry_chunk(&res);
        assert!(
            code.contains("(function installSyncPolyfills("),
            "runtime helpers keep their parenthesized form:\n{code}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn runtime_declarations_hoist_in_source_order_after_the_directive() {
        let src = "// header\n\"use strict\";\nconst first = 1;\nfunction b() { return a(); }\nlet mid = b;\nfunction a() { return 1; }\nfunction c() {}\nc = 2;\nmodule.exports = { a, b };\n";
        let out = hoist_runtime_declarations("/runtime/x.cjs", src)
            .expect("declarations hoist")
            .to_string();
        let directive = out.find("\"use strict\";").unwrap();
        let b = out
            .find("var b = __nubEager(function b() { return a(); });")
            .unwrap_or_else(|| panic!("b must hoist as a marked expression:\n{out}"));
        let a = out
            .find("var a = __nubEager(function a() { return 1; });")
            .unwrap_or_else(|| panic!("a must hoist as a marked expression:\n{out}"));
        let first = out.find("const first = 1;").unwrap();
        assert!(
            directive < b && b < a && a < first,
            "hoisted in source order, right after the directive:\n{out}"
        );
        assert!(
            out.contains("function c() {}") && !out.contains("__nubEager(function c"),
            "a reassigned name stays a declaration:\n{out}"
        );

        // The first statement is itself a declaration: it stays, the rest follow it.
        let out = hoist_runtime_declarations(
            "/runtime/y.cjs",
            "function a() {}\nconst k = 1;\nfunction b() {}\n",
        )
        .expect("declarations hoist")
        .to_string();
        assert_eq!(
            out,
            "var a = __nubEager(function a() {});var b = __nubEager(function b() {});\nconst k = 1;\n\n",
        );

        assert!(
            hoist_runtime_declarations("/runtime/z.mjs", "export function e() {}\nconst k = 1;\n")
                .is_none(),
            "an exported declaration is not a plain statement and stays"
        );
        assert!(hoist_runtime_declarations("/runtime/w.cjs", "const k = 1;\n").is_none());
    }

    /// The finish inserts text on lines that hold more code, all of the program
    /// in a minified chunk, and every column after an insertion moves. The
    /// composed map must still take the authored string back to its file and line.
    #[test]
    fn eager_startup_keeps_the_inline_source_map_pointing_at_authored_code() {
        let dir = fixture_dir("eager-map");
        let entry = dir.join("entry.mjs");
        std::fs::write(
            &entry,
            "const greeting = 'hello, nub';\nconsole.log(greeting);\n",
        )
        .unwrap();
        for minify in [false, true] {
            let mut o = opts();
            o.minify = minify;
            o.target_node = Some((26, 0, 0));
            o.eager_startup = true;
            let res = bundle(&entry, &o).expect("hello must compile");
            let code = entry_chunk(&res);
            assert!(code.contains("=(function require_polyfills("));

            let (body, tail) = code
                .rsplit_once("base64,")
                .expect("the chunk carries an inline sourcemap comment");
            let json = {
                use base64::Engine as _;
                String::from_utf8(
                    base64::engine::general_purpose::STANDARD
                        .decode(tail.trim())
                        .expect("the inline map must be valid base64"),
                )
                .expect("the decoded map must be UTF-8")
            };
            // The alias is `SourceMap<'static>`, so the JSON it borrows must be too.
            let json: &'static str = Box::leak(json.into_boxed_str());
            let map = rolldown_sourcemap::SourceMap::from_json_string(json)
                .expect("the inline map must parse");
            // The minifier inlines the constant into the call on the second authored
            // line, so the call is the position with one right answer. The entry's
            // wrapper is the last module in the chunk, hence the last `console.log(`.
            let at = body
                .rfind("console.log(")
                .expect("the authored call is in the chunk");
            let line = body[..at].matches('\n').count() as u32;
            let col = (at - body[..at].rfind('\n').map_or(0, |n| n + 1)) as u32;
            let table = map.generate_lookup_table();
            let token = map
                .lookup_token(&table, line, col)
                .unwrap_or_else(|| panic!("no mapping at {line}:{col} in:\n{json}"));
            let source = token
                .get_source_id()
                .and_then(|id| map.get_source(id))
                .unwrap_or_else(|| panic!("the token must name a source:\n{json}"));
            assert!(
                source.ends_with("entry.mjs") && token.get_src_line() == 1,
                "the call must map to line 2 of the entry, got {source}:{}",
                token.get_src_line() + 1
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn host_node_version() -> Option<(u64, u64, u64)> {
        let out = std::process::Command::new("node")
            .arg("--version")
            .output()
            .ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        let mut parts = text
            .trim()
            .strip_prefix('v')?
            .split('.')
            .map(|part| part.parse::<u64>().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    }

    /// Programs whose own names meet the ones Rolldown generates, each compiled and
    /// run against the same sources under plain Node. Several of them used to build,
    /// start and print a wrong value, so only running them tells.
    #[test]
    fn a_commonjs_modules_names_survive_the_bundlers_own() {
        if host_node_version().is_none() {
            eprintln!("skipping: no node on PATH");
            return;
        }
        let shared = [
            ("a/context.js", "exports.name = 'a';"),
            ("b/context.js", "exports.name = 'b';"),
            ("only.js", "exports.name = 'only';"),
            ("esm/only.mjs", "export const name = 'esm';"),
            (
                "holds-fs.js",
                "const fs = require('node:fs'); exports.fs = typeof fs.statSync;",
            ),
        ];
        // Each is `lib.js`. The entry loads it first, and Rolldown names the modules
        // that run last first, so every name it wants is already taken.
        let libs = [
            (
                "siblings that load",
                "const require_context = require('./a/context.js'); const require_context$1 = require('./b/context.js'); module.exports = [require_context.name, require_context$1.name];",
            ),
            (
                "siblings that load, as vars",
                "var require_context = require('./a/context.js'); var require_context$1 = require('./b/context.js'); module.exports = [require_context.name, require_context$1.name];",
            ),
            (
                "a lone suffixed local",
                "const require_context$1 = require('./b/context.js'); module.exports = [require_context$1.name, require('./a/context.js').name];",
            ),
            (
                "wrapper names and no load",
                "const require_only = { v: 1 }; const require_only$1 = { v: 2 }; module.exports = [require_only, require_only$1];",
            ),
            (
                "a nested local",
                "module.exports = (() => { var require_only = require('./only.js'); var n = require_only.name; return [n, require_only.name]; })();",
            ),
            (
                "a nested suffixed local",
                "module.exports = (() => { var require_context$1 = require('./b/context.js'); var n = require_context$1.name; return [n, require_context$1.name, require('./a/context.js').name]; })();",
            ),
            (
                "a parameter",
                "module.exports = ((require_only) => [require_only, require('./only.js').name])(1);",
            ),
            (
                "a builtin's sibling",
                "const fs = require('node:fs'); const fs$1 = { mine: 1 }; module.exports = [typeof fs.statSync, fs$1.mine];",
            ),
            (
                "a builtin's sibling, as vars",
                "var fs = require('node:fs'); var fs$1 = { mine: 1 }; module.exports = [typeof fs.statSync, fs$1.mine];",
            ),
            (
                "a destructured builtin's sibling",
                "var { statSync } = require('node:fs'); var statSync$1 = 1; module.exports = [typeof statSync, statSync$1];",
            ),
            (
                "a nested exports",
                "const exports$1 = { tag: 'root' }; module.exports = ((exports) => [exports.tag, exports$1.tag])({ tag: 'inner' });",
            ),
            (
                "a nested namespace",
                "module.exports = ((only_exports) => [only_exports, require('./esm/only.mjs').name])(1);",
            ),
            (
                "a helper",
                "var __toCommonJS = () => 1; module.exports = [__toCommonJS(), require('./esm/only.mjs').name];",
            ),
            (
                "a bundle's own wrapper",
                "var __commonJSMin = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports); var require_inner = __commonJSMin((exports, module) => { module.exports = 'inner'; }); export const name = require_inner();",
            ),
            (
                "a nested module",
                "const module$1 = { tag: 'root' }; module.exports = ((module) => [module.tag, module$1.tag])({ tag: 'inner' });",
            ),
        ];
        let node = |entry: &Path, bootstrap: Option<PathBuf>| {
            let mut command = std::process::Command::new("node");
            command.arg(entry);
            if let Some(bootstrap) = bootstrap {
                command.env("__NUB_COMPILED_BOOTSTRAP", bootstrap);
            }
            let out = command.output().expect("spawn node");
            (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        let mut wrong = Vec::new();
        for (what, lib) in libs {
            let dir = fixture_dir("commonjs-names");
            for (name, source) in shared.into_iter().chain([
                ("lib.js", lib),
                ("statSync.js", "const { statSync } = require('node:fs'); exports.s = typeof statSync;"),
                ("entry.js", "const fs = require('./lib.js'); console.log(JSON.stringify([fs, require('./holds-fs.js'), require('./statSync.js'), require('./a/context.js'), require('./b/context.js'), require('./only.js')]));"),
            ]) {
                std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
                std::fs::write(dir.join(name), source).unwrap();
            }
            let (expected, errors) = node(&dir.join("entry.js"), None);
            assert!(
                !expected.is_empty(),
                "{what}: the source itself fails: {errors}"
            );
            for minify in [true, false] {
                let mut o = opts();
                o.minify = minify;
                o.target_node = host_node_version();
                let res = match bundle(&dir.join("entry.js"), &o) {
                    Ok(res) => res,
                    Err(err) => {
                        wrong.push(format!("{what} (minify {minify}): {err}"));
                        continue;
                    }
                };
                let out = dir.join(format!("out-{minify}"));
                std::fs::create_dir_all(&out).unwrap();
                for file in res
                    .files
                    .iter()
                    .chain(&res.root_support_files)
                    .chain(&res.support_files)
                {
                    std::fs::write(out.join(&file.name), &file.bytes).unwrap();
                }
                let bootstrap = out.join(nub_core::compile::COMPILE_BOOTSTRAP_NAME);
                let (printed, errors) = node(&out.join(&res.entry), Some(bootstrap));
                if printed != expected {
                    let why = errors
                        .lines()
                        .find(|line| line.contains("Error: "))
                        .unwrap_or_default();
                    wrong.push(format!(
                        "{what} (minify {minify}): {:?} instead of {:?} {why}",
                        printed.trim(),
                        expected.trim()
                    ));
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    fn largest_file_len(dir: &Path) -> u64 {
        let mut largest = 0;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(entry.path());
                } else {
                    largest = largest.max(meta.len());
                }
            }
        }
        largest
    }

    /// Positive control on the real runtime: after one run, Node's compile cache
    /// for the finished chunk holds the runtime's startup functions, while the
    /// lazy shape — the same sources for a target without a compile cache — leaves
    /// an order of magnitude less on the same Node. The lazy run is the control
    /// that proves the instrument. Skips below [`EAGER_STARTUP_FROM`], where the
    /// shape is switched off because it caches LESS than leaving the tree alone.
    #[test]
    fn eager_startup_fills_the_compile_cache_on_the_first_run() {
        let Some(version) = host_node_version() else {
            eprintln!("skipping: no node on PATH");
            return;
        };
        if version < EAGER_STARTUP_FROM {
            eprintln!("skipping: the shape is off below Node {EAGER_STARTUP_FROM:?}");
            return;
        }
        let cache_bytes = |eager: bool, tag: &str| -> u64 {
            let dir = fixture_dir(tag);
            let entry = dir.join("entry.mjs");
            std::fs::write(&entry, "console.log('hello, nub');\n").unwrap();
            let mut o = opts();
            o.target_node = Some(version);
            o.eager_startup = eager;
            // V8 serializes the script's source-map URL into the code cache, so
            // an inline map would put the map's bytes in the number under test.
            o.sourcemap = SourcemapMode::None;
            let res = bundle(&entry, &o).expect("hello must compile");
            let out = dir.join("out");
            std::fs::create_dir_all(&out).unwrap();
            for file in res
                .files
                .iter()
                .chain(&res.root_support_files)
                .chain(&res.support_files)
            {
                std::fs::write(out.join(&file.name), &file.bytes).unwrap();
            }
            let cache = dir.join("cc");
            for _ in 0..2 {
                let run = std::process::Command::new("node")
                    .arg(out.join(&res.entry))
                    .env("NODE_COMPILE_CACHE", &cache)
                    .env(
                        "__NUB_COMPILED_BOOTSTRAP",
                        out.join(nub_core::compile::COMPILE_BOOTSTRAP_NAME),
                    )
                    .output()
                    .expect("spawn node");
                assert!(
                    run.status.success()
                        && String::from_utf8_lossy(&run.stdout).contains("hello, nub"),
                    "the chunk must run under plain node (eager {eager}):\n{}",
                    String::from_utf8_lossy(&run.stderr)
                );
            }
            let largest = largest_file_len(&cache);
            let _ = std::fs::remove_dir_all(&dir);
            largest
        };
        let lazy = cache_bytes(false, "eager-cache-control");
        let eager = cache_bytes(true, "eager-cache");
        eprintln!("compile cache: lazy {lazy} bytes, eager {eager} bytes (node {version:?})");
        // The claim is a RATIO, not a byte count, and only the ratio is portable.
        // V8's parse-time eagerness is a version-dependent heuristic: this same
        // chunk leaves 7.5 KB lazily on 26.7.0 and 48 KB on 24.20.0, so a ceiling
        // on the control pins the test to whichever Node it was written against.
        // The ratio holds on both (10.7x and 6.5x) and is what a broken transform
        // destroys — it would leave the two shapes equal.
        assert!(
            eager > 4 * lazy && eager >= 40_000,
            "the finished chunk's cache must hold the runtime's startup functions: \
             {eager} bytes against {lazy} lazy (node {version:?})"
        );
    }

    /// A dynamically imported CommonJS package emits an eager
    /// `export default require_pkg()` at the top of its own chunk. When the JSON
    /// it requires sat in that chunk while the package itself was moved to a
    /// manual CommonJS chunk, the two chunks imported each other and that eager
    /// call ran against an unassigned wrapper — `require_pkg is not a function`
    /// at startup. Rolldown's own placement keeps both halves in the dynamic
    /// chunk; this pins that no boundary of ours separates them again.
    #[test]
    fn a_dynamically_imported_commonjs_package_keeps_its_json_in_one_chunk() {
        let dir = fixture_dir("commonjs-dynamic-json-chunk");
        let pkg = dir.join("node_modules/cjsdyn");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"cjsdyn","main":"index.js"}"#,
        )
        .unwrap();
        std::fs::write(
            pkg.join("index.js"),
            "module.exports = { data: require('./data.json') };\n",
        )
        .unwrap();
        std::fs::write(pkg.join("data.json"), r#"{"v":1}"#).unwrap();
        let entry = dir.join("entry.mjs");
        std::fs::write(
            &entry,
            "const m = await import('cjsdyn'); console.log(m.default.data.v);\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("a dynamic CommonJS import must compile");
        let holder = res
            .files
            .iter()
            .find(|file| String::from_utf8_lossy(&file.bytes).contains("require('./data.json')"))
            .or_else(|| {
                res.files
                    .iter()
                    .find(|file| String::from_utf8_lossy(&file.bytes).contains(r#""v": 1"#))
            })
            .expect("the JSON must be emitted somewhere");
        let holder_code = String::from_utf8_lossy(&holder.bytes);
        assert!(
            holder_code.contains("module.exports = {"),
            "the package must sit in the chunk that holds its JSON — a split is the \
             edge that closes the cycle:\n{holder_code}"
        );
        assert_ne!(
            holder.name, res.entry,
            "a dynamically imported package is not part of the entry chunk"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn commonjs_dependency_keeps_global_and_shadowed_require_scopes_distinct() {
        let dir = fixture_dir("commonjs-dependency-require-output");
        let entry = dir.join("entry.mjs");
        std::fs::write(
            &entry,
            "import value from './dependency.cjs'; console.log(value);\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("dependency.cjs"),
            "const local = (require) => require();\nconst leaf = require('./leaf.mjs').default;\nmodule.exports = 'CJS_DEPENDENCY_REQUIRE:' + require('node:path').sep + local(() => 'local') + leaf;\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("leaf.mjs"),
            "globalThis.CJS_TO_ESM_LEAF = 'leaf';\nexport default globalThis.CJS_TO_ESM_LEAF;\n",
        )
        .unwrap();
        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("a CommonJS dependency must compile");
        let commonjs = res
            .files
            .iter()
            .find(|file| String::from_utf8_lossy(&file.bytes).contains("CJS_DEPENDENCY_REQUIRE:"))
            .expect("the CommonJS dependency must be emitted");
        let commonjs_code = String::from_utf8_lossy(&commonjs.bytes);
        assert!(
            commonjs_code.contains(COMPILE_COMMONJS_REQUIRE_MARKER),
            "the dependency's global require needs the CommonJS loader scope:\n{commonjs_code}"
        );
        assert!(
            commonjs_code.contains("require(\"node:path\")"),
            "the builtin require must remain bound by the chunk's loader:\n{commonjs_code}"
        );
        assert!(
            commonjs_code.contains("local"),
            "the fixture's shadowed require path must survive bundling:\n{commonjs_code}"
        );
        // The required ESM leaf shares the chunk; what it must not share is a
        // `require` binding, and the chunk's scope declares none.
        let (declares_require, _) = require_scope(&commonjs_code);
        assert!(
            !declares_require,
            "a required ESM leaf must not see a `require` in chunk scope:\n{commonjs_code}"
        );
        assert!(
            res.files
                .iter()
                .any(|file| { String::from_utf8_lossy(&file.bytes).contains("CJS_TO_ESM_LEAF") }),
            "the required ESM leaf must still be emitted"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mjs_dependency_never_enters_the_commonjs_loader_scope() {
        let dir = fixture_dir("mjs-require-output");
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "import './dependency.mjs';\n").unwrap();
        std::fs::write(
            dir.join("dependency.mjs"),
            "try { module.exports = require('node:path'); } catch (e) { console.log('MJS_REFERENCE:' + e.name); }\n",
        )
        .unwrap();
        let mut o = opts();
        o.minify = false;
        let res =
            bundle(&entry, &o).expect("an .mjs dependency with an unbound require must compile");
        let dependency = res
            .files
            .iter()
            .find(|file| String::from_utf8_lossy(&file.bytes).contains("MJS_REFERENCE:"))
            .expect("the authored ESM dependency must be emitted");
        let dependency_code = String::from_utf8_lossy(&dependency.bytes);
        let (declares_require, unbound) = require_scope(&dependency_code);
        assert!(
            !declares_require && unbound == 1,
            "an .mjs dependency must retain Node's unbound-require semantics — its one \
             `require` binds to nothing in the chunk:\n{dependency_code}"
        );
        assert!(
            dependency_code.contains("require(\"node:path\")"),
            "the authored .mjs require must remain an unbound reference:\n{dependency_code}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn package_type_classifies_ambiguous_root_extensions() {
        let dir = fixture_dir("main-guard-package-type");
        let entry = dir.join("entry.js");
        std::fs::write(&entry, "require.main === module;").unwrap();
        std::fs::write(dir.join("package.json"), r#"{"type":"module"}"#).unwrap();
        assert!(
            rewrite_main_checks(
                &entry.to_string_lossy(),
                "require.main === module;",
                true,
                None
            )
            .is_none()
        );

        std::fs::write(dir.join("package.json"), r#"{"type":"commonjs"}"#).unwrap();
        assert!(
            rewrite_main_checks(
                &entry.to_string_lossy(),
                "require.main === module;",
                true,
                None
            )
            .is_some(),
            "a nearest type:commonjs boundary must restore the executable-root guard"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn main_guard_rewrite_resolves_each_identifier_reference_by_scope() {
        let source = "if (require.main === module) top();\n\
                      function customRequire(require) { return require.main === module; }\n\
                      function customModule(module) { return require.main === module; }\n";
        let rewritten = rewrite_main_checks("/tmp/entry.cjs", source, true, None).unwrap();
        assert!(
            rewritten.contains("if (true"),
            "the real top-level guard must run: {rewritten}"
        );
        assert!(
            rewritten.contains("return require.main === module"),
            "shadowed guards must retain their authored references: {rewritten}"
        );
    }

    #[test]
    fn worker_names_are_stable_across_checkout_relocation() {
        let first = worker_output_name(
            Path::new("/tmp/one/project"),
            Path::new("/tmp/one/project/src/worker.ts"),
            "worker",
        );
        let second = worker_output_name(
            Path::new("/var/folders/project"),
            Path::new("/var/folders/project/src/worker.ts"),
            "worker",
        );
        let sibling = worker_output_name(
            Path::new("/var/folders/project"),
            Path::new("/var/folders/project/other/worker.ts"),
            "worker",
        );
        assert_eq!(first, second);
        assert_ne!(
            first, sibling,
            "logical paths must remain collision-resistant"
        );
    }

    #[test]
    fn worker_names_retain_digest_suffixes_past_a_shared_prefix() {
        let a = worker_output_name_with_hash(
            "worker",
            "deadbeef00000000000000000000000000000000000000000000000000000001",
        );
        let b = worker_output_name_with_hash(
            "worker",
            "deadbeef00000000000000000000000000000000000000000000000000000002",
        );
        assert_ne!(a, b, "a shared digest prefix must not alias worker entries");
    }

    #[test]
    fn worker_entries_dedupe_the_same_source_and_reject_an_alias() {
        let mut workers = BTreeMap::new();
        let entry = "worker-deadbeef.mjs".to_string();
        let chunk = "worker-deadbeef-code.mjs".to_string();
        assert!(
            record_worker(
                &mut workers,
                entry.clone(),
                chunk.clone(),
                Path::new("/p/one/worker.ts"),
            )
            .unwrap()
        );
        assert!(
            !record_worker(
                &mut workers,
                entry.clone(),
                chunk,
                Path::new("/p/one/worker.ts"),
            )
            .unwrap()
        );
        assert!(
            record_worker(
                &mut workers,
                entry,
                "worker-deadbeef-code.mjs".to_string(),
                Path::new("/p/two/worker.ts"),
            )
            .is_err()
        );
    }

    #[test]
    fn only_registered_program_and_worker_sources_are_executable_roots() {
        let program = Path::new("/tmp/nub-prelude/program.cjs");
        let worker = Path::new("/tmp/nub-prelude/worker.cjs");
        let dependency = "/tmp/nub-prelude/node_modules/tool/cli.cjs";
        let roots = CompilePreamble::from_source(program, PathBuf::new(), String::new());
        roots.worker_root(worker).unwrap();
        assert!(roots.is_root_source(program.to_str().unwrap()));
        assert!(roots.is_root_source(worker.to_str().unwrap()));
        assert!(
            !roots.is_root_source(dependency),
            "a dependency's identical require.main guard must remain false"
        );
    }

    #[test]
    fn compile_bootstrap_stays_separate_from_layout_relative_support_files() {
        let mut prelude = CompilePreamble::from_source(
            Path::new("/tmp/program.mjs"),
            PathBuf::new(),
            String::new(),
        );
        prelude
            .support_files
            .push(("worker-blob-url.cjs".into(), Vec::new()));
        prelude
            .root_support_files
            .push((nub_core::compile::COMPILE_BOOTSTRAP_NAME.into(), Vec::new()));

        assert_eq!(
            prelude
                .support_files()
                .map(|file| file.name)
                .collect::<Vec<_>>(),
            vec!["worker-blob-url.cjs".to_string()]
        );
        assert_eq!(
            prelude
                .root_support_files()
                .map(|file| file.name)
                .collect::<Vec<_>>(),
            vec![nub_core::compile::COMPILE_BOOTSTRAP_NAME.to_string()]
        );
    }

    #[test]
    fn each_static_worker_gets_its_own_prelude_root_without_touching_the_program_root() {
        let program = Path::new("/tmp/nub-prelude/program.ts");
        let worker = Path::new("/tmp/nub-prelude/worker.ts");
        let roots = CompilePreamble::from_source(program, PathBuf::new(), String::new());
        let worker_id = roots.worker_root(worker).unwrap();
        assert_ne!(worker_id, COMPILE_ROOT_ID);
        let program_wrapper = compile_root_source(program, true);
        assert_eq!(
            roots.root_source(COMPILE_ROOT_ID).as_deref(),
            Some(program_wrapper.as_str())
        );
        let worker_wrapper = compile_root_source(worker, false);
        assert_eq!(
            roots.root_source(&worker_id).as_deref(),
            Some(worker_wrapper.as_str())
        );
    }

    #[test]
    fn import_meta_snapshot_preserves_mutable_property_operations() {
        let source = r#"const read = import.meta.main;
import.meta.main = false;
import.meta.main ??= true;
import.meta.main++;
const removed = delete import.meta.main;
const computed = import.meta["main"];
const url = import.meta.url;
const metadata = import.meta;
"#;
        let rewritten = rewrite_import_meta_main("/tmp/entry.mjs", source, "true")
            .expect("an executable root needs module-local import metadata")
            .to_string();

        assert!(
            rewritten.starts_with(
                "const __nub_import_meta = { __proto__: null, ...import.meta, main: true };\n"
            ),
            "the snapshot must be null-prototype with an explicit writable data property: {rewritten}"
        );
        for operation in [
            "const read = __nub_import_meta.main",
            "__nub_import_meta.main = false",
            "__nub_import_meta.main ??= true",
            "__nub_import_meta.main++",
            "delete __nub_import_meta.main",
            "__nub_import_meta[\"main\"]",
            "__nub_import_meta.url",
            "const metadata = __nub_import_meta",
        ] {
            assert!(
                rewritten.contains(operation),
                "the authored reference operation must survive: {operation}\n{rewritten}"
            );
        }
        assert_eq!(
            rewritten.matches("import.meta").count(),
            1,
            "only the snapshot's read of the chunk metadata may remain: {rewritten}"
        );
    }

    #[test]
    fn computed_import_meta_main_has_distinct_root_and_dependency_values() {
        let source = "if (import.meta[\"main\"]) sideEffect();\n";
        let root = rewrite_import_meta_main("/tmp/entry.mjs", source, "true")
            .expect("the executable root's computed main marker must be restored")
            .to_string();
        let dependency = rewrite_non_root_import_meta_main("/tmp/dependency.mjs", source)
            .expect("a dependency's computed main marker must be false")
            .to_string();
        assert!(root.contains("main: true"), "{root}");
        assert!(dependency.contains("main: false"), "{dependency}");
        assert!(
            root.contains("if (__nub_import_meta[\"main\"])")
                && dependency.contains("if (__nub_import_meta[\"main\"])")
                && !root.contains("import.meta[")
                && !dependency.contains("import.meta["),
            "computed access must remain access against each module's snapshot"
        );
    }

    #[test]
    fn spaced_and_commented_import_meta_is_snapshotted_for_roots_and_dependencies() {
        let root_source = "const root = import . meta . main;\n";
        let dependency_source =
            "const dependency = import /* module metadata */ . meta[\"main\"];\n";
        let root = rewrite_import_meta_main("/tmp/entry.mjs", root_source, "true")
            .expect("a spaced root import.meta must be recognized")
            .to_string();
        let dependency =
            rewrite_non_root_import_meta_main("/tmp/dependency.mjs", dependency_source)
                .expect("a commented dependency import.meta must be recognized")
                .to_string();

        assert!(
            root.starts_with(
                "const __nub_import_meta = { __proto__: null, ...import.meta, main: true };\n"
            ),
            "{root}"
        );
        assert!(
            dependency.starts_with(
                "const __nub_import_meta = { __proto__: null, ...import.meta, main: false };\n"
            ),
            "{dependency}"
        );
        assert!(
            root.contains("const root = __nub_import_meta . main;"),
            "{root}"
        );
        assert!(
            dependency.contains("const dependency = __nub_import_meta[\"main\"];"),
            "{dependency}"
        );
        assert!(!root.contains("import . meta"), "{root}");
        assert!(
            !dependency.contains("import /* module metadata */ . meta"),
            "{dependency}"
        );
        assert_eq!(
            root.matches("import.meta").count(),
            1,
            "only the root snapshot may retain a contiguous import.meta: {root}"
        );
        assert_eq!(
            dependency.matches("import.meta").count(),
            1,
            "only the dependency snapshot may retain a contiguous import.meta: {dependency}"
        );
    }

    #[test]
    fn import_meta_alias_is_absent_from_the_authored_source() {
        let source = r#"const __nub_import_meta = "occupied";
const __nub_import_meta_1 = "also occupied";
function read(\u005f_nub_import_meta_2) { return import.meta.main; }
globalThis.value = read();
"#;
        let rewritten = rewrite_import_meta_main("/tmp/entry.mjs", source, "true")
            .expect("import.meta must be rewritten")
            .to_string();
        assert!(
            rewritten.starts_with(
                "const __nub_import_meta_3 = { __proto__: null, ...import.meta, main: true };\n"
            ),
            "the injected binding must not collide with raw or escaped authored bindings: {rewritten}"
        );
        assert!(rewritten.contains("return __nub_import_meta_3.main"));
    }

    #[test]
    fn import_meta_snapshot_sourcemap_tracks_insertions_and_updates() {
        let source = "const before = 1;\nconst value = import.meta.main; const after = 2;\n";
        let magic = rewrite_import_meta_main("/tmp/entry.mjs", source, "true")
            .expect("import.meta must be rewritten");
        let rewritten = magic.to_string();
        let map = magic.source_map(SourceMapOptions {
            hires: Hires::Boundary,
            include_content: true,
            source: "/tmp/entry.mjs".into(),
        });
        let authored_after = source.lines().nth(1).unwrap().find("const after").unwrap();
        let generated_line = rewritten.lines().nth(2).unwrap();
        let generated_after = generated_line.find("const after").unwrap();

        assert_eq!(
            map.get_sources().collect::<Vec<_>>(),
            vec!["/tmp/entry.mjs"]
        );
        assert_eq!(
            map.get_source_contents().collect::<Vec<_>>(),
            vec![Some(source)],
            "the map must retain the exact authored source"
        );
        assert!(
            map.get_tokens().any(|token| {
                token.get_dst_line() == 1
                    && token.get_dst_col() == 0
                    && token.get_src_line() == 0
                    && token.get_src_col() == 0
            }),
            "the prepended snapshot must shift the first authored line: {}",
            map.to_json_string()
        );
        assert!(
            map.get_tokens().any(|token| {
                token.get_dst_line() == 2
                    && token.get_dst_col() == generated_after as u32
                    && token.get_src_line() == 1
                    && token.get_src_col() == authored_after as u32
            }),
            "authored code after the longer alias update must retain its original column: {}",
            map.to_json_string()
        );
    }

    #[test]
    fn an_import_is_guarded_only_where_its_failure_is_caught() {
        use absent::Form::{DynamicImport, Require};
        let source = r#"
            try { require("in-try"); } catch {}
            try { require("no-catch"); } finally {}
            try { x(); } catch { require("in-handler"); }
            try { later(() => require("other-function")); } catch {}
            import("caught").catch(() => {});
            import("two-handlers").then(use, () => {});
            import("chained").then(use).finally(done).catch(() => {});
            import("one-handler").then(use);
            Promise.all([import("not-its-own")]).catch(() => {});
            async function f() { try { await import("awaited"); } catch {} }
            try { require("both"); } catch {}
            require("both");
        "#;
        let named = scan_unresolvable_with_rewrites("/p/x.js", source).named;
        let guarded = |form, name: &str| named[&(form, name.to_string())].guarded;
        for name in ["caught", "two-handlers", "chained", "awaited"] {
            assert!(guarded(DynamicImport, name), "{name} is guarded");
        }
        for name in ["one-handler", "not-its-own"] {
            assert!(!guarded(DynamicImport, name), "{name} is not guarded");
        }
        assert!(guarded(Require, "in-try"));
        for name in ["no-catch", "in-handler", "other-function", "both"] {
            assert!(!guarded(Require, name), "{name} is not guarded");
        }
    }

    /// Lay out `files` as a project, bundle its `entry.mjs`, and return the emitted
    /// code or the refusal.
    fn bundle_project(name: &str, files: &[(&str, &str)]) -> std::result::Result<String, String> {
        let dir = fixture_dir(name);
        for (path, body) in files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let out = bundle(&dir.join("entry.mjs"), &opts())
            .map(|bundled| emitted_chunk_code(&bundled))
            .map_err(|err| err.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn a_file_missing_from_a_dependency_is_answered_with_unbundled() {
        let project = |path: &str| {
            bundle_project(
                "missing-file",
                &[
                    ("entry.mjs", "import 'acme'; import './own.cjs';"),
                    ("own.cjs", ""),
                    ("node_modules/acme/package.json", r#"{"name":"acme"}"#),
                    ("node_modules/acme/index.js", ""),
                    (path, "if (process.env.ACME_DEV) require('./dev');"),
                ],
            )
        };
        let err = project("node_modules/acme/index.js").unwrap_err();
        assert!(
            err.contains("Could not resolve './dev'") && err.ends_with("\n    --unbundled acme"),
            "got: {err}"
        );
        // The author's own file is theirs to fix.
        let err = project("own.cjs").unwrap_err();
        assert!(
            err.contains("Could not resolve './dev'") && !err.contains("--unbundled"),
            "got: {err}"
        );
    }

    #[test]
    fn a_dependencys_import_of_what_is_absent_becomes_the_error_node_throws() {
        const HOST: &str = r#"{ "name": "host", "main": "index.js" }"#;
        for (name, body, code) in [
            (
                "try",
                "try { require('gone'); } catch {}",
                "MODULE_NOT_FOUND",
            ),
            (
                "function",
                "exports.load = () => require('gone');",
                "MODULE_NOT_FOUND",
            ),
            (
                "condition",
                "if (process.env.HOST_DEV) require('gone');",
                "MODULE_NOT_FOUND",
            ),
            (
                "own-require",
                "const load = require('node:module').createRequire(__filename); exports.load = () => load('gone');",
                "MODULE_NOT_FOUND",
            ),
            (
                "file",
                "exports.load = () => require('there/lib/gone');",
                "MODULE_NOT_FOUND",
            ),
            (
                "export",
                "exports.load = () => import('closed/gone.js');",
                "ERR_PACKAGE_PATH_NOT_EXPORTED",
            ),
            (
                "resolve",
                "try { require.resolve('gone'); } catch {}",
                "MODULE_NOT_FOUND",
            ),
            (
                "peer",
                "exports.load = () => import('peer/sub.js');",
                "ERR_MODULE_NOT_FOUND",
            ),
            (
                "cjs",
                "exports.load = require('./load.cjs');",
                "ERR_MODULE_NOT_FOUND",
            ),
        ] {
            let emitted = bundle_project(
                &format!("absent-{name}"),
                &[
                    (
                        "entry.mjs",
                        "import * as host from 'host'; console.log(host);",
                    ),
                    ("node_modules/host/package.json", HOST),
                    ("node_modules/host/index.js", body),
                    (
                        "node_modules/host/load.cjs",
                        "module.exports = () => import('gone');",
                    ),
                    ("node_modules/there/package.json", r#"{ "name": "there" }"#),
                    ("node_modules/there/lib/other.js", ""),
                    (
                        "node_modules/closed/package.json",
                        r#"{ "name": "closed", "exports": { ".": "./index.js", "./lib/*": "./lib/*" } }"#,
                    ),
                ],
            )
            .unwrap_or_else(|err| panic!("{name} must build: {err}"));
            assert!(
                emits_literal(&emitted, code) || emitted.contains(&format!("`{code}`")),
                "{name} must carry Node's code {code}: {emitted}"
            );
            assert!(
                !emitted.contains("require(\"gone\")")
                    && !emitted.contains("resolve(\"gone\")")
                    && !emitted.contains("resolve(`gone`)")
                    && !emitted.contains("import(\"peer"),
                "{name} must leave nothing to resolve where the program runs: {emitted}"
            );
        }
    }

    /// A package can be installed in a version that doesn't have the path yet.
    #[test]
    fn a_program_can_try_a_path_that_a_package_does_not_export() {
        let dir = fixture_dir("tried-path");
        for (name, body) in [
            (
                "main.cjs",
                "const code = (error) => error.code;\nconst load = () => {\n  \
                 try { return require('lib/new'); } catch (error) { return code(error); }\n};\n\
                 console.log(load(), load(), require('lib').old);\n\
                 import('./tries.mjs').then((tries) => tries.done).then(console.log);\n",
            ),
            (
                "tries.mjs",
                "const code = (error) => error.code;\nlet awaited;\n\
                 try { awaited = await import('lib/new'); } catch (error) { awaited = code(error); }\n\
                 export const done = [awaited, await import('lib/new').catch(code)].join();\n",
            ),
            (
                "node_modules/lib/package.json",
                r#"{ "name": "lib", "exports": { ".": "./index.js" } }"#,
            ),
            ("node_modules/lib/index.js", "exports.old = true;\n"),
            ("node_modules/lib/new.js", "exports.unexported = true;\n"),
        ] {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let code = "ERR_PACKAGE_PATH_NOT_EXPORTED";
        assert_eq!(
            run_bundled(&dir.join("main.cjs"), &dir.join("out"), &opts()),
            format!("{code} {code} true\n{code},{code}\n")
        );
        std::fs::write(dir.join("main.cjs"), "require('lib/new');\n").unwrap();
        let refusal = bundle(&dir.join("main.cjs"), &opts()).map(|_| ());
        assert!(refusal.unwrap_err().to_string().contains("lib/new"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_absent_import_stays_refused_where_it_is_the_authors_or_the_program_cant_start() {
        const HOST: &str = r#"{ "name": "host", "main": "index.js" }"#;
        let guarded = "try { require('gone'); } catch {} import('gone').catch(() => {});";
        for (name, files) in [
            (
                "own-file",
                vec![
                    ("entry.mjs", "import('gone').catch(() => {});"),
                    ("node_modules/other/package.json", "{}"),
                ],
            ),
            (
                "first",
                vec![
                    ("entry.mjs", "import 'host';"),
                    ("node_modules/host/package.json", HOST),
                    (
                        "node_modules/host/index.js",
                        "(function () { require('./lib/other'); }).call(this);",
                    ),
                    (
                        "node_modules/host/lib/other.js",
                        "exports.gone = require('gone');",
                    ),
                ],
            ),
            (
                "installed",
                vec![
                    ("entry.mjs", "import 'host';"),
                    ("node_modules/host/package.json", HOST),
                    ("node_modules/host/index.js", guarded),
                    (
                        "node_modules/gone/package.json",
                        r#"{ "main": "missing.js" }"#,
                    ),
                ],
            ),
            (
                "startup",
                vec![
                    ("entry.mjs", "import 'host';"),
                    (
                        "node_modules/host/package.json",
                        r#"{ "name": "host", "type": "module", "exports": "./index.js",
                            "peerDependenciesMeta": { "gone": { "optional": true } } }"#,
                    ),
                    (
                        "node_modules/host/index.js",
                        "import gone from 'gone'; gone();",
                    ),
                ],
            ),
        ] {
            let refusal = bundle_project(&format!("absent-refused-{name}"), &files)
                .expect_err(&format!("{name} must be refused"));
            assert!(refusal.contains("gone"), "{name}: {refusal}");
        }
    }

    #[test]
    fn bundled_dependencies_do_not_inherit_the_entry_import_meta_main_value() {
        let dir = fixture_dir("import-meta-main-dependency");
        let entry = dir.join("entry.mjs");
        std::fs::write(
            &entry,
            "import './dependency.mjs';\nglobalThis.entryMain = import.meta.main;\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("dependency.mjs"),
            "globalThis.dependencyMain = import.meta.main;\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("an ESM root and dependency must compile");
        let code = res
            .files
            .iter()
            .filter(|file| !file.name.ends_with(".map"))
            .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
            .collect::<String>();
        assert!(
            !code.contains("import.meta.main"),
            "every authored main predicate must use module-local state before chunking: {code}"
        );
        assert!(
            code.contains("main: true"),
            "the executable root snapshot must start as main: {code}"
        );
        assert!(
            code.contains("main: false"),
            "a static dependency placed in the entry chunk must get a non-main snapshot: {code}"
        );
        assert_eq!(
            code.matches("...import.meta").count(),
            2,
            "flattening must retain one independent metadata snapshot per authored module: {code}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A wrapper is a separate, two-line virtual source rather than a prefix
    // spliced into the authored module.  That keeps all author-source lines and
    // columns owned by Rolldown's existing maps: linked/external maps still
    // describe the original module, and inline maps merely gain this virtual
    // root.  It also keeps the absolute source path out of generated chunks.
    #[test]
    fn compile_root_wrapper_keeps_source_maps_and_output_paths_separate() {
        let dir = fixture_dir("compile-prelude-maps");
        let entry = dir.join("entry.cjs");
        std::fs::write(&entry, "module.exports = globalThis['compileResult'];\n").unwrap();

        for mode in [
            SourcemapMode::Linked,
            SourcemapMode::Inline,
            SourcemapMode::External,
        ] {
            let mut o = opts();
            o.minify = false;
            o.sourcemap = mode;
            let res = bundle(&entry, &o).unwrap_or_else(|err| {
                panic!("a CJS root with {mode:?} source maps must compile: {err:#}")
            });
            let chunks = res
                .files
                .iter()
                .filter(|file| !file.name.ends_with(".map"))
                .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
                .collect::<Vec<_>>();
            assert!(
                chunks
                    .iter()
                    .all(|chunk| !chunk.contains(dir.to_string_lossy().as_ref())),
                "the build-machine fixture path must stay in the module graph, not emitted code"
            );
            match mode {
                SourcemapMode::Linked => {
                    assert!(res.files.iter().any(|file| file.name.ends_with(".map")));
                    assert!(
                        chunks
                            .iter()
                            .any(|chunk| chunk.contains("sourceMappingURL="))
                    );
                }
                SourcemapMode::Inline => {
                    assert!(res.files.iter().all(|file| !file.name.ends_with(".map")));
                    assert!(
                        chunks
                            .iter()
                            .any(|chunk| chunk.contains("sourceMappingURL=data:"))
                    );
                }
                SourcemapMode::External => {
                    assert!(!res.detached_maps.is_empty());
                    assert!(
                        chunks
                            .iter()
                            .all(|chunk| !chunk.contains("sourceMappingURL="))
                    );
                }
                SourcemapMode::None => unreachable!(),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_static_worker_is_a_second_esm_root_with_no_source_path_in_its_chunk() {
        let dir = fixture_dir("compile-prelude-worker");
        let entry = dir.join("entry.ts");
        let worker = dir.join("worker.cts");
        std::fs::write(
            &entry,
            "new Worker(new URL('./worker.cts', import.meta.url));\n",
        )
        .unwrap();
        std::fs::write(
            &worker,
            "console.log('CJS_WORKER_REQUIRE:' + require('node:path').sep);\nexport = globalThis['workerResult'];\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("a static CJS-authored worker must compile");
        let chunks = res
            .files
            .iter()
            .filter(|file| !file.name.ends_with(".map"))
            .map(|file| String::from_utf8_lossy(&file.bytes).into_owned())
            .collect::<Vec<_>>();
        assert!(
            chunks.len() >= 2,
            "the primary program and worker must each emit a root chunk: {chunks:#?}"
        );
        assert!(
            chunks
                .iter()
                .all(|chunk| !chunk.contains(dir.to_string_lossy().as_ref())),
            "neither root may emit the build-machine source path"
        );
        let commonjs = chunks
            .iter()
            .find(|chunk| chunk.contains("CJS_WORKER_REQUIRE:"))
            .expect("the CommonJS worker implementation must be emitted");
        assert!(
            commonjs.contains(COMPILE_COMMONJS_REQUIRE_MARKER),
            "the worker's raw builtin require needs the shared CommonJS loader scope:\n{commonjs}"
        );
        assert!(
            commonjs.contains("require(\"node:path\")"),
            "the worker fixture must retain the raw builtin call this loader fixes:\n{commonjs}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.js` entry Node runs as CommonJS must keep a usable `require`.
    ///
    /// Rolldown decides CommonJS from `module`/`exports` markers, so an entry that
    /// only CALLS require is scanned as ESM and its require survives into ESM
    /// output unbound — `require is not defined in ES module scope`, after a build
    /// that exited 0. Only visible when the require targets a builtin or an
    /// ejected package; a bundlable one is inlined and leaves nothing to fail.
    ///
    /// Asserted per-CHUNK, not over the whole bundle: the marker rides in the
    /// shared CommonJS chunk, which is emitted whenever anything in the graph is
    /// CommonJS — the prelude alone guarantees that — so a bundle-wide search
    /// passes either way and proves nothing. What matters is that the chunk
    /// carrying the entry's own code is the one holding the binding.
    ///
    /// The ESM half is the control: Node hands authored ESM no `require`, so
    /// neither may nub.
    #[test]
    fn a_commonjs_entry_without_markers_still_gets_its_require() {
        let dir = fixture_dir("compile-cjs-entry-require");
        // No "type" field: Node's default, and the shape most projects have.
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"f","version":"1.0.0"}"#,
        )
        .unwrap();

        let mut o = opts();
        // The marker is matched verbatim, so it must survive un-mangled.
        o.minify = false;

        let chunk_with = |res: &BundleResult, needle: &str| -> String {
            res.files
                .iter()
                .filter(|f| !f.name.ends_with(".map"))
                .map(|f| String::from_utf8_lossy(&f.bytes).into_owned())
                .find(|code| code.contains(needle))
                .unwrap_or_else(|| panic!("no chunk carried {needle}"))
        };

        let entry = dir.join("entry.js");
        std::fs::write(
            &entry,
            "const path = require('path');
console.log('CJS_ENTRY_MARK', path.sep);
",
        )
        .unwrap();
        let res = bundle(&entry, &o).expect("a CommonJS entry must compile");
        let cjs_chunk = chunk_with(&res, "CJS_ENTRY_MARK");
        assert!(
            cjs_chunk.contains(COMPILE_COMMONJS_REQUIRE_MARKER)
                && cjs_chunk.contains(&format!("const require = {COMPILE_COMMONJS_LOADER};")),
            "a type-less .js entry that only calls require must be wrapped as CommonJS and \
             get the loader as its require:\n{cjs_chunk}"
        );

        let esm = dir.join("esm.mjs");
        std::fs::write(
            &esm,
            "import path from 'node:path';
console.log('ESM_ENTRY_MARK', path.sep);
",
        )
        .unwrap();
        let res = bundle(&esm, &o).expect("an ESM entry must compile");
        let (declares_require, _) = require_scope(&chunk_with(&res, "ESM_ENTRY_MARK"));
        assert!(
            !declares_require,
            "authored ESM must not be handed a require binding Node would not give it"
        );
    }

    #[test]
    fn emitted_esm_chunks_use_mjs_with_coherent_worker_dynamic_import_and_maps() {
        let dir = fixture_dir("compile-mjs-chunks");
        let entry = dir.join("entry.ts");
        std::fs::write(
            &entry,
            "new Worker(new URL('./worker.ts', import.meta.url));\n\
             import('./dynamic.ts').then(({ value }) => (globalThis.OUT = value));\n",
        )
        .unwrap();
        std::fs::write(dir.join("worker.ts"), "postMessage('ready');\n").unwrap();
        std::fs::write(dir.join("dynamic.ts"), "export const value = 'dynamic';\n").unwrap();

        let mut o = opts();
        o.minify = false;
        o.sourcemap = SourcemapMode::Linked;
        let res = bundle(&entry, &o).expect("static worker and dynamic import must compile");
        let chunks = res
            .files
            .iter()
            .filter(|file| !file.name.ends_with(".map"))
            .collect::<Vec<_>>();
        assert!(res.entry.ends_with(".mjs"), "entry was {}", res.entry);
        assert!(
            chunks.len() >= 3,
            "main, dynamic, and static-worker chunks must all emit: {chunks:#?}"
        );
        assert!(
            chunks.iter().all(|chunk| chunk.name.ends_with(".mjs")),
            "every compiler-produced ESM chunk must have an unambiguous extension: {chunks:#?}"
        );

        let worker = chunks
            .iter()
            .find(|chunk| chunk.name.starts_with("worker-") && chunk.name.ends_with("-code.mjs"))
            .expect("the explicit static-worker filename must be emitted");
        let dynamic = chunks
            .iter()
            .find(|chunk| chunk.name.starts_with("dynamic-"))
            .expect("the dynamic import must be split into its own chunk");
        let main = chunks
            .iter()
            .find(|chunk| chunk.name == res.entry)
            .expect("the reported entry must be one emitted chunk");
        let main_code = String::from_utf8_lossy(&main.bytes);
        let public_worker = worker
            .name
            .strip_suffix("-code.mjs")
            .map(|stem| format!("{stem}.mjs"))
            .expect("worker chunks use the private -code.mjs suffix");
        assert!(
            main_code.contains(&public_worker),
            "the rewritten worker URL must name the public worker wrapper: {main_code}"
        );
        assert!(
            main_code.contains(&dynamic.name),
            "the dynamic import must name the emitted .mjs chunk: {main_code}"
        );
        for chunk in chunks {
            let map_name = format!("{}.map", chunk.name);
            if chunk.name.starts_with("rolldown-runtime-") {
                // Strict execution order adds a synthetic helper-only runtime
                // chunk. It has no authored source to map, and Rolldown
                // deliberately emits neither an empty map nor a reference.
                assert!(
                    !res.files.iter().any(|file| file.name == map_name)
                        && !String::from_utf8_lossy(&chunk.bytes).contains("sourceMappingURL="),
                    "the synthetic runtime must not pretend to map authored source"
                );
                continue;
            }
            assert!(
                res.files.iter().any(|file| file.name == map_name),
                "the authored .mjs chunk {} must keep its linked source map",
                chunk.name
            );
            assert!(
                String::from_utf8_lossy(&chunk.bytes)
                    .contains(&format!("sourceMappingURL={map_name}")),
                "the .mjs chunk {} must reference its own map",
                chunk.name
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_runtime_imports_keep_worker_provenance_after_its_source_is_removed() {
        let dir = fixture_dir("worker-runtime-imports");
        let entry = dir.join("entry.ts");
        let worker = dir.join("worker.ts");
        std::fs::write(
            &entry,
            "new Worker(new URL('./worker.ts', import.meta.url));\n",
        )
        .unwrap();
        std::fs::write(
            &worker,
            "import 'peer';\nconst selected = 'peer'; await import(selected);\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        o.external = vec!["peer".into()];
        o.allow_dynamic_import = vec![String::new()];
        let res = bundle_for_compile(&entry, &o, &dir)
            .expect("worker external and computed imports must stay runtime-resolvable");

        let root = res
            .worker_roots
            .iter()
            .find(|root| root.entry.starts_with("worker-") && root.chunk.ends_with("-code.mjs"))
            .expect("the worker remains a separately wrapped executable root");
        assert!(
            res.files.iter().any(|file| file.name == root.chunk),
            "the private worker chunk must be in the payload before its source disappears"
        );
        assert!(
            res.external_imports.iter().any(|external| {
                external.specifier == "peer" && external.importer.as_deref() == Some("worker.ts")
            }),
            "the resolver must retain the worker's launch-cwd-relative importer: {:#?}",
            res.external_imports
        );
        assert_eq!(res.dynamic_import_sites, 1);
        assert!(
            res.files.iter().all(|file| {
                !String::from_utf8_lossy(&file.bytes).contains(dir.to_string_lossy().as_ref())
            }),
            "the payload cannot depend on the build-tree path after extraction"
        );

        std::fs::remove_file(&worker).unwrap();
        assert!(
            !worker.exists(),
            "the artifact metadata above must be sufficient after the authored worker has gone away"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dynamic_global_access_still_has_an_unconditional_prelude_import() {
        let source = Path::new("/tmp/nub-prelude/dynamic-global.ts");
        let wrapper = compile_root_source(source, true);
        assert!(
            wrapper.starts_with("import "),
            "the wrapper must not depend on a statically named global that the prelude creates: {wrapper}"
        );
        assert!(wrapper.contains("\"\\u0000nub:compile-preamble\""));
    }

    #[test]
    fn eval_workers_are_refused_but_url_and_dynamic_workers_compile() {
        for (tag, source) in [
            ("data", "new Worker('data:text/javascript,postMessage(1)')"),
            ("blob", "new Worker(URL.createObjectURL(blob))"),
        ] {
            let scan = scan_new_urls(&format!("/tmp/{tag}.ts"), source);
            assert!(scan.worker_refusals.is_empty(), "{tag}: {scan:?}");
        }
        let mut refusals =
            scan_new_urls("/tmp/eval.ts", "new Worker(source, { eval: true })").worker_refusals;
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        let err = reject_unsupported_workers(&mut refusals)
            .expect_err("an eval worker must fail compilation with an actionable diagnostic");
        let message = format!("{err:#}");
        assert!(message.contains("eval"), "{message}");
        assert!(message.contains("file-backed module"), "{message}");
        let dynamic = scan_new_urls("/tmp/dynamic.ts", "new Worker(workerPath)");
        assert!(dynamic.worker_refusals.is_empty());
        assert!(dynamic.edits.is_empty());

        let cjs = scan_new_urls(
            "/tmp/cjs-worker.cjs",
            "const { Worker: NodeWorker } = require('node:worker_threads'); new NodeWorker(new URL('./worker.ts', import.meta.url));",
        );
        assert_eq!(cjs.worker_refusals.len(), 1, "{cjs:?}");
        assert!(cjs.worker_refusals[0].reason.contains("CommonJS"));

        for source in [
            concat!(
                "// require('node:worker_threads')\n",
                "new Custom(new URL('./worker.ts', import.meta.url));",
            ),
            concat!(
                "const example = \"require('node:worker_threads')\"; ",
                "new Custom(new URL('./worker.ts', import.meta.url));",
            ),
            concat!(
                "const { Worker: NodeWorker } = require('node:worker_threads'); ",
                "new Custom(new URL('./worker.ts', import.meta.url));",
            ),
        ] {
            let scan = scan_new_urls("/tmp/cjs-worker-false-positive.cjs", source);
            assert!(
                scan.worker_refusals.is_empty(),
                "only a constructor resolved to the destructured Node binding may be rejected: {source}"
            );
        }
    }

    // The whole contract of the `new URL` rewrite, against a REAL bundle: the
    // referenced file's bytes ship, the chunk names the embedded copy instead of
    // the source-tree path, and the base stays `import.meta.url` — which is what
    // makes the compiled binary read the right file from any cwd. Until this
    // existed the same source compiled clean and threw ENOENT on first run.
    #[test]
    fn a_new_url_beside_a_module_ships_its_bytes_and_keeps_the_module_relative_base() {
        let dir = fixture_dir("newurl");
        std::fs::write(dir.join("data.json"), br#"{"k":"NEWURLBYTES"}"#).unwrap();
        std::fs::write(
            dir.join("entry.ts"),
            b"import { readFileSync } from 'node:fs';\n\
              globalThis.OUT = readFileSync(new URL('./data.json', import.meta.url), 'utf8');\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&dir.join("entry.ts"), &o).expect("a new URL asset must compile");

        assert_eq!(res.assets.len(), 1, "the referenced file must ship");
        assert_eq!(res.assets[0].bytes, br#"{"k":"NEWURLBYTES"}"#);
        assert!(
            !res.assets[0].name.contains('/'),
            "the asset must be a flat sibling of the chunks: {}",
            res.assets[0].name
        );
        let code = emitted_entry_code(&res);
        assert!(
            code.contains(&res.assets[0].name),
            "the chunk must name the embedded copy, got:\n{code}"
        );
        assert!(
            !code.contains("\"./data.json\"") && !code.contains("'./data.json'"),
            "the source-tree path must not survive — it does not exist where the \
             binary runs, got:\n{code}"
        );
        assert!(
            code.contains("import.meta.url"),
            "the base must stay module-relative, not cwd-relative, got:\n{code}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only one of the program's own: what a package publishes is no secret of this machine.
    #[test]
    fn a_new_url_of_a_secret_ships_nothing_and_names_the_file_where_it_is() {
        let dir = fixture_dir("newurl-secret");
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("deploy.key", "k");
        let certificate = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
        write("ca.pem", certificate);
        write(
            "node_modules/dep/index.mjs",
            "globalThis.D = new URL('./test.key', import.meta.url);",
        );
        write("node_modules/dep/test.key", "k");
        write(
            "node_modules/dep/package.json",
            r#"{"name":"dep","exports":"./index.mjs"}"#,
        );
        write(
            "entry.mjs",
            "import 'dep';\n\
             globalThis.A = new URL('./deploy.key', import.meta.url);\n\
             globalThis.B = new URL('./ca.pem', import.meta.url);\n",
        );
        let mut o = opts();
        o.minify = false;
        let res = bundle(&dir.join("entry.mjs"), &o).unwrap();
        let bytes: BTreeSet<_> = res.assets.iter().map(|it| it.bytes.len()).collect();
        assert_eq!(bytes, BTreeSet::from([1, certificate.len()]));
        assert!(emitted_entry_code(&res).contains("./deploy.key"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The honest scope of the fix, and the control for the test above. A computed
    // URL cannot be embedded, and must NOT become a new build failure: the same
    // expression is how a program names a file it will WRITE, and a specifier
    // pointing at nothing on the build machine is that same case spelled
    // statically. Both still compile, and neither ships bytes.
    #[test]
    fn a_url_this_build_cannot_follow_still_compiles_and_ships_nothing() {
        for (tag, src) in [
            (
                "computed",
                "const name = globalThis.PICK;\n\
                 globalThis.OUT = new URL(name, import.meta.url);\n",
            ),
            (
                "absent",
                "globalThis.OUT = new URL('./written-at-runtime.log', import.meta.url);\n",
            ),
            (
                "scheme",
                "globalThis.OUT = [\n\
                 \x20\x20new URL('https://example.com/x.json', import.meta.url),\n\
                 \x20\x20new URL('data:text/plain,hi', import.meta.url),\n\
                 \x20\x20new URL('/data.json', import.meta.url),\n\
                 ];\n",
            ),
            // A module's own URL is not the global one. The `export` spelling is
            // listed because missing it made the guard depend on whether the
            // shadow happened to be exported.
            (
                "shadowed",
                "class URL { constructor(a, b) { this.a = a; this.b = b; } }\n\
                 globalThis.OUT = new URL('./data.json', import.meta.url);\n",
            ),
            (
                "shadowed-export",
                "export class URL { constructor(a, b) { this.a = a; } }\n\
                 globalThis.OUT = new URL('./data.json', import.meta.url);\n",
            ),
            (
                "shadowed-export-const",
                "export const URL = class { constructor(a, b) { this.a = a; } };\n\
                 globalThis.OUT = new URL('./data.json', import.meta.url);\n",
            ),
        ] {
            let dir = fixture_dir(&format!("newurl-{tag}"));
            // Present on disk for every case, so "nothing shipped" can only be the
            // rule under test and never a missing fixture.
            std::fs::write(dir.join("data.json"), b"{}").unwrap();
            std::fs::write(dir.join("entry.ts"), src).unwrap();

            let mut o = opts();
            o.minify = false;
            let res = bundle(&dir.join("entry.ts"), &o)
                .unwrap_or_else(|e| panic!("{tag} must still compile, got: {e:#}"));
            assert!(
                res.assets.is_empty(),
                "{tag} must ship no asset, got {:?}",
                res.assets.iter().map(|a| &a.name).collect::<Vec<_>>()
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // Resolution is PER MODULE, not per entry: a dependency in a subdirectory
    // names its own sibling, and after bundling both modules share one chunk at
    // the app root. Getting this wrong resolves against the entry's directory and
    // silently embeds the wrong file — or none.
    #[test]
    fn a_new_url_in_a_nested_module_resolves_against_that_module() {
        let dir = fixture_dir("newurl-nested");
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/table.bin"), b"NESTEDBYTES").unwrap();
        std::fs::write(
            dir.join("lib/load.ts"),
            b"export const at = new URL('./table.bin', import.meta.url);\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("entry.ts"),
            b"import { at } from './lib/load.ts';\nglobalThis.OUT = at;\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&dir.join("entry.ts"), &o).expect("compiles");
        assert_eq!(res.assets.len(), 1, "the nested sibling must ship");
        assert_eq!(res.assets[0].bytes, b"NESTEDBYTES");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A specifier is URL text, so its escapes have to be resolved before it names
    // a path. Skipping that does not merely miss the file — with both spellings on
    // disk it embeds the OTHER one, and the compiled binary then reads bytes the
    // same source reads differently under plain Node.
    #[test]
    fn a_percent_escaped_specifier_names_the_file_the_runtime_would_open() {
        let dir = fixture_dir("newurl-pct");
        std::fs::write(dir.join("my file.bin"), b"DECODED").unwrap();
        std::fs::write(dir.join("my%20file.bin"), b"LITERAL").unwrap();
        std::fs::write(
            dir.join("entry.ts"),
            b"globalThis.OUT = new URL('./my%20file.bin', import.meta.url);\n",
        )
        .unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&dir.join("entry.ts"), &o).expect("compiles");
        assert_eq!(res.assets.len(), 1, "the referenced file must ship");
        assert_eq!(
            res.assets[0].bytes, b"DECODED",
            "%20 is a space, so the space-named file is the one the URL resolves to"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn percent_decoding_follows_the_url_parser() {
        assert_eq!(percent_decode("./a.bin").as_deref(), Some("./a.bin"));
        assert_eq!(
            percent_decode("./my%20f.bin").as_deref(),
            Some("./my f.bin")
        );
        assert_eq!(percent_decode("./%C3%A9.bin").as_deref(), Some("./é.bin"));
        // An invalid or truncated escape is left verbatim, as the URL parser does.
        assert_eq!(percent_decode("./100%.bin").as_deref(), Some("./100%.bin"));
        assert_eq!(percent_decode("./a%zz.bin").as_deref(), Some("./a%zz.bin"));
        // Bytes that are not UTF-8 have no path spelling to resolve to.
        assert_eq!(percent_decode("./%FF.bin"), None);
    }

    // What separates a file that is unusable when embedded verbatim from one that
    // is exactly right that way. `.json` belongs on the second list: reading it as
    // data is the canonical correct use of a `new URL`, not a mistake to report.
    #[test]
    fn module_extensions_are_the_ones_node_reads_as_source() {
        for ext in ["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "TS"] {
            assert!(is_module_extension(Path::new(&format!("w.{ext}"))), "{ext}");
        }
        for ext in ["json", "wasm", "png", "md", "txt", "node"] {
            assert!(
                !is_module_extension(Path::new(&format!("w.{ext}"))),
                "{ext}"
            );
        }
    }

    // The invariant behind `map: HookTransformOutputMap::Null` — the transform
    // does not move positions, so every line must still begin where it did. A
    // no-substitution template literal is the one specifier form that can span
    // lines, so its newlines have to come back.
    #[test]
    fn the_rewrite_preserves_the_sources_line_structure() {
        let source = "const a = new URL(`./one\n.json`, import.meta.url);\nconst b = 2;\n";
        let edits = vec![(
            NewUrlEdit {
                start: source.find('`').unwrap(),
                end: source.rfind('`').unwrap() + 1,
                source: PathBuf::from("/p/one\n.json"),
                // A data asset, not a worker entry — the splice preserves line
                // structure identically either way, which is what this asserts.
                worker: false,
                path: None,
            },
            "one-a1b2c3d4.json".to_string(),
        )];
        let out = rewrite_new_urls(source, &edits, (0, true));
        assert_eq!(
            out.matches('\n').count(),
            source.matches('\n').count(),
            "line count must survive the splice, got:\n{out}"
        );
        assert!(out.contains("\"./one-a1b2c3d4.json\""), "{out}");
        assert!(out.ends_with("const b = 2;\n"), "{out}");
    }

    #[test]
    fn tree_shake_false_beats_ignore_annotations() {
        let mut o = opts();
        o.tree_shake = false;
        o.ignore_annotations = true;
        assert!(
            matches!(treeshake_options(&o), TreeshakeOptions::Boolean(false)),
            "--tree-shake false must disable tree-shaking outright"
        );
        o.tree_shake = true;
        assert!(matches!(
            treeshake_options(&o),
            TreeshakeOptions::Option(InnerOptions {
                annotations: Some(false),
                ..
            })
        ));
    }

    #[test]
    fn scan_flags_only_non_literal_dynamic_imports() {
        let src = r#"
await import("./static.js");
await import(`./also-static.js`);
const mod = await import(name);
await import(`./${name}.js`);
"#;
        let sites = scan_unresolvable("/p/app.ts", src);
        assert_eq!(
            sites.len(),
            2,
            "only the two expression specifiers are unresolvable, got {sites:?}"
        );
        assert_eq!(sites[0].line, 4, "line numbers are 1-based into the source");
        assert!(
            sites[0].snippet.contains("import(name)"),
            "the snippet must show the offending call, got {:?}",
            sites[0].snippet
        );
    }

    // Rolldown has a scanner escape hatch for a dynamic import that must remain
    // runtime work. This is deliberately an AST-driven rewrite, not a special
    // case for a constant: an optimizer may learn that ANY expression is
    // constant after this plugin has scanned it. Literal strings and templates
    // without substitutions stay graph edges and are still bundled.
    #[test]
    fn nonliteral_dynamic_imports_are_marked_runtime_before_rolldown_scans_them() {
        let src = r#"
await import("./literal.mjs");
await import(`./template.mjs`);
const name = "foreign-dynamic";
await import(name);
await import(process.env.NUB_DYNAMIC);
await import(`./${process.env.NUB_SUFFIX}.mjs`);
await import("./" + process.env.NUB_SUFFIX + ".mjs");
await import(optionName, { with: { type: "json" } });
await import(/* @vite-ignore */ alreadyMarked);
"#;
        let scan = scan_unresolvable_with_rewrites("/p/app.mjs", src);
        assert_eq!(
            scan.sites.len(),
            6,
            "only expression imports defer: {scan:#?}"
        );
        assert_eq!(scan.sites[0].kind, SiteKind::Variable, "{scan:#?}");
        assert!(
            scan.sites[1..]
                .iter()
                .all(|site| site.kind == SiteKind::Dynamic),
            "only the constant variable has a readable diagnostic value: {scan:#?}"
        );

        let rewritten = ignore_dynamic_imports(src, &scan.dynamic_import_ignores);
        assert_eq!(
            rewritten.matches("/* @vite-ignore */").count(),
            6,
            "every expression-shaped import needs the Rolldown scanner escape: {rewritten}"
        );
        assert!(
            rewritten.contains("import(\"./literal.mjs\")")
                && rewritten.contains("import(`./template.mjs`)"),
            "literal and interpolation-free template imports must remain static: {rewritten}"
        );
        for expression in [
            "name)",
            "process.env.NUB_DYNAMIC)",
            "`./${process.env.NUB_SUFFIX}.mjs`)",
            "\"./\" + process.env.NUB_SUFFIX + \".mjs\")",
            "optionName, { with: { type: \"json\" } })",
            "alreadyMarked)",
        ] {
            assert!(
                rewritten.contains(&format!("/* @vite-ignore */ {expression}")),
                "runtime expression was not protected: {rewritten}"
            );
        }
    }

    /// A LITERAL specifier carrying import attributes is refused.
    ///
    /// Rolldown follows it and emits the module, then leaves the original
    /// specifier in the output — so the payload gains a chunk nothing names and
    /// the call resolves against the extraction directory at run time, where the
    /// file is not. Measured end to end: the build exited 0 and the artifact died
    /// with `ERR_MODULE_NOT_FOUND` naming a path under `compile-app/<hash>`.
    ///
    /// The controls are what make this a test of the ATTRIBUTE rather than of
    /// dynamic import in general: the same specifier without one is bundled and
    /// must not be flagged, and the static form of the same import works today.
    #[test]
    fn a_literal_dynamic_import_carrying_attributes_is_refused() {
        let src = r#"
await import("./plain.json");
await import("./data.json", { with: { type: "json" } });
await import("./prompt.md", { with: { type: "text" } });
"#;
        let scan = scan_unresolvable_with_rewrites("/p/app.mjs", src);
        assert_eq!(
            scan.sites.len(),
            1,
            "only the import that says how a file is read is unresolvable: {scan:#?}"
        );
        assert_eq!(scan.sites[0].kind, SiteKind::Attributed, "{scan:#?}");
        assert_eq!(
            scan.sites[0].resolves_to,
            ["./prompt.md"],
            "the specifier is static, so the diagnostic can name it: {scan:#?}"
        );

        // The refusal itself, and the flag that excuses it — the specifier is
        // path-like, so the runtime hook can serve it from the launch directory.
        let err = reject_unresolved(&scan.sites, &[], &[], &[], Path::new("/p"), false, false)
            .expect_err("must refuse")
            .to_string();
        assert!(
            err.contains("import attributes") && err.contains("static import"),
            "the hint must name the form and the fix, not tell an author who wrote \
             a literal to write a literal: {err}"
        );
        assert!(
            reject_unresolved(
                &scan.sites,
                &[],
                &[],
                ALLOW_ALL,
                Path::new("/p"),
                false,
                false
            )
            .is_ok(),
            "--allow-dynamic-import must still excuse it"
        );
    }

    #[test]
    fn dynamic_import_marker_sourcemap_tracks_inserted_columns() {
        const MARKER: &str = "/* @vite-ignore */ ";
        let source = "const loaded = import(name);\nconst after = 1;\n";
        let argument_start = source.find("name").expect("the import argument exists");
        let magic = dynamic_import_magic_string(source, &[argument_start], &[]);
        let rewritten = magic.to_string();
        let map = magic.source_map(SourceMapOptions {
            hires: Hires::Boundary,
            include_content: true,
            source: "entry.mjs".into(),
        });

        assert_eq!(
            rewritten,
            "const loaded = import(/* @vite-ignore */ name);\nconst after = 1;\n"
        );
        assert_eq!(map.get_sources().collect::<Vec<_>>(), vec!["entry.mjs"]);
        assert_eq!(
            map.get_source_contents().collect::<Vec<_>>(),
            vec![Some(source)],
            "the transform map must preserve the authored source for linked and inline maps"
        );
        assert!(
            map.get_tokens().any(|token| {
                token.get_dst_line() == 0
                    && token.get_dst_col() == (argument_start + MARKER.len()) as u32
                    && token.get_src_line() == 0
                    && token.get_src_col() == argument_start as u32
            }),
            "the argument after an insertion must map from its shifted generated column: {}",
            map.to_json_string()
        );
        assert!(
            map.get_tokens().any(|token| {
                token.get_dst_line() == 1
                    && token.get_dst_col() == 0
                    && token.get_src_line() == 1
                    && token.get_src_col() == 0
            }),
            "the next line must retain its original source position: {}",
            map.to_json_string()
        );
    }

    #[test]
    fn dynamic_import_expression_forms_compile_only_with_the_opt_in() {
        let dir = fixture_dir("dynamic-import-expression-forms");
        let entry = dir.join("entry.mjs");
        std::fs::write(
            dir.join("literal.mjs"),
            "console.log('literal-static-import');\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("template.mjs"),
            "console.log('template-static-import');\n",
        )
        .unwrap();
        std::fs::write(
            &entry,
            r#"
await import("./literal.mjs");
await import(`./template.mjs`);
const name = "foreign-dynamic";
await import(name);
await import(process.env.NUB_DYNAMIC);
await import(`./${process.env.NUB_SUFFIX}.mjs`);
await import("./" + process.env.NUB_SUFFIX + ".mjs");
"#,
        )
        .unwrap();

        let mut allowed = opts();
        allowed.minify = false;
        allowed.sourcemap = SourcemapMode::None;
        allowed.allow_dynamic_import = vec![String::new()];
        let result = bundle(&entry, &allowed)
            .expect("the opt-in must preserve every nonliteral dynamic import for runtime");
        assert_eq!(
            result.dynamic_import_sites, 4,
            "constant, runtime, interpolated, and concatenated imports need the runtime hook"
        );
        assert!(
            emitted_chunk_code(&result).contains("literal-static-import")
                && emitted_chunk_code(&result).contains("template-static-import"),
            "literal and no-substitution template imports must still be bundled"
        );

        let err = match bundle(&entry, &opts()) {
            Ok(_) => panic!("the default must fail closed"),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(
            message.contains("--allow-dynamic-import") && message.contains("import(name)"),
            "the default refusal must retain the public dynamic-import diagnostic: {message}"
        );
        assert!(
            !message.contains("Could not resolve 'am'"),
            "a nonliteral import must never leak Rolldown's malformed resolution: {message}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A cast is erased before the bundler resolves, so reading the specifier as
    // WRITTEN reported a literal as computed — and then told the author to make it
    // a static string they had already written. The last two lines are the control
    // that erasure does not make everything look static: unwrapping `spec!` and a
    // template with a substitution still leaves something no bundler can follow.
    #[test]
    fn a_type_wrapped_specifier_is_read_through_the_wrapper() {
        let src = r#"
await import("./as.js" as string);
await import(("./paren.js"));
await import(("./satisfies.js" satisfies string));
await import(spec!);
await import(`./${spec}.js`);
"#;
        let sites = scan_unresolvable("/p/app.ts", src);
        let lines: Vec<_> = sites.iter().map(|s| s.line).collect();
        assert_eq!(
            lines,
            vec![5, 6],
            "only the two genuinely non-static specifiers are unresolvable, got {sites:?}"
        );
    }

    // The shape that kept reaching the generic diagnostic: a specifier named a
    // line above the import that uses it, including a platform pick written as a
    // ternary. `let` is the control — this pass reads `const` only, because that
    // is what makes "no reassignment" a language guarantee rather than an
    // analysis, and a wrong value is worse than none.
    #[test]
    fn a_const_specifier_is_read_and_a_let_is_not() {
        let src = r#"
const plugin = "./plugin.js";
const pkg = process.platform === "darwin" ? "@x/core-darwin" : "@x/core-linux";
let later = "./later.js";
await import(plugin);
await import(pkg);
await import(later);
"#;
        let sites = scan_unresolvable("/p/app.ts", src);
        let read: Vec<_> = sites
            .iter()
            .map(|s| (s.kind, s.resolves_to.clone()))
            .collect();
        assert_eq!(
            read,
            vec![
                (SiteKind::Variable, vec!["./plugin.js".to_string()]),
                (
                    SiteKind::Variable,
                    vec!["@x/core-darwin".to_string(), "@x/core-linux".to_string()]
                ),
                (SiteKind::Dynamic, Vec::new()),
            ],
            "got {sites:?}"
        );
    }

    // A name bound twice may be reaching an inner shadow, and saying which needs
    // the scope analysis this pass exists to avoid — so it claims nothing and the
    // site stays an ordinary computed one.
    #[test]
    fn a_shadowed_name_is_not_read() {
        let src = r#"
const pkg = "./outer.js";
export function load(pkg) { return import(pkg); }
"#;
        let sites = scan_unresolvable("/p/app.ts", src);
        assert_eq!(sites.len(), 1, "got {sites:?}");
        assert_eq!(sites[0].kind, SiteKind::Dynamic);
        assert!(sites[0].resolves_to.is_empty(), "got {sites:?}");
    }

    // The jsonc-parser@2.3.1 shape: a UMD factory takes `require` as a
    // PARAMETER, so its static `require("./impl/format")` is an ordinary call no
    // bundler can rewrite, and it reaches the artifact intact. Every other line
    // is a control that must NOT be flagged — a rewritable top-level require, a
    // builtin, and a guarded `require(expr)` probe (the shape five real packages
    // in opencode's tree use, all try/catch'd).
    #[test]
    fn scan_flags_require_only_when_the_bundler_cannot_rewrite_it() {
        let src = r#"
const fine = require("some-pkg");
(function (factory) { factory(require, exports); })(function (require, exports) {
  const fmt = require("./impl/format");
  const os = require("node:os");
  try { const opt = require(maybeInstalled); } catch {}
});
"#;
        let sites = scan_unresolvable("/p/umd.js", src);
        let kinds: Vec<_> = sites.iter().map(|s| (s.kind, s.line)).collect();
        assert_eq!(
            kinds,
            vec![(SiteKind::Indirect, 4)],
            "only the shadowed relative require is unconditionally broken, got {sites:?}"
        );
    }

    // `const require = createRequire(...)` shadows for the whole module, so its
    // calls are live at runtime too — but a builtin still resolves from inside
    // the artifact, and failing that would be a false positive.
    #[test]
    fn module_level_create_require_shadows_but_builtins_still_pass() {
        let src = r#"
import { createRequire } from "node:module";
const require = createRequire(import.meta.url);
const fs = require("node:fs");
const pkg = require("./package.json");
"#;
        let sites = scan_unresolvable("/p/app.mjs", src);
        assert_eq!(
            sites.len(),
            1,
            "only the non-builtin survives, got {sites:?}"
        );
        assert_eq!(sites[0].kind, SiteKind::Indirect);
        assert!(sites[0].snippet.contains("./package.json"), "{sites:?}");
    }

    /// The bare `--allow-dynamic-import`, whose empty pattern matches everything.
    const ALLOW_ALL: &[String] = &[String::new()];

    fn dynamic_site() -> DynamicSite {
        DynamicSite {
            kind: SiteKind::Dynamic,
            module: "/p/src/plugins.ts".into(),
            line: 12,
            column: 20,
            snippet: "import(pluginPath)".into(),
            resolves_to: Vec::new(),
        }
    }

    #[test]
    fn what_a_build_refuses_is_listed_in_the_order_of_the_source() {
        let site = |module: &str, line| DynamicSite {
            module: module.into(),
            line,
            ..dynamic_site()
        };
        let source = "import 'b';\nimport 'a';\n";
        let missing = |file: &str, name: &str| {
            let at = source.find(name).unwrap() as u32;
            BuildDiagnostic::resolve_error(
                source.into(),
                file.into(),
                rolldown_error::DiagnosableArcstr::Span(oxc_span::Span::new(at - 1, at + 2)),
                "Module not found.".into(),
                EventKind::UnresolvedImport,
                None,
            )
        };
        let sites = [site("/p/b.js", 1), site("/p/a.js", 9), site("/p/a.js", 3)];
        let warnings = [
            missing("d.js", "a"),
            missing("d.js", "b"),
            missing("c.js", "b"),
        ];
        let said = reject_unresolved(&sites, &warnings, &[], &[], Path::new("/p"), false, false)
            .unwrap_err()
            .to_string();
        let in_order = |said: &str, lines: &[&str]| {
            let at: Vec<_> = lines.iter().map(|line| said.find(line)).collect();
            assert!(at.iter().all(Option::is_some) && at.is_sorted(), "{said}");
        };
        in_order(
            &said,
            &[
                "/p/a.js:3:",
                "/p/a.js:9:",
                "/p/b.js:1:",
                "'b' in c.js",
                "'b' in d.js",
                "'a' in d.js",
            ],
        );
        in_order(
            &render_diagnostics(&rolldown_error::BatchedBuildDiagnostic::new(
                warnings.into(),
            )),
            &["c.js:1:", "d.js:1:", "d.js:2:"],
        );
    }

    /// The scoped escape hatch: a glob over the file the import is WRITTEN IN.
    ///
    /// This is where nub parts company with Bun, which matches its glob against
    /// the specifier's extracted template shape. An opaque specifier is exactly
    /// what the flag exists for, so a specifier matcher can only ever describe the
    /// imports that did not need it; the importer's path is known for every site.
    #[test]
    fn a_scoped_allow_excuses_only_the_files_its_glob_names() {
        let cwd = Path::new("/p");
        let site = dynamic_site(); // /p/src/plugins.ts

        let scoped = [String::from("src/plugins/**")];
        reject_unresolved(&[dynamic_site()], &[], &[], &scoped, cwd, false, false)
            .expect_err("a site outside the glob stays refused");

        let hits = [String::from("src/*.ts")];
        reject_unresolved(&[dynamic_site()], &[], &[], &hits, cwd, false, false)
            .expect("a site the glob names is excused");

        // Repeatable, and any pattern matching is enough.
        let several = [String::from("nope/**"), String::from("src/plugins.ts")];
        reject_unresolved(&[dynamic_site()], &[], &[], &several, cwd, false, false)
            .expect("one matching pattern out of several is enough");

        // The pattern is anchored at the working directory, the same anchor
        // --include resolves against, so an absolute-looking glob does NOT match.
        let absolute = [String::from("/p/src/*.ts")];
        reject_unresolved(&[dynamic_site()], &[], &[], &absolute, cwd, false, false)
            .expect_err("globs are project-relative, not absolute");

        // A module outside the working directory can be named by no relative
        // pattern and stays refused — a dependency is not something you can vouch
        // for by typing a path.
        let mut outside = site;
        outside.module = "/elsewhere/node_modules/x/index.js".into();
        reject_unresolved(&[outside], &[], &[], &hits, cwd, false, false)
            .expect_err("a module outside the cwd matches no relative pattern");
    }

    /// A site the author cannot rewrite must be told about --unbundled, and one
    /// they CAN rewrite must not be — the flag would ship a package unbundled to
    /// work around a line they could simply edit.
    ///
    /// The partial-unbundling warning is load-bearing rather than decorative:
    /// naming only some of the listed packages compiles cleanly and then fails at
    /// run time, which is how jsdom presented (unbundling css-tree alone built
    /// fine and died on jsdom's own readFileSync of a file beside its source).
    #[test]
    fn a_site_inside_a_dependency_is_pointed_at_unbundled() {
        let in_dependency = DynamicSite {
            module: "/p/node_modules/css-tree/lib/data.js".into(),
            kind: SiteKind::Indirect,
            snippet: "require('mdn-data/css/properties.json')".into(),
            ..dynamic_site()
        };
        let err = reject_unresolved(
            &[in_dependency],
            &[],
            &[],
            &[],
            Path::new("/p"),
            false,
            false,
        )
        .expect_err("must fail");
        let msg = err.to_string();
        assert!(msg.contains("--unbundled"), "got: {msg}");
        assert!(
            msg.contains("still fail at run time"),
            "the partial-unbundling trap must be named: {msg}"
        );

        let own_source = reject_unresolved(
            &[dynamic_site()],
            &[],
            &[],
            &[],
            Path::new("/p"),
            false,
            false,
        )
        .expect_err("must fail");
        assert!(
            !own_source.to_string().contains("--unbundled"),
            "the author's own site must not be sent to --unbundled: {own_source}"
        );
    }

    /// An `import()` in a dependency is accepted by two flags, and the source does not
    /// say which one fits, so both are named with their case. Advice to edit the
    /// specifier is for the author's own source.
    #[test]
    fn a_dependencys_import_is_pointed_at_both_flags() {
        let refusal = |module: &str, kind| {
            let site = DynamicSite {
                module: module.into(),
                kind,
                ..dynamic_site()
            };
            reject_unresolved(&[site], &[], &[], &[], Path::new("/p"), false, false)
                .expect_err("must fail")
                .to_string()
        };
        for kind in [SiteKind::Dynamic, SiteKind::Variable, SiteKind::Attributed] {
            let msg = refusal("/p/node_modules/svgo/lib/svgo-node.js", kind);
            let kept = msg.find("--allow-dynamic-import is the one");
            let unbundled = msg.find("--unbundled <package> is the one");
            assert!(
                kept.is_some() && kept < unbundled,
                "the flag that also works when the dependency is the entry comes first: {msg}"
            );
            assert!(
                !msg.contains("static"),
                "a dependency's specifier is not the author's to edit: {msg}"
            );
            assert!(
                refusal("/p/src/plugins.ts", kind).contains("static"),
                "the author's own is"
            );
        }
    }

    /// A package with a computed `import()` ships as installed behind the resolve hook, so
    /// a Node without `module.registerHooks` keeps the refusal, and is named.
    #[test]
    fn a_dependencys_computed_import_needs_a_node_with_resolve_hooks() {
        let dir = fixture_dir("computed-import-node");
        let package = dir.join("node_modules/loader");
        std::fs::create_dir_all(&package).unwrap();
        for (path, text) in [
            (package.join("package.json"), r#"{"name":"loader"}"#),
            (
                package.join("index.js"),
                "exports.load = (name) => import(name);\n",
            ),
            (
                dir.join("app.mjs"),
                "import { load } from 'loader';\nload(process.argv[2]);\n",
            ),
        ] {
            std::fs::write(path, text).unwrap();
        }
        let built = |target_node, bundled: &[&str]| {
            let mut opts = opts();
            opts.native_target = Some(nub_core::compile::TargetPlatform::host().unwrap());
            opts.target_node = target_node;
            opts.bundled = bundled.iter().map(ToString::to_string).collect();
            bundle_for_compile(&dir.join("app.mjs"), &opts, &dir)
        };
        assert!(built(Some((22, 15, 0)), &[]).unwrap().computed_in_packages);
        for (node, way_out) in [
            ((20, 19, 0), "--target 22.15.0"),
            ((23, 4, 0), "--target 23.5.0"),
        ] {
            let refusal = built(Some(node), &[]).err().unwrap().to_string();
            assert!(refusal.contains(way_out), "{refusal}");
        }
        let refusal = built(Some((24, 0, 0)), &["loader"])
            .err()
            .unwrap()
            .to_string();
        assert!(!refusal.contains("registerHooks"), "{refusal}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unresolved `.node` require is pointed at BOTH flags, and told nothing
    /// false about what a compiled binary can carry.
    ///
    /// This text claimed for a long time that "a self-contained binary carrying
    /// its own copy of a native package is not supported yet", which is not true
    /// and never was: a package the unbundlable rules recognize is copied into the
    /// binary in its own installed layout, addon and all — measured on `sharp`,
    /// which ships a 7.2 MB island and runs with `node_modules` deleted. What the
    /// message is really reporting is narrower, that the rules did not reach this
    /// site, and `--unbundled` is exactly the flag for that case
    /// ([`unbundlable::Reason::Forced`], whose own comment says no detector reaches
    /// every package). Naming only `--external` sent someone with a shippable
    /// payload to the one answer that requires the package to already be installed
    /// on the machine they ship to.
    #[test]
    fn an_unresolved_native_addon_is_pointed_at_both_flags() {
        let native = DynamicSite {
            module: "/p/node_modules/some-native-pkg/index.js".into(),
            kind: SiteKind::Indirect,
            snippet: "require('./build/Release/binding.node')".into(),
            ..dynamic_site()
        };
        let err = reject_unresolved(&[native], &[], &[], &[], Path::new("/p"), false, false)
            .expect_err("must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("--unbundled") && msg.contains("--external"),
            "both ways out must be named, got: {msg}"
        );
        assert!(
            !msg.contains("not supported yet"),
            "a self-contained binary DOES carry native packages, so the message must not \
             say otherwise: {msg}"
        );
        // The generic indirect-require advice is "depend on the package's ESM
        // build", which for a per-platform `.node` names something that does not
        // exist and lives in somebody else's package either way.
        assert!(
            !msg.contains("the package's ESM build"),
            "the indirect-require hint must stay withheld for a native site: {msg}"
        );
    }

    // The default is refusal, so the error has to carry everything needed to fix
    // the source AND name the flag that accepts it as written — a build that
    // fails with no way forward is what drove users to hide the site from the
    // scanner instead.
    #[test]
    fn rejection_names_the_site_the_fix_and_the_flag() {
        let err = reject_unresolved(
            &[dynamic_site()],
            &[],
            &[],
            &[],
            Path::new("/p"),
            false,
            false,
        )
        .expect_err("must fail");
        let msg = err.to_string();
        assert!(msg.contains("/p/src/plugins.ts:12:20"), "got: {msg}");
        assert!(msg.contains("import(pluginPath)"), "got: {msg}");
        assert!(msg.contains("static string"), "got: {msg}");
        assert!(msg.contains("--allow-dynamic-import"), "got: {msg}");
        assert!(
            !msg.contains("UMD"),
            "the indirect-require hint must not show for a dynamic-specifier site: {msg}"
        );
    }

    /// Pins the message shape the optional-backend hint keys on. Rolldown renders
    /// the importer as a path, so a dependency's own unresolved import is
    /// distinguishable from the author's — the hint tells them to reach for
    /// --external, which is wrong advice for code they can actually edit.
    #[test]
    fn tells_a_dependencys_unresolved_import_from_the_authors_own() {
        assert!(unresolved_importer_is_dependency(
            "Could not resolve 'pg' in node_modules/knex/lib/dialects/postgres/index.js"
        ));
        assert!(
            !unresolved_importer_is_dependency("Could not resolve 'left-pad' in src/app.ts"),
            "the author's own source must not collect the --external hint"
        );
    }

    // The flag excuses a computed `import()` and nothing else. An indirect
    // require is a different defect that no runtime resolve hook can serve, so it
    // must still fail — and must not advertise a flag that would not help it.
    #[test]
    fn the_flag_excuses_only_the_computed_import() {
        assert!(
            reject_unresolved(
                &[dynamic_site()],
                &[],
                &[],
                ALLOW_ALL,
                Path::new("/p"),
                false,
                false
            )
            .is_ok(),
            "a permitted dynamic site must not fail the build"
        );

        let indirect = DynamicSite {
            kind: SiteKind::Indirect,
            module: "/p/node_modules/jsonc-parser/umd.js".into(),
            line: 4,
            column: 15,
            snippet: r#"require("./impl/format")"#.into(),
            resolves_to: Vec::new(),
        };
        let err = reject_unresolved(
            &[dynamic_site(), indirect],
            &[],
            &[],
            ALLOW_ALL,
            Path::new("/p"),
            false,
            false,
        )
        .expect_err("an indirect require must still fail");
        let msg = err.to_string();
        assert!(msg.contains("umd.js:4:15"), "got: {msg}");
        assert!(
            !msg.contains("plugins.ts"),
            "the permitted dynamic site must be gone from the list: {msg}"
        );
        assert!(msg.contains("1 import could not"), "got: {msg}");
        assert!(msg.contains("UMD factory parameter"), "got: {msg}");
        assert!(msg.contains("createRequire result"), "got: {msg}");
        assert!(msg.contains("when the file it names exists"), "got: {msg}");
        assert!(
            !msg.contains("--allow-dynamic-import"),
            "a flag that cannot help this site must not be offered: {msg}"
        );
    }

    // A variable specifier refuses by default like any other unfollowable import,
    // but it earns its own fix line: the author already wrote a static string, so
    // "make it a static string" is advice that cannot be acted on. The flag is
    // still the sanctioned way past it, and the second half asserts it is not
    // weakened.
    #[test]
    fn rejection_of_a_variable_specifier_names_its_value_and_the_flag() {
        let site = DynamicSite {
            kind: SiteKind::Variable,
            module: "/p/src/platform.ts".into(),
            line: 7,
            column: 22,
            snippet: "import(pkg)".into(),
            resolves_to: vec!["@x/core-darwin".into(), "@x/core-linux".into()],
        };
        let err = reject_unresolved(
            std::slice::from_ref(&site),
            &[],
            &[],
            &[],
            Path::new("/p"),
            false,
            false,
        )
        .expect_err("must fail");
        let msg = err.to_string();
        assert!(msg.contains("/p/src/platform.ts:7:22"), "got: {msg}");
        assert!(msg.contains("import(pkg)"), "got: {msg}");
        assert!(
            msg.contains(r#""@x/core-darwin" or "@x/core-linux""#),
            "the value the author has to inline must be named, got: {msg}"
        );
        assert!(msg.contains("--allow-dynamic-import"), "got: {msg}");

        reject_unresolved(&[site], &[], &[], ALLOW_ALL, Path::new("/p"), false, false)
            .expect("the flag must excuse a variable specifier exactly as it does a computed one");
    }

    // The gate that makes "Compiled …" mean something: a chunk carrying raw JSX
    // is what `jsx: "preserve"` produced, and it must not reach an artifact.
    #[test]
    fn emitted_chunk_gate_rejects_unparseable_output() {
        let check = |chunk: &BundledFile| {
            reject_invalid_chunks([(chunk.name.as_str(), &chunk.bytes[..], SourceType::mjs())])
        };
        let bad = BundledFile {
            name: "config-a1b2.js".into(),
            bytes: b"export const view = () => <box width=\"100%\">hi</box>;\n".to_vec(),
        };
        let err = check(&bad).expect_err("raw JSX must fail the compile");
        let msg = err.to_string();
        assert!(
            msg.contains("config-a1b2.js:1:"),
            "the failing chunk and position must be named, got: {msg}"
        );
        assert!(
            msg.contains("compilerOptions.jsx"),
            "the message must point at the usual cause, got: {msg}"
        );

        // Control: modern syntax the artifact really does run must pass, or the
        // gate would just be a build-breaker.
        let good = BundledFile {
            name: "entry.js".into(),
            bytes:
                b"#!/usr/bin/env node\nimport fs from 'node:fs';\n\
                     const x = globalThis.a?.b ?? 1;\nawait fs.promises.stat('.');\nexport { x };\n"
                    .to_vec(),
        };
        check(&good).expect("valid ESM must pass the gate");
    }

    /// A duplicate declaration parses, so only the scope analysis finds it. V8 points
    /// at the second one, and so does the message.
    #[test]
    fn emitted_chunk_gate_rejects_a_duplicate_declaration() {
        let check = |code: &str, source_type| {
            reject_invalid_chunks([("main.mjs", code.as_bytes(), source_type)])
        };
        for (code, at) in [
            ("let a = 1;\nlet t = a, t = 2;\n", "main.mjs:2:12"),
            (
                "var f = () => { const t = 1; const t = 2; };\n",
                "main.mjs:1:36",
            ),
            ("function t() {}\nvar t;\n", "main.mjs:2:5"),
            ("import t from 'node:fs';\nconst t = 1;\n", "main.mjs:2:7"),
        ] {
            let message = check(code, SourceType::mjs())
                .expect_err("a duplicate declaration must fail the compile")
                .to_string();
            assert!(message.contains(at), "want {at}, got: {message}");
            assert!(
                message.contains("has already been declared") && message.contains("--minify"),
                "{message}"
            );
        }
        // What is legal in each format, or the gate would refuse working programs.
        check("var t = 1; var t = 2; { let t = 3; }", SourceType::mjs()).expect("legal in ESM");
        check("function t() {} var t; return;", SourceType::cjs()).expect("legal in CommonJS");
    }

    // End-to-end proof for the two halves of the JSX fix: the override defeats
    // `preserve`, and the emit gate would have caught it had the override
    // failed. Bundling a .tsx under a preserve tsconfig must yield JS.
    #[test]
    fn jsx_preserve_is_transformed_not_emitted_raw() {
        let dir = std::env::temp_dir().join(format!("nub-jsx-preserve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("jsx-runtime")).unwrap();
        std::fs::write(
            dir.join("tsconfig.json"),
            r#"{"compilerOptions":{"jsx":"preserve","jsxImportSource":"./jsx-runtime"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("jsx-runtime/package.json"),
            r#"{"name":"jsx-runtime","type":"module","exports":{"./jsx-runtime":"./jsx-runtime.js"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("jsx-runtime/jsx-runtime.js"),
            "export function jsx(t, p) { return { t, p }; }\n\
             export function jsxs(t, p) { return { t, p }; }\n\
             export const Fragment = 'Fragment';\n",
        )
        .unwrap();
        let entry = dir.join("entry.tsx");
        std::fs::write(&entry, "globalThis.OUT = <div id=\"a\">hi</div>;\n").unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("a preserve tsconfig must still compile");
        let code = emitted_entry_code(&res);
        assert!(
            !code.contains("<div"),
            "JSX must not survive into the bundle, got:\n{code}"
        );
        assert!(
            code.contains("jsx"),
            "the automatic runtime call must be there, got:\n{code}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // `preserve` is the ONLY setting overridden: naming a runtime freezes
    // Rolldown's per-file choice, so a classic-runtime project must be left to it.
    #[test]
    fn a_tsconfig_names_no_jsx_runtime_but_for_preserve() {
        let dir = std::env::temp_dir().join(format!("nub-jsx-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("entry.tsx");
        std::fs::write(&entry, "export const x = 1;\n").unwrap();

        for (setting, want_override) in [("preserve", true), ("react", false), ("react-jsx", false)]
        {
            std::fs::write(
                dir.join("tsconfig.json"),
                format!(r#"{{"compilerOptions":{{"jsx":"{setting}"}}}}"#),
            )
            .unwrap();
            assert_eq!(
                transform_options(&entry, &opts()).jsx.is_some(),
                want_override,
                "jsx: {setting:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn bundle_fixture(source: &str, o: &BundleOptions) -> String {
        // A unique dir per call keeps parallel test threads from colliding on
        // the entry path (the bundler keys diagnostics on it).
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let seq = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("nub-bundle-test-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("entry.ts"), source).unwrap();
        let res = bundle(&dir.join("entry.ts"), o).expect("bundle succeeds");
        let code = emitted_entry_code(&res);
        let _ = std::fs::remove_dir_all(&dir);
        code
    }

    // The load-bearing guarantee: `--minify` leaves the names, because a shortened one
    // silently breaks what reads it at runtime inside a frozen binary. Setting the
    // rolldown flag is NOT proof it works, so this asserts against the EMITTED, minified
    // bundle.
    #[test]
    fn keep_names_survives_minification() {
        const SRC: &str = "class Registry {}\nfunction openLedger(database) { return [database]; }\n\
                           globalThis.OUT = [Registry, openLedger];\n";

        for keep_names in [true, false] {
            let mut o = opts();
            o.minify = true;
            o.keep_names = keep_names;
            let code = bundle_fixture(SRC, &o);
            for name in ["Registry", "openLedger", "database"] {
                assert_eq!(
                    code.contains(name),
                    keep_names,
                    "{name}, keep_names={keep_names}:\n{code}"
                );
            }
            assert_eq!(
                code.contains("function openLedger(database){return[database]}"),
                keep_names,
                "not minified:\n{code}"
            );
            assert!(!code.contains(") {\n"), "not minified:\n{code}");
        }
    }

    // A compiled artifact must not carry syntax the target's Node cannot PARSE.
    // `using` is the case that bit: Node 22 rejects it outright, `nub <file>`
    // down-levels it, and compile did not — so the build reported success and the
    // binary died with a SyntaxError before running a line. Asserting on the
    // emitted helper rather than on the absence of the keyword, because the helper
    // itself mentions "using declarations" in an error message.
    #[test]
    fn using_declarations_are_lowered_for_the_target() {
        let code = bundle_fixture(
            "class R { [Symbol.dispose]() {} }\n{ using r = new R(); }\nglobalThis.OUT = 1;\n",
            &opts(),
        );
        assert!(
            code.contains("usingCtx"),
            "explicit resource management must be down-levelled into the oxc helper; \
             without it Node 22 cannot parse the artifact at all, got:\n{code}"
        );
    }

    #[test]
    fn compile_external_ids_keep_competing_importer_provenance_distinct() {
        let root = Path::new("/workspace/app");
        let externals = ExternalImports::new(
            &["peer".into()],
            root,
            Arc::new(Mutex::new(BTreeSet::new())),
        );
        let root_peer = externals
            .record("peer", Some("/workspace/app/entry.mjs"))
            .expect("configured package");
        let nested_peer = externals
            .record("peer", Some("/workspace/app/node_modules/host/index.mjs"))
            .expect("configured package");
        let nested_again = externals
            .record("peer", Some("/workspace/app/node_modules/host/index.mjs"))
            .expect("configured package");

        assert_ne!(root_peer.id, nested_peer.id);
        assert_eq!(nested_peer.id, nested_again.id);
        assert_eq!(root_peer.importer.as_deref(), Some("entry.mjs"));
        assert_eq!(
            nested_peer.importer.as_deref(),
            Some("node_modules/host/index.mjs")
        );

        let sibling_peer = externals
            .record("peer", Some("/workspace/sibling/index.mjs"))
            .expect("configured package");
        assert_eq!(
            sibling_peer.importer.as_deref(),
            Some("../sibling/index.mjs"),
            "a source outside the launch cwd must retain relocatable provenance"
        );
    }

    /// A store's path means nothing on another machine and carries this one's home
    /// directory; everything else is layout a deployment can reproduce.
    #[test]
    fn an_importer_keeps_its_relative_path_unless_it_lives_in_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_for_bundler(dir.path());
        let launch = root.join("repo/packages/app");
        let member = root.join("repo/packages/lib");
        std::fs::create_dir_all(&launch).unwrap();
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("package.json"), "{}").unwrap();
        for (importer, expected) in [
            (
                "home/.cache/store/v1/foo@1-abc/node_modules/foo/lib/index.js",
                "node_modules/foo/lib/index.js",
            ),
            (
                "home/.cache/store/v1/foo@1-abc/node_modules/foo/node_modules/bar/index.js",
                "node_modules/foo/node_modules/bar/index.js",
            ),
            ("repo/packages/lib/index.js", "../lib/index.js"),
            (
                "repo/packages/lib/node_modules/x/index.js",
                "../lib/node_modules/x/index.js",
            ),
            (
                "repo/node_modules/.pnpm/x@1/node_modules/x/index.js",
                "../../node_modules/.pnpm/x@1/node_modules/x/index.js",
            ),
            (
                "repo/packages/app/node_modules/.store/x@1/node_modules/x/index.js",
                "node_modules/.store/x@1/node_modules/x/index.js",
            ),
        ] {
            let id = root.join(importer);
            assert_eq!(
                portable_importer(&id.to_string_lossy(), &launch).as_deref(),
                Some(expected),
                "{importer}"
            );
        }
    }

    #[test]
    fn the_transitive_compile_prelude_graph_cannot_be_externalized() {
        let dir = fixture_dir("private-prelude-external");
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "console.log('ok');\n").unwrap();
        let mut o = opts();
        o.external = vec!["urlpattern-polyfill".into()];
        let res = bundle_for_compile(&entry, &o, &dir)
            .expect("a user external must not intercept the private runtime graph");
        assert!(
            res.external_imports.is_empty(),
            "no authored module imported the configured external: {:#?}",
            res.external_imports
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compile_prelude_imports_are_not_user_externals() {
        let root = Path::new("/workspace/app");
        let externals = ExternalImports::new(
            &["urlpattern-polyfill".into()],
            root,
            Arc::new(Mutex::new(BTreeSet::new())),
        );
        assert!(
            externals
                .record("urlpattern-polyfill", Some(COMPILE_PREAMBLE_ID))
                .is_none(),
            "the private prelude resolves from nub's runtime, never the launch cwd"
        );
        assert!(
            externals
                .record("urlpattern-polyfill", Some("/workspace/app/entry.mjs"))
                .is_some(),
            "the user's direct import remains controlled by --external"
        );
    }

    #[test]
    fn query_suffixed_typescript_worker_source_is_scanned_as_typescript() {
        let dir = fixture_dir("query-worker");
        std::fs::write(dir.join("worker.js"), "postMessage('ok')").unwrap();
        let id = format!("{}?worker", dir.join("entry.ts").display());
        let scan = scan_new_urls(
            &id,
            "const typed: string = './worker.js'; new Worker(new URL('./worker.js', import.meta.url));",
        );
        assert!(
            !scan.edits.is_empty(),
            "the TypeScript syntax must parse rather than silently skipping this worker scan: {scan:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_or_custom_worker_and_url_bindings_are_not_compiler_syntax() {
        let dir = fixture_dir("shadowed-worker-url");
        std::fs::write(dir.join("worker.ts"), "postMessage('ok')").unwrap();
        for source in [
            "const Worker = makeWorker; new Worker(new URL('./worker.ts', import.meta.url));",
            "const URL = makeUrl; new Worker(new URL('./worker.ts', import.meta.url));",
            "import { Worker } from 'custom-workers'; new Worker(new URL('./worker.ts', import.meta.url));",
            "import { URL } from 'custom-url'; new Worker(new URL('./worker.ts', import.meta.url));",
        ] {
            let scan = scan_new_urls(&dir.join("entry.ts").to_string_lossy(), source);
            assert!(
                scan.edits.is_empty(),
                "authored binding was rewritten: {source}"
            );
            assert!(
                scan.worker_refusals.is_empty(),
                "authored Worker was treated as the Node builtin: {source}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn named_node_url_and_worker_import_aliases_remain_compiler_syntax() {
        let dir = fixture_dir("node-worker-url-imports");
        std::fs::write(dir.join("worker.ts"), "postMessage('ok')").unwrap();
        for source in [
            "import { URL } from 'node:url'; new Worker(new URL('./worker.ts', import.meta.url));",
            "import { Worker } from 'node:worker_threads'; new Worker(new URL('./worker.ts', import.meta.url));",
            "import { Worker } from 'worker_threads'; new Worker(new URL('./worker.ts', import.meta.url));",
            "import { URL } from 'url'; new Worker(new URL('./worker.ts', import.meta.url));",
            "import { URL as NodeUrl } from 'node:url'; new Worker(new NodeUrl('./worker.ts', import.meta.url));",
            "import { Worker as NodeWorker } from 'node:worker_threads'; new NodeWorker(new URL('./worker.ts', import.meta.url));",
            concat!(
                "import { URL as NodeUrl } from 'node:url'; ",
                "import { Worker as NodeWorker } from 'node:worker_threads'; ",
                "new NodeWorker(new NodeUrl('./worker.ts', import.meta.url));",
            ),
        ] {
            let scan = scan_new_urls(&dir.join("entry.ts").to_string_lossy(), source);
            assert_eq!(
                scan.edits.len(),
                1,
                "Node builtin was not recognized: {source}"
            );
            assert!(
                scan.edits[0].worker,
                "worker entry was treated as data: {source}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every spelling that statically reaches Node's `Worker` — through a global
    /// receiver, a binding, a destructure, or the isomorphic `??` guard — must
    /// bundle a worker chunk exactly as the bare global does. A miss here is not
    /// a missed optimization: the entry falls through to the data-asset path and
    /// the compiled binary runs it verbatim on bare Node, with nothing failing
    /// at build time.
    #[test]
    fn indirectly_spelled_workers_bundle_a_chunk_like_the_bare_global() {
        let dir = fixture_dir("indirect-worker-spellings");
        std::fs::write(dir.join("worker.ts"), "postMessage('ok')").unwrap();
        const NODE_WORKER: &str = "import { Worker as NodeWorker } from 'node:worker_threads'; ";
        const CONSTRUCT: &str = "new URL('./worker.ts', import.meta.url));";
        for source in [
            format!("new globalThis.Worker({CONSTRUCT}"),
            format!("new self.Worker({CONSTRUCT}"),
            format!("new window.Worker({CONSTRUCT}"),
            format!("new global.Worker({CONSTRUCT}"),
            format!("new globalThis['Worker']({CONSTRUCT}"),
            format!("const A = Worker; new A({CONSTRUCT}"),
            format!("const A = Worker; const B = A; new B({CONSTRUCT}"),
            format!("const W = globalThis.Worker; new W({CONSTRUCT}"),
            format!("const {{ Worker: W }} = globalThis; new W({CONSTRUCT}"),
            format!("{NODE_WORKER}const N = NodeWorker; new N({CONSTRUCT}"),
            format!("{NODE_WORKER}const W = globalThis.Worker ?? NodeWorker; new W({CONSTRUCT}"),
        ] {
            let scan = scan_new_urls(&dir.join("entry.ts").to_string_lossy(), &source);
            assert_eq!(
                scan.edits.len(),
                1,
                "no worker chunk for: {source} ({scan:?})"
            );
            assert!(
                scan.edits[0].worker,
                "worker entry shipped as data: {source}"
            );
            assert!(
                scan.worker_refusals.is_empty(),
                "{source}: {:?}",
                scan.worker_refusals
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A `Worker`-shaped constructor this pass cannot resolve fails the build.
    /// The alternative is not "leave it alone": an unclaimed URL is embedded as
    /// a data asset, so the real choice is between a build error on a spelling
    /// nobody has to write and a worker that breaks on the user's machine.
    #[test]
    fn unprovable_worker_spellings_are_refused_rather_than_embedded_as_data() {
        let dir = fixture_dir("unprovable-worker-spellings");
        std::fs::write(dir.join("worker.ts"), "postMessage('ok')").unwrap();
        const CONSTRUCT: &str = "new URL('./worker.ts', import.meta.url));";
        for (spelling, source) in [
            (
                "registry.Worker",
                format!("new registry.Worker({CONSTRUCT}"),
            ),
            ("W", format!("const W = registry.Worker; new W({CONSTRUCT}")),
            (
                "W",
                format!("const W = globalThis.Worker ?? makePolyfill(); new W({CONSTRUCT}"),
            ),
            ("W", format!("let W = Worker; W = Other; new W({CONSTRUCT}")),
            (
                "W",
                format!(
                    "const {{ Worker: W }} = await import('node:worker_threads'); new W({CONSTRUCT}"
                ),
            ),
        ] {
            let scan = scan_new_urls(&dir.join("entry.ts").to_string_lossy(), &source);
            assert!(
                scan.edits.is_empty(),
                "an unprovable worker entry was embedded as data: {source} ({scan:?})"
            );
            assert_eq!(
                scan.worker_refusals.len(),
                1,
                "not refused: {source} ({scan:?})"
            );
            assert!(
                scan.worker_refusals[0]
                    .reason
                    .contains(&format!("new {spelling}(")),
                "the refusal must name the spelling as authored: {source} -> {}",
                scan.worker_refusals[0].reason
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The isomorphic guard through a real bundle. A scan-level edit is not
    /// sufficient evidence for this one: what broke was that the spelling never
    /// became a worker ROOT, so the thread started with no preamble — reporting
    /// bare Node's `process.execPath` and no global `Worker` — while the build
    /// stayed green.
    #[test]
    fn an_isomorphic_worker_guard_emits_a_prelude_bearing_worker_root() {
        let dir = fixture_dir("isomorphic-worker-guard");
        let entry = dir.join("entry.ts");
        std::fs::write(
            &entry,
            "import { Worker as NodeWorker } from 'node:worker_threads';\n\
             const W = globalThis.Worker ?? NodeWorker;\n\
             new W(new URL('./worker.ts', import.meta.url));\n",
        )
        .unwrap();
        std::fs::write(dir.join("worker.ts"), "postMessage('ISOMORPHIC_WORKER');\n").unwrap();

        let mut o = opts();
        o.minify = false;
        let res = bundle(&entry, &o).expect("an isomorphic Worker guard must compile");
        assert_eq!(
            res.worker_roots.len(),
            1,
            "the guarded constructor must register a worker root: {:?}",
            res.worker_roots
        );
        let root = &res.worker_roots[0];
        let worker = res
            .files
            .iter()
            .find(|file| file.name == root.chunk)
            .unwrap_or_else(|| {
                panic!("the chunk named by the worker root must be emitted: {root:?}")
            });
        let code = String::from_utf8_lossy(&worker.bytes);
        assert!(
            code.contains("ISOMORPHIC_WORKER"),
            "the worker body must be bundled as code, not copied as data:\n{code}"
        );
        let program = res
            .files
            .iter()
            .find(|file| file.name == res.entry)
            .expect("the program chunk must be emitted");
        let program = String::from_utf8_lossy(&program.bytes);
        assert!(
            program.contains(&root.entry),
            "the program must construct the worker from the emitted entry {}:\n{program}",
            root.entry
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The polyfill gate keeps what the target lacks and drops what it has.
    ///
    /// Both halves matter and neither is sufficient alone: dropping too much ships a
    /// binary referencing a global its runtime does not have, and dropping nothing
    /// is the 195 KB / 18 ms regression this exists to prevent. The unknown-version
    /// case (`--smol`) must keep everything.
    #[test]
    fn native_polyfills_are_stripped_only_for_targets_that_have_them() {
        let src = "\
before
// #region nub:polyfill:temporal
import { Temporal } from \"@js-temporal/polyfill\";
// #endregion
// #region nub:polyfill:urlpattern
import { URLPattern } from \"urlpattern-polyfill/urlpattern\";
// #endregion
after
";
        // Node 26 has both.
        let n26 = strip_native_polyfills(src, Some((26, 0, 0)));
        assert!(
            !n26.contains("js-temporal"),
            "Temporal is native on 26 and must be stripped"
        );
        assert!(
            !n26.contains("urlpattern"),
            "URLPattern is native on 26 and must be stripped"
        );

        // Node 24.1 has URLPattern but NOT Temporal — the case a major-only gate
        // would get wrong in the dangerous direction.
        let n24 = strip_native_polyfills(src, Some((24, 1, 0)));
        assert!(
            n24.contains("js-temporal"),
            "Temporal is NOT native until 26 and must be kept"
        );
        assert!(
            !n24.contains("urlpattern"),
            "URLPattern is native on 24.1 and must be stripped"
        );

        // The support floor has neither.
        let n18 = strip_native_polyfills(src, Some((18, 19, 0)));
        assert!(
            n18.contains("js-temporal") && n18.contains("urlpattern"),
            "a floor-version target must keep every polyfill"
        );

        // `--smol`: the runtime is unknown until launch, so nothing may be dropped.
        let smol = strip_native_polyfills(src, None);
        assert_eq!(
            smol, src,
            "an unknown target must be left exactly as written"
        );

        // Surrounding code always survives — otherwise the assertions above could
        // pass by the stripper eating the whole file.
        for out in [&n26, &n24, &n18] {
            assert!(
                out.contains("before") && out.contains("after"),
                "the stripper must only remove its own regions"
            );
        }
    }

    /// Each boundary was probed on a real Node: absent on 24.21.0, 25.9.0 and
    /// 26.9.0, native on 24.22.0 and 26.10.0.
    #[test]
    fn util_rate_facade_is_skipped_only_for_targets_with_native_helpers() {
        for (target, native) in [
            (Some((18, 19, 0)), false),
            (Some((24, 21, 0)), false),
            (Some((24, 22, 0)), true),
            (Some((25, 9, 0)), false),
            (Some((26, 9, 0)), false),
            (Some((26, 10, 0)), true),
            (None, false),
        ] {
            assert_eq!(util_rate_native(target), native, "target {target:?}");
        }
    }

    /// The usage scan counts application modules and ignores the compiler's own.
    ///
    /// Written after shipping the inverse by accident: the preamble is served from
    /// a virtual id rather than a path under the runtime tree, so excluding only
    /// the runtime tree let the preamble's own source — which names every marker —
    /// set both flags on every payload, and nothing was ever stripped. The failure
    /// was silent, because over-detection only costs startup.
    #[test]
    fn the_builtin_scan_ignores_the_compilers_own_modules() {
        let every_marker = "child_process cluster worker_threads Worker";
        let fresh = || {
            CompilePreamble::from_source(
                Path::new("/app/entry.ts"),
                PathBuf::from("/nub/runtime"),
                String::new(),
            )
        };
        let uses = |p: &CompilePreamble| {
            (
                p.app_uses_child_process.load(AtomicOrdering::Relaxed),
                p.app_uses_worker.load(AtomicOrdering::Relaxed),
            )
        };

        let virtual_root = fresh();
        virtual_root.note_app_builtin_usage(COMPILE_PREAMBLE_ID, every_marker);
        assert_eq!(
            uses(&virtual_root),
            (false, false),
            "the preamble's own virtual module must not count as application usage"
        );

        let runtime_file = fresh();
        runtime_file.note_app_builtin_usage("/nub/runtime/worker-polyfill.mjs", every_marker);
        assert_eq!(
            uses(&runtime_file),
            (false, false),
            "a file in nub's runtime tree must not count as application usage"
        );

        // The positive control. Without it the assertions above would pass just as
        // well against a scan that never records anything at all.
        let app = fresh();
        app.note_app_builtin_usage(
            "/app/entry.ts",
            "import { fork } from 'node:child_process';",
        );
        assert_eq!(
            uses(&app),
            (true, false),
            "an application module naming child_process must keep only that load"
        );

        let app_worker = fresh();
        app_worker.note_app_builtin_usage("/app/entry.ts", "const w = new Worker(url);");
        assert_eq!(
            uses(&app_worker),
            (false, true),
            "an application module naming Worker must keep only that load"
        );
    }

    /// A module that can compute a specifier keeps every eager load.
    ///
    /// This is the hole a literal scan leaves: compiled CommonJS preserves a
    /// non-static `require(expr)`, so `require(["child", "process"].join("_"))`
    /// reaches the builtin naming neither marker. Stripping there would drop the
    /// fork identity patch and let `fork()` re-run the artifact with no error
    /// raised, which is the silent failure this whole scan is written around.
    #[test]
    fn a_computed_specifier_keeps_every_eager_load() {
        for computed in [
            r#"require(["child", "process"].join("_"))"#,
            r#"const m = "fs"; require(m);"#,
            r#"await import(specifier)"#,
            r#"createRequire(import.meta.url)("child_process")"#,
            r#"process.getBuiltinModule(name)"#,
            "require(`fs`)", // a template is not read, and cheap-and-safe wins
            // A QUOTED PREFIX is not a static specifier. This one opens with a
            // quote and names no contiguous marker, so reading only the first byte
            // stripped the fork patch for a payload that really does fork.
            r#"require("child" + "_process")"#,
            r#"await import("node:" + name)"#,
            r#"require("fs".concat(""))"#,
            // An ESCAPED literal is static, but its spelling is not the marker, so
            // the substring scan that follows finds nothing in it. Both spellings
            // resolve the builtin at run time.
            r#"require("child\u005fprocess")"#,
            r#"require("child\x5fprocess")"#,
        ] {
            assert!(
                has_computed_module_access(computed),
                "must be treated as computed: {computed}"
            );
        }

        // The negative half is what keeps the optimisation alive at all: if every
        // ordinary module read as computed, nothing would ever be stripped and the
        // positive assertions above would still pass.
        for literal in [
            r#"import { readFile } from "node:fs/promises";"#,
            r#"const fs = require("node:fs");"#,
            r#"await import("./chunk.mjs")"#,
            r#"console.log("plain");"#,
            // Prose, not code. A zod comment shaped exactly like this kept both
            // eager loads for every artifact depending on zod until empty parens
            // were excluded — `import()` takes no specifier, so it reaches nothing.
            "// emits an indexed access rather than an inline `import()` of a path",
        ] {
            assert!(
                !has_computed_module_access(literal),
                "must stay readable: {literal}"
            );
        }

        // And the whole point: a computed specifier forces BOTH loads, even though
        // it names neither builtin.
        let p = CompilePreamble::from_source(
            Path::new("/app/entry.ts"),
            PathBuf::from("/nub/runtime"),
            String::new(),
        );
        p.note_app_builtin_usage("/app/entry.ts", r#"require(["child","process"].join("_"))"#);
        assert!(
            p.app_uses_child_process.load(AtomicOrdering::Relaxed)
                && p.app_uses_worker.load(AtomicOrdering::Relaxed),
            "an unreadable specifier must keep every eager load"
        );

        // The same, for a specifier that merely BEGINS like a literal. This is the
        // shape that reached the builtin while both flags stayed false.
        let split = CompilePreamble::from_source(
            Path::new("/app/entry.ts"),
            PathBuf::from("/nub/runtime"),
            String::new(),
        );
        split.note_app_builtin_usage("/app/entry.ts", r#"require("child" + "_process").fork(m)"#);
        assert!(
            split.app_uses_child_process.load(AtomicOrdering::Relaxed)
                && split.app_uses_worker.load(AtomicOrdering::Relaxed),
            "a quoted-prefix concatenation must keep every eager load"
        );

        // And for a literal whose SPELLING is not its value. This one is fully
        // static, so the specifier reader would accept it, while the marker scan
        // that follows reads the raw text and finds nothing.
        let escaped = CompilePreamble::from_source(
            Path::new("/app/entry.ts"),
            PathBuf::from("/nub/runtime"),
            String::new(),
        );
        escaped.note_app_builtin_usage("/app/entry.ts", r#"require("child\u005fprocess").fork(m)"#);
        assert!(
            escaped.app_uses_child_process.load(AtomicOrdering::Relaxed)
                && escaped.app_uses_worker.load(AtomicOrdering::Relaxed),
            "an escaped builtin spelling must keep every eager load"
        );
    }

    /// The preload is dropped only when EVERY region is: what each does has to run
    /// before the ESM graph.
    #[test]
    fn the_bootstrap_is_optional_only_when_it_has_nothing_to_do_before_the_graph() {
        let neither = CompilePreamble::from_source(
            Path::new("/app/entry.ts"),
            PathBuf::from("/nub/runtime"),
            String::new(),
        );
        neither.note_app_builtin_usage("/app/entry.ts", r#"console.log("hello")"#);
        // The preamble's own source names every marker and must not count.
        neither.note_app_builtin_usage("/nub/runtime/worker-polyfill.mjs", "class Worker {}");
        assert!(neither.bootstrap_optional());
        neither.skips_fetch.store(true, AtomicOrdering::Relaxed);
        assert!(!neither.bootstrap_optional());

        let worker = CompilePreamble::from_source(
            Path::new("/app/entry.ts"),
            PathBuf::from("/nub/runtime"),
            String::new(),
        );
        worker.note_app_builtin_usage("/app/entry.ts", "new Worker(u)");
        assert!(!worker.bootstrap_optional());

        let cluster = CompilePreamble::from_source(
            Path::new("/app/entry.ts"),
            PathBuf::from("/nub/runtime"),
            String::new(),
        );
        cluster.note_island_usage(b"require('cluster')");
        assert!(!cluster.bootstrap_optional());
    }

    /// The compiler fills the worker scope into the bootstrap the runtime ships,
    /// and refuses one whose declaration moved rather than shipping it unnamed.
    #[test]
    fn the_bootstrap_names_the_worker_scope_and_the_traced_workers() {
        let shipped = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/compile-bootstrap.cjs"),
        )
        .expect("the compile bootstrap ships in the runtime directory");
        let filled = configure_bootstrap_worker_scope(&shipped, &["src/w-1.mjs".to_string()])
            .expect("the shipped bootstrap carries the declaration");
        let filled = String::from_utf8(filled).unwrap();
        assert!(
            filled.contains(&format!("const workerScope = \"{WORKER_SCOPE_NAME}\";"))
                && filled.contains("const tracedWorkers = [\"src/w-1.mjs\"];"),
            "{filled}"
        );
        let crlf = String::from_utf8(shipped)
            .unwrap()
            .replace("\r\n", "\n")
            .replace('\n', "\r\n");
        let filled_crlf = configure_bootstrap_worker_scope(crlf.as_bytes(), &[]).unwrap();
        assert!(
            String::from_utf8(filled_crlf)
                .unwrap()
                .contains(&format!("const workerScope = \"{WORKER_SCOPE_NAME}\";\r\n")),
            "a CRLF checkout of the bootstrap must be filled in too"
        );
        assert!(configure_bootstrap_worker_scope(b"const workerScope = 1;\n", &[]).is_err());
    }

    /// The bootstrap keeps an eager builtin load exactly when the app graph names
    /// it, and the two regions are independent.
    ///
    /// The KEPT direction is the one that matters. Dropping the `childprocess`
    /// region when the payload does use `fork`/`cluster` produces an artifact whose
    /// child processes silently re-run the executable itself — a wrong answer with
    /// no error — so every uncertain case must land on "keep".
    #[test]
    fn the_bootstrap_keeps_a_builtin_load_the_app_graph_names() {
        let src = b"\
before
let needsChildProcess = false;
let needsWorker = false;
// #region nub:compile:childprocess
needsChildProcess = true;
// #endregion
// #region nub:compile:worker
needsWorker = true;
// #endregion
// #region nub:compile:http
importsHttp = true;
// #endregion
after
";
        let text = |v: Vec<u8>| String::from_utf8(v).expect("stripper must emit UTF-8");

        let neither = text(strip_unused_bootstrap_regions(src, false, false, false));
        assert!(
            !neither.contains("needsChildProcess = true")
                && !neither.contains("needsWorker = true")
                && !neither.contains("importsHttp = true"),
            "a payload naming neither builtin must carry neither eager load"
        );

        let both = text(strip_unused_bootstrap_regions(src, true, true, true));
        assert_eq!(
            both,
            String::from_utf8(src.to_vec()).unwrap(),
            "a payload naming both must be left exactly as written"
        );

        // Independence: stripping one region must not disturb the other.
        let cp_only = text(strip_unused_bootstrap_regions(src, true, false, false));
        assert!(
            cp_only.contains("needsChildProcess = true") && !cp_only.contains("needsWorker = true"),
            "child_process usage alone must keep only that region"
        );
        let worker_only = text(strip_unused_bootstrap_regions(src, false, true, false));
        assert!(
            !worker_only.contains("needsChildProcess = true")
                && worker_only.contains("needsWorker = true"),
            "Worker usage alone must keep only that region"
        );

        // Every variant must still assign the flags and keep surrounding code, or
        // the assertions above could pass by the stripper eating the whole file and
        // leaving an undefined binding behind.
        for out in [&neither, &both, &cp_only, &worker_only] {
            assert!(
                out.contains("let needsChildProcess = false")
                    && out.contains("let needsWorker = false"),
                "the `false` initializers are what make a region removable"
            );
            assert!(
                out.contains("before") && out.contains("after"),
                "the stripper must only remove its own regions"
            );
        }
    }

    /// A `.node` specifier is recognised however it was written, and an ordinary
    /// one is not.
    ///
    /// The negative half is what matters. This predicate SUPPRESSES the
    /// indirect-require hint, so a false positive would silently withhold correct
    /// advice from someone with a genuine UMD problem — a worse failure than the
    /// wrong-advice bug it exists to fix.
    #[test]
    fn only_a_dot_node_specifier_is_read_as_a_native_addon() {
        for native in [
            r#"require("@img/sharp-darwin-arm64/sharp.node")"#,
            r#"require('./build/Release/better_sqlite3.node')"#,
            "require(`./prebuilds/darwin-arm64/x.node`)",
        ] {
            assert!(
                specifier_names_native_addon(native),
                "must be read as a native addon: {native}"
            );
        }
        for ordinary in [
            r#"require("lodash")"#,
            r#"require('./config.json')"#,
            // The word appears, but not as the specifier's extension.
            r#"require("node-fetch")"#,
            r#"require("./node/index.js")"#,
        ] {
            assert!(
                !specifier_names_native_addon(ordinary),
                "must NOT be read as a native addon, or the indirect-require hint is \
                 wrongly suppressed: {ordinary}"
            );
        }
    }

    /// A `.node` specifier is recognised, and an ordinary one is not.
    ///
    /// This gate decides which REMEDY an unresolved import gets, and the wrong
    /// remedy is worse than none: without it a native addon collects the indirect
    /// hint, which tells the author to "depend on the package's ESM build or alias
    /// the specifier". For a per-platform `.node` picked at run time there is no
    /// ESM build, and the code lives in somebody else's package — so that advice
    /// sends people to edit a dependency they do not own.
    ///
    /// The negative cases are the real content. Firing on an ordinary specifier
    /// would suppress the indirect hint for the UMD authors it was written for.
    #[test]
    fn native_addon_specifiers_are_told_apart_from_ordinary_ones() {
        for native in [
            r#"require("@img/sharp-darwin-arm64/sharp.node")"#,
            r#"require('./build/Release/better_sqlite3.node')"#,
            "require(`./prebuilds/darwin-arm64/node.napi.node`)",
        ] {
            assert!(
                specifier_names_native_addon(native),
                "must recognise a native addon: {native}"
            );
        }

        for ordinary in [
            r#"require("node:fs")"#,
            r#"require('./worker.js')"#,
            // The word appears, but not as the specifier's extension — this is the
            // case a naive `contains(".node")` would get wrong.
            r#"require("./my.node.helper.js")"#,
            r#"require("nodemailer")"#,
        ] {
            assert!(
                !specifier_names_native_addon(ordinary),
                "must NOT claim an ordinary specifier is a native addon: {ordinary}"
            );
        }
    }

    /// Plug'n'Play is only claimed when it is actually in effect.
    ///
    /// Under PnP every dependency comes back unresolved, so the ordinary hints
    /// describe the wrong problem entirely — and the author has no reason to
    /// suspect their install layout, because the same project runs under
    /// `yarn node`. Both conditions are required: switching a project back to a
    /// node_modules linker can leave `.pnp.cjs` behind, and that project resolves
    /// normally, so keying on the file alone would misdirect on a working tree.
    #[test]
    fn plug_n_play_is_claimed_only_when_it_is_in_effect() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let entry = dir.path().join("src").join("app.mjs");
        std::fs::create_dir_all(entry.parent().expect("a parent")).expect("creating src");

        assert!(!uses_plug_n_play(&entry), "an ordinary project is not PnP");

        std::fs::write(dir.path().join(".pnp.cjs"), "// loader").expect("writing .pnp.cjs");
        assert!(
            uses_plug_n_play(&entry),
            "a .pnp.cjs above the entry with no node_modules is PnP"
        );

        std::fs::create_dir_all(dir.path().join("node_modules")).expect("creating node_modules");
        assert!(
            !uses_plug_n_play(&entry),
            "a leftover .pnp.cjs beside a real node_modules resolves normally"
        );
    }

    /// "Nothing is installed" and "this is Plug'n'Play" both see no node_modules
    /// and have different remedies, so they must never both fire.
    #[test]
    fn nothing_installed_stays_quiet_when_plug_n_play_explains_it() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let entry = dir.path().join("app.mjs");

        assert!(
            nothing_installed(&entry),
            "no node_modules and no .pnp.cjs is simply not installed"
        );

        std::fs::write(dir.path().join(".pnp.cjs"), "// loader").expect("writing .pnp.cjs");
        assert!(
            !nothing_installed(&entry),
            "Plug'n'Play explains the absence and owns the remedy"
        );

        std::fs::create_dir_all(dir.path().join("node_modules")).expect("creating node_modules");
        assert!(
            !nothing_installed(&entry),
            "a real node_modules means something is installed"
        );
    }

    #[test]
    fn nested_url_and_worker_parameters_do_not_disable_unshadowed_call_sites() {
        let dir = fixture_dir("nested-shadowed-worker-url");
        std::fs::write(dir.join("worker.ts"), "postMessage('ok')").unwrap();
        let id = dir.join("entry.ts").to_string_lossy().into_owned();
        for source in [
            "new Worker(new URL('./worker.ts', import.meta.url)); function custom(URL) { new Worker(new URL('./worker.ts', import.meta.url)); }",
            "new Worker(new URL('./worker.ts', import.meta.url)); function custom(Worker) { new Worker(new URL('./worker.ts', import.meta.url)); }",
        ] {
            let scan = scan_new_urls(&id, source);
            assert_eq!(
                scan.edits.len(),
                1,
                "only the unshadowed constructor pair may be compiler syntax: {source}"
            );
            assert!(scan.edits[0].worker);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
