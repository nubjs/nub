//! pnpmfile.js hook support.
//!
//! Shells out to `node` to run hooks from a project's `.pnpmfile.mjs`
//! or `.pnpmfile.cjs`,
//! matching pnpm's hook interface closely enough that existing
//! pnpmfiles that use `hooks.afterAllResolved` work unchanged. We
//! pipe a JSON representation of the resolved lockfile to a small
//! node shim, invoke the hook, and apply the narrow set of
//! mutations we understand back to the `LockfileGraph`.
//!
//! `afterAllResolved` is shelled out to a one-shot node child per
//! install. `readPackage` runs inside the resolver's hot loop and is
//! served by a single long-lived node child (see [`ReadPackageHost`])
//! that exchanges newline-delimited JSON messages — one request per
//! version-picked package. Keeping the child resident avoids
//! spawning a fresh `node` per hook (which, on macOS especially,
//! costs tens of milliseconds each and would dominate the resolver
//! budget) and lets the resolver `await` each call in sequence, so
//! its own loop still looks synchronous from its point of view.
//!
//! TODO: once the ecosystem settles, consider replacing the node
//! shellout with an embedded JS runtime or Wasm sandbox so we can
//! drop the hard dependency on `node` at resolve time and cut the
//! per-process overhead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::diagnostic::IntoDiagnostic;
use aube_lockfile::LockfileGraph;
use aube_registry::{HookedManifest, VersionMetadata};
use aube_resolver::ReadPackageHook;
use miette::{Result, WrapErr, miette};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};

pub const PNPMFILE_MJS_NAME: &str = ".pnpmfile.mjs";
pub const PNPMFILE_CJS_NAME: &str = ".pnpmfile.cjs";

/// Whether [`PnpmfileFlags::resolve`] reads the `pnpmfile` / `globalPnpmfile`
/// settings and probes the cwd-default `.pnpmfile.mjs` / `.pnpmfile.cjs`.
/// Sourced from the engine context; defaults to `true` (upstream
/// behavior). An embedder whose active package manager isn't pnpm — and
/// for whom a pnpmfile is another tool's resolution-shaping config, not
/// theirs to honor — sets `pnpmfile_default_enabled = false` on the
/// context. A `--pnpmfile` / `--global-pnpmfile` path is untouched: a
/// path named on the command line still loads. See the brand-boundary
/// note in nub's `engine_brand_preflight`.
fn pnpmfile_default_enabled() -> bool {
    aube_util::engine_context().pnpmfile_default_enabled
}

/// The cwd-default pnpmfile path if one exists, ignoring the
/// [`pnpmfile_default_enabled`] gate. Lets an embedder discover that a
/// default `.pnpmfile` is present *before* it suppresses detection, so it
/// can emit a one-line "ignored" warning naming the file. Mirrors the
/// `.mjs`-over-`.cjs` precedence [`detect`] uses.
pub fn default_path(cwd: &Path) -> Option<PathBuf> {
    for name in [PNPMFILE_MJS_NAME, PNPMFILE_CJS_NAME] {
        let p = cwd.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Flipped on by `main` when `--reporter=ndjson` is in effect. Read by
/// the per-hook stderr forwarder to decide whether `ctx.log` records get
/// re-emitted as `pnpm:hook` ndjson on stdout (machine-readable mode) or
/// fall back to a friendly `[pnpmfile] message` on stderr.
static NDJSON_REPORTER: AtomicBool = AtomicBool::new(false);

pub fn set_ndjson_reporter(on: bool) {
    NDJSON_REPORTER.store(on, Ordering::Relaxed);
}

fn ndjson_reporter() -> bool {
    NDJSON_REPORTER.load(Ordering::Relaxed)
}

/// Sentinel our shims prepend to every `ctx.log` line they write to
/// stderr. Internal contract between the shim and this crate; chosen to
/// be unique enough that user-authored `console.error` output (require()
/// stack traces, hook-body diagnostics) never collides.
const HOOK_LOG_SENTINEL: &str = "__AUBE_HOOK_LOG__ ";

/// Sentinel our shims prepend to a chunk the hook wrote to its own
/// stdout — a bare `console.log` in a pnpmfile body. Every shim owns
/// the child's stdout as a machine-readable result channel, so a user
/// write there would corrupt the protocol; [`STDOUT_CAPTURE_JS`]
/// re-routes it through stderr under this tag and the parent replays
/// it verbatim on its own stdout, which is where pnpm puts it.
const HOOK_STDOUT_SENTINEL: &str = "__AUBE_HOOK_STDOUT__ ";

/// The pnpmfiles a command runs, resolved as pnpm's `requireHooks` does:
/// the global one first, then the project's.
///
/// The project's are what `--pnpmfile` names, else the `pnpmfile` setting
/// (one path or several), else the cwd-default `.pnpmfile.mjs` (preferred)
/// or `.pnpmfile.cjs`. A named file replaces the default rather than joining
/// it. The global one is `--global-pnpmfile`, else the `globalPnpmfile`
/// setting. [`Folders`] says where they are looked for, `~/` being the home
/// directory. A named file that is missing is an error, as in pnpm; only the
/// default may be absent.
///
/// None run when `--ignore-pnpmfile` says so, or, with no such flag, the
/// `ignorePnpmfile` setting. The engine context's `pnpmfile_default_enabled`
/// (off for a non-pnpm embedder, for whom a pnpmfile is another tool's
/// resolution-shaping config) gates the default and all three settings. A
/// path named on the command line still loads.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pnpmfiles {
    pub global: Option<PathBuf>,
    /// Each file once, in the order named: the files hooks run from and the
    /// files `pnpmfileChecksum` hashes are this one list.
    pub local: Vec<PathBuf>,
    /// None run because `ignorePnpmfile` (or the flag) said so.
    pub ignored: bool,
}

/// A command's three pnpmfile flags, carried as one value so a path that
/// resolves pnpmfiles cannot drop one of them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PnpmfileFlags {
    /// `--ignore-pnpmfile[=BOOL]`.
    pub ignore: Option<bool>,
    /// `--pnpmfile`.
    pub local: Option<PathBuf>,
    /// `--global-pnpmfile`.
    pub global: Option<PathBuf>,
}

/// Where the pnpmfiles of the project at `cwd` are looked for. pnpm keeps them with the
/// lockfile, so `lockfileDir` moves them.
struct Folders {
    default: PathBuf,
    /// What a relative path in a flag or a setting starts from.
    named: PathBuf,
}

impl Folders {
    fn of(cwd: &Path, ctx: &aube_settings::ResolveCtx<'_>) -> Self {
        let cwd = cwd.to_path_buf();
        let default = crate::commands::install::configured_lockfile_dir(&cwd, ctx);
        let default = default.unwrap_or_else(|| cwd.clone());
        let named = match aube_util::engine_context().lockfile_dir_moves_named_pnpmfiles {
            true => default.clone(),
            false => cwd,
        };
        Self { default, named }
    }
}

/// What a reused pnpm lockfile's `pnpmfileChecksum` has to say for the
/// lockfile to stand, as pnpm's `getOutdatedLockfileSetting` decides it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockfileChecksum {
    /// The checksum of the running project's pnpmfiles; `None` when none of
    /// them exports hooks, so none is recorded.
    Expected(Option<String>),
    /// Not compared: pnpm 11 leaves a recorded checksum standing for a run
    /// that skips the pnpmfile with `ignorePnpmfile`.
    Unchecked,
}

impl PnpmfileFlags {
    /// The pnpmfiles to run at `cwd`. `cli_flags` are the settings on the command line.
    pub fn resolve(&self, cwd: &Path, cli_flags: &[(String, String)]) -> Result<Pnpmfiles> {
        let none_run = Pnpmfiles {
            ignored: true,
            ..Pnpmfiles::default()
        };
        if self.ignore == Some(true) {
            return Ok(none_run);
        }
        let configured = pnpmfile_default_enabled();
        let (folders, local, global, ignored) = if configured {
            crate::commands::with_settings_ctx_and_cli(cwd, cli_flags, |ctx| {
                (
                    Folders::of(cwd, ctx),
                    aube_settings::resolved::pnpmfile(ctx),
                    aube_settings::resolved::global_pnpmfile(ctx),
                    aube_settings::resolved::ignore_pnpmfile(ctx),
                )
            })
        } else {
            let (default, named) = (cwd.to_path_buf(), cwd.to_path_buf());
            (Folders { default, named }, None, None, false)
        };
        if self.ignore.unwrap_or(ignored) {
            return Ok(none_run);
        }
        let local = local.map(|names| names.into_iter().map(PathBuf::from).collect());
        Pnpmfiles::from_names(
            &folders,
            self.local.clone().map(|path| vec![path]).or(local),
            self.global.clone().or(global.map(PathBuf::from)),
            configured,
            aube_util::home::user_home().as_deref(),
        )
    }
}

impl Pnpmfiles {
    fn from_names(
        folders: &Folders,
        local: Option<Vec<PathBuf>>,
        global: Option<PathBuf>,
        default_enabled: bool,
        home: Option<&Path>,
    ) -> Result<Self> {
        // Every path here reaches a `node -e` shim that `require()`s it, and
        // Node cannot dereference a Windows verbatim path: `path.resolve(r"\\?\C:\…")`
        // mangles the prefix and the require dies with `EISDIR … lstat 'C:'`.
        // A folder is sometimes canonicalized (and so verbatim), so strip on the
        // way out rather than trusting every producer.
        let plain = aube_util::path::strip_verbatim_prefix;
        let named = |name: &Path| {
            let home_relative = name
                .to_str()
                .and_then(|n| n.strip_prefix("~/").or_else(|| n.strip_prefix("~\\")));
            let path = match (home_relative, home) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => folders.named.join(name),
            };
            let path = plain(&path);
            if path.is_file() {
                Ok(path)
            } else {
                Err(miette!(
                    code = aube_codes::errors::ERR_AUBE_PNPMFILE_NOT_FOUND,
                    "pnpmfile at \"{}\" is not found",
                    path.display()
                ))
            }
        };
        let mut local: Vec<PathBuf> = match local {
            Some(names) => names
                .iter()
                .map(PathBuf::as_path)
                .map(&named)
                .collect::<Result<_>>()?,
            None if default_enabled => default_path(&folders.default)
                .map(|p| plain(&p))
                .into_iter()
                .collect(),
            None => Vec::new(),
        };
        let mut seen = std::collections::HashSet::new();
        local.retain(|path| seen.insert(path.clone()));
        let global = global.as_deref().map(named).transpose()?;
        Ok(Self {
            global,
            local,
            ignored: false,
        })
    }

    /// The `pnpmfileChecksum` a lockfile reused for this run must record.
    pub async fn lockfile_checksum(&self) -> LockfileChecksum {
        if self.ignored && aube_util::engine_context().ignored_pnpmfile_keeps_checksum {
            return LockfileChecksum::Unchecked;
        }
        LockfileChecksum::Expected(self.checksum().await)
    }

    /// pnpm's `pnpmfileChecksum`: the hash of the project's files, `None`
    /// unless one of the files that run, the global one included, exports
    /// hooks. A global file's hooks alone record the hash of no files. A file
    /// that fails to load or read counts as hookless, with a warning. A
    /// project file that is also the global one is hashed as pnpm 11 does;
    /// pnpm 10 loads it once, as the global, and leaves it out.
    pub async fn checksum(&self) -> Option<String> {
        let mut hooked = false;
        for path in self.ordered() {
            match exports_hooks(&path).await {
                Ok(exports) => hooked |= exports,
                Err(e) => tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_PNPMFILE_CHECKSUM_FAILED,
                    "failed to inspect pnpmfile {} for hooks: {e}",
                    path.display()
                ),
            }
        }
        if !hooked {
            return None;
        }
        let global_hashed = aube_util::engine_context().global_pnpmfile_duplicate_hashed;
        hash_off_worker(self.hashed_files(global_hashed)).await
    }

    /// The files `pnpmfileChecksum` covers: the project's, less one that is
    /// also the global file unless `global_hashed`.
    fn hashed_files(&self, global_hashed: bool) -> Vec<PathBuf> {
        self.local
            .iter()
            .filter(|path| global_hashed || self.global.as_ref() != Some(*path))
            .cloned()
            .collect()
    }

    /// The order pnpm runs them in: global first, so a project's hooks land
    /// on top of org-wide ones. A file named twice runs once.
    pub fn ordered(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = Vec::with_capacity(self.local.len() + 1);
        for path in self.global.iter().chain(&self.local) {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        paths
    }

    /// Start these files' `readPackage`, for one that has it.
    pub async fn read_package(&self, cwd: &Path) -> Result<ReadPackage> {
        let started = ReadPackageHostChain::spawn(&self.ordered(), cwd)
            .await
            .wrap_err("failed to start pnpmfile readPackage host")?;
        Ok(match started {
            Some((host, forwarders)) => ReadPackage {
                hook: Some(Box::new(host)),
                forwarders,
            },
            None => ReadPackage::default(),
        })
    }
}

/// The `readPackage` hook an install compares the lockfile under. The lockfile holds what a
/// resolve made of each manifest, so a manifest on disk goes through the hook first.
#[derive(Default)]
pub struct ReadPackage {
    pub hook: Option<Box<dyn ReadPackageHook>>,
    forwarders: Vec<ReadPackageForwarder>,
}

impl ReadPackage {
    /// Stop it, once what the hook has logged is printed.
    pub async fn finish(self) {
        drop(self.hook);
        ReadPackageHostChain::drain_forwarders(self.forwarders).await;
    }
}

/// The object at `root[key]`, or an empty one, so the walks below stay
/// flat for fields pnpm legitimately omits (a lockfile with no packages
/// carries no `packages` key at all).
fn json_object<'a>(root: &'a Value, key: &str) -> &'a serde_json::Map<String, Value> {
    static EMPTY: std::sync::OnceLock<serde_json::Map<String, Value>> = std::sync::OnceLock::new();
    root.get(key)
        .and_then(Value::as_object)
        .unwrap_or_else(|| EMPTY.get_or_init(serde_json::Map::new))
}

/// A `name -> string` block (`dependencies`, `peerDependencies`) off one
/// package entry. A non-string value is dropped rather than guessed at:
/// pnpm's own blocks are always strings, so anything else is a hook
/// writing something the graph has no field to hold.
fn string_block(entry: &Value, key: &str) -> BTreeMap<String, String> {
    json_object(entry, key)
        .iter()
        .filter_map(|(name, value)| value.as_str().map(|s| (name.clone(), s.to_string())))
        .collect()
}

/// Fold a hook's edits to one `name -> version` block into `current`.
///
/// `current` is in the GRAPH's spelling while `sent` and `returned` are
/// both in pnpm's, so this applies the hook's DELTA rather than adopting
/// the returned map wholesale: a value the hook left alone keeps the
/// graph's spelling, one it changed or added is taken verbatim, and one it
/// deleted is removed.
///
/// A name `current` holds that never appeared in the projection at all is
/// left untouched, which is how an optional dependency survives — the
/// writer strips those out of a snapshot's `dependencies` block while the
/// graph keeps them in both, so adopting the returned map wholesale would
/// silently delete every one of them.
fn fold_block_edits(
    current: &mut BTreeMap<String, String>,
    sent: &BTreeMap<String, String>,
    returned: &BTreeMap<String, String>,
) {
    for name in sent.keys() {
        if !returned.contains_key(name) {
            current.remove(name);
        }
    }
    for (name, value) in returned {
        if sent.get(name) != Some(value) {
            current.insert(name.clone(), value.clone());
        }
    }
}

/// Apply an `afterAllResolved` result back onto the graph.
///
/// `sent` is the projection the hook was handed, `returned` is what it
/// gave back, and `snapshot_keys` maps a projected `packages` key to the
/// graph `dep_path` it came from.
///
/// Only `packages[].dependencies` and `packages[].peerDependencies` are
/// honored. Everything else would need the resolver re-run to stay
/// consistent, so it is warned about instead — pnpm writes whatever the
/// hook returns, so an edit aube drops silently is one the author has no
/// way to notice.
fn apply_hook_result(
    sent: &Value,
    returned: &Value,
    snapshot_keys: &BTreeMap<String, String>,
    graph: &mut LockfileGraph,
) {
    let sent_importers = json_object(sent, "importers");
    for (path, block) in json_object(returned, "importers") {
        match sent_importers.get(path) {
            Some(before) if before == block => {}
            Some(_) => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_HOOK_IMPORTER_MUTATED,
                "[pnpmfile] afterAllResolved mutated importers[{path}]; \
                 aube ignores importer edits because they would require \
                 re-running the resolver",
            ),
            None => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_HOOK_IMPORTER_ADDED,
                "[pnpmfile] afterAllResolved added importers[{path}]; \
                 aube ignores new importer entries",
            ),
        }
    }

    // Everything except the two blocks that can be applied. Compared as
    // whole objects because pnpm's entry carries `resolution`, `engines`
    // and friends, none of which the graph can take from a hook.
    let ignored_fields = |value: &Value| {
        let mut map = value.as_object().cloned().unwrap_or_default();
        map.shift_remove("dependencies");
        map.shift_remove("peerDependencies");
        map
    };

    let sent_packages = json_object(sent, "packages");
    for (view_key, entry) in json_object(returned, "packages") {
        let Some(dep_path) = snapshot_keys.get(view_key) else {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_HOOK_PACKAGE_ADDED,
                "[pnpmfile] afterAllResolved added a new package entry {view_key}; \
                 aube ignores newly-introduced packages from the hook",
            );
            continue;
        };
        let Some(locked) = graph.packages.get_mut(dep_path) else {
            continue;
        };
        let sent_entry = sent_packages.get(view_key);
        if let Some(before) = sent_entry
            && ignored_fields(before) != ignored_fields(entry)
        {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_HOOK_IDENTITY_REWRITTEN,
                "[pnpmfile] afterAllResolved edited a field of {view_key} that is \
                 fixed by resolution (resolution, engines, identity); aube applies \
                 only dependencies and peerDependencies",
            );
        }
        fold_block_edits(
            &mut locked.dependencies,
            &sent_entry
                .map(|e| string_block(e, "dependencies"))
                .unwrap_or_default(),
            &string_block(entry, "dependencies"),
        );
        fold_block_edits(
            &mut locked.peer_dependencies,
            &sent_entry
                .map(|e| string_block(e, "peerDependencies"))
                .unwrap_or_default(),
            &string_block(entry, "peerDependencies"),
        );
    }
}

/// Preamble every shim runs before it loads the pnpmfile. Swaps
/// `process.stdout.write` for one that tags the chunk and sends it down
/// stderr, and stashes the real writer on `globalThis.__aubeRawStdout`
/// for the shim's own protocol frames.
///
/// pnpm runs hooks inside its own process, so `console.log` in a
/// pnpmfile reaches the user's terminal. Our shims run the hook in a
/// child whose stdout carries the result (the round-tripped lockfile,
/// the `readPackage` NDJSON responses, the hooks-gate bit), so before
/// this the user's line was either swallowed or — worse, on the
/// long-lived `readPackage` host — spliced into the response stream as
/// an unparseable frame.
///
/// Installed ahead of `loadPnpmfile` so a `console.log` at module scope
/// is captured too.
const STDOUT_CAPTURE_JS: &str = r#"
const __AUBE_STDOUT_SENTINEL = '__AUBE_HOOK_STDOUT__ ';
globalThis.__aubeRawStdout = process.stdout.write.bind(process.stdout);
process.stdout.write = function (chunk, encoding, callback) {
  if (typeof encoding === 'function') { callback = encoding; encoding = undefined; }
  const text = Buffer.isBuffer(chunk) ? chunk.toString('utf8') : String(chunk);
  const ok = process.stderr.write(__AUBE_STDOUT_SENTINEL + JSON.stringify(text) + '\n');
  if (typeof callback === 'function') callback();
  return ok;
};
"#;

const LOAD_PNPMFILE_JS: &str = r#"
const path = require('path');
const { pathToFileURL } = require('url');
async function loadPnpmfile(file) {
  const resolved = path.resolve(file);
  const mod = resolved.endsWith('.mjs')
    ? await import(pathToFileURL(resolved).href)
    : require(resolved);
  if (mod && mod.default && !mod.default.hooks && mod.hooks) {
    console.error('[pnpmfile] default export has no hooks; using named hooks export');
    return mod;
  }
  return (mod && (mod.default || mod)) || {};
}
"#;

const SHIM: &str = r#"
const pnpmfile = process.env.AUBE_PNPMFILE;
const hookName = process.env.AUBE_HOOK;
const SENTINEL = '__AUBE_HOOK_LOG__ ';
let chunks = [];
process.stdin.on('data', (c) => chunks.push(c));
process.stdin.on('end', async () => {
  try {
    const input = JSON.parse(Buffer.concat(chunks).toString('utf8'));
    const mod = await loadPnpmfile(pnpmfile);
    const hooks = (mod && mod.hooks) || {};
    const fn = hooks[hookName];
    let result = input;
    if (typeof fn === 'function') {
      const emit = (...args) => {
        const message = args.map((a) => typeof a === 'string' ? a : require('util').inspect(a)).join(' ');
        process.stderr.write(SENTINEL + JSON.stringify({hook: hookName, message}) + '\n');
      };
      // pnpm gives each hook a different second argument: `readPackage`
      // and `afterAllResolved` get `{log}`, `preResolution` gets a
      // `{info, warn}` logger and no `log` at all (`requireHooks.ts`
      // `createReadPackageHookContext` vs `createPreResolutionHookLogger`).
      // `log` stays on the preResolution object as well, because it has
      // been aube's spelling since the hook landed and dropping it would
      // break pnpmfiles written against aube for nothing.
      const ctx = hookName === 'preResolution'
        ? { info: emit, warn: emit, log: emit }
        : { log: emit };
      const out = await fn(input, ctx);
      if (out && typeof out === 'object') result = out;
    }
    globalThis.__aubeRawStdout(JSON.stringify(result));
  } catch (err) {
    console.error('[pnpmfile] hook failed:', (err && err.stack) || err);
    process.exit(1);
  }
});
"#;

/// Generic shim used for any one-shot hook (`afterAllResolved`,
/// `preResolution`, …). Dispatches on `process.env.AUBE_HOOK` so a new
/// one-shot hook only needs a `run_one_shot_hook(.., name, ..)` call —
/// don't add a parallel shim.
fn one_shot_hook_shim() -> String {
    format!("{STDOUT_CAPTURE_JS}{LOAD_PNPMFILE_JS}{SHIM}")
}

/// Drain the child's stderr line-by-line. Lines tagged with
/// `HOOK_LOG_SENTINEL` are `ctx.log` records: in ndjson reporter mode
/// they're enriched with `prefix` (project root) and `from` (pnpmfile
/// path) and re-emitted as `{"name":"pnpm:hook",…}` on stdout, matching
/// pnpm's `--reporter=ndjson` surface. In default mode they fall back to
/// the legacy `[pnpmfile] message` format on stderr. Untagged lines are
/// passed through verbatim so require()-time errors and user
/// `console.error` calls keep working unchanged.
fn spawn_stderr_forwarder(
    stderr: ChildStderr,
    prefix: PathBuf,
    from: PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut stdout = tokio::io::stdout();
        let mut stderr_w = tokio::io::stderr();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(rest) = line.strip_prefix(HOOK_STDOUT_SENTINEL) {
                forward_hook_stdout(rest, &mut stdout, &mut stderr_w).await;
            } else if let Some(rest) = line.strip_prefix(HOOK_LOG_SENTINEL) {
                forward_hook_log(rest, &prefix, &from, &mut stdout, &mut stderr_w).await;
            } else {
                let _ = stderr_w.write_all(line.as_bytes()).await;
                let _ = stderr_w.write_all(b"\n").await;
            }
        }
    })
}

#[derive(Deserialize)]
struct HookLogRecord {
    hook: String,
    message: String,
}

/// Replay one chunk the hook wrote to its own stdout. The payload is a
/// JSON string holding the chunk verbatim, newlines included, so it is
/// written through unchanged — this is a passthrough of the user's own
/// output, not a log record we get to reformat. A payload we cannot
/// decode falls back to stderr rather than being dropped.
async fn forward_hook_stdout(
    payload: &str,
    stdout: &mut tokio::io::Stdout,
    stderr_w: &mut tokio::io::Stderr,
) {
    match serde_json::from_str::<String>(payload) {
        Ok(text) => {
            let _ = stdout.write_all(text.as_bytes()).await;
            let _ = stdout.flush().await;
        }
        Err(_) => {
            let _ = stderr_w.write_all(payload.as_bytes()).await;
            let _ = stderr_w.write_all(b"\n").await;
        }
    }
}

#[derive(Serialize)]
struct PnpmHookLog<'a> {
    name: &'a str,
    prefix: &'a str,
    from: &'a str,
    hook: &'a str,
    message: &'a str,
}

async fn forward_hook_log(
    payload: &str,
    prefix: &Path,
    from: &Path,
    stdout: &mut tokio::io::Stdout,
    stderr_w: &mut tokio::io::Stderr,
) {
    let Ok(rec) = serde_json::from_str::<HookLogRecord>(payload) else {
        // Malformed sentinel record. Pass the original line through so
        // the user sees something rather than swallowing it silently.
        let _ = stderr_w.write_all(HOOK_LOG_SENTINEL.as_bytes()).await;
        let _ = stderr_w.write_all(payload.as_bytes()).await;
        let _ = stderr_w.write_all(b"\n").await;
        return;
    };
    if ndjson_reporter() {
        let out = PnpmHookLog {
            name: "pnpm:hook",
            prefix: prefix.to_str().unwrap_or(""),
            from: from.to_str().unwrap_or(""),
            hook: &rec.hook,
            message: &rec.message,
        };
        if let Ok(s) = serde_json::to_string(&out) {
            let _ = stdout.write_all(s.as_bytes()).await;
            let _ = stdout.write_all(b"\n").await;
            let _ = stdout.flush().await;
        }
    } else {
        let line = format!("[pnpmfile] {}\n", rec.message);
        let _ = stderr_w.write_all(line.as_bytes()).await;
    }
}

/// Spawn a one-shot `node` child running the shared shim for `hook_name`,
/// pipe `input_json` in on stdin, and return the captured stdout. Shared
/// scaffolding for `afterAllResolved` (which round-trips a lockfile) and
/// `preResolution` (which fires-and-forgets a context object). `prefix`
/// is the project root used to enrich `ctx.log` records when the ndjson
/// reporter is active.
async fn run_one_shot_hook(
    pnpmfile: &Path,
    prefix: &Path,
    hook_name: &str,
    input_json: &[u8],
) -> Result<Vec<u8>> {
    tracing::debug!("running pnpmfile hook {hook_name} ({})", pnpmfile.display());

    let mut cmd = tokio::process::Command::new(crate::runtime::internal_node_program());
    cmd.arg("-e")
        .arg(one_shot_hook_shim())
        .env("AUBE_PNPMFILE", pnpmfile)
        .env("AUBE_HOOK", hook_name)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Match ReadPackageHost::spawn below. Without kill_on_drop the
        // Node child keeps running when the parent future is cancelled
        // (install panics, user Ctrl-C's, etc) and the hook body races
        // on past stdin close. Unlikely to bite in practice but
        // zero-cost to guard.
        .kill_on_drop(true);

    let mut child = nub_given_files::start(|| cmd.spawn())
        .into_diagnostic()
        .wrap_err("failed to spawn `node` for pnpmfile hook — is node installed and on PATH?")?;

    let forwarder = child
        .stderr
        .take()
        .map(|stderr| spawn_stderr_forwarder(stderr, prefix.to_path_buf(), pnpmfile.to_path_buf()));

    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| miette!("failed to open stdin for pnpmfile node child"))?;
        stdin
            .write_all(input_json)
            .await
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to write JSON to pnpmfile {hook_name} hook"))?;
        stdin
            .shutdown()
            .await
            .into_diagnostic()
            .wrap_err("failed to close stdin for pnpmfile hook")?;
    }

    let output = child
        .wait_with_output()
        .await
        .into_diagnostic()
        .wrap_err("pnpmfile hook child process failed")?;
    // Drain any remaining buffered stderr lines before returning, so
    // their `pnpm:hook` records aren't reordered after the install
    // step that follows this hook.
    if let Some(handle) = forwarder {
        let _ = handle.await;
    }
    if !output.status.success() {
        return Err(miette!(
            "pnpmfile hook `{hook_name}` exited with status {}",
            output.status
        ));
    }
    Ok(output.stdout)
}

/// Run the `afterAllResolved` hook against a resolved lockfile graph.
/// Mutations to `packages[].dependencies` and `packages[].peerDependencies`
/// are applied in place. All other fields are round-tripped but
/// ignored on the way back. `prefix` is the project root used to enrich
/// `ctx.log` records under `--reporter=ndjson`.
///
/// The hook is handed pnpm's in-memory `LockfileObject`
/// ([`aube_lockfile::pnpm::hook_view`]) — the same projection
/// `preResolution` gets, and the one every pnpmfile in the wild is written
/// against. It used to receive a narrow aube-shaped object instead
/// (`{importers: {".": [{name, version}]}, packages: {k: {name, version,
/// dependencies, peerDependencies}}}`), which has no `resolution`, no
/// `engines`, no `specifiers`, and renders each importer as an ARRAY where
/// pnpm's is an object. A hook doing `lockfile.packages[k].resolution
/// .integrity` — the shape pnpm's own docs show — threw on it.
pub async fn run_after_all_resolved(
    pnpmfile: &Path,
    prefix: &Path,
    manifest: &aube_manifest::PackageJson,
    graph: &mut LockfileGraph,
) -> Result<()> {
    let (sent, snapshot_keys) =
        aube_lockfile::pnpm::hook_view::lockfile_object_with_keys(prefix, graph, manifest)
            .map_err(|e| miette!("failed to project the lockfile for afterAllResolved: {e}"))?;
    let input_json = serde_json::to_vec(&sent)
        .into_diagnostic()
        .wrap_err("failed to serialize lockfile for pnpmfile hook")?;
    let stdout = run_one_shot_hook(pnpmfile, prefix, "afterAllResolved", &input_json).await?;
    let returned: Value = serde_json::from_slice(&stdout)
        .into_diagnostic()
        .wrap_err("pnpmfile hook returned invalid JSON from afterAllResolved")?;
    apply_hook_result(&sent, &returned, &snapshot_keys, graph);
    Ok(())
}

/// Run `afterAllResolved` for each pnpmfile in `paths` in order. pnpm
/// runs the global hook first and the local hook second, so local
/// mutations land on top. Empty list is a no-op. `prefix` is the
/// project root used to enrich `ctx.log` records under
/// `--reporter=ndjson`; the same value flows through every entry.
pub async fn run_after_all_resolved_chain(
    paths: &[PathBuf],
    prefix: &Path,
    manifest: &aube_manifest::PackageJson,
    graph: &mut LockfileGraph,
) -> Result<()> {
    for p in paths {
        run_after_all_resolved(p, prefix, manifest, graph)
            .await
            .wrap_err_with(|| format!("pnpmfile afterAllResolved hook failed ({})", p.display()))?;
    }
    Ok(())
}

/// Snapshot passed to the `preResolution` hook before resolve starts.
/// Mirrors pnpm's context shape (camelCase on the wire) so existing
/// pnpmfiles can read the fields they expect.
///
/// The two lockfiles are pnpm's **in-memory** `LockfileObject`
/// ([`aube_lockfile::pnpm::hook_view`]), never `null`: pnpm hands the
/// hook an empty object when there is no lockfile on disk, and hooks
/// written against it dereference `wantedLockfile.packages[key]
/// .resolution` without a guard.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreResolutionContext<'a> {
    pub lockfile_dir: &'a Path,
    pub store_dir: Option<&'a Path>,
    pub current_lockfile: serde_json::Value,
    pub wanted_lockfile: serde_json::Value,
    pub exists_current_lockfile: bool,
    pub exists_non_empty_wanted_lockfile: bool,
    pub registries: BTreeMap<String, String>,
}

/// Everything [`PreResolutionContext::from_existing`] needs that isn't
/// already a field of the context. Grouped rather than passed
/// positionally: seven arguments of which three are paths and two are
/// borrowed slices is a signature that invites a silent swap.
pub struct PreResolutionInputs<'a> {
    pub project_dir: &'a Path,
    pub lockfile_dir: &'a Path,
    pub store_dir: Option<&'a Path>,
    /// The on-disk lockfile graph, or `None` when there is none.
    pub existing: Option<&'a LockfileGraph>,
    /// Root manifest — the projection needs it for the same reason the
    /// lockfile writer does (patched dependencies, alias recovery).
    pub manifest: &'a aube_manifest::PackageJson,
    /// Importer ids to seed the empty lockfile with when `existing` is
    /// `None`. `["."]` for a single project.
    pub importer_ids: &'a [String],
    /// Resolved lockfile settings, stamped into that empty lockfile the
    /// way pnpm's `createLockfileObject` does.
    pub settings: aube_lockfile::LockfileSettings,
    pub registries: BTreeMap<String, String>,
}

impl<'a> PreResolutionContext<'a> {
    /// Build the snapshot for `inputs.project_dir`. Both
    /// `currentLockfile` and `wantedLockfile` are derived from the
    /// on-disk lockfile because at preResolution time they're identical
    /// — pnpm only diverges them after resolve has produced the wanted
    /// graph, and aube keeps no separate installed-state lockfile of
    /// its own for the `current` side to come from.
    ///
    /// A projection failure is not fatal: the hook is an observation
    /// point, and refusing the whole install because one lockfile entry
    /// would not render is a worse outcome than handing the hook the
    /// empty object. The error is logged.
    pub fn from_existing(inputs: PreResolutionInputs<'a>) -> Self {
        let PreResolutionInputs {
            project_dir,
            lockfile_dir,
            store_dir,
            existing,
            manifest,
            importer_ids,
            settings,
            registries,
        } = inputs;
        use aube_lockfile::pnpm::hook_view;
        let empty = || hook_view::empty_lockfile_object(project_dir, importer_ids, &settings);
        let lockfile = match existing {
            Some(graph) => match hook_view::lockfile_object(project_dir, graph, manifest) {
                Ok(value) => value,
                Err(e) => {
                    tracing::warn!(
                        "[pnpmfile] could not project the lockfile for preResolution: {e}"
                    );
                    empty()
                }
            },
            None => empty(),
        };
        let exists_current_lockfile = existing.is_some();
        // pnpm's `existsWantedLockfile && !isEmptyLockfile(wanted)`, and
        // `isEmptyLockfile` reads IMPORTERS, not packages — "every importer has
        // an empty `specifiers` and an empty `dependencies`"
        // (`lockfile/fs/src/write.ts`). A workspace whose only edges are
        // `workspace:*` links writes no `packages:` rows at all and is still
        // not empty, so deriving this from the package map flips the answer on
        // exactly that shape. Reading it off the projected object also leaves
        // one definition of empty rather than two that can drift.
        let exists_non_empty_wanted_lockfile =
            existing.is_some() && !hook_view::is_empty(&lockfile);
        Self {
            lockfile_dir,
            store_dir,
            current_lockfile: lockfile.clone(),
            wanted_lockfile: lockfile,
            exists_current_lockfile,
            exists_non_empty_wanted_lockfile,
            registries,
        }
    }
}

/// Run the `preResolution` hook before the resolver walks the graph.
/// The hook's declared return type is `Promise<void>`, so nothing comes
/// back by design. Skips spawning `node` when the pnpmfile doesn't
/// reference `preResolution` so a hook-less pnpmfile doesn't pay the
/// per-install node-startup cost on every command. `prefix` is the
/// project root used to enrich `ctx.log` records under
/// `--reporter=ndjson`.
///
/// The one place the contract genuinely differs: pnpm runs the hook
/// in-process against the live lockfile object, so a hook that *mutates*
/// `ctx.wantedLockfile` in place changes what pnpm resolves. Aube runs it
/// in a child, so that edit cannot cross back. Rather than let it no-op
/// in silence — the worst kind of divergence, because the pnpmfile looks
/// like it worked — the returned snapshot is compared against what was
/// sent and any edit is reported.
pub async fn run_pre_resolution(
    pnpmfile: &Path,
    prefix: &Path,
    ctx: &PreResolutionContext<'_>,
) -> Result<()> {
    if !has_hook(pnpmfile, "preResolution").await? {
        return Ok(());
    }
    let input_json = serde_json::to_vec(ctx)
        .into_diagnostic()
        .wrap_err("failed to serialize preResolution context")?;
    let stdout = run_one_shot_hook(pnpmfile, prefix, "preResolution", &input_json).await?;
    warn_on_pre_resolution_mutation(pnpmfile, ctx, &stdout);
    Ok(())
}

/// Compare the context the hook handed back against the one it was
/// given. A malformed or missing reply is not a mutation and is
/// ignored — the hook already ran, and its exit status was checked.
fn warn_on_pre_resolution_mutation(
    pnpmfile: &Path,
    sent: &PreResolutionContext<'_>,
    stdout: &[u8],
) {
    let Ok(returned) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return;
    };
    let Some(returned) = returned.get("wantedLockfile") else {
        return;
    };
    if *returned != sent.wanted_lockfile {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_HOOK_PRE_RESOLUTION_MUTATED,
            "[pnpmfile] preResolution in {} edited the lockfile it was given; \
             aube runs the hook out of process, so the edit is discarded. \
             Use readPackage or afterAllResolved to change resolution.",
            pnpmfile.display(),
        );
    }
}

/// Run `preResolution` for each pnpmfile in `paths` (global first,
/// then local). pnpm fires both hooks against the same context, so we
/// don't thread state between them — each hook gets the original
/// pre-resolve snapshot. `prefix` is the project root used to enrich
/// `ctx.log` records under `--reporter=ndjson`.
pub async fn run_pre_resolution_chain(
    paths: &[PathBuf],
    prefix: &Path,
    ctx: &PreResolutionContext<'_>,
) -> Result<()> {
    for p in paths {
        run_pre_resolution(p, prefix, ctx)
            .await
            .wrap_err_with(|| format!("pnpmfile preResolution hook failed ({})", p.display()))?;
    }
    Ok(())
}

/// Node shim for the long-lived `readPackage` host. Reads NDJSON
/// requests of the form `{"id":N,"pkg":{...}}` on stdin and writes
/// one response per line on stdout: either `{"id":N,"pkg":{...}}` or
/// `{"id":N,"error":"..."}`. The hook module is `require`d exactly
/// once at startup, so filesystem I/O and V8 compilation aren't
/// repeated per call. Calls are processed sequentially — the
/// resolver already serializes them, and a sequential loop sidesteps
/// the interleaving hazards you'd otherwise get from async readline
/// callbacks.
const READ_PACKAGE_SHIM: &str = r#"
const readline = require('readline');
const pnpmfile = process.env.AUBE_PNPMFILE;
const SENTINEL = '__AUBE_HOOK_LOG__ ';
const ctx = {
  log: (...args) => {
    const message = args.map((a) => typeof a === 'string' ? a : require('util').inspect(a)).join(' ');
    process.stderr.write(SENTINEL + JSON.stringify({hook: 'readPackage', message}) + '\n');
  },
};
process.stdout.on('error', (e) => {
  if (e && e.code === 'EPIPE') process.exit(0);
});
async function main() {
  const mod = await loadPnpmfile(pnpmfile);
  const hooks = (mod && mod.hooks) || {};
  const readPackage = hooks.readPackage;
  const rl = readline.createInterface({
    input: process.stdin,
    crlfDelay: Infinity,
  });
  for await (const line of rl) {
    if (!line) continue;
    let id = null;
    try {
      const req = JSON.parse(line);
      id = req.id;
      let result = req.pkg;
      if (typeof readPackage === 'function') {
        const out = await readPackage(req.pkg, ctx);
        // Match pnpm: a defined hook must return the (possibly mutated)
        // manifest. Silently passing through req.pkg on a missing return
        // hides the common bug of forgetting `return pkg` in an else branch.
        if (!out || typeof out !== 'object') {
          const name = (req.pkg && req.pkg.name) || '<unknown>';
          const version = (req.pkg && req.pkg.version) || '<unknown>';
          throw new Error('hook did not return a package manifest object (called with ' + name + '@' + version + ')');
        }
        result = out;
      }
      globalThis.__aubeRawStdout(JSON.stringify({ id, pkg: result }) + '\n');
    } catch (err) {
      const msg = (err && err.stack) || String(err);
      globalThis.__aubeRawStdout(JSON.stringify({ id, error: String(msg) }) + '\n');
    }
  }
}
main().catch((err) => {
  console.error('[pnpmfile] readPackage host crashed:', (err && err.stack) || err);
  process.exit(1);
});
"#;

fn read_package_shim() -> String {
    format!("{STDOUT_CAPTURE_JS}{LOAD_PNPMFILE_JS}{READ_PACKAGE_SHIM}")
}

/// Long-lived node child that answers `readPackage` calls one at a
/// time. Owned by the install command for the span of a single
/// resolve, then dropped (which kills the child). Implements
/// [`ReadPackageHook`] so the resolver can call it directly from its
/// hot loop.
///
/// The stderr forwarder JoinHandle is intentionally returned alongside
/// the host (not stored inside) so callers can `await` it after
/// dropping the host — that drain step is what makes sure every
/// `ctx.log` record reaches stdout before the next install phase
/// starts emitting its own output. Aborting in Drop would race the
/// forwarder against any sentinel lines still sitting in the OS pipe
/// buffer at host-teardown time.
pub struct ReadPackageHost {
    // Held only so Drop kills the child when the host is torn down;
    // `kill_on_drop(true)` above wires the actual kill, which closes
    // the child's stderr write end and lets the forwarder EOF cleanly.
    #[allow(dead_code)]
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    line_buf: String,
}

/// Forwarder JoinHandle returned from [`ReadPackageHost::spawn`].
/// `await` it (via [`ReadPackageHost::drain_forwarder`]) after
/// dropping the host so all buffered `ctx.log` records flush to
/// stdout before the next install phase runs.
pub type ReadPackageForwarder = tokio::task::JoinHandle<()>;

#[derive(Serialize)]
struct ReadPackageRequest<'a> {
    id: u64,
    pkg: &'a VersionMetadata,
}

#[derive(Deserialize)]
struct ReadPackageResponse {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    pkg: Option<HookedManifest>,
    #[serde(default)]
    error: Option<String>,
}

impl ReadPackageHost {
    /// Spawn the node child for `pnpmfile`. Returns `Ok(None)` if the
    /// pnpmfile does not declare a `readPackage` hook (callers can
    /// skip attaching a hook entirely in that case and save the
    /// per-call JSON round-trip), otherwise the live host paired with
    /// the stderr forwarder JoinHandle (see [`ReadPackageForwarder`]).
    /// `prefix` is the project root used to enrich `ctx.log` records
    /// under `--reporter=ndjson`.
    pub async fn spawn(
        pnpmfile: &Path,
        prefix: &Path,
    ) -> Result<Option<(Self, ReadPackageForwarder)>> {
        if !has_hook(pnpmfile, "readPackage").await? {
            return Ok(None);
        }
        tracing::debug!(
            "spawning pnpmfile readPackage host ({})",
            pnpmfile.display()
        );
        let mut cmd = tokio::process::Command::new(crate::runtime::internal_node_program());
        cmd.arg("-e")
            .arg(read_package_shim())
            .env("AUBE_PNPMFILE", pnpmfile)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = nub_given_files::start(|| cmd.spawn()).into_diagnostic().wrap_err(
            "failed to spawn `node` for pnpmfile readPackage hook — is node installed and on PATH?",
        )?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| miette!("failed to open stdin for pnpmfile readPackage host"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| miette!("failed to open stdout for pnpmfile readPackage host"))?;
        let stderr = child.stderr.take().ok_or_else(|| {
            miette!("failed to open stderr for pnpmfile readPackage host (Stdio::piped lost?)")
        })?;
        let forwarder =
            spawn_stderr_forwarder(stderr, prefix.to_path_buf(), pnpmfile.to_path_buf());
        Ok(Some((
            Self {
                child,
                stdin,
                stdout: BufReader::new(stdout),
                next_id: 0,
                line_buf: String::new(),
            },
            forwarder,
        )))
    }

    /// Drain the forwarder, surfacing any task-panic via `tracing::warn!`.
    /// Call after the host has been dropped (or otherwise torn down) so
    /// every `ctx.log` record flushes to stdout before subsequent
    /// install phases emit their own output.
    pub async fn drain_forwarder(forwarder: ReadPackageForwarder) {
        if let Err(e) = forwarder.await {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_PNPMFILE_STDERR_FORWARDER,
                "pnpmfile readPackage stderr forwarder task failed: {e}"
            );
        }
    }

    async fn call(&mut self, pkg: VersionMetadata) -> Result<VersionMetadata, String> {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let req = ReadPackageRequest { id, pkg: &pkg };
        let mut line = serde_json::to_string(&req)
            .map_err(|e| format!("serialize readPackage request: {e}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("write to readPackage host: {e}"))?;
        self.line_buf.clear();
        let n = self
            .stdout
            .read_line(&mut self.line_buf)
            .await
            .map_err(|e| format!("read from readPackage host: {e}"))?;
        if n == 0 {
            return Err(
                "readPackage host closed stdout unexpectedly (check stderr for the hook stack trace)"
                    .to_string(),
            );
        }
        let resp: ReadPackageResponse = serde_json::from_str(self.line_buf.trim_end())
            .map_err(|e| format!("parse readPackage response: {e}"))?;
        // Protocol sanity check. The resolver calls us strictly in
        // lockstep, so a mismatch here means the node shim printed an
        // extra line to stdout (usually a `require`-time warning) and
        // we've fallen out of sync. Fail loudly instead of silently
        // consuming a stale response — a future debug session will
        // thank us.
        if let Some(resp_id) = resp.id
            && resp_id != id
        {
            return Err(format!(
                "readPackage response id mismatch: sent {id}, got {resp_id} \
                 (did the pnpmfile print to stdout at require time?)"
            ));
        }
        // The hook's return value is surfaced untouched — the resolver
        // owns identity/platform restoration *after* its own warning
        // check, so pre-sanitizing here would silently swallow hook
        // edits to name/version.
        if let Some(err) = resp.error {
            return Err(err);
        }
        resp.pkg
            .map(|HookedManifest(pkg)| pkg)
            .ok_or_else(|| "readPackage response missing `pkg`".to_string())
    }
}

impl ReadPackageHook for ReadPackageHost {
    fn read_package<'a>(
        &'a mut self,
        pkg: VersionMetadata,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<VersionMetadata, String>> + Send + 'a>>
    {
        Box::pin(self.call(pkg))
    }
}

/// Chains multiple [`ReadPackageHost`]s so pnpm's `--global-pnpmfile`
/// composes with the local `.pnpmfile.cjs`: the global hook runs first,
/// the local hook receives the global's output, and the resolver sees
/// the final result.
///
/// With a single host this is a thin wrapper over
/// [`ReadPackageHost::call`]; the multi-host path is what makes the
/// global-plus-local pnpm test cases (hooks.ts:135 and :176) pass.
///
/// Each host is paired with the pnpmfile path it was spawned from so a
/// rejection from one node child surfaces with its source file in the
/// error string — without it, the resolver-side error reads the same
/// whether the global or local hook is to blame.
pub struct ReadPackageHostChain {
    hosts: Vec<(PathBuf, ReadPackageHost)>,
}

impl ReadPackageHostChain {
    /// Spawn one node child per pnpmfile in `paths` that declares a
    /// `readPackage` hook. Returns `Ok(None)` when nothing in the chain
    /// uses the hook (saves the resolver from per-call JSON
    /// round-trips), otherwise the live chain paired with one
    /// [`ReadPackageForwarder`] per spawned host. `prefix` is the
    /// project root used to enrich `ctx.log` records under
    /// `--reporter=ndjson`; the same value flows to every host.
    pub async fn spawn(
        paths: &[PathBuf],
        prefix: &Path,
    ) -> Result<Option<(Self, Vec<ReadPackageForwarder>)>> {
        let mut hosts = Vec::new();
        let mut forwarders = Vec::new();
        for p in paths {
            if let Some((host, forwarder)) = ReadPackageHost::spawn(p, prefix).await? {
                hosts.push((p.clone(), host));
                forwarders.push(forwarder);
            }
        }
        if hosts.is_empty() {
            return Ok(None);
        }
        Ok(Some((Self { hosts }, forwarders)))
    }

    /// Drain every forwarder JoinHandle returned by [`spawn`]. Logs any
    /// task panic via `tracing::warn!` rather than swallowing it.
    pub async fn drain_forwarders(forwarders: Vec<ReadPackageForwarder>) {
        for f in forwarders {
            ReadPackageHost::drain_forwarder(f).await;
        }
    }

    async fn call(&mut self, pkg: VersionMetadata) -> Result<VersionMetadata, String> {
        let mut current = pkg;
        for (path, host) in &mut self.hosts {
            current = host
                .call(current)
                .await
                .map_err(|e| format!("readPackage hook ({}): {e}", path.display()))?;
        }
        Ok(current)
    }
}

impl ReadPackageHook for ReadPackageHostChain {
    fn read_package<'a>(
        &'a mut self,
        pkg: VersionMetadata,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<VersionMetadata, String>> + Send + 'a>>
    {
        Box::pin(self.call(pkg))
    }
}

/// Quick scan of the pnpmfile source for a hook identifier. Avoids
/// the cost of spawning a node child when the hook doesn't exist —
/// the vast majority of pnpmfiles use only `afterAllResolved`. False
/// positives are fine: if a pnpmfile references the hook name in a
/// comment but doesn't export it, the child spawns, the hook is
/// absent, and the call short-circuits through the
/// `typeof ... === 'function'` check in the shim.
async fn has_hook(pnpmfile: &Path, name: &str) -> Result<bool> {
    let contents = tokio::fs::read_to_string(pnpmfile)
        .await
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read pnpmfile at {}", pnpmfile.display()))?;
    Ok(contents.contains(name))
}

/// Whether any pnpmfile in `paths` mentions `name`. Same cheap
/// text scan [`has_hook`] uses to decide whether spawning `node` is
/// worth it — over-reporting (the name appears in a comment) costs one
/// wasted child, under-reporting would silently skip a real hook.
///
/// An unreadable pnpmfile answers `false` here rather than erroring:
/// this gate only decides whether to take a fast path, and the real
/// hook run downstream is where a broken pnpmfile should surface.
pub async fn any_declares_hook(paths: &[PathBuf], name: &str) -> bool {
    for path in paths {
        if has_hook(path, name).await.unwrap_or(false) {
            return true;
        }
    }
    false
}

/// Node shim that loads the pnpmfile the way pnpm does and prints `1`
/// when it exports a `hooks` object, `0` otherwise. Reuses the shared
/// [`LOAD_PNPMFILE_JS`] loader so default-vs-named export resolution
/// matches the hook-execution path exactly.
const HOOKS_GATE_SHIM: &str = r#"
loadPnpmfile(process.env.AUBE_PNPMFILE)
  .then((mod) => { globalThis.__aubeRawStdout(mod != null && mod.hooks != null ? '1' : '0'); })
  .catch((err) => {
    console.error('[pnpmfile] failed to load for checksum gate:', (err && err.stack) || err);
    process.exit(1);
  });
"#;

/// `pnpmfile_checksum` on a blocking thread, since it reads with std I/O.
async fn hash_off_worker(files: Vec<PathBuf>) -> Option<String> {
    let hashed =
        tokio::task::spawn_blocking(move || aube_lockfile::pnpm::pnpmfile_checksum(&files)).await;
    match hashed {
        Ok(Ok(sum)) => Some(sum),
        Ok(Err(e)) => {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_PNPMFILE_CHECKSUM_FAILED,
                "failed to read a pnpmfile for checksum: {e}"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_PNPMFILE_CHECKSUM_FAILED,
                "pnpmfile checksum task failed: {e}"
            );
            None
        }
    }
}

/// Whether the pnpmfile, loaded the way pnpm loads it, exports a
/// `hooks` object.
///
/// pnpm records `pnpmfileChecksum` in the lockfile **only** when a
/// loaded pnpmfile actually exports hooks — `requireHooks` gates
/// `calculatePnpmfileChecksum` on `entries.some((e) => e.hooks != null)`.
/// A pnpmfile that exists but exports nothing or no hooks (e.g. an empty
/// `.pnpmfile.cjs`) yields no checksum. Stamping one regardless makes
/// pnpm abort a frozen install with `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`,
/// so this gate must look at the *export*, not at file existence.
///
/// Runs the module through [`LOAD_PNPMFILE_JS`] so
/// `module.exports = { hooks }`, `export default { hooks }`, and
/// `export const hooks = …` all count, mirroring pnpm's resolution.
pub async fn exports_hooks(pnpmfile: &Path) -> Result<bool> {
    let shim = format!("{STDOUT_CAPTURE_JS}{LOAD_PNPMFILE_JS}{HOOKS_GATE_SHIM}");
    let output = tokio::process::Command::new(crate::runtime::internal_node_program())
        .arg("-e")
        .arg(shim)
        .env("AUBE_PNPMFILE", pnpmfile)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .into_diagnostic()
        .wrap_err(
            "failed to spawn `node` to inspect pnpmfile hooks — is node installed and on PATH?",
        )?;
    if !output.status.success() {
        return Err(miette!(
            "pnpmfile {} failed to load: {}",
            pnpmfile.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout.first() == Some(&b'1'))
}

/// `pnpmfile_default_enabled` is a process-global embedder seam, so a test that
/// flips it races every test that relies on its default under cargo's parallel
/// runner — the reader observes the flipped value and finds no pnpmfile.
/// Both sides of the seam take this lock.
///
/// It lives at module scope, not inside `mod tests`, because the readers are
/// NOT all in this file: every module of this crate shares one lib test binary,
/// so `state`'s and `commands::install::settings`'s tests reach the same seam
/// through [`PnpmfileFlags::resolve`] and have to be able to take the same lock.
///
/// Restoring the seam from a trailing statement is not enough on its own
/// either: a panic mid-body would skip it and leak the flipped value into the
/// rest of the run, which is why the writers pair this with a drop guard.
#[cfg(test)]
pub(crate) fn default_gate_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    match LOCK.get_or_init(|| std::sync::Mutex::new(())).lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checksum reads leave the async worker free. Opening a FIFO blocks
    /// until a writer arrives, and on a one-thread runtime the writer is a
    /// task on that same thread, so the hash completes only when the read
    /// runs elsewhere.
    #[cfg(unix)]
    #[test]
    fn checksum_reads_run_off_the_async_worker() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("hook.cjs");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path for the call's duration.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let (reader, writer) = (fifo.clone(), fifo.clone());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let sum = rt.block_on(async move {
                let write = tokio::spawn(async move { tokio::fs::write(writer, "x").await });
                let sum = hash_off_worker(vec![reader]).await;
                write.await.unwrap().unwrap();
                sum
            });
            let _ = tx.send(sum);
        });
        let sum = rx.recv_timeout(std::time::Duration::from_secs(20));
        if sum.is_err() {
            // Release the reader blocked on the worker before failing.
            let _ = std::fs::write(&fifo, "x");
        }
        let plain = dir.path().join("plain.cjs");
        std::fs::write(&plain, "x").unwrap();
        assert_eq!(
            sum.expect("the checksum read blocked the async worker"),
            aube_lockfile::pnpm::pnpmfile_checksum(&[plain]).ok()
        );
    }

    struct DefaultGateGuard {
        old: bool,
    }

    impl DefaultGateGuard {
        fn set(enabled: bool) -> Self {
            let old = pnpmfile_default_enabled();
            aube_util::update_engine_context(|ctx| ctx.pnpmfile_default_enabled = enabled);
            Self { old }
        }
    }

    impl Drop for DefaultGateGuard {
        fn drop(&mut self) {
            let old = self.old;
            aube_util::update_engine_context(|ctx| ctx.pnpmfile_default_enabled = old);
        }
    }

    impl Folders {
        fn both(dir: &Path) -> Self {
            let (default, named) = (dir.to_path_buf(), dir.to_path_buf());
            Self { default, named }
        }
    }

    /// The default is `.pnpmfile.mjs`, else `.pnpmfile.cjs`, and may be absent.
    #[test]
    fn the_default_pnpmfile_prefers_mjs_and_may_be_absent() {
        let dir = tempfile::tempdir().unwrap();
        let local = || {
            Pnpmfiles::from_names(&Folders::both(dir.path()), None, None, true, None)
                .unwrap()
                .local
        };
        assert!(local().is_empty());
        std::fs::write(dir.path().join(PNPMFILE_CJS_NAME), "").unwrap();
        assert_eq!(local(), [dir.path().join(PNPMFILE_CJS_NAME)]);
        std::fs::write(dir.path().join(PNPMFILE_MJS_NAME), "").unwrap();
        assert_eq!(local(), [dir.path().join(PNPMFILE_MJS_NAME)]);
    }

    /// Named pnpmfiles replace the default and run after the global one,
    /// resolve against the project or, for `~/`, the home directory, and
    /// fail when missing, as in pnpm.
    #[test]
    fn named_pnpmfiles_replace_the_default_and_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let absolute = dir.path().join("b.cjs");
        for file in [
            dir.path().join(PNPMFILE_CJS_NAME),
            dir.path().join("a.cjs"),
            absolute.clone(),
            home.path().join("g.cjs"),
        ] {
            std::fs::write(file, "").unwrap();
        }
        let found = Pnpmfiles::from_names(
            &Folders::both(dir.path()),
            Some(vec!["a.cjs".into(), absolute.clone()]),
            Some("~/g.cjs".into()),
            true,
            Some(home.path()),
        )
        .unwrap();
        assert_eq!(
            found.ordered(),
            [
                home.path().join("g.cjs"),
                dir.path().join("a.cjs"),
                absolute
            ]
        );
        let twice = Pnpmfiles::from_names(
            &Folders::both(dir.path()),
            Some(vec!["a.cjs".into()]),
            Some("a.cjs".into()),
            true,
            None,
        )
        .unwrap();
        assert_eq!(twice.ordered(), [dir.path().join("a.cjs")]);
        // The list hooks run from is the list the checksum hashes, so a file
        // named twice is in it once.
        let repeated = Pnpmfiles::from_names(
            &Folders::both(dir.path()),
            Some(vec!["a.cjs".into(), "b.cjs".into(), "a.cjs".into()]),
            None,
            true,
            None,
        )
        .unwrap();
        assert_eq!(
            repeated.local,
            [dir.path().join("a.cjs"), dir.path().join("b.cjs")]
        );
        let missing = Pnpmfiles::from_names(
            &Folders::both(dir.path()),
            Some(vec!["missing.cjs".into()]),
            None,
            true,
            None,
        )
        .unwrap_err();
        assert_eq!(
            missing.to_string(),
            format!(
                "pnpmfile at \"{}\" is not found",
                dir.path().join("missing.cjs").display()
            )
        );
        assert!(
            Pnpmfiles::from_names(
                &Folders::both(dir.path()),
                None,
                Some("missing.cjs".into()),
                true,
                None
            )
            .is_err()
        );
    }

    /// `lockfileDir` takes the default pnpmfile with it, and the ones a project names
    /// unless pnpm 12 runs it.
    #[test]
    fn lockfile_dir_moves_the_pnpmfiles() {
        let _lock = default_gate_lock();
        let _gate = DefaultGateGuard::set(true);
        let named = PnpmfileFlags {
            local: Some("a.cjs".into()),
            global: Some("b.cjs".into()),
            ignore: None,
        };
        // A folder for each case: a process reads an `.npmrc` once.
        let run = |npmrc: &str, moves_named: bool| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("locks")).unwrap();
            for file in [PNPMFILE_CJS_NAME, "a.cjs", "b.cjs"] {
                std::fs::write(dir.path().join(file), "").unwrap();
                std::fs::write(dir.path().join("locks").join(file), "").unwrap();
            }
            std::fs::write(dir.path().join(".npmrc"), npmrc).unwrap();
            aube_util::update_engine_context(|c| {
                c.lockfile_dir_moves_named_pnpmfiles = moves_named;
            });
            let run = [PnpmfileFlags::default(), named.clone()].map(|flags| {
                let run = flags.resolve(dir.path(), &[]).unwrap().ordered();
                run.iter()
                    .map(|path| path.strip_prefix(dir.path()).unwrap())
                    .map(|path| path.to_string_lossy().replace('\\', "/"))
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            aube_util::update_engine_context(|c| c.lockfile_dir_moves_named_pnpmfiles = true);
            run
        };

        let setting = "lockfile-dir=./locks\n";
        let beside_the_lockfile = ["locks/.pnpmfile.cjs", "locks/b.cjs locks/a.cjs"];
        assert_eq!(run("", true), [".pnpmfile.cjs", "b.cjs a.cjs"]);
        assert_eq!(run(setting, true), beside_the_lockfile);
        let of_pnpm_12 = ["locks/.pnpmfile.cjs", "b.cjs a.cjs"];
        assert_eq!(run(setting, false), of_pnpm_12);
    }

    /// A non-pnpm embedder gates off the default and both settings; a path
    /// named on the command line still loads.
    #[test]
    fn the_gate_leaves_only_command_line_pnpmfiles() {
        let _lock = default_gate_lock();
        let _gate = DefaultGateGuard::set(false);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PNPMFILE_CJS_NAME), "").unwrap();
        std::fs::write(dir.path().join("a.cjs"), "").unwrap();
        std::fs::write(
            dir.path().join(".npmrc"),
            "pnpmfile=a.cjs\nglobal-pnpmfile=a.cjs\n",
        )
        .unwrap();
        let resolve = |flags: PnpmfileFlags| flags.resolve(dir.path(), &[]).unwrap();
        assert_eq!(resolve(PnpmfileFlags::default()), Pnpmfiles::default());
        let named = PnpmfileFlags {
            local: Some("a.cjs".into()),
            ..PnpmfileFlags::default()
        };
        assert_eq!(resolve(named).local, [dir.path().join("a.cjs")]);
    }

    /// `ignorePnpmfile` drops every pnpmfile, and `--ignore-pnpmfile[=BOOL]`
    /// outranks it in both directions.
    #[test]
    fn the_ignore_setting_yields_to_the_flag() {
        let _lock = default_gate_lock();
        let _gate = DefaultGateGuard::set(true);
        let project = |npmrc: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package.json"), "{}").unwrap();
            std::fs::write(dir.path().join(".npmrc"), npmrc).unwrap();
            std::fs::write(dir.path().join(PNPMFILE_CJS_NAME), "").unwrap();
            dir
        };
        let run = |dir: &tempfile::TempDir, ignore: Option<bool>| {
            let flags = PnpmfileFlags {
                ignore,
                ..PnpmfileFlags::default()
            };
            flags.resolve(dir.path(), &[]).unwrap().ordered().len()
        };
        let plain = project("");
        assert_eq!(run(&plain, None), 1);
        assert_eq!(run(&plain, Some(true)), 0);
        let ignored = project("ignore-pnpmfile=true\n");
        assert_eq!(run(&ignored, None), 0);
        assert_eq!(run(&ignored, Some(false)), 1);
    }

    /// Node cannot dereference a Windows verbatim path — the shim's
    /// `path.resolve()` mangles the `\\?\` prefix and the `require` dies with
    /// `EISDIR … lstat 'C:'`. A caller whose project root was canonicalized
    /// hands one of these in, so every resolved path is the plain form.
    #[cfg(windows)]
    #[test]
    fn resolved_paths_are_never_windows_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PNPMFILE_CJS_NAME), "").unwrap();
        std::fs::write(dir.path().join("hooks.cjs"), "").unwrap();
        // Strip before prepending: whether the temp dir arrives plain or
        // already verbatim, this names the same directory rather than the
        // unopenable `\\?\\\?\C:\…` a blind prefix would build.
        let plain_dir = aube_util::path::strip_verbatim_prefix(dir.path());
        let verbatim = PathBuf::from(format!(r"\\?\{}", plain_dir.display()));
        let default =
            Pnpmfiles::from_names(&Folders::both(&verbatim), None, None, true, None).unwrap();
        let named = Pnpmfiles::from_names(
            &Folders::both(&verbatim),
            Some(vec!["hooks.cjs".into()]),
            Some("hooks.cjs".into()),
            true,
            None,
        )
        .unwrap();
        let found: Vec<PathBuf> = default
            .ordered()
            .into_iter()
            .chain(named.ordered())
            .collect();
        assert_eq!(found.len(), 2, "the files exist under both spellings");
        for path in found {
            assert!(
                !path.to_string_lossy().starts_with(r"\\?\"),
                "a verbatim path reaches Node's require and fails there: {}",
                path.display()
            );
        }
    }

    /// True iff `node --version` exits 0. The `exports_hooks` tests gate
    /// on this so CI runners without node skip rather than fail.
    fn node_available() -> bool {
        std::process::Command::new(crate::runtime::internal_node_program())
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn exports_hooks_false_for_empty_pnpmfile() {
        if !node_available() {
            eprintln!("skipping: `node` not on PATH");
            return;
        }
        // pnpm's repro: an empty `.pnpmfile.cjs` exports no hooks, so no
        // pnpmfileChecksum is recorded.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(PNPMFILE_CJS_NAME);
        std::fs::write(&p, "").unwrap();
        assert!(!exports_hooks(&p).await.unwrap());
    }

    #[tokio::test]
    async fn exports_hooks_false_when_no_hooks_export() {
        if !node_available() {
            eprintln!("skipping: `node` not on PATH");
            return;
        }
        // A pnpmfile that exports an object but no `hooks` key must not
        // get a checksum either — file existence alone is not enough.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(PNPMFILE_CJS_NAME);
        std::fs::write(&p, "module.exports = { notHooks: 1 }\n").unwrap();
        assert!(!exports_hooks(&p).await.unwrap());
    }

    #[tokio::test]
    async fn exports_hooks_true_for_cjs_hooks_object() {
        if !node_available() {
            eprintln!("skipping: `node` not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(PNPMFILE_CJS_NAME);
        std::fs::write(
            &p,
            "module.exports = { hooks: { readPackage: (pkg) => pkg } }\n",
        )
        .unwrap();
        assert!(exports_hooks(&p).await.unwrap());
    }

    #[tokio::test]
    async fn exports_hooks_true_for_esm_default_hooks() {
        if !node_available() {
            eprintln!("skipping: `node` not on PATH");
            return;
        }
        // `.mjs` with a default export carrying hooks — the shared loader
        // unwraps `default`, matching the hook-execution path.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(PNPMFILE_MJS_NAME);
        std::fs::write(
            &p,
            "export default { hooks: { readPackage(pkg) { return pkg } } }\n",
        )
        .unwrap();
        assert!(exports_hooks(&p).await.unwrap());
    }

    fn block(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The hook sees pnpm's spelling of a dependency value; the graph
    /// stores its own. Anything the hook did not touch has to come back
    /// carrying the GRAPH's spelling, or the round-trip rewrites every
    /// non-registry dep into a form the linker cannot resolve.
    #[test]
    fn untouched_dependency_values_keep_the_graphs_spelling() {
        let mut current = block(&[("is-obj", "is-obj@url+f5ca9b17a622e185")]);
        let sent = block(&[("is-obj", "is-obj@https://codeload.example/tar.gz/abc")]);
        fold_block_edits(&mut current, &sent, &sent.clone());
        assert_eq!(
            current,
            block(&[("is-obj", "is-obj@url+f5ca9b17a622e185")]),
            "a value the hook left alone must not be rewritten into pnpm's spelling"
        );
    }

    /// An optional dependency is in the graph's `dependencies` map but is
    /// stripped out of the projected snapshot block, so it never reaches
    /// the hook. Adopting the returned map wholesale would delete it —
    /// silently, and only for packages that have one.
    #[test]
    fn a_dependency_absent_from_the_projection_survives() {
        let mut current = block(&[("left-pad", "1.0.0"), ("fsevents", "2.3.3")]);
        let sent = block(&[("left-pad", "1.0.0")]);
        fold_block_edits(&mut current, &sent, &sent.clone());
        assert_eq!(
            current,
            block(&[("left-pad", "1.0.0"), ("fsevents", "2.3.3")]),
            "an optional dep the projection never showed the hook must be left alone"
        );
    }

    #[test]
    fn hook_edits_are_applied_and_deletions_honored() {
        let mut current = block(&[("left-pad", "1.0.0"), ("dropped", "1.0.0")]);
        let sent = block(&[("left-pad", "1.0.0"), ("dropped", "1.0.0")]);
        let returned = block(&[("left-pad", "2.0.0"), ("added", "3.0.0")]);
        fold_block_edits(&mut current, &sent, &returned);
        assert_eq!(
            current,
            block(&[("left-pad", "2.0.0"), ("added", "3.0.0")]),
            "a changed value is taken verbatim, an added one inserted, a removed one dropped"
        );
    }

    /// The hook is keyed by pnpm's dep path; the graph is keyed by its own
    /// hashed one. Without the correspondence the edit lands nowhere and
    /// is reported as a phantom "added package" instead.
    #[test]
    fn package_edits_map_back_through_the_snapshot_keys() {
        let pnpm_key = "is-obj@https://codeload.example/tar.gz/abc";
        let graph_key = "is-obj@url+f5ca9b17a622e185";

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.packages.insert(
            graph_key.to_string(),
            aube_lockfile::LockedPackage {
                name: "is-obj".to_string(),
                version: "2.0.0".to_string(),
                dependencies: block(&[("left-pad", "1.0.0")]),
                ..Default::default()
            },
        );

        let sent = serde_json::json!({
            "packages": { pnpm_key: { "dependencies": { "left-pad": "1.0.0" } } }
        });
        let returned = serde_json::json!({
            "packages": { pnpm_key: { "dependencies": { "left-pad": "2.0.0" } } }
        });
        let keys = BTreeMap::from([(pnpm_key.to_string(), graph_key.to_string())]);

        apply_hook_result(&sent, &returned, &keys, &mut graph);
        assert_eq!(
            graph.packages[graph_key].dependencies,
            block(&[("left-pad", "2.0.0")]),
            "the hook's edit under pnpm's key must reach the graph's own entry"
        );
    }
}
