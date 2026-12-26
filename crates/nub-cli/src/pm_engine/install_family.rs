//! Install family — dependency-graph mutation and linking through the
//! embedded aube engine. Live verbs: `nub install` / `nub ci` (natives on
//! nub's own top-level parser,
//! slice 2) plus the registry-dispatched `add`, `remove`, `update`, `link`,
//! `unlink`, `import`, `prune`, `dedupe`, `rebuild`, `fetch`,
//! `approve-builds`, `ignored-builds`, `dlx`, `create` (the dlx sugar), and
//! the patch workflow (`patch`, `patch-commit`, `patch-remove`).
//!
//! Deliberately excluded (honest per-verb errors in [`run_verb`], not
//! backlog): `recursive` (no meta-verb — its nested legs overlap nub's
//! reserved runner surface; the per-verb `-r`/`--filter` flags cover the
//! fanout), `clean`/`purge` (nub doesn't delete node_modules for you, and
//! their script-override semantics delegate to the *engine's* `run`,
//! colliding with the reserved script runner), `deploy` (not yet wired).
//! `init` is excluded one level up — it's nub-reserved and never enters the
//! engine registry (pm_engine module doc).
//!
//! # Wiring shape (registry verbs)
//!
//! Each verb parses its argv with **aube's own `usage_rs::Args` type** (full
//! upstream flag fidelity, zero hand-mirrored structs) plus
//! [`EngineGlobals`] — the subset of aube's global flags nub honors at the
//! verb position (`-C/--dir`, `-r`, `-F/--filter`, `--filter-prod`,
//! `--fail-if-no-match`, `--include-workspace-root`). It then builds the
//! shared [`super::EngineSession`] (chdir → lockfile detection → embedder
//! preflight → runtime), applies the write-tier policy, runs the
//! `aube::commands::<verb>::run` entry on the session runtime, and routes
//! every failure through [`super::present`] (brand rewrite + the engine's
//! own exit-code table). `--help` and usage errors are settled by the parser
//! at the nub layer; the rendered text also flows through the rewrite.
//!
//! # Write-tier policy (yarn gate)
//!
//! aube's yarn.lock *write* fidelity is unproven, so anything that would
//! mutate `yarn.lock` (classic or berry) is refused. The gate keys on the
//! session's RESOLVED identity (declared-first, see
//! `super::resolve_identity_walk_up`), so it also covers a Yarn project with
//! no yarn.lock yet (declared, or a `.yarnrc.yml` beside its manifest) —
//! there each verb below would *create* the gated file, and refuses with a
//! remedy that also names `nub pm use nub` (`refuse_fresh_yarn`); verbs that
//! never write the project lockfile proceed. With a yarn.lock:
//! `install`/`ci` gate on drift or explicit-rewrite flags
//! (frozen-satisfiable installs proceed — reads never rewrite);
//! `add`/`remove`/`update` re-resolve by definition and are refused
//! outright (their `--global` forms never touch the project lockfile and
//! proceed); `dedupe` is refused except `--check` (which writes nothing);
//! `patch-commit`/`patch-remove` chain into a prefer-frozen install that
//! only rewrites on drift, so they gate exactly like `install` does
//! (drifted yarn.lock ⇒ refuse; satisfiable ⇒ proceed, no write). The
//! non-lockfile-writing verbs (`prune`, `rebuild`, `fetch`, `link`,
//! `unlink`, `approve-builds`, `ignored-builds`, `dlx`, `import`, `patch`)
//! are not gated — `import` *reads* yarn.lock and writes nub's own
//! pnpm-lock.yaml (and deliberately skips the session's identity errors:
//! it must keep working in the contradicted states it cleans up).
//!
//! # nub-side divergences from aube's dispatch (each deliberate)
//!
//! - **`import` is reimplemented at the nub layer** over aube-lockfile's
//!   public API (`parse_for_import` + `write_lockfile_as(Pnpm)`): upstream's
//!   `commands::import::run` hardcodes `aube-lock.yaml` as the target, which
//!   would drop an aube-branded lockfile into the user's project and print
//!   its name. nub's canonical lockfile is `pnpm-lock.yaml`
//!   (`defaultLockfileFormat=pnpm`), so `nub import` converts *to pnpm*,
//!   like `pnpm import`. (Upstream fork item: an import target-format knob
//!   honoring `defaultLockfileFormat` would let this fold back into the
//!   engine entry.) Approximations vs upstream: no project-file lock during
//!   the write (`take_project_lock` is crate-private; the write itself is
//!   atomic), and the manifest root is a bounded package.json walk-up.
//! - **`dlx` with no command / leading `--help`** renders nub-side help: the
//!   engine's internal help path prints aube's own CLI help (the trailing
//!   var-arg swallows `--help` before the parser can settle it).
//! - **`patch` stdout and `unlink` stderr are fd-captured**
//!   ([`super::with_fd_captured`]) and re-emitted through the rewrite: those
//!   verbs print branded hint lines (`` Run `aube install`… ``,
//!   `` run "aube patch-commit …" ``) via raw
//!   `println!`/`eprintln!` that bypass the report path. Capture is safe
//!   exactly there: no child processes and no progress UI. `approve-builds`
//!   is not captured: it runs build scripts in-process (see
//!   `run_approve_builds`).
//!
//! # KNOWN GAPS / residuals (documented, deliberate)
//!
//! - `link`/`unlink -g` use the engine's global-links registry under
//!   `<XDG_CACHE_HOME>/nub/pm/global-links`. `global_links_dir()` derives from
//!   `aube_store::dirs::cache_dir()`, so it follows the identity's
//!   `cache_namespace` but NOT a `cacheDir` override — relocating the cache
//!   leaves the global-links registry behind. Same shape as #643 on the
//!   `storeDir` axis: an override the settings-resolved consumers honor and a
//!   platform-default consumer does not.
//!   Printed paths name that directory truthfully; the rewrite preserves
//!   on-disk names by design.
//! - `dlx` propagates the child's exit code via `std::process::exit`
//!   inside the engine (no return through nub's exit path), and its scratch
//!   project uses the engine's `aube-dlx-*` tempdir prefix + `aube-dlx`
//!   manifest name (on-disk temp state, never printed on success).
//! - `approve-builds` writes the policy through the engine's workspace-yaml
//!   selection (fork toggles decide the created filename / package.json
//!   namespace — not this layer's concern).
//! - (resolved) The engine's node-gyp shim re-invokes `current_exe()` as
//!   `<exe> __node-gyp-bootstrap <dir>`; the fork exports the entry point
//!   and cli.rs intercepts the verb → `pm_engine::run_node_gyp_bootstrap`.
//! - (resolved) `patch-commit`'s binary-file skip warning is a raw eprintln
//!   the rewrite can't reach (the verb chains into a real install, so
//!   stderr fd-capture is unsafe there); the fork now prints
//!   `ua::product_name()` in it (vendor 781ac4e), so it reads `nub can't
//!   diff binary files`. The `.aube_patch_state.json` sidecar inside the
//!   edit parent is on-disk temp state, never printed.
//!
//! KNOWN APPROXIMATIONS (install/ci, from slice 2):
//! - (resolved) `frozenLockfile` and `preferFrozenLockfile` from `.npmrc` /
//!   workspace yaml are consulted when defaulting the frozen mode, through the
//!   `install::resolve_configured_frozen` seam (`FileSources` is still
//!   crate-private; the seam builds the `ResolveCtx` engine-side). An unset
//!   project still falls back to aube's env-aware default (CI ⇒ frozen, else
//!   prefer-frozen), so only a project that sets the key changes behavior.
//! - (resolved) The yarn gate now maps aube's frozen-drift failure by its
//!   stable `ERR_AUBE_OUTDATED_LOCKFILE` diagnostic code; the old message
//!   substring backstop is gone.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use aube::commands::install::{
    DepSelection, FrozenMode, FrozenOverride, InstallArgs, InstallOptions,
};
use aube::diagnostic::IntoDiagnostic as _;
use aube_lockfile::LockfileKind;
use aube_workspace::selector::EffectiveFilter;
use miette::{WrapErr as _, miette};

use super::min_release_age::{AgeGateFlags, HiddenAgeGateFlags, ResolveAgeFlags};
use super::platform_flags::{HiddenPlatformFlags, PlatformFlags};
use super::publish_family::{Parsed, separate_value_flags, verb_cli};
use super::{EngineSession, VerbSpec, present, stub_error, use_align};

/// Dispatcher for the family's registry verbs. `install`/`ci` never arrive
/// here — they are native verbs in cli.rs dispatching to [`run_install`] /
/// [`run_ci`] directly. The arms not yet wired fall through to the shared
/// stub error (verb + real-PM fallback).
pub(crate) fn run_verb(
    spec: &'static VerbSpec,
    typed: &str,
    args: &[String],
    pm_hint: &str,
) -> Result<i32> {
    match spec.canonical {
        "add" => run_add(typed, args),
        "remove" => run_remove(typed, args),
        "update" => run_update(typed, args),
        "import" => run_import(typed, args),
        "dedupe" => run_dedupe(typed, args),
        "prune" => run_prune(typed, args),
        "rebuild" => run_rebuild(typed, args),
        "fetch" => run_fetch(typed, args),
        "link" => run_link(typed, args),
        "unlink" => run_unlink(typed, args),
        "approve-builds" => run_approve_builds(typed, args),
        "ignored-builds" => run_ignored_builds(typed, args),
        "dlx" => run_dlx(typed, args),
        "create" => run_create(typed, args),
        "patch" => run_patch(typed, args),
        "patch-commit" => run_patch_commit(typed, args),
        "patch-remove" => run_patch_remove(typed, args),
        // Deliberate exclusions — each errors with an honest per-verb
        // message instead of dispatching (module doc has the reasons).
        "recursive" => Err(anyhow::anyhow!(
            "nub {typed}: not supported — nub has no recursive meta-verb.\n\
             \x20\x20Use the verb's own workspace flags instead: `nub -r <verb>` /\n\
             \x20\x20`nub <verb> -r` or `--filter <pattern>` (e.g. `nub run -r build`,\n\
             \x20\x20`nub update -r`)."
        )),
        "clean" | "purge" => Err(anyhow::anyhow!(
            "nub {typed}: not supported — nub does not delete node_modules for you.\n\
             \x20\x20Remove it directly (`rm -rf node_modules`) and reinstall with\n\
             \x20\x20`nub install`; `nub ci` does the clean + frozen install in one step."
        )),
        "deploy" => Err(anyhow::anyhow!(
            "nub {typed}: not yet supported — the engine's deploy (copy a workspace\n\
             \x20\x20package + its production deps into a self-contained directory) hasn't\n\
             \x20\x20been wired. For now: pnpm deploy"
        )),
        _ => Err(stub_error(typed, args, pm_hint)),
    }
}

// ───────────────────────── parse plumbing ──────────────────────────

// What nub adds to every install-family verb, parsed at the verb position (nub
// has no pre-verb engine flag surface): the subset of aube's *global* flags nub
// honors (`--dir`, the workspace selectors, the output flags), and the nub-own
// release-age and platform groups, whose spellings come from pnpm.
//
// Every verb ACCEPTS all of them, but a verb documents only the groups it
// consults. The `Hidden*` twins keep the other spellings parsing, out of
// `--help` and of the CLI reference: `nub fetch --filter app` fetches for the
// whole project, so listing `--filter` there would be a lie.
//
// Deliberately absent: `--workspace-root` (aube chdirs to the workspace
// root pre-dispatch; the helper is crate-private, and half-honoring the
// flag as filter-only would silently run against the wrong directory —
// the verb-level `-w/--workspace-root` on `add`/`remove` covers the use case),
// and diagnostic flags (`--diag*`, …).
// (Plain `//` comments: a rustdoc comment on a usage `Args` struct becomes
// the augmented command's `--help` about-text, clobbering the verb's own.)
macro_rules! engine_globals {
    ($name:ident, $filter:ty, $age:ty, $platform:ty) => {
        #[derive(Debug, Default, usage_rs::Args)]
        struct $name {
            /// Run as if started in this directory.
            #[usage(short = 'C', long = "dir", alias("cd", "prefix"), value_name = "DIR")]
            dir: Option<PathBuf>,
            #[usage(flatten)]
            filter: $filter,
            #[usage(flatten)]
            output: super::output::OutputFlags,
            #[usage(flatten)]
            age_gate: $age,
            #[usage(flatten)]
            platform: $platform,
        }

        impl $name {
            /// Publish before the verb runs: the engine reads both through
            /// process-global state, not through anything threaded into its args.
            fn publish(&self) {
                self.age_gate.apply();
                self.platform.apply();
            }
        }
    };
}

// Verbs that select workspace packages and install.
engine_globals!(
    EngineGlobals,
    WorkspaceFilterFlags,
    AgeGateFlags,
    PlatformFlags
);
// Verbs that install, always for the whole project.
engine_globals!(
    ProjectGlobals,
    HiddenFilterFlags,
    AgeGateFlags,
    PlatformFlags
);
// `dlx` and `create`: an install of their own, which starts without a lockfile.
engine_globals!(
    ScratchGlobals,
    HiddenFilterFlags,
    ResolveAgeFlags,
    PlatformFlags
);
// `rebuild`: builds what is installed, for the platform it is installed for.
engine_globals!(
    RebuildGlobals,
    WorkspaceFilterFlags,
    AgeGateFlags,
    HiddenPlatformFlags
);
// `fetch`: downloads what the lockfile holds, for every platform.
engine_globals!(
    FetchGlobals,
    HiddenFilterFlags,
    AgeGateFlags,
    HiddenPlatformFlags
);
// Verbs that select workspace packages and act on what is installed there.
engine_globals!(
    SelectionGlobals,
    WorkspaceFilterFlags,
    HiddenAgeGateFlags,
    HiddenPlatformFlags
);
// `import`: takes over the versions of another lockfile, for every platform, and
// looks up those that lockfile lacks.
engine_globals!(
    ImportGlobals,
    HiddenFilterFlags,
    ResolveAgeFlags,
    HiddenPlatformFlags
);
// Verbs that act on what is installed, always for the whole project.
engine_globals!(
    LocalGlobals,
    HiddenFilterFlags,
    HiddenAgeGateFlags,
    HiddenPlatformFlags
);

/// One `usage_rs::Cli` root per engine verb: aube's own args type flattened
/// beside the [`engine_globals`] group for what the verb consults. The doc
/// comment on each root is the command's description, in `--help` and in the
/// docs' CLI reference.
///
/// usage's derive rejects generic structs, so the former hand-built
/// `clap::Command` (and the `A: ClapArgs` parse that went with it) becomes a
/// concrete root per verb. The command NAME is still the spelling the user
/// typed — `publish_family`'s `verb_cli` publishes it as the root's runtime
/// identity, so usage and errors read `nub add …`, never the engine's name.
/// `$spec` is the portable literal the emitted spec carries.
///
/// The engine args come FIRST so `--help` lists the verb's own flags ahead of
/// the nub globals, matching the augment order the clap build used.
macro_rules! install_cli {
    ($(#[$($doc:tt)*])* $name:ident, $spec:tt, $engine:ty, $globals:ty) => {
        crate::pm_engine::publish_family::verb_cli! {
            $(#[$($doc)*])*
            $name, $spec, {
                #[usage(flatten)]
                args: $engine,
                #[usage(flatten)]
                globals: $globals,
            }
        }
    };
}

/// Parse one verb's argv, or early-return the settled exit code.
///
/// Help → stdout exit 0; usage error → stderr exit
/// [`aube_codes::exit::EXIT_CLI_USAGE`], matching the engine's own exit
/// table. Both texts flow through the help-grade rewrite (brand pass + the
/// config-vocabulary map — help describes nub's configured contract, see
/// [`present::rewrite_help`]).
macro_rules! parse_or_return {
    ($root:ident, $typed:expr, $args:expr) => {
        match $root::parse_argv(&format!("nub {}", $typed), $args) {
            Parsed::Ok(cli) => {
                cli.globals.publish();
                (cli.globals, cli.args)
            }
            Parsed::Exit(code) => return Ok(code),
        }
    };
}

install_cli! {
    /// Add packages to the project.
    AddCli, "nub add", aube::commands::add::AddArgs, EngineGlobals
}
install_cli! {
    /// Remove packages from the project.
    RemoveCli, "nub remove", aube::commands::remove::RemoveArgs, EngineGlobals
}
install_cli! {
    /// Update packages to the newest versions their ranges allow.
    UpdateCli, "nub update", aube::commands::update::UpdateArgs, EngineGlobals
}
install_cli! {
    /// Convert another package manager's lockfile to `pnpm-lock.yaml`.
    ImportCli, "nub import", aube::commands::import::ImportArgs, ImportGlobals
}
install_cli! {
    /// Remove duplicate package versions from the lockfile.
    DedupeCli, "nub dedupe", aube::commands::dedupe::DedupeArgs, ProjectGlobals
}
install_cli! {
    /// Remove packages from `node_modules` that the project doesn't need. If it has changed since
    /// the last install, this installs first.
    PruneCli, "nub prune", aube::commands::prune::PruneArgs, SelectionGlobals
}
install_cli! {
    /// Run the approved build scripts of installed packages again.
    RebuildCli, "nub rebuild", aube::commands::rebuild::RebuildArgs, RebuildGlobals
}
install_cli! {
    /// Download the lockfile's packages into the store without installing them.
    FetchCli, "nub fetch", aube::commands::fetch::FetchArgs, FetchGlobals
}
install_cli! {
    /// Link a local package into the project, or register it for linking.
    LinkCli, "nub link", aube::commands::link::LinkArgs, LocalGlobals
}
install_cli! {
    /// Remove linked packages.
    UnlinkCli, "nub unlink", aube::commands::unlink::UnlinkArgs, SelectionGlobals
}
install_cli! {
    /// Approve dependencies' build scripts and run them.
    ApproveBuildsCli, "nub approve-builds",
    aube::commands::approve_builds::ApproveBuildsArgs, ProjectGlobals
}
install_cli! {
    /// List the dependencies whose build scripts were skipped.
    IgnoredBuildsCli, "nub ignored-builds",
    aube::commands::ignored_builds::IgnoredBuildsArgs, LocalGlobals
}
install_cli! {
    /// Fetch a package and run its binary without installing it.
    DlxCli, "nub dlx", aube::commands::dlx::DlxArgs, ScratchGlobals
}
install_cli! {
    /// Create a project from a `create-*` package.
    CreateCli, "nub create", aube::commands::create::CreateArgs, ScratchGlobals
}
install_cli! {
    /// Extract an installed package into a directory for editing.
    PatchCli, "nub patch", aube::commands::patch::PatchArgs, LocalGlobals
}
crate::pm_engine::publish_family::verb_cli! {
    /// Save the edits made to a package extracted by `nub patch`.
    PatchCommitCli, "nub patch-commit", {
        #[usage(flatten)]
        args: aube::commands::patch_commit::PatchCommitArgs,
        // pnpm takes `-w` on every command. It stays off the shared globals
        // because `add -w` and friends would then accept it and act on the
        // member instead of the root. A no-op, so hidden: the patch is always
        // written at the workspace root `nub patch` recorded.
        #[usage(short = 'w', long, hide)]
        workspace_root: bool,
        #[usage(flatten)]
        globals: ProjectGlobals,
    }
}
install_cli! {
    /// Delete saved patches and reinstall the original packages.
    PatchRemoveCli, "nub patch-remove",
    aube::commands::patch_remove::PatchRemoveArgs, ProjectGlobals
}

// The `dlx` help surface, which is NOT the `dlx` parse surface: `--node` is
// nub's own and comes off argv before the parse (`take_dlx_node_flag`), so it
// has no derive-level home on `DlxArgs`. Declared here purely so the
// documented surface matches the real one — putting it on `DlxCli` instead
// would let the parser claim a post-command `--node` that belongs to the
// fetched tool.
verb_cli! {
    /// Fetch a package and run its binary without installing it.
    DlxHelpCli, "nub dlx", {
        #[usage(flatten)]
        args: aube::commands::dlx::DlxArgs,
        #[usage(flatten)]
        globals: ScratchGlobals,
        /// Run on plain Node, without Nub's augmentation.
        #[usage(long)]
        node: bool,
    }
}

#[cfg(test)]
pub(crate) fn dlx_help_spec() -> &'static usage_rs::spec::Spec<'static> {
    DlxHelpCli::spec()
}

/// Apply the forwarded output flags (`--reporter`/`--silent`/`--loglevel`) for
/// the duration of `f`, then restore. The returned [`output::OutputGuard`] is
/// held only across `f` (the engine run) and dropped before the caller's
/// `finish`/`finish_code` — so under `--silent` the progress/summary written
/// during the run is suppressed while a final error report still reaches the
/// real stderr. The progress-mode and log-level side effects persist (harmless
/// once the command is done).
fn with_output<T>(output: &super::output::OutputFlags, f: impl FnOnce() -> T) -> T {
    let _guard = output.apply();
    f()
}

/// Run an engine future to completion under the forwarded output flags, then
/// map its result to nub's exit contract via [`finish`]. The output guard is
/// dropped before `finish`, so errors print even under `--silent`.
fn finish_quieted(
    output: &super::output::OutputFlags,
    session: &EngineSession,
    fut: impl std::future::Future<Output = miette::Result<()>>,
) -> Result<i32> {
    finish(with_output(output, || session.runtime.block_on(fut)))
}

/// [`finish_quieted`] for engine verbs that return an explicit exit code.
fn finish_code_quieted(
    output: &super::output::OutputFlags,
    session: &EngineSession,
    fut: impl std::future::Future<Output = miette::Result<Option<i32>>>,
) -> Result<i32> {
    finish_code(with_output(output, || session.runtime.block_on(fut)))
}

/// Map an engine result to nub's exit contract: success → 0, failure →
/// rendered through the presentation layer + the engine's exit table.
fn finish(result: miette::Result<()>) -> Result<i32> {
    Ok(Exit::of(result.map(|()| None)).code)
}

/// Same exit contract as [`finish`], for engine verbs that return an
/// explicit exit code (`process-exit-sweep`): `Some(code)` is the engine's
/// chosen code, `None` is plain success (0), `Err` renders via the
/// presentation layer + the engine's exit table.
fn finish_code(result: miette::Result<Option<i32>>) -> Result<i32> {
    Ok(Exit::of(result).code)
}

/// A tree-materializing verb's exit code, and whether it left the tree
/// complete.
#[derive(Clone, Copy)]
struct Exit {
    code: i32,
    /// True on success, and on unapproved build scripts under
    /// `strictDepBuilds`: like pnpm, the engine raises that only after
    /// linking, the approved builds, the root hooks and the state write.
    settled: bool,
}

impl Exit {
    fn of(result: miette::Result<Option<i32>>) -> Self {
        match result {
            Ok(code) => {
                let code = code.unwrap_or(0);
                Self {
                    code,
                    settled: code == 0,
                }
            }
            Err(report) => Self {
                settled: report.code().is_some_and(|code| {
                    code.to_string() == aube_codes::errors::ERR_AUBE_IGNORED_BUILDS
                }),
                code: present::emit_report(&report),
            },
        }
    }

    /// The code the bookkeeping that describes a finished tree keys on —
    /// the engine stamp, the first-install `devEngines` stamp, Vite's
    /// `.modules.yaml`, recorded release-age exclusions. Each skips a failed
    /// verb, and a settled tree is not one.
    fn tree_code(self) -> i32 {
        if self.settled { 0 } else { self.code }
    }
}

/// [`finish_quieted`] for the verbs that materialize the tree.
fn finish_tree_quieted(
    output: &super::output::OutputFlags,
    session: &EngineSession,
    fut: impl std::future::Future<Output = miette::Result<Option<i32>>>,
) -> Exit {
    Exit::of(with_output(output, || session.runtime.block_on(fut)))
}

/// pnpm settles a `--filter` that selects no project before the command does
/// anything. `Some(code)` is that outcome, already reported: the caller skips
/// the command and every post-install step (the engine stamp, the Vite compat
/// writes, the `devEngines` stamp), since nothing was materialized.
fn settled_empty_selection(
    output: &super::output::OutputFlags,
    session: &EngineSession,
    filter: &EffectiveFilter,
    command: &str,
) -> Option<i32> {
    match with_output(output, || {
        aube::commands::empty_selection_noop(&session.cwd, filter, command)
    }) {
        Ok(false) => None,
        Ok(true) => Some(0),
        Err(report) => Some(present::emit_report(&report)),
    }
}

// ───────────────────────── wired verbs ──────────────────────────

/// Put the global bin directory on PATH after a successful global install.
///
/// Installing a package globally has exactly one purpose — running it by name —
/// so an install that leaves the directory unreachable has not done what was
/// asked. The engine has already warned and named the line; this wires it.
///
/// Deliberately narrow. It runs ONLY on a successful global install, only when
/// the directory is genuinely absent from PATH (after the move to the shared
/// user-binary directory that is already true for few systems), and it writes
/// through the marker-keyed path so a profile can never collect a second copy
/// of the block. A failure here is reported and swallowed: the packages are
/// installed either way, and an unwritable profile must not fail the install.
fn wire_global_bin_path(code: i32) {
    if code != 0 {
        return;
    }
    let Ok(layout) = aube::commands::global::GlobalLayout::resolve() else {
        return;
    };
    if aube::commands::global::dir_is_on_path(&layout.bin_dir) {
        return;
    }
    // Windows profile/registry editing is out of scope for v0 — the same call
    // `nub pm shim` makes (cli.rs, `run_pm_shim_install`). Without this, the
    // shell probe below finds no `SHELL`, falls back to the POSIX dialect, and
    // writes `export PATH=…` into a `.profile` that neither cmd.exe nor
    // PowerShell reads — then reports PATH configured. Printing the line is
    // honest; the silent POSIX write is worse than either doing it properly or
    // not doing it at all.
    if cfg!(windows) {
        eprintln!(
            "  PATH: add {} to your PATH (PATH editing isn't automated on Windows yet)",
            layout.bin_dir.display()
        );
        return;
    }
    match nub_core::pm::shim::add_global_bin_path_block(&layout.bin_dir) {
        Ok(nub_core::pm::shim::ProfileOutcome::Added(p)) => {
            eprintln!(
                "  PATH: added {} to {}",
                layout.bin_dir.display(),
                p.display()
            );
            eprintln!("  Restart your shell, or source that file, to pick it up.");
        }
        Ok(nub_core::pm::shim::ProfileOutcome::Rewritten(p)) => {
            eprintln!(
                "  PATH: updated the nub global bin entry in {} to {} — restart \
                 your shell, or source that file, to pick it up.",
                p.display(),
                layout.bin_dir.display()
            );
        }
        // The line is in a profile this shell reads, but the CURRENT shell has
        // not sourced it — otherwise the on-PATH check above would have
        // returned. Say what to do about the session in hand.
        Ok(nub_core::pm::shim::ProfileOutcome::AlreadyPresent(p)) => {
            eprintln!(
                "  PATH: {} is already configured in {} — restart your shell, \
                 or source that file, to pick it up.",
                layout.bin_dir.display(),
                p.display()
            );
        }
        // No profile this shell reads could be written. This is the ONLY path
        // that asks the user to do it by hand, which is why the engine no
        // longer prints a remediation of its own.
        Ok(nub_core::pm::shim::ProfileOutcome::Manual { line }) => {
            eprintln!(
                "warning: {} is not on PATH, so the commands just installed will \
                 not run.\n  No shell profile could be written — add this line \
                 yourself:\n    {line}",
                layout.bin_dir.display()
            );
        }
        // The bin dir is in the temp directory (a scratch XDG_DATA_HOME, say) and
        // the profiles are not; recording it would leave a PATH entry to a
        // directory that is about to disappear. See `ProfileOutcome::Ephemeral`.
        Ok(nub_core::pm::shim::ProfileOutcome::Ephemeral { line }) => {
            eprintln!(
                "  PATH: {} is in the temporary directory, so it was not added to a shell \
                 profile. For this session only, run:\n    {line}",
                layout.bin_dir.display()
            );
        }
        Err(e) => eprintln!("warning: could not update your shell profile: {e}"),
    }
}

/// The session for a verb with a global form. The global form installs or links
/// into a directory nub owns, so the CWD project must not shape it
/// ([`super::engine_session_global_install`]).
fn session_for(global: bool, dir: Option<&Path>) -> Result<EngineSession> {
    if global {
        super::engine_session_global_install(dir)
    } else {
        super::engine_session(dir)
    }
}

/// Stamp the project's tree with the engine it was built for, unless the
/// session was detached and built none of it.
fn record_engine(session: &EngineSession, code: i32) {
    if !session.detached {
        crate::install_engine::record(&session.root, code);
    }
}

/// Record the run's age-gated fallback picks in the project's config, unless
/// the session was detached: its lockfile is nub's own, and no other package
/// manager reads it.
fn persist_release_age(
    session: &EngineSession,
    success: bool,
    output: &super::output::OutputFlags,
) {
    if !session.detached {
        super::min_release_age::persist(&session.root, success, output);
    }
}

fn run_add(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(AddCli, typed, args);
    // Before `engine_session`, for the reason `run_install` does it — and
    // this is also the path `nub install <pkg> --pnpmfile <p>` lands on.
    if verb.pnpmfile.is_some() || verb.global_pnpmfile.is_some() || verb.ignore_pnpmfile.is_some() {
        super::note_explicit_pnpmfile_choice();
    }
    if verb.lockfile_only {
        super::note_project_lockfile_is_named();
    }
    let session = session_for(verb.global, globals.dir.as_deref())?;
    if let Some(code) = settled_empty_selection(
        &globals.output,
        &session,
        &globals.filter.effective_filter(),
        "add",
    ) {
        return Ok(code);
    }
    if !verb.global && yarn_detected(&session) {
        refuse_fresh_yarn(typed, &session, &yarn_remedy("add", &verb.packages))?;
        return Err(yarn_gate_error(
            typed,
            "adding a dependency re-resolves and rewrites yarn.lock",
            &yarn_remedy("add", &verb.packages),
        ));
    }
    // Read before the move: `run` consumes `verb`.
    let is_global = verb.global;
    super::min_release_age::arm();
    let exit = finish_tree_quieted(&globals.output, &session, async {
        aube::commands::add::run(verb, globals.filter.effective_filter())
            .await
            .map(|()| None)
    });
    let code = exit.tree_code();
    persist_release_age(&session, code == 0, &globals.output);
    if is_global {
        wire_global_bin_path(code);
    }
    stamp_if_virgin(&session, code);
    record_engine(&session, code);
    // `nub add vite` (or adding any dep to a vite project) changes the graph;
    // refresh `.modules.yaml` + the < 8.1 patch. Note: a FIRST `nub add vite`
    // can't have disk-materialized vite yet (the manifest didn't declare it at
    // settings time), so Unit A applies immediately (≥ 8.1) and the < 8.1 dist
    // patch lands on the next `nub install` once vite is a declared direct dep.
    apply_vite_compat(&session, code);
    Ok(exit.code)
}

fn run_remove(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(RemoveCli, typed, args);
    if verb.lockfile_only {
        super::note_project_lockfile_is_named();
    }
    let session = session_for(verb.global, globals.dir.as_deref())?;
    if let Some(code) = settled_empty_selection(
        &globals.output,
        &session,
        &globals.filter.effective_filter(),
        "remove",
    ) {
        return Ok(code);
    }
    if !verb.global && yarn_detected(&session) {
        refuse_fresh_yarn(typed, &session, &yarn_remedy("remove", &verb.packages))?;
        return Err(yarn_gate_error(
            typed,
            "removing a dependency rewrites yarn.lock",
            &yarn_remedy("remove", &verb.packages),
        ));
    }
    super::min_release_age::arm();
    let exit = finish_tree_quieted(&globals.output, &session, async {
        aube::commands::remove::run(verb, globals.filter.effective_filter())
            .await
            .map(|()| None)
    });
    persist_release_age(&session, exit.tree_code() == 0, &globals.output);
    stamp_if_virgin(&session, exit.tree_code());
    record_engine(&session, exit.tree_code());
    Ok(exit.code)
}

fn run_update(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(UpdateCli, typed, args);
    // Same ordering requirement as `run_install` / `run_add`.
    if verb.pnpmfile.is_some() || verb.global_pnpmfile.is_some() || verb.ignore_pnpmfile.is_some() {
        super::note_explicit_pnpmfile_choice();
    }
    if verb.lockfile_only {
        super::note_project_lockfile_is_named();
    }
    let session = session_for(verb.global, globals.dir.as_deref())?;
    if let Some(code) = settled_empty_selection(
        &globals.output,
        &session,
        &globals.filter.effective_filter(),
        "update",
    ) {
        return Ok(code);
    }
    if !verb.global && yarn_detected(&session) {
        let dir = &session
            .detected
            .as_ref()
            .expect("yarn implies detection")
            .dir;
        let classic = yarn_runs_classic(dir);
        let remedy = yarn_update_remedy(classic, verb.latest, &verb.packages);
        // With no yarn.lock yet, an in-range update is the first install, and
        // Classic's `upgrade` refuses to run before one. One command per line:
        // Windows PowerShell 5.1 has no `&&`.
        let fresh_remedy = match (verb.latest, classic) {
            (false, _) => "yarn install".to_string(),
            (true, true) => format!("yarn install\n    {remedy}"),
            (true, false) => remedy.clone(),
        };
        refuse_fresh_yarn(typed, &session, &fresh_remedy)?;
        return Err(yarn_gate_error(
            typed,
            "updating dependencies re-resolves and rewrites yarn.lock",
            &remedy,
        ));
    }
    super::min_release_age::arm();
    let exit = finish_tree_quieted(
        &globals.output,
        &session,
        aube::commands::update::run(verb, globals.filter.effective_filter()),
    );
    let code = exit.tree_code();
    persist_release_age(&session, code == 0, &globals.output);
    stamp_if_virgin(&session, code);
    record_engine(&session, code);
    // `nub update` re-resolves; a vite bump can cross the 8.1 boundary, so
    // refresh `.modules.yaml` + the < 8.1 patch to match the new graph.
    apply_vite_compat(&session, code);
    Ok(exit.code)
}

fn run_dedupe(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(DedupeCli, typed, args);
    let session = super::engine_session(globals.dir.as_deref())?;
    // `--check` writes nothing (diff + exit code only) and stays usable on
    // yarn projects; a real dedupe re-resolves and rewrites the lockfile.
    if !verb.check && yarn_detected(&session) {
        refuse_fresh_yarn(typed, &session, "yarn install")?;
        return Err(yarn_gate_error(
            typed,
            "deduping re-resolves and rewrites yarn.lock",
            "yarn dedupe",
        ));
    }
    super::min_release_age::arm();
    let exit = finish_tree_quieted(&globals.output, &session, async {
        aube::commands::dedupe::run(verb).await.map(|()| None)
    });
    persist_release_age(&session, exit.tree_code() == 0, &globals.output);
    Ok(exit.code)
}

fn run_prune(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, mut verb) = parse_or_return!(PruneCli, typed, args);
    let session = super::engine_session(globals.dir.as_deref())?;
    let filter = globals.filter.effective_filter();
    let outdated = match aube::commands::prune::outdated(&verb, &filter) {
        Ok(outdated) => outdated,
        Err(report) => return Ok(present::emit_report(&report)),
    };
    // Unapproved build scripts fail an install that is complete.
    let mut code = 0;
    if let Some(outdated) = outdated {
        with_output(&globals.output, || {
            let reason = present::rewrite(&outdated.reason);
            eprintln!("nub: {reason}. Running `nub install` first.");
        });
        let filter = match outdated.projects {
            Some(filter) => WorkspaceFilterFlags {
                filter,
                ..Default::default()
            },
            None => globals.filter,
        };
        let flags = InstallFlags {
            prod: outdated.dep_selection.prod_only(),
            dev: outdated.dep_selection.dev_only(),
            no_optional: outdated.dep_selection.skip_optional(),
            ignore_scripts: verb.ignore_scripts,
            stays_in_project: true,
            filter,
            output: globals.output,
            ..Default::default()
        };
        let exit = install_in(&session, flags)?;
        if exit.tree_code() != 0 {
            return Ok(exit.code);
        }
        code = exit.code;
        verb.installed = true;
    }
    let run = aube::commands::prune::run(verb, filter);
    let pruned = finish_quieted(&globals.output, &session, run)?;
    Ok(if pruned == 0 { code } else { pruned })
}

fn run_rebuild(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(RebuildCli, typed, args);
    let session = super::engine_session(globals.dir.as_deref())?;
    finish_quieted(
        &globals.output,
        &session,
        aube::commands::rebuild::run(verb, globals.filter.effective_filter()),
    )
}

fn run_fetch(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(FetchCli, typed, args);
    let session = super::engine_session(globals.dir.as_deref())?;
    finish_quieted(&globals.output, &session, aube::commands::fetch::run(verb))
}

fn run_link(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(LinkCli, typed, args);
    // Bare `link` registers the current package in the global-links registry;
    // only `link <pkg>` writes the project's `node_modules`.
    let session = session_for(verb.package.is_none(), globals.dir.as_deref())?;
    finish_quieted(&globals.output, &session, aube::commands::link::run(verb))
}

fn run_unlink(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(UnlinkCli, typed, args);
    let session = session_for(verb.global, globals.dir.as_deref())?;
    // The unlink-all path ends with a raw `` Run `aube install` … `` hint
    // on stderr; capture + rewrite (no children, no progress UI here). Under
    // `--silent` the output guard redirects stderr, suppressing the reprint.
    let result = with_output(&globals.output, || {
        let (result, captured) = super::with_fd_captured(2, || {
            session.runtime.block_on(aube::commands::unlink::run(
                verb,
                globals.filter.effective_filter(),
            ))
        });
        eprint!("{}", present::rewrite(&captured));
        result
    });
    finish(result)
}

fn run_approve_builds(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(ApproveBuildsCli, typed, args);
    let session = session_for(verb.global, globals.dir.as_deref())?;
    // No fd capture: the engine's remaining prints brand through
    // `prog()`/`cmd()` (already profile-aware), and the verb now runs the
    // approved packages' build scripts in-process — buffering fd 1 for the
    // whole call would hold back live script output until the end, reading
    // as a hang during long native builds. Same shape as `run_rebuild`.
    finish_quieted(
        &globals.output,
        &session,
        aube::commands::approve_builds::run(verb),
    )
}

fn run_ignored_builds(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(IgnoredBuildsCli, typed, args);
    let session = session_for(verb.global, globals.dir.as_deref())?;
    finish_quieted(
        &globals.output,
        &session,
        aube::commands::ignored_builds::run(verb),
    )
}

/// Every `dlx` flag that consumes its value from the following argv token.
///
/// This is read off the very tables `run_dlx` parses against, so a
/// value-taking field added to `DlxArgs`, [`EngineGlobals`], or
/// [`super::output::OutputFlags`] cannot make `--node` stop scanning early.
/// `require_equals` flags intentionally stay out: their next token is a
/// positional (or a parse error), never their value.
fn dlx_separate_value_flags() -> &'static [String] {
    static FLAGS: OnceLock<Vec<String>> = OnceLock::new();
    FLAGS.get_or_init(|| separate_value_flags(DlxCli::command()))
}

/// Split nub's own `--node` off a `dlx`/`x` argv → `(compat_mode, rest)`.
///
/// It has to come off BEFORE the parse: `DlxArgs.params` is a greedy trailing
/// positional (`double_dash = "automatic"`), so an unrecognized leading flag
/// does not error — it
/// becomes the command positional and dlx asks the registry for a package
/// named `--node` (and swallows any `-p` behind it). Only a `--node` in the
/// flag region, before the command, is nub's; after the command the token is
/// the fetched tool's and forwards verbatim — the three-position rule
/// `split_subcommand_argv` already applies to `nubx`, this command's other
/// spelling.
fn take_dlx_node_flag(args: &[String]) -> (bool, Vec<String>) {
    let mut compat = false;
    let mut kept = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--node" {
            compat = true;
            i += 1;
            continue;
        }
        if !arg.starts_with('-') || arg == "--" {
            break;
        }
        kept.push(arg.clone());
        i += 1;
        if dlx_separate_value_flags().contains(arg) && i < args.len() {
            kept.push(args[i].clone());
            i += 1;
        }
    }
    kept.extend(args[i..].iter().cloned());
    (compat, kept)
}

fn run_dlx(typed: &str, args: &[String]) -> Result<i32> {
    // `nub --node dlx <tool>` and `nub dlx --node <tool>` both land here as
    // `--node` in the flag region: `leading::command_first` moves an
    // option written before the verb to just after it.
    let (compat_mode, args) = take_dlx_node_flag(args);
    let (globals, verb) = parse_or_return!(DlxCli, typed, &args);
    // Bare `nub dlx` / leading `--help`: the trailing var-arg swallowed the
    // flag, and the engine's internal help path would print *aube's* CLI
    // help. Render nub's own (the same surface we just parsed), rewritten.
    if verb.package.is_empty()
        && matches!(
            verb.params.first().map(String::as_str),
            None | Some("--help" | "-h")
        )
    {
        // `DlxHelpCli`, not `DlxCli`: `--node` is nub's, comes off argv before
        // the parse (`take_dlx_node_flag`), and has no derive-level home on
        // `DlxArgs`. It is declared on the help-only root so the documented
        // surface matches the real one — declaring it on the PARSE root would
        // let the parser claim a `--node` that belongs to the fetched tool.
        println!("{}", DlxHelpCli::long_help(&format!("nub {typed}")));
        return Ok(0);
    }
    // Transient fetch-and-run into a scratch project (see
    // `engine_session_scratch`): the CWD project neither blocks nor shapes it,
    // beyond the registry config `npx` would read there too.
    let session = super::engine_session_scratch(globals.dir.as_deref())?;
    // NOTE: on child failure the engine propagates the child's exit code via
    // std::process::exit — control does not return here on that path. Output
    // flags quiet the fetch; the run tool's own output is preserved (the
    // silencer registers the saved fd for child stderr).
    finish_code_quieted(
        &globals.output,
        &session,
        aube::commands::dlx::run_in(verb, None, crate::cli::dlx_child_env(compat_mode)),
    )
}

/// DLX fallback for the `nubx <tool> [args]` entry point: the bin was absent
/// from `node_modules/.bin`, so fetch it into a throwaway project and run it,
/// matching `npx` / `pnpm dlx`. Reuses the engine's `dlx` command end-to-end
/// (resolve → install into a scratch tempdir → exec the bin → drop the tempdir)
/// rather than reimplementing the fetch pipeline; the engine itself does a final
/// local-`.bin` recheck (a no-op here since the caller already missed) before
/// fetching, and resolves the project's Node pin via the user's cwd. We follow
/// `pnpm dlx` semantics deliberately: no interactive confirm-prompt — fetch+run.
///
/// `<tool>` is passed as the positional, so by default the engine derives the
/// actual bin name from the installed package's `bin` map when the command name
/// and package name differ (e.g. `@tanstack/cli` ships `tanstack`). nubx's own
/// flag handling already split off the bin; everything in `args` is forwarded to
/// the tool verbatim. The npx flags in `flags` steer the fetch: `-p`/`--package`
/// populates `DlxArgs.package` (the package(s) to fetch, with `<tool>` as the bin
/// to run from them) and `-q`/`--quiet` switches the engine's progress UI to
/// text mode.
/// Returns `(exit_code, fetched_ok)`. `fetched_ok` distinguishes "the tool was
/// resolved, installed, and executed" (engine `Ok` — whatever the tool's own exit
/// code) from "the fetch/install itself failed" (404 / resolution error /
/// binary-not-found — engine `Err`, surfaced here as a nonzero code). The consent
/// caller MUST gate its ledger write on `fetched_ok`: recording a failed fetch
/// would turn a one-time `y` on a not-yet-published spec into a permanent silent
/// run-grant that activates if the name is later (maliciously) published.
pub fn run_dlx_for_nubx(
    bin: &str,
    args: &[String],
    flags: &crate::cli::NubxDlxFlags,
    compat_mode: bool,
) -> Result<(i32, bool)> {
    if flags.quiet {
        // Same knob aube's own startup flips for `--silent`: drop the animated
        // progress UI to plain text so a `-q` fetch stays quiet.
        clx::progress::set_output(clx::progress::ProgressOutput::Text);
    }
    let verb = nubx_dlx_args(bin, args, flags);
    // Transient fetch-and-run (see `engine_session_scratch`): `nubx <tool>`
    // fetches a throwaway package and runs it, so a multi-lockfile project must
    // not raise ERR_NUB_LOCKFILE_AMBIGUOUS, the way npm/pnpm/bun's npx/dlx/bunx
    // don't, and the project's overrides do not apply.
    let session = super::engine_session_scratch(None)?;
    // `Ok` = fetched + ran (the tool's own code via Ok(Some(code)), success via
    // Ok(None)); `Err` = the fetch/install failed before the tool ran. We surface
    // the Err's report exactly as `finish_code` would, but also report the
    // success bit so the consent caller never records a failed fetch.
    match session.runtime.block_on(aube::commands::dlx::run_in(
        verb,
        None,
        crate::cli::dlx_child_env(compat_mode),
    )) {
        Ok(code) => Ok((code.unwrap_or(0), true)),
        Err(report) => Ok((present::emit_report(&report), false)),
    }
}

/// Build the `dlx` invocation for a `nubx <tool> [args]` fallback: `<tool>` is
/// the positional (so the engine derives the actual bin name from the package's
/// `bin` map, or runs it from `-p` packages) and `args` forward verbatim. The
/// dlx-only `-c` shell-mode and `--allow-build` are not in nubx's surface yet, so
/// they stay at their safe defaults — matching `npx <tool> [args]`.
fn nubx_dlx_args(
    bin: &str,
    args: &[String],
    flags: &crate::cli::NubxDlxFlags,
) -> aube::commands::dlx::DlxArgs {
    let mut params = Vec::with_capacity(args.len() + 1);
    params.push(bin.to_string());
    params.extend(args.iter().cloned());
    aube::commands::dlx::DlxArgs {
        params,
        shell_mode: false,
        package: flags.package.clone(),
        allow_build: Vec::new(),
        lockfile: Default::default(),
        network: Default::default(),
        virtual_store: Default::default(),
    }
}

fn run_create(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(CreateCli, typed, args);
    // Bare `nub create` / leading `--help`: the engine's internal help path
    // prints aube's own CLI help (CreateArgs collapses the template into a
    // trailing var-arg with the help flag disabled, so the parser never
    // settles it). Render nub's own surface instead, rewritten — same shape
    // as dlx.
    if matches!(
        verb.params.first().map(String::as_str),
        None | Some("--help" | "-h")
    ) {
        println!("{}", CreateCli::long_help(&format!("nub {typed}")));
        return Ok(0);
    }
    // Transient: `nub create` chains into dlx (fetch the create-* package and
    // run it), so it takes dlx's scratch session.
    let session = super::engine_session_scratch(globals.dir.as_deref())?;
    // The engine maps the template to its create-* package (foo → create-foo,
    // @scope/foo → @scope/create-foo) and chains into dlx; like dlx, on child
    // failure the engine propagates the exit code via std::process::exit.
    finish_code_quieted(&globals.output, &session, aube::commands::create::run(verb))
}

// ───────────────────────── patch workflow ──────────────────────────

fn run_patch(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(PatchCli, typed, args);
    let session = super::engine_session(globals.dir.as_deref())?;
    // The success message ends with `` run "aube patch-commit '<dir>'" `` via
    // raw println; capture + rewrite (no children, no progress UI here).
    let (result, captured) = super::with_fd_captured(1, || {
        with_output(&globals.output, || {
            session.runtime.block_on(aube::commands::patch::run(verb))
        })
    });
    print!("{}", present::rewrite(&captured));
    finish(result)
}

fn run_patch_commit(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, mut verb) = parse_or_return!(PatchCommitCli, typed, args);
    // The project is the one that `patch` recorded. Where this runs can be another
    // one: the edit directory itself has the package's own `package.json`.
    super::identity::register();
    let from = globals.dir.clone().unwrap_or_default();
    verb.edit_dir = std::path::absolute(from.join(&verb.edit_dir))?;
    let recorded = aube::commands::patch::read_state(&verb.edit_dir).ok();
    let project = recorded.and_then(|state| state.project).or(globals.dir);
    let session = super::engine_session(project.as_deref())?;
    patch_chained_install_yarn_gate(typed, &session)?;
    finish_quieted(
        &globals.output,
        &session,
        aube::commands::patch_commit::run(verb),
    )
}

fn run_patch_remove(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(PatchRemoveCli, typed, args);
    let session = super::engine_session(globals.dir.as_deref())?;
    patch_chained_install_yarn_gate(typed, &session)?;
    finish_quieted(
        &globals.output,
        &session,
        aube::commands::patch_remove::run(verb),
    )
}

/// `patch-commit` / `patch-remove` end by chaining into a prefer-frozen
/// install. On a satisfiable yarn.lock that install reads without writing;
/// on a drifted one it would re-resolve and rewrite yarn.lock — the same
/// state `nub install` gates on, refused with the same message shape.
fn patch_chained_install_yarn_gate(typed: &str, session: &EngineSession) -> Result<()> {
    if yarn_detected(session) {
        refuse_fresh_yarn(typed, session, "yarn install")?;
        let detected = session.detected.as_ref().expect("yarn implies detection");
        if let Some(reason) = yarn_drift_reason(&detected.dir) {
            return Err(yarn_gate_error(
                typed,
                &format!("the chained install would re-resolve a stale yarn.lock ({reason})"),
                "yarn install",
            ));
        }
    }
    Ok(())
}

// ───────────────────────── import (nub-side) ──────────────────────────

/// `nub import` — convert a foreign lockfile to `pnpm-lock.yaml` (nub's
/// canonical format), like `pnpm import`. Reimplemented over aube-lockfile's
/// public API; see the module doc for why the engine entry is unusable
/// (hardcoded `aube-lock.yaml` target).
fn run_import(typed: &str, args: &[String]) -> Result<i32> {
    let (globals, verb) = parse_or_return!(ImportCli, typed, args);
    // Upstream parity no-ops, kept so wrappers that pass them keep working:
    // import never chains into install (`--ignore-scripts`) and already
    // only writes the lockfile (`--lockfile-only`).
    let _ = (verb.ignore_scripts, verb.lockfile_only);
    // Deliberately NOT engine_session: its identity resolution errors on the
    // contradicted / multi-lockfile states import exists to clean up, and
    // import needs neither the runtime nor the layout policy — just the
    // chdir and the brand seams (registered before any engine read).
    super::apply_dir(globals.dir.as_deref())?;
    crate::cli::initialize_config_snapshot(false, false)?;
    super::engine_brand_preflight();
    match import_to_pnpm_lock(verb.force, &globals.output) {
        Ok(summary) => {
            // import writes no progress UI; the only output is this summary,
            // suppressed under `--silent` to match `pnpm import --silent`.
            if !globals.output.is_silent() {
                present::info(&summary);
            }
            Ok(0)
        }
        Err(report) => Ok(present::emit_report(&report)),
    }
}

fn import_to_pnpm_lock(force: bool, output: &super::output::OutputFlags) -> miette::Result<String> {
    let cwd = std::env::current_dir().into_diagnostic()?;
    let root = super::install_root(&cwd).ok_or_else(|| {
        miette!(
            "no package.json found in {} or any parent directory",
            cwd.display()
        )
    })?;
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json"))
        .map_err(miette::Report::new)
        .wrap_err("failed to read package.json")?;
    super::scope_config_to_import(&root).map_err(|e| miette!("{e:#}"))?;
    aube_util::update_engine_context(|c| c.lockfile_place = Some(super::moved_lockfile));

    // pnpm-lock.yaml is the *target*, never a source. An existing one is
    // moved aside for the parse (so detection falls through to the foreign
    // formats) and deleted on success / restored on failure — gated on
    // `--force`, mirroring upstream's existence check on its own target.
    let destinations = aube::commands::install::import_destinations(&root)?;
    let targets: Vec<PathBuf> = destinations
        .iter()
        .map(|dir| dir.join(aube_lockfile::pnpm_lock_filename(dir)))
        .collect();
    let shown = |target: &Path| {
        let target = aube_lockfile::on_disk(target);
        let path = target.strip_prefix(&root).unwrap_or(&target);
        path.display().to_string()
    };
    let taken = |target: &&PathBuf| {
        let target = aube_lockfile::on_disk(target);
        target.exists() && !use_align::locks_nothing(&target)
    };
    if let Some(target) = targets.iter().find(taken).filter(|_| !force) {
        return Err(miette!(
            "{} already exists\nRemove it first, or pass --force to overwrite",
            shown(target)
        ));
    }
    let mut replaced = ReplacedLockfiles::default();
    for target in &targets {
        replaced
            .set_aside(target)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to move {} aside", shown(target)))?;
    }

    let (mut graph, kind) = match aube_lockfile::parse_for_import(&root, &manifest) {
        Ok(pair) => pair,
        Err(aube_lockfile::Error::NotFound(_)) => {
            return Err(miette!(
                "no source lockfile found\n\
                 Expected one of: package-lock.json, npm-shrinkwrap.json, yarn.lock, bun.lock"
            ));
        }
        Err(e) => return Err(miette::Report::new(e)).wrap_err("failed to parse source lockfile"),
    };
    if kind == LockfileKind::YarnBerry
        && let Some(why) = aube_manifest::workspace::YarnCatalogs::load(&root).split_default_error()
    {
        return Err(miette!("{why}"));
    }
    if kind == LockfileKind::YarnBerry {
        aube::commands::install::refuse_yarn_patches(&root, &graph)?;
    }

    aube::commands::install::prepare_to_convert(&root, &mut graph, kind)?;
    let per_project = destinations.len() > 1;
    super::backfill_imported_graph(&mut graph, kind, LockfileKind::Pnpm, &root, per_project)
        .map_err(|e| present::carried(e).unwrap_or_else(|e| miette!("{e:#}")))?;

    let write = aube::commands::install::write_imported_lockfile;
    let written = write(&root, &graph, &destinations, LockfileKind::Pnpm)?;
    let replace = aube::commands::imported_versions::replace_refused_versions;
    super::min_release_age::arm();
    let refused = super::build_runtime()
        .map_err(|e| miette!("{e:#}"))?
        .block_on(replace(&root, &graph, &written))?;
    replaced.discard();
    super::min_release_age::persist(&root, true, output);
    let projects = match written.len() {
        1 => String::new(),
        n => format!(" in {n} projects"),
    };
    let refused = match refused.is_empty() {
        true => String::new(),
        false => format!(
            "\nReplaced because of minimumReleaseAge or trustPolicy: {}",
            aube_resolver::listed(refused.into_iter(), ", ")
        ),
    };
    Ok(format!(
        "Imported {} packages from {} to {}{projects}{refused}",
        graph.packages.len(),
        kind.filename(),
        shown(&targets[0]),
    ))
}

/// The lockfiles an import replaces. Unless it succeeds, each is put back and one
/// that wasn't there before is removed.
#[derive(Default)]
struct ReplacedLockfiles(Vec<(PathBuf, Option<PathBuf>)>);

impl ReplacedLockfiles {
    /// The document about pnpm itself stays, and the writer carries it over, as
    /// `pnpm import` does.
    fn set_aside(&mut self, target: &Path) -> std::io::Result<()> {
        let env = aube_lockfile::pnpm::preserved_env_document(target);
        let target = &*aube_lockfile::on_disk(target);
        let aside = if target.exists() {
            let mut name = target.as_os_str().to_owned();
            name.push(".import-backup");
            let aside = PathBuf::from(name);
            std::fs::rename(target, &aside)?;
            Some(aside)
        } else {
            None
        };
        self.0.push((target.to_path_buf(), aside));
        match env {
            Some(env) => {
                let env = aube_lockfile::pnpm::compose_with_env_document(&env, "");
                std::fs::write(target, env)
            }
            None => Ok(()),
        }
    }

    /// A project that the imported lockfile doesn't know gets its own back.
    fn discard(mut self) {
        for (target, aside) in std::mem::take(&mut self.0) {
            if let Some(aside) = aside {
                let _ = match target.exists() && !use_align::locks_nothing(&target) {
                    true => std::fs::remove_file(aside),
                    false => std::fs::rename(aside, target),
                };
            }
        }
    }
}

impl Drop for ReplacedLockfiles {
    fn drop(&mut self) {
        for (target, aside) in &self.0 {
            let _ = match aside {
                Some(aside) => std::fs::rename(aside, target),
                None => std::fs::remove_file(target),
            };
        }
    }
}

/// Run the Vite symlink-GVS compat post-step ([`super::vite_compat::apply`]) for
/// a successful engine verb (`install`/`add`/`update`), at the project the verb
/// acted on. `nub ci` (project-local store) does not call this — its store is already
/// under the workspace root, so Vite serves it unchanged.
fn apply_vite_compat(session: &EngineSession, code: i32) {
    if code == 0 && !session.detached {
        super::vite_compat::apply(&session.root);
    }
}

// ───────────────────────── yarn write gate ──────────────────────────

/// Did the session's lockfile walk-up land on a yarn.lock (classic/berry)?
fn yarn_detected(session: &EngineSession) -> bool {
    matches!(
        session.detected.as_ref().map(|d| d.kind),
        Some(LockfileKind::Yarn | LockfileKind::YarnBerry)
    )
}

/// The yarn write gate. See the module doc; the message names the remedy.
fn yarn_gate_error(verb: &str, reason: &str, remedy: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "nub {verb}: refusing to modify yarn.lock — {reason}\n\
         \x20\x20yarn.lock write fidelity is unproven in the embedded engine, so commands\n\
         \x20\x20that would rewrite it are blocked. Run it with yarn directly:\n\
         \x20\x20\x20\x20{remedy}"
    )
}

/// The gate's fresh arm, for every verb that writes or needs the project
/// lockfile: a Yarn project with no yarn.lock yet, which `verb` would create.
/// A `.yarnrc.yml` alone is a weaker claim than a declaration, so that refusal
/// also names the command that hands the project to Nub instead. A project inside
/// a Yarn one that doesn't list it needs a lockfile of its own, which Yarn 1 writes
/// and later Yarn refuses to.
fn refuse_fresh_yarn(verb: &str, session: &EngineSession, yarn_command: &str) -> Result<()> {
    let Some(detected) = session
        .detected
        .as_ref()
        .filter(|d| d.fresh && matches!(d.kind, LockfileKind::Yarn | LockfileKind::YarnBerry))
    else {
        return Ok(());
    };
    let owner = yarn_project_around(&detected.dir);
    let declared = aube_lockfile::declared_package_manager(&owner)
        .is_some_and(|declared| declared.name == "yarn");
    let (cause, remedy) = if owner != detected.dir {
        let remedy = if yarn_runs_classic(&detected.dir) {
            yarn_command.to_string()
        } else {
            format!(
                "{yarn_command}\n  Yarn 2 and later want it listed in the `workspaces` of {} first, \
                 or given an empty yarn.lock of its own.",
                owner.join("package.json").display()
            )
        };
        let cause = format!(
            "{} is not one of the workspaces of the Yarn project around it, {}",
            detected.dir.display(),
            owner.display()
        );
        (cause, remedy)
    } else if declared {
        (
            "this project declares yarn".to_string(),
            yarn_command.to_string(),
        )
    } else {
        // With nothing pinning a release, `yarn` is Yarn 1 (Corepack's default,
        // or the npm-global install), which ignores `.yarnrc.yml` and writes a
        // v1 lockfile. Classic's `set version` pins a Berry release first.
        let pinned = nub_core::pm::resolve::committed_yarn_path(&detected.dir)
            .is_some_and(|release| release.is_file());
        let command = if pinned {
            yarn_command.to_string()
        } else {
            format!("yarn set version stable\n    {yarn_command}")
        };
        (
            "its .yarnrc.yml makes this a Yarn project".to_string(),
            format!("{command}\n  To make it a Nub project instead, run `nub pm use nub` first."),
        )
    };
    Err(yarn_gate_error(
        verb,
        &format!("{cause}, and it has no yarn.lock yet, which this would create"),
        &remedy,
    ))
}

/// The project that makes the one at `dir` Yarn's: itself, or one around it.
fn yarn_project_around(dir: &Path) -> PathBuf {
    super::resolve_identity_walk_up(dir, super::IdentityStrictness::Lenient)
        .ok()
        .flatten()
        .map_or_else(|| dir.to_path_buf(), |found| found.dir)
}

/// Whether `yarn` in this project runs Classic (v1). The `yarn` a user types
/// runs the declared version (Corepack reads the pin), unless a committed
/// `yarnPath` hands off to a Berry release, so the declared major decides and
/// the project's files speak only without one.
fn yarn_runs_classic(dir: &Path) -> bool {
    use nub_core::pm::resolve;
    let dir = &yarn_project_around(dir);
    if resolve::committed_yarn_path(dir).is_some() {
        return false;
    }
    match resolve::declared_pm_raw(dir) {
        Some((name, Some(version))) if name == "yarn" => resolve::yarn_range_major(&version)
            .map_or_else(|| super::yarn_surface_is_classic(dir), |major| major < 2),
        _ => super::yarn_surface_is_classic(dir),
    }
}

/// The Yarn command `nub update` stands for: Classic's `upgrade`, or Berry's
/// `up`. Berry's plain `up` moves each manifest range to the latest release,
/// so an in-range update is `up -R`, which takes bare names only and selects
/// nothing without one. Its patterns are plain globs, where `*` stops at the
/// `/` of a scoped name; plain `up` special-cases `*` as every package.
fn yarn_update_remedy(classic: bool, latest: bool, packages: &[String]) -> String {
    if classic {
        let command = yarn_remedy("upgrade", packages);
        return if latest {
            format!("{command} --latest")
        } else {
            command
        };
    }
    let names_only = packages
        .iter()
        .all(|spec| !spec.get(1..).is_some_and(|rest| rest.contains('@')));
    let verb = if latest || !names_only { "up" } else { "up -R" };
    if packages.is_empty() {
        let every = if verb == "up" { "*" } else { "**" };
        format!("yarn {verb} '{every}'")
    } else {
        yarn_remedy(verb, packages)
    }
}

/// `yarn <verb> <packages…>` remedy line for the gate message.
fn yarn_remedy(yarn_verb: &str, packages: &[String]) -> String {
    std::iter::once(format!("yarn {yarn_verb}"))
        .chain(packages.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ")
}

// ───────────────────────── install / ci (slice 2) ──────────────────────────

/// `nub install` flags, as parsed by nub's own top-level parser. A deliberate
/// subset
/// of aube's `InstallArgs` — the flags with a nub-level contract; everything
/// else stays at aube's defaults.
#[derive(Debug, Default)]
pub struct InstallFlags {
    pub frozen_lockfile: bool,
    pub no_frozen_lockfile: bool,
    pub prefer_frozen_lockfile: bool,
    pub no_prefer_frozen_lockfile: bool,
    pub fix_lockfile: bool,
    pub prod: bool,
    pub dev: bool,
    /// `--ignore-scripts[=bool]`; `None` leaves it to the setting.
    pub ignore_scripts: Option<bool>,
    /// `--pnpmfile` / `--global-pnpmfile` / `--ignore-pnpmfile`. An explicitly
    /// named path is the documented way to run hooks in a project whose
    /// incumbent is not pnpm — the scope warning in `pm_engine::mod` tells the
    /// user exactly that, so the flags have to exist for the advice to hold.
    pub pnpmfile: Option<std::path::PathBuf>,
    pub global_pnpmfile: Option<std::path::PathBuf>,
    pub ignore_pnpmfile: Option<bool>,
    pub no_optional: bool,
    pub offline: bool,
    pub prefer_offline: bool,
    pub lockfile_only: bool,
    pub force: bool,
    pub node_linker: Option<String>,
    pub shamefully_hoist: Option<bool>,
    /// Leave the packages in the project if they are there. Not a CLI flag: set only by
    /// [`run_prune`].
    pub stays_in_project: bool,
    pub registry: Option<String>,
    pub dir: Option<std::path::PathBuf>,
    /// Run every lifecycle script, as npm does. Not a CLI flag: set only by the
    /// `npm` shim's install routing, where the user typed `npm ci` and npm's
    /// contract is that scripts run. Behaves as `dangerouslyAllowAllBuilds`:
    /// an explicit `allowBuilds: false` still denies.
    pub allow_all_builds: bool,
    /// Run npm's project lifecycle stages: `prepublish` and the `prepare`
    /// family on every install, and no `pnpm:devPreinstall`. Not a CLI flag: set only by the `npm` shim's
    /// install routing, alongside [`Self::allow_all_builds`].
    pub npm_lifecycle: bool,
    /// Workspace selectors (`--filter`/`-r`/…), routed through the same
    /// `EffectiveFilter` path the registry verbs (`add`/`remove`/`update`) use.
    pub filter: WorkspaceFilterFlags,
    /// Output-verbosity flags (`--reporter`/`--silent`/`--loglevel`).
    pub output: super::output::OutputFlags,
}

/// `nub ci` flags. `ci` is frozen + clean by definition, so the lockfile-mode
/// knobs are fixed; the dep-axis / script / optional-dep / registry knobs stay
/// configurable (mirrors `aube ci`'s `CiArgs`, whose flattened NetworkArgs
/// carries `--registry` upstream).
#[derive(Debug, Default)]
pub struct CiFlags {
    pub prod: bool,
    pub dev: bool,
    /// `--ignore-scripts[=bool]`; `None` leaves it to the setting.
    pub ignore_scripts: Option<bool>,
    pub no_optional: bool,
    pub registry: Option<String>,
    pub dir: Option<std::path::PathBuf>,
    /// See [`InstallFlags::allow_all_builds`].
    pub allow_all_builds: bool,
    /// See [`InstallFlags::npm_lifecycle`].
    pub npm_lifecycle: bool,
    /// Workspace selectors (`--filter`/`-r`/…) — same path as `install`.
    pub filter: WorkspaceFilterFlags,
    /// Output-verbosity flags (`--reporter`/`--silent`/`--loglevel`).
    pub output: super::output::OutputFlags,
}

// The workspace-selection flags, for every command whose engine entry takes an
// `EffectiveFilter`. (Plain `//`: a rustdoc comment on a usage `Args` struct
// becomes the command's `--help` about-text.)
//
// `hide` is for a verb that always acts on the whole project, which reads none of
// them.
macro_rules! workspace_filter_flags {
    ($(#[$attr:meta])* $name:ident $(, $hide:ident)?) => {
        $(#[$attr])*
        #[derive(Debug, Default, usage_rs::Args)]
        pub struct $name {
            /// Select workspace packages by name, path, dependency graph, or git changes.
            ///
            /// Takes a name, a glob (`@scope/*`), a path (`./packages/*`), `pkg...` for
            /// a package and its dependencies, `...pkg` for its dependents, or
            /// `[origin/main]` for packages changed since a git ref. A leading `!`
            /// excludes. Repeat it to select more.
            #[usage(short = 'F', long, value_name = "PATTERN" $(, $hide)?)]
            pub filter: Vec<String>,

            /// Like `--filter`, but a dependency walk skips `devDependencies`.
            #[usage(long, value_name = "PATTERN" $(, $hide)?)]
            pub filter_prod: Vec<String>,

            /// Run in every workspace package.
            #[usage(short = 'r', long $(, $hide)?)]
            pub recursive: bool,

            /// Fail when the selection matches no package.
            #[usage(long $(, $hide)?)]
            pub fail_if_no_match: bool,

            /// With `-r`, include the workspace root package.
            #[usage(long $(, $hide)?)]
            pub include_workspace_root: bool,
        }
    };
}
workspace_filter_flags!(WorkspaceFilterFlags);
workspace_filter_flags!(
    #[allow(dead_code)]
    HiddenFilterFlags,
    hide
);

impl WorkspaceFilterFlags {
    /// Mirror of aube's `compute_effective_filter`: `-r` is sugar for
    /// `--filter=*`, a no-op when an explicit selector is already present.
    pub(crate) fn effective_filter(&self) -> EffectiveFilter {
        let mut filters = self.filter.clone();
        let recursive = self.recursive && filters.is_empty() && self.filter_prod.is_empty();
        if recursive {
            filters.push("*".to_string());
        }
        EffectiveFilter {
            filters,
            filter_prods: self.filter_prod.clone(),
            fail_if_no_match: self.fail_if_no_match,
            include_workspace_root: self.include_workspace_root,
            recursive,
        }
    }
}

/// `nub install` — route through the embedded aube install engine.
pub fn run_install(flags: InstallFlags) -> Result<i32> {
    // Before `engine_session`, which drives the brand preflight that emits the
    // "pnpmfile ignored" scope warning: an invocation that named its own
    // pnpmfile has already answered the question that warning asks.
    if flags.pnpmfile.is_some()
        || flags.global_pnpmfile.is_some()
        || flags.ignore_pnpmfile.is_some()
    {
        super::note_explicit_pnpmfile_choice();
    }
    if flags.lockfile_only || flags.frozen_lockfile {
        super::note_project_lockfile_is_named();
    }
    let session = super::engine_session(flags.dir.as_deref())?;
    Ok(install_in(&session, flags)?.code)
}

/// The rest of [`run_install`], for a command that has the session already.
fn install_in(session: &EngineSession, flags: InstallFlags) -> Result<Exit> {
    if let Some(code) = settled_empty_selection(
        &flags.output,
        session,
        &flags.filter.effective_filter(),
        "install",
    ) {
        return Ok(Exit::of(Ok(Some(code))));
    }

    // Config-derived install knobs (the IMPLEMENT wins): the active PM's
    // persistent config can pin a dep-axis (`omit`/`production`), request a
    // frozen install (bun `frozenLockfile` / yarn `--immutable`), or disable
    // all build scripts (yarn `enableScripts: false`). Resolved here, applied
    // below — the explicit CLI flag always wins (it's OR'd in, never overridden).
    let config = super::install_config_signals(session);

    // FAIL LOUD when STRICT offline mode is active AND a yarn `yarn-offline-mirror`
    // is configured: nub can't read a configured mirror directory, so in strict
    // offline mode (where the mirror is the user's intended package source)
    // silently hitting the public registry would diverge. The mirror is moot
    // online, so gate on the effective strict-offline state (yarn
    // `enableNetwork: false` / Berry `--offline`, or the `--offline` CLI flag).
    // `--prefer-offline` is deliberately EXCLUDED: it permits network fallback,
    // so it is not strict offline and must not trip the mirror fatal.
    if let Some(err) = offline_mirror_preflight(session, flags.offline || config.offline) {
        return Err(err);
    }

    // Mirror `run_install_command`: the engine's declared defaults, nub's
    // flags on top.
    let mut args = default_install_args();
    args.prod = flags.prod || config.dep_selection.prod;
    args.dev = flags.dev;
    args.ignore_scripts = flags.ignore_scripts;
    // An explicitly named pnpmfile loads whatever the project's incumbent is
    // — `detect`'s `pnpmfile_default_enabled` gate only ever suppresses the
    // cwd DEFAULT. That is the remedy the non-pnpm-incumbent scope warning
    // offers, so these three ride straight through to the engine.
    args.pnpmfile = flags.pnpmfile.clone();
    args.global_pnpmfile = flags.global_pnpmfile.clone();
    args.ignore_pnpmfile = flags.ignore_pnpmfile;
    args.no_optional = flags.no_optional || config.dep_selection.no_optional;
    args.cache.offline = flags.offline || config.offline;
    args.cache.prefer_offline = flags.prefer_offline;
    args.lockfile_only = flags.lockfile_only;
    args.force = flags.force;
    args.node_linker = flags.node_linker.clone();
    args.shamefully_hoist = flags.shamefully_hoist;
    args.network.registry = flags.registry.clone();
    args.dangerously_allow_all_builds = flags.allow_all_builds;
    // Config-requested frozen seeds the strict mode unless the CLI explicitly
    // opted out (`--no-frozen-lockfile`).
    args.lockfile.frozen_lockfile =
        flags.frozen_lockfile || (config.frozen && !flags.no_frozen_lockfile);
    args.lockfile.no_frozen_lockfile = flags.no_frozen_lockfile;
    args.lockfile.prefer_frozen_lockfile = flags.prefer_frozen_lockfile;
    args.lockfile.no_prefer_frozen_lockfile = flags.no_prefer_frozen_lockfile;
    // pnpm accepts `--fix-lockfile` beside the frozen flags and the fix wins
    // (measured on pnpm 10.34 and 11.28), so it clears whichever is set, a
    // config-requested frozen included.
    if flags.fix_lockfile {
        args.fix_lockfile = true;
        args.lockfile.frozen_lockfile = false;
        args.lockfile.no_frozen_lockfile = false;
        args.lockfile.prefer_frozen_lockfile = false;
        args.lockfile.no_prefer_frozen_lockfile = false;
    }

    args.cache.install_overrides();
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    let global_frozen = args.lockfile.frozen_override();
    let cli_flags = args.to_cli_flag_bag(global_frozen, args.virtual_store.flags());

    // The project's own `frozenLockfile` or `preferFrozenLockfile`, and `None` —
    // no source sets one — is the same env-aware default this used to pass
    // unconditionally. Resolved lazily because the resolution is real file I/O
    // (`FileSources::load` plus the workspace yaml) and either of the flags for
    // `frozenLockfile` itself settles it — which is the common CI shape, where
    // `--frozen-lockfile` is passed on every run.
    let configured_frozen = match global_frozen {
        Some(FrozenOverride::Frozen | FrozenOverride::No) => None,
        _ => aube::commands::install::resolve_configured_frozen(),
    };
    let mut opts = args.into_options(
        global_frozen,
        configured_frozen,
        cli_flags,
        super::env_snapshot(),
    );
    // `No` starts over from a lockfile it can't read, as pnpm does.
    if opts.mode != FrozenMode::No
        && let Some(err) = pnpm_lockfile_version_preflight(session)
    {
        return Err(err);
    }
    // The settings hash makes release-policy drift miss the no-op warm path.
    // Once there is real install work, opt into revalidating the existing
    // lockfile picks under the effective age gate. The engine only re-resolves
    // when the age policy itself actually moved since the last install — an
    // ordinary catalog or overrides edit keeps normal prefer-frozen reuse.
    // A frozen install, and a project whose lockfile the engine checks against
    // the age gate, keep the picks they have.
    opts.revalidate_release_policy = true;
    if flags.npm_lifecycle {
        opts.project_stages = aube::commands::install::ProjectStages::Npm;
    }
    // yarn `enableScripts: false` — honor the security opt-out by forcing a
    // block-all-builds policy that overrides even nub's curated default-trust floor.
    if config.scripts_disabled {
        opts.build_policy_override =
            Some(std::sync::Arc::new(aube_scripts::BuildPolicy::deny_all()));
    }
    // Workspace scoping (`--filter`/`-r`/…) rides the engine's own
    // `workspace_filter` — the same field `aube install --filter` sets in
    // `run_install_command` (vendor/aube lib.rs) and feeds to
    // `discover_workspace_plan`.
    opts.workspace_filter = flags.filter.effective_filter();
    opts.stays_in_project = flags.stays_in_project;

    let yarn = yarn_detected(session);
    if yarn {
        refuse_fresh_yarn("install", session, "yarn install")?;
        let detected = session.detected.as_ref().expect("yarn implies detection");
        let dir = &detected.dir;
        // Refuse upfront when the flags *ask* for a lockfile write…
        if flags.no_frozen_lockfile || flags.fix_lockfile || flags.force || flags.lockfile_only {
            return Err(yarn_gate_error(
                "install",
                "the requested install would rewrite yarn.lock",
                "yarn install",
            ));
        }
        // …or when the lockfile can't satisfy the manifest (the install would
        // have to re-resolve, which writes yarn.lock).
        if let Some(reason) = yarn_drift_reason(dir) {
            return Err(yarn_gate_error(
                "install",
                &format!("yarn.lock is out of date ({reason})"),
                "yarn install",
            ));
        }
        // Belt-and-braces: force strict-frozen so anything the pre-flight
        // missed errors instead of rewriting yarn.lock. (`strict_no_lockfile`
        // stays as `into_options` resolved it — a missing yarn.lock can't
        // happen past the fresh guard above; detection just saw one.)
        opts.mode = FrozenMode::Frozen;
    }

    super::min_release_age::arm();
    let exit = run_engine(session, opts, "install", yarn, &flags.output)?;
    let code = exit.tree_code();
    persist_release_age(session, code == 0, &flags.output);
    // Vite symlink-GVS serving compat (#315): after a successful install, write
    // `node_modules/.modules.yaml` and (for Vite < 8.1) patch the ejected vite
    // dist so its dev server serves the machine-global store. Gated internally on
    // vite-in-graph only (unconditional — no user opt-out); best-effort, never
    // fails the install.
    apply_vite_compat(session, code);
    // Virgin install only: stamp a caret RANGE into `devEngines.packageManager`
    // so the project advertises nub the standard, cross-tool way WITHOUT locking
    // itself to one exact nub version. nub's canonical lockfile is deliberately
    // NEUTRAL (`nub.lock`), so — unlike every other PM, whose branded lockfile
    // is itself the repo's PM signal — nub leaves no signal downstream tools
    // (turbo, pmd, nypm) can read; the `devEngines.packageManager` object IS that
    // signal, and detectors key on its `name`, so a `^` range is signal-equivalent
    // to an exact pin while staying a non-locking floor (upgrades just work). It is
    // NOT the exact `packageManager: nub@<v>` field: that hard, corepack-visible
    // pin freezes the repo at one nub version and stays the OPT-IN gesture of an
    // explicit `nub pm use nub@<exact>`. The write is gated on
    // `session.truly_fresh`, captured BEFORE the engine wrote `nub.lock`: `true`
    // ONLY when nub is the FIRST package manager to touch the project (no foreign
    // lockfile, no pre-existing nub lockfile, no `packageManager`/`devEngines`
    // declaration). Any incumbent signal ⇒ `false` ⇒ no write — nub never imposes
    // its brand on another PM's project (the symmetric brand boundary).
    stamp_if_virgin(session, code);
    record_engine(session, code);
    Ok(exit)
}

/// Stamp the virgin `devEngines.packageManager` range after a successful
/// package.json-modifying engine verb (`install`/`add`/`remove`/`update`).
/// Gated on `session.truly_fresh` — captured at session build, BEFORE the verb
/// wrote the lockfile — so it fires exactly once, on the FIRST package-manager
/// operation in a project nub is first to touch, and the gate self-corrects:
/// a non-virgin project (any lockfile/declaration present) never stamps,
/// whichever verb ran. `import` is intentionally not a caller — it converts an
/// existing FOREIGN lockfile, so its project is non-virgin by construction.
fn stamp_if_virgin(session: &EngineSession, code: i32) {
    if code == 0 && session.truly_fresh {
        stamp_virgin_dev_engines(&session.root);
    }
}

/// Write `devEngines.packageManager = {name:"nub", version:"^<x.y.z>",
/// onFail:"ignore"}` into the project manifest of a VIRGIN install — the
/// non-locking cross-tool PM signal (see the call-site comment). Best-effort: a
/// successful install must not fail on a manifest the stamp can't reach (no
/// `package.json` — nub never scaffolds one — or an unwritable file).
/// Format-preserving + atomic via the shared manifest editor; it ranks the new
/// key by insertion order at the manifest's tail, leaving the user's existing
/// keys untouched. The caller has already proven virginity (no prior
/// `devEngines`), so the object is created wholesale.
fn stamp_virgin_dev_engines(root: &Path) {
    // Stamp ONLY when this op wrote nub's OWN canonical (neutral) lockfile. The
    // stamp's whole purpose is to supply the PM signal that nub's UNBRANDED
    // lockfile otherwise withholds; when a virgin project resolves to a FOREIGN
    // lockfile format instead (e.g. `default_lockfile_format=pnpm`), that
    // lockfile IS the signal — so the stamp is unneeded, AND a nub claim beside a
    // pnpm/npm-format lock misrepresents the project. Keyed off the
    // canonical-lockfile NAME accessor (rename-safe; resolves the embedder
    // profile + git-branch variant).
    if !root.join(aube_lockfile::aube_lock_filename(root)).exists() {
        return;
    }
    let range = format!("^{}", env!("CARGO_PKG_VERSION"));
    let _ = nub_core::pm::resolve::edit_root_manifest(root, |obj| {
        let dev = obj
            .entry("devEngines")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let Some(dev) = dev.as_object_mut() {
            // Never overwrite an existing `devEngines.packageManager`. The
            // `truly_fresh` gate keys on lockfiles + pnpm-named files, NOT on the
            // manifest's declaration fields, so a hand-written foreign
            // `devEngines.packageManager` (e.g. `{name:"pnpm"}`) can coexist with
            // a virgin lockfile state — and clobbering it would impose nub's
            // brand over another PM's declaration (the symmetric brand boundary).
            dev.entry("packageManager").or_insert_with(
                || serde_json::json!({ "name": "nub", "version": range, "onFail": "ignore" }),
            );
        }
    });
}

/// FAIL LOUD if `offline_active` and the session's yarn project configures a
/// classic `.yarnrc` `yarn-offline-mirror` nub can't honor. No-op when offline
/// mode is off (the mirror is moot online) or the session has no resolved
/// identity. Shared by `run_install` and `run_ci`.
fn offline_mirror_preflight(
    session: &EngineSession,
    offline_active: bool,
) -> Option<anyhow::Error> {
    if !offline_active {
        return None;
    }
    let (role, root) = super::session_role_root(session)?;
    super::unsupported_config::offline_mirror_fatal(role, &root)
}

/// `nub ci` — frozen + clean install, npm-ci semantics. Constructed at the
/// nub layer as a field-for-field mirror of `aube ci`
/// (`vendor/aube/crates/aube/src/commands/ci.rs`) rather than calling
/// `commands::ci::run`. (Historical reason: the ci entry point's empty
/// `cli_flags` bag left no channel for the layout policy, which then rode the
/// CLI tier. The policy now rides the embedder-defaults tier, so the mirror
/// persists to keep the nub-side yarn drift pre-flight and the clean step
/// explicit — `commands::ci::run` would be equivalent otherwise.) Semantics
/// shipped: delete `node_modules`, then install with `FrozenMode::Frozen` +
/// `strict_no_lockfile` (drift or no lockfile ⇒ hard error), root lifecycle
/// hooks on unless `--ignore-scripts`.
pub fn run_ci(flags: CiFlags) -> Result<i32> {
    super::note_project_lockfile_is_named();
    // `engine_session_ci` forces a project-local virtual store (GVS off) so
    // ci's frozen node_modules is COPY-relocatable across multi-stage Docker
    // (#241); isolation/phantom-dep protection is preserved.
    let session = super::engine_session_ci(flags.dir.as_deref())?;
    // `ci` is a frozen, ephemeral install — it NEVER writes the lockfile, so
    // the writer's `lock.yaml` → `nub.lock` migration (which rides a real
    // write) never fires. Read-both still lets it install from an existing
    // `lock.yaml`; it just leaves the file untouched.
    if let Some(err) = pnpm_lockfile_version_preflight(&session) {
        return Err(err);
    }

    // `--registry`: mirror `aube ci`'s `args.network.install_overrides()`
    // (the registry override is process-global; only set when given so the
    // settings-tier resolution stays untouched otherwise).
    if flags.registry.is_some() {
        let mut network = default_install_args().network;
        network.registry = flags.registry.clone();
        network.install_overrides();
    }

    // Before the clean: a Yarn project's missing yarn.lock gets the Yarn remedy.
    // Berry's install is immutable under CI, so the lockfile is made elsewhere.
    refuse_fresh_yarn(
        "ci",
        &session,
        "yarn install\n  Run outside CI and commit the yarn.lock this writes: `nub ci` installs only from a committed lockfile.",
    )?;
    // Clean first, like `aube ci` / `npm ci`, at the root where the lockfile
    // lives. With no lockfile the strict install below refuses, so leave the
    // tree alone: npm and pnpm both refuse a lockfile-less frozen install
    // before touching `node_modules`. Approximation: assumes the default
    // `node_modules` modulesDir name.
    if let Some(detected) = session.detected.as_ref().filter(|d| !d.fresh) {
        remove_node_modules(&detected.dir.join("node_modules"))?;
    }
    // pnpm's `ci` cleans before it selects, so a filter that selects no
    // project still leaves the tree removed; nothing is installed after it.
    if let Some(code) = settled_empty_selection(
        &flags.output,
        &session,
        &flags.filter.effective_filter(),
        "ci",
    ) {
        return Ok(code);
    }

    // Config-derived knobs (ci is frozen by definition, so the dep-axis, the
    // yarn block-all-scripts opt-out, and the yarn `enableNetwork: false`
    // offline mode apply — `ci` has no `--offline` CLI flag, so offline mode
    // here comes solely from config).
    let config = super::install_config_signals(&session);

    // Same offline-mirror fail-loud gate as `run_install`: in offline mode a
    // configured `yarn-offline-mirror` nub can't honor is fatal (moot online).
    if let Some(err) = offline_mirror_preflight(&session, config.offline) {
        return Err(err);
    }

    let mut cache = default_install_args().cache;
    cache.offline = config.offline;
    cache.install_overrides();
    let dep = config.dep_selection;
    let opts = InstallOptions {
        mode: FrozenMode::Frozen,
        // The explicit CLI flag always wins (OR'd in, never overridden) — same
        // contract as `run_install`.
        dep_selection: DepSelection::from_flags(
            dep.prod || flags.prod,
            flags.dev,
            dep.no_optional || flags.no_optional,
        ),
        dangerously_allow_all_builds: flags.allow_all_builds,
        build_policy_override: config
            .scripts_disabled
            .then(|| std::sync::Arc::new(aube_scripts::BuildPolicy::deny_all())),
        // yarn `enableNetwork: false` ⇒ offline (serve cached only, error on a
        // miss). `ci` builds opts directly, so set the mode explicitly here.
        network_mode: cache.mode(),
        strict_no_lockfile: true,
        cli_flags: aube::commands::ignore_scripts_flag(flags.ignore_scripts)
            .into_iter()
            .collect(),
        env_snapshot: super::env_snapshot(),
        // `nub ci` is the argumentless-install shape: the projects' lifecycle
        // hooks run, `pnpm:devPreinstall` included, as `aube ci` sets them.
        skip_root_lifecycle: false,
        run_dev_preinstall: true,
        project_stages: if flags.npm_lifecycle {
            aube::commands::install::ProjectStages::Npm
        } else {
            aube::commands::install::ProjectStages::Install
        },
        // Workspace scoping (`--filter`/`-r`/…) — same `workspace_filter`
        // channel as `run_install`, into `discover_workspace_plan`.
        workspace_filter: flags.filter.effective_filter(),
        ..InstallOptions::with_mode(FrozenMode::Frozen)
    };

    let yarn = yarn_detected(&session);
    if yarn {
        // `nub ci` never writes the lockfile (strict frozen), but the engine's
        // frozen drift check is blind to yarn formats (see yarn_drift_reason)
        // — a drifted yarn.lock would under-install and exit 0. `ci` means
        // "the lockfile is law", so surface the drift as the gate error.
        let dir = &session
            .detected
            .as_ref()
            .expect("yarn implies detection")
            .dir;
        if let Some(reason) = yarn_drift_reason(dir) {
            return Err(yarn_gate_error(
                "ci",
                &format!("yarn.lock is out of date ({reason})"),
                "yarn install",
            ));
        }
    }
    let exit = run_engine(&session, opts, "ci", yarn, &flags.output)?;
    record_engine(&session, exit.tree_code());
    Ok(exit.code)
}

/// Yarn-kind drift pre-flight, at the nub layer.
///
/// Why this exists: the yarn readers reconstruct importers by
/// cross-referencing current manifests against the lockfile, silently dropping
/// any dependency the lockfile cannot satisfy. Berry also records no direct
/// dependency specifiers, so generic frozen drift reports those reconstructed
/// importers fresh. This pre-flight compares each reconstructed importer back
/// to its current manifest before the engine can under-install it. A berry
/// lockfile's entry missing further down is reported here too, because the
/// remedy is the same: yarn has to write it.
///
/// Parse/read failures return None (no drift claim); the engine surfaces those
/// errors itself with better diagnostics.
fn yarn_drift_reason(dir: &Path) -> Option<String> {
    let root_manifest = aube_manifest::PackageJson::from_path(&dir.join("package.json")).ok()?;
    let graph = aube_lockfile::yarn::parse(&dir.join("yarn.lock"), &root_manifest).ok()?;
    let berry = aube_lockfile::yarn::is_berry_path(&dir.join("yarn.lock"));
    let precedence = aube_lockfile::SectionPrecedence::of(if berry {
        aube_lockfile::LockfileKind::YarnBerry
    } else {
        aube_lockfile::LockfileKind::Yarn
    });
    let no_ignored = std::collections::BTreeSet::new();
    let extensions = match berry {
        true => aube_manifest::yarn_package_extensions(dir),
        false => Default::default(),
    };

    for (importer, locked_deps) in &graph.importers {
        let manifest = if importer == "." {
            root_manifest.clone()
        } else {
            let importer_path = Path::new(importer);
            // Workspace patterns may intentionally select a sibling via `..`;
            // keep that supported relative form while rejecting other shapes.
            if importer_path.as_os_str().is_empty()
                || importer_path.components().any(|component| {
                    !matches!(
                        component,
                        std::path::Component::Normal(_) | std::path::Component::ParentDir
                    )
                })
            {
                return None;
            }
            let importer_dir = aube_util::path::normalize_lexical(&dir.join(importer_path));
            aube_manifest::PackageJson::from_path(&importer_dir.join("package.json")).ok()?
        };
        let manifest =
            aube_lockfile::yarn::extended_project(&manifest, &extensions).unwrap_or(manifest);
        let is_satisfied = |name: &str, dep_type: aube_lockfile::DepType| {
            locked_deps
                .iter()
                .any(|dep| dep.name == name && dep.dep_type == dep_type)
        };
        let format_reason = |name: &str, spec: &str| {
            let missing = format!("{name}@{spec} is not satisfied by yarn.lock");
            if importer == "." {
                missing
            } else {
                format!("{importer}: {missing}")
            }
        };

        // Each name once, from the section yarn installs it from.
        let skipped = graph.skipped_optional_dependencies.get(importer);
        if let Some(dep) =
            aube_lockfile::declared_dependencies(&manifest, &no_ignored, precedence, |_| false)
                .find(|dep| {
                    !is_satisfied(dep.name, dep.dep_type)
                        && !(dep.dep_type == aube_lockfile::DepType::Optional
                            && skipped.is_some_and(|deps| deps.contains_key(dep.name.as_str())))
                })
        {
            return Some(format_reason(dep.name, dep.range));
        }
    }
    // Yarn 1 fills a missing entry from the registry and the install does too;
    // `yarn install --immutable` refuses one.
    if !berry {
        return None;
    }
    match graph.check_required_entries(LockfileKind::YarnBerry) {
        aube_lockfile::DriftStatus::Stale { reason } => Some(reason),
        aube_lockfile::DriftStatus::Fresh => None,
    }
}

// ───────────────────────── pnpm lockfile-version gate ──────────────────────────

/// The pnpm `lockfileVersion` major that nub's embedded reader understands.
/// pnpm 9+ writes `lockfileVersion: '9.0'`; pnpm 8 wrote `'6.0'`, pnpm 7
/// `'5.4'`, and so on, and pnpm 12 writes `'13.0'` where `lockfile.format`
/// asks for it. The engine refuses the others too, but only once it reads the
/// lockfile, and `nub ci` has deleted `node_modules` by then.
const PNPM_SUPPORTED_LOCKFILE_MAJOR: u64 = 9;

/// Pre-flight: refuse an install when the active `pnpm-lock.yaml` is a
/// `lockfileVersion` nub can't read (anything but v9 today).
///
/// Returns `Some(err)` to abort, `None` to proceed. Fires only for a real
/// on-disk `pnpm-lock.yaml` that is the project's *resolved* lockfile (kind
/// `Pnpm`, not `fresh`); every other identity (npm/yarn/bun/aube, or a
/// declared-but-absent pnpm lockfile) is out of scope. The check is read-only
/// — it never touches `node_modules` or the lockfile, so on refusal both are
/// left exactly as found. Any read/parse hiccup (unreadable file, malformed
/// YAML, missing `lockfileVersion`) returns `None`: those are the engine's to
/// diagnose with its own richer errors, not this narrow guard's.
fn pnpm_lockfile_version_preflight(session: &EngineSession) -> Option<anyhow::Error> {
    let detected = session.detected.as_ref()?;
    // With the lockfile off, an install doesn't read the project's.
    let reads_it = aube_lockfile::kept_lockfile_dir(&detected.dir).is_none();
    if detected.kind != LockfileKind::Pnpm || detected.fresh || !reads_it {
        return None;
    }
    let path = detected
        .dir
        .join(aube_lockfile::pnpm_lock_filename(&detected.dir));
    let content = std::fs::read_to_string(&path).ok()?;
    let version = parse_pnpm_lockfile_version(&content)?;
    let major = version
        .split('.')
        .next()
        .and_then(|m| m.parse::<u64>().ok());
    if major == Some(PNPM_SUPPORTED_LOCKFILE_MAJOR) {
        return None;
    }
    Some(unsupported_lockfile_version_error(version))
}

/// The `lockfileVersion` a `pnpm-lock.yaml` declares, read off its own line in
/// the document after pnpm 11's leading one. pnpm has written it quoted
/// (`'9.0'`), bare (`5.4`) and, in the v13 format, as JSON.
fn parse_pnpm_lockfile_version(content: &str) -> Option<&str> {
    let (_, main) = aube_lockfile::pnpm::split_env_document(content);
    main.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        let version = value.trim_matches(|c: char| !c.is_ascii_digit());
        (key.trim().trim_matches('"') == "lockfileVersion" && !version.is_empty())
            .then_some(version)
    })
}

/// The hard-error for an unreadable `pnpm-lock.yaml` version. Carries the
/// engine's stable `ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT` code (rewritten to
/// `ERR_NUB_*` by [`present`], exit 12 via the engine's table) and names the
/// detected version plus the re-lock remedy.
fn unsupported_lockfile_version_error(version: &str) -> anyhow::Error {
    let pnpm_era = pnpm_era_for_lockfile_version(version);
    let help = if version.starts_with("13") {
        "Remove `format: v13` under `lockfile` in pnpm-workspace.yaml and re-lock (`pnpm install`), then `nub install`."
    } else {
        "Re-lock under pnpm 9+ (`pnpm install`), then `nub install`."
    };
    let report = miette::miette!(
        code = aube_codes::errors::ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT,
        help = help,
        "pnpm-lock.yaml is lockfileVersion {version}{pnpm_era}; nub reads v9 (pnpm 9+)."
    );
    anyhow::anyhow!("{}", present::render_report(&report))
}

/// Map a pnpm `lockfileVersion` to a parenthetical naming the pnpm release
/// that wrote it, for the refusal message. Only the versions a user is
/// realistically carrying are named; anything else gets no parenthetical
/// (the version number alone is unambiguous).
fn pnpm_era_for_lockfile_version(version: &str) -> &'static str {
    match version {
        "6.0" | "6" => " (pnpm 8)",
        "5.4" => " (pnpm 7)",
        "5.3" => " (pnpm 6)",
        _ => "",
    }
}

/// Run the install on the session runtime, route failures through the
/// presentation layer. `yarn_gated` switches the frozen-drift failure to the
/// yarn write-gate message, which names `verb` (`install` or `ci`).
fn run_engine(
    session: &EngineSession,
    opts: InstallOptions,
    verb: &str,
    yarn_gated: bool,
    output: &super::output::OutputFlags,
) -> Result<Exit> {
    // The two halves of the install report bracket the engine: the resolved
    // layout prints ahead of the progress display, and the materialization
    // digest is registered here so the engine fires it after linking — above its
    // own success line, which stays last. Both are no-ops under `--silent`.
    super::install_report::print_resolved_layout(&session.root, output, &opts.cli_flags);
    super::install_report::register(*output);
    // Hold the output guard only across the engine run (so `--silent` suppresses
    // the progress/summary written during install) and drop it before the match
    // below, so a final error report still reaches the real stderr.
    let result = with_output(output, || {
        let result = session.runtime.block_on(aube::commands::install::run(opts));
        // Flush the diagnostics recorder (summary table, critical-path, etc.) so
        // that AUBE_DIAG_* env vars work end-to-end via `nub install`. aube's own
        // CLI entry flushes from lib.rs; the library path needs an explicit call.
        aube_util::diag::flush();
        result
    });
    match result {
        // Frozen-drift on a gated yarn project: the install *would* rewrite
        // yarn.lock if allowed to re-resolve. Surface the gate, not aube's
        // "run without --frozen-lockfile" hint (which would punch through it).
        // Matched on the engine's stable drift code (both frozen-drift sites
        // carry it), not the human message.
        Err(report)
            if yarn_gated
                && report.code().is_some_and(|code| {
                    code.to_string() == aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE
                }) =>
        {
            Err(yarn_gate_error(
                verb,
                &format!("yarn.lock is out of date ({report})"),
                "yarn install",
            ))
        }
        // Everything else: render with the brand rewrite, exit with the
        // engine's own code for the diagnostic (EXIT_TABLE; generic 1
        // fallback) — matching aube's own cli_main behavior.
        result => Ok(Exit::of(result.map(|()| None))),
    }
}

/// aube's `InstallArgs` at its declared defaults, via a throwaway parse of an
/// empty argv (the struct has no `Default` impl and ~30 fields; the parse
/// keeps nub compiling unchanged when upstream adds defaulted flags).
fn default_install_args() -> InstallArgs {
    #[derive(usage_rs::Cli)]
    #[usage(name = "nub-install-defaults")]
    struct Defaults {
        #[usage(flatten)]
        args: InstallArgs,
    }
    Defaults::parse_from(&[])
        .expect("InstallArgs declares no required argument")
        .args
}

/// Symlink-aware `node_modules` removal, mirroring `aube ci`'s
/// `remove_existing`: a symlinked node_modules is unlinked (not followed —
/// `remove_dir_all` on a symlink-to-dir would wipe the *target*).
fn remove_node_modules(nm: &Path) -> Result<()> {
    use anyhow::Context as _;
    let Ok(meta) = nm.symlink_metadata() else {
        return Ok(()); // nothing to remove
    };
    present::info("Removing existing node_modules...");
    if meta.file_type().is_symlink() {
        aube_util::fs::remove_link(nm)
    } else {
        std::fs::remove_dir_all(nm)
    }
    .with_context(|| format!("failed to remove {}", nm.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linked_node_modules_is_removed_and_its_target_kept() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("shared-modules");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep me").unwrap();
        let nm = dir.path().join("node_modules");
        aube_linker::create_dir_link(&target, &nm).unwrap();

        remove_node_modules(&nm).unwrap();

        assert!(nm.symlink_metadata().is_err());
        assert!(target.join("keep.txt").exists());
    }

    #[test]
    fn yarn_update_remedy_keeps_manifest_ranges_unless_latest() {
        let pkgs = |list: &[&str]| list.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let cases = [
            (true, false, pkgs(&["lodash"]), "yarn upgrade lodash"),
            (true, false, pkgs(&[]), "yarn upgrade"),
            (
                true,
                true,
                pkgs(&["lodash"]),
                "yarn upgrade lodash --latest",
            ),
            (
                false,
                false,
                pkgs(&["lodash", "@babel/core"]),
                "yarn up -R lodash @babel/core",
            ),
            (false, false, pkgs(&[]), "yarn up -R '**'"),
            (false, true, pkgs(&["lodash"]), "yarn up lodash"),
            (false, true, pkgs(&[]), "yarn up '*'"),
            (false, false, pkgs(&["lodash@^4"]), "yarn up lodash@^4"),
        ];
        for (classic, latest, packages, want) in cases {
            assert_eq!(
                yarn_update_remedy(classic, latest, &packages),
                want,
                "classic={classic} latest={latest} {packages:?}"
            );
        }
    }

    #[test]
    fn a_declared_yarn_major_outranks_the_projects_yarn_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        for (manifest, classic) in [
            (r#"{"packageManager":"yarn@1.22.22"}"#, true),
            (r#"{"packageManager":"yarn@4.5.0"}"#, false),
            // No version: the leftover `.yarnrc.yml` is the evidence.
            (
                r#"{"devEngines":{"packageManager":{"name":"yarn"}}}"#,
                false,
            ),
            ("{}", false),
        ] {
            std::fs::write(dir.join("package.json"), manifest).unwrap();
            assert_eq!(yarn_runs_classic(dir), classic, "{manifest}");
        }
    }

    /// Parse a verb root's argv (the words AFTER the verb) into
    /// `(globals, engine args)`, panicking on any outcome that is not a real
    /// parse.
    macro_rules! parse {
        ($root:ident, $typed:literal, $argv:expr) => {
            match $root::parse_argv(concat!("nub ", $typed), &owned($argv)) {
                Parsed::Ok(cli) => (cli.globals, cli.args),
                Parsed::Exit(code) => {
                    panic!("expected a parse, the parser settled with exit {code}")
                }
            }
        };
    }

    fn owned(argv: &[&str]) -> Vec<String> {
        argv.iter().map(|s| s.to_string()).collect()
    }

    /// The pre-command scanner derives its value-taking spellings from the
    /// parse tables themselves. Keep this expected set explicit so a parser
    /// surface change gets reviewed alongside the scanner's three-position
    /// contract.
    #[test]
    fn dlx_node_scanner_tracks_every_separate_value_flag() {
        let actual = dlx_separate_value_flags();
        let expected = [
            "--cd",
            "--cpu",
            "--dir",
            "--fetch-retries",
            "--fetch-retry-factor",
            "--fetch-retry-maxtimeout",
            "--fetch-retry-mintimeout",
            "--fetch-timeout",
            "--filter",
            "--filter-prod",
            "--libc",
            "--loglevel",
            "--minimum-release-age",
            "--minimum-release-age-exclude",
            "--os",
            "--package",
            "--prefix",
            "--registry",
            "--reporter",
            "-C",
            "-F",
            "-p",
        ];
        assert_eq!(
            actual,
            expected.map(str::to_string).as_slice(),
            "a flattened value flag must not make --node look post-command"
        );
    }

    #[test]
    fn dlx_node_flag_skips_flattened_output_values_before_the_command() {
        let args = ["--loglevel", "debug", "--node", "prisma"].map(str::to_string);
        assert_eq!(
            take_dlx_node_flag(&args),
            (
                true,
                ["--loglevel", "debug", "prisma"]
                    .map(str::to_string)
                    .to_vec()
            )
        );

        // After the command, `--node` belongs to the fetched binary unchanged.
        let args = ["--loglevel", "debug", "prisma", "--node"].map(str::to_string);
        assert_eq!(take_dlx_node_flag(&args), (false, args.to_vec()));
    }

    #[test]
    fn yarn_drift_preflight_accepts_satisfied_classic_workspace_importers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"root","private":true,"packageManager":"yarn@1.22.22","workspaces":["packages/*"],"dependencies":{"@fixture/utils":"1.0.0"}}"#,
        )
        .unwrap();
        for (member, manifest) in [
            (
                "app",
                r#"{"name":"@fixture/app","version":"1.0.0","dependencies":{"@fixture/utils":"1.0.0"}}"#,
            ),
            ("utils", r#"{"name":"@fixture/utils","version":"1.0.0"}"#),
        ] {
            let member_dir = root.join("packages").join(member);
            std::fs::create_dir_all(&member_dir).unwrap();
            std::fs::write(member_dir.join("package.json"), manifest).unwrap();
        }
        std::fs::write(root.join("yarn.lock"), "# yarn lockfile v1\n").unwrap();
        std::fs::write(
            root.join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )
        .unwrap();

        assert_eq!(
            yarn_drift_reason(root),
            None,
            "the preflight must parse the exact yarn.lock even with a stray foreign lockfile"
        );
    }

    #[test]
    fn yarn_drift_preflight_checks_the_effective_dependency_type() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"root","private":true,"packageManager":"yarn@4.17.0","dependencies":{"foo":"1.0.0"},"devDependencies":{"foo":"2.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("yarn.lock"),
            r#"__metadata:
  version: 10
  cacheKey: 10c0

"foo@npm:1.0.0":
  version: 1.0.0
  resolution: "foo@npm:1.0.0"
  languageName: node
  linkType: hard

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  dependencies:
    foo: "npm:1.0.0"
  languageName: unknown
  linkType: soft
"#,
        )
        .unwrap();

        assert_eq!(
            yarn_drift_reason(root).as_deref(),
            Some("foo@2.0.0 is not satisfied by yarn.lock"),
            "yarn berry installs the dev range, so a satisfied production edge must not mask it"
        );
        std::fs::write(
            root.join("yarn.lock"),
            "foo@1.0.0:\n  version \"1.0.0\"\n  resolved \"https://registry.npmjs.org/foo/-/foo-1.0.0.tgz\"\n",
        )
        .unwrap();
        assert_eq!(
            yarn_drift_reason(root),
            None,
            "yarn 1 installs the production range"
        );
    }

    #[test]
    fn yarn_drift_preflight_refuses_a_berry_hole_and_leaves_a_classic_one_to_the_install() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"root","private":true,"dependencies":{"parent":"1.0.0"}}"#,
        )
        .unwrap();
        let berry = "__metadata:\n  version: 6\n\n\"parent@npm:1.0.0\":\n  version: 1.0.0\n  resolution: \"parent@npm:1.0.0\"\n  dependencies:\n    gone: ^2.0.0\n";
        std::fs::write(root.join("yarn.lock"), berry).unwrap();
        assert_eq!(
            yarn_drift_reason(root).as_deref(),
            Some("parent@1.0.0 depends on gone@^2.0.0, which has no entry in the lockfile"),
        );
        let classic = "parent@1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    gone \"^2.0.0\"\n";
        std::fs::write(root.join("yarn.lock"), classic).unwrap();
        assert_eq!(yarn_drift_reason(root), None);
    }

    #[test]
    fn yarn_drift_preflight_checks_parent_relative_workspace_importers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let sibling = tmp.path().join("sibling");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"root","private":true,"packageManager":"yarn@4.17.0","workspaces":["../sibling"]}"#,
        )
        .unwrap();
        std::fs::write(
            sibling.join("package.json"),
            r#"{"name":"@fixture/sibling","version":"1.0.0","dependencies":{"is-odd":"3.0.1"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("yarn.lock"),
            r#"__metadata:
  version: 10
  cacheKey: 10c0

"@fixture/sibling@workspace:../sibling":
  version: 0.0.0-use.local
  resolution: "@fixture/sibling@workspace:../sibling"
  languageName: unknown
  linkType: soft

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft
"#,
        )
        .unwrap();

        assert_eq!(
            yarn_drift_reason(&root).as_deref(),
            Some("../sibling: is-odd@3.0.1 is not satisfied by yarn.lock"),
            "supported parent-relative workspace importers must not bypass drift validation"
        );
    }

    /// pnpm declares no conflict between `--ignore-pnpmfile` and the pnpmfile
    /// path flags: `=false` runs the named files and `true` runs none.
    #[test]
    fn pnpmfile_paths_combine_with_ignore_pnpmfile_either_way() {
        for ignore in ["--ignore-pnpmfile=false", "--ignore-pnpmfile"] {
            let argv = [
                ignore,
                "--pnpmfile",
                "h.cjs",
                "--global-pnpmfile",
                "g.cjs",
                "react",
            ];
            let (_, add) = parse!(AddCli, "add", &argv);
            assert!(
                add.pnpmfile.is_some() && add.global_pnpmfile.is_some(),
                "add {ignore}"
            );
            let (_, up) = parse!(UpdateCli, "up", &argv);
            assert!(
                up.pnpmfile.is_some() && up.global_pnpmfile.is_some(),
                "update {ignore}"
            );
        }
    }

    /// The aube args types parse through nub's stamped verb roots with their
    /// upstream spellings intact — spot-checked on the daily drivers
    /// (deeper flag semantics are upstream's tests; this guards the
    /// augment/flatten wiring and the alias spellings nub advertises).
    #[test]
    fn verb_args_parse_with_aubes_upstream_flag_spellings() {
        let (_, add) = parse!(
            AddCli,
            "add",
            &["-D", "-E", "--allow-build=esbuild", "lodash", "react"]
        );
        assert!(add.save_dev && add.save_exact);
        assert_eq!(add.allow_build, ["esbuild"]);
        assert_eq!(add.packages, ["lodash", "react"]);

        let (_, add) = parse!(
            AddCli,
            "add",
            &["--allow-similar-name", "--allow-new-name", "reylo"]
        );
        assert!(add.allow_similar_name && add.allow_new_name && !add.allow_low_downloads);

        let (_, rm) = parse!(RemoveCli, "rm", &["-g", "lodash"]);
        assert!(rm.global);
        assert_eq!(rm.packages, ["lodash"]);

        let (_, up) = parse!(UpdateCli, "up", &["--latest", "--no-save", "react"]);
        assert!(up.latest && up.no_save);
        assert_eq!(up.packages, ["react"]);

        let (_, dlx) = parse!(
            DlxCli,
            "dlx",
            &["-p", "cowsay", "-c", "cowsay hi", "|", "tr"]
        );
        assert!(dlx.shell_mode);
        assert_eq!(dlx.package, ["cowsay"]);
        // trailing var-arg: everything after the first positional rides along
        assert_eq!(dlx.params, ["cowsay hi", "|", "tr"]);

        // one representative for the rest of the family's flag surfaces
        let (_, dedupe) = parse!(DedupeCli, "dedupe", &["--check"]);
        assert!(dedupe.check);
        let (_, prune) = parse!(PruneCli, "prune", &["--prod", "--no-optional"]);
        assert!(prune.prod && prune.no_optional);
        let (_, fetch) = parse!(FetchCli, "fetch", &["-P"]);
        assert!(fetch.prod && !fetch.dev);
        let (_, link) = parse!(LinkCli, "link", &["../sibling"]);
        assert_eq!(link.package.as_deref(), Some("../sibling"));
        let (_, ab) = parse!(ApproveBuildsCli, "approve-builds", &["--all"]);
        assert!(ab.all);
        let (_, imp) = parse!(ImportCli, "import", &["--force"]);
        assert!(imp.force);
        let (_, rb) = parse!(RebuildCli, "rb", &["esbuild"]);
        assert_eq!(rb.packages, ["esbuild"]);

        let (_, patch) = parse!(
            PatchCli,
            "patch",
            &["lodash@4.17.21", "--edit-dir", "/tmp/edit"]
        );
        assert_eq!(patch.package, "lodash@4.17.21");
        assert_eq!(patch.edit_dir.as_deref(), Some(Path::new("/tmp/edit")));
        let (_, pc) = parse!(
            PatchCommitCli,
            "patch-commit",
            &["/tmp/edit/user", "--patches-dir", "fixes", "-w"]
        );
        assert_eq!(pc.edit_dir, Path::new("/tmp/edit/user"));
        assert_eq!(pc.patches_dir, Path::new("fixes"));
        let (_, pr) = parse!(PatchRemoveCli, "patch-remove", &["lodash@4.17.21"]);
        assert_eq!(pr.packages, ["lodash@4.17.21"]);
    }

    /// A bare `nubx <tool>` DLX fallback (run when the bin is absent from
    /// `node_modules/.bin`) hands the tool to the engine's `dlx` as a plain
    /// positional with args forwarded verbatim — `npx`/`pnpm dlx` semantics:
    /// the tool name doubles as the package (no `-p`, so the engine resolves the
    /// real bin name from the package's `bin` map), nothing is run through `sh -c`
    /// (no `-c`), and no lifecycle scripts are auto-approved (no `--allow-build`).
    #[test]
    fn nubx_dlx_fallback_forwards_tool_and_args_with_no_dlx_flags() {
        let flags = crate::cli::NubxDlxFlags::default();
        let verb = nubx_dlx_args(
            "cowsay",
            &["-f".into(), "tux".into(), "hi there".into()],
            &flags,
        );
        // Tool is the positional; args ride after it untouched (a tool flag like
        // `-f` is the tool's, never consumed by nubx/dlx).
        assert_eq!(verb.params, ["cowsay", "-f", "tux", "hi there"]);
        // With no `-p`, the tool name is the package — the engine derives the bin.
        assert!(verb.package.is_empty(), "no -p: tool name is the package");
        assert!(
            !verb.shell_mode,
            "no -c: tool argv must round-trip, not sh -c"
        );
        assert!(verb.allow_build.is_empty(), "no scripts auto-approved");

        // A tool with no args still produces a single-positional invocation.
        let bare = nubx_dlx_args("serve", &[], &flags);
        assert_eq!(bare.params, ["serve"]);
    }

    /// `nubx -p <spec> <bin> [args]` populates `DlxArgs.package` with the spec(s)
    /// and keeps `<bin>` as the positional, so the engine fetches the package and
    /// runs the named bin from it (npx's package≠bin decoupling).
    #[test]
    fn nubx_dlx_package_flag_drives_the_fetch_set() {
        let flags = crate::cli::NubxDlxFlags {
            package: vec!["@tanstack/cli".into()],
            ..Default::default()
        };
        let verb = nubx_dlx_args("tanstack", &["--help".into()], &flags);
        assert_eq!(verb.package, ["@tanstack/cli"], "-p spec drives the fetch");
        assert_eq!(
            verb.params,
            ["tanstack", "--help"],
            "the positional bin + its args still ride params[0..]"
        );
    }

    /// The nub-honored global flags ride every engine verb and merge into
    /// the EffectiveFilter exactly like aube's compute_effective_filter
    /// (`-r` = `--filter=*`, explicit selectors win).
    #[test]
    fn engine_globals_parse_and_merge_into_the_effective_filter() {
        let (globals, _) = parse!(AddCli, "add", &["-C", "/tmp", "-r", "lodash"]);
        assert_eq!(globals.dir.as_deref(), Some(Path::new("/tmp")));
        assert_eq!(globals.filter.effective_filter().filters, ["*"]);

        let (globals, _) = parse!(
            RemoveCli,
            "remove",
            &["-r", "--filter", "app...", "--fail-if-no-match", "lodash"]
        );
        let filter = globals.filter.effective_filter();
        assert_eq!(filter.filters, ["app..."], "explicit --filter beats -r");
        assert!(filter.fail_if_no_match);

        let (globals, _) = parse!(UpdateCli, "update", &["-r", "--filter-prod", "lib"]);
        let filter = globals.filter.effective_filter();
        assert!(filter.filters.is_empty(), "--filter-prod alone beats -r");
        assert_eq!(filter.filter_prods, ["lib"]);
    }

    /// A shared flag a verb ignores still parses, and its help says nothing
    /// about it.
    #[test]
    fn ignored_shared_flags_parse_but_are_not_documented() {
        let argv = [
            "--filter",
            "app",
            "-r",
            "--os",
            "linux",
            "--minimum-release-age",
            "3d",
        ];
        let (globals, _) = parse!(LinkCli, "link", &argv);
        assert_eq!(globals.filter.filter, ["app"]);
        let help = LinkCli::long_help("nub link");
        for flag in ["--filter", "--recursive", "--os", "--minimum-release-age"] {
            assert!(!help.contains(flag), "`nub link` ignores {flag}: {help}");
        }
    }

    /// Usage errors and --help settle at the nub layer: help goes through
    /// the help-grade rewrite (aube's doc comments name the engine and its
    /// config files — `aube/pnpm`, `aube-workspace.yaml`, `aube-lock.yaml`,
    /// `$AUBE_HOME` all appear upstream), errors carry the engine's
    /// CLI-usage exit code. Sweeps every wired verb's rendered help.
    #[test]
    fn parse_outcomes_are_rewritten_and_exit_like_the_engine() {
        // An unknown flag is a usage error → EXIT_CLI_USAGE. It is only one
        // because every root sets `unknown_flags = "error"`; usage's default
        // would bind the token as a value.
        match PruneCli::parse_argv("nub prune", &owned(&["--definitely-not-a-flag"])) {
            Parsed::Exit(code) => assert_eq!(code, aube_codes::exit::EXIT_CLI_USAGE),
            Parsed::Ok(_) => panic!("unknown flag must not parse"),
        }
        for (typed, help) in [
            ("add", AddCli::long_help("nub add")),
            ("remove", RemoveCli::long_help("nub remove")),
            ("update", UpdateCli::long_help("nub update")),
            ("import", ImportCli::long_help("nub import")),
            ("dedupe", DedupeCli::long_help("nub dedupe")),
            ("prune", PruneCli::long_help("nub prune")),
            ("rebuild", RebuildCli::long_help("nub rebuild")),
            ("fetch", FetchCli::long_help("nub fetch")),
            ("link", LinkCli::long_help("nub link")),
            ("unlink", UnlinkCli::long_help("nub unlink")),
            (
                "approve-builds",
                ApproveBuildsCli::long_help("nub approve-builds"),
            ),
            (
                "ignored-builds",
                IgnoredBuildsCli::long_help("nub ignored-builds"),
            ),
            ("dlx", DlxHelpCli::long_help("nub dlx")),
            ("create", CreateCli::long_help("nub create")),
            ("patch", PatchCli::long_help("nub patch")),
            (
                "patch-commit",
                PatchCommitCli::long_help("nub patch-commit"),
            ),
            (
                "patch-remove",
                PatchRemoveCli::long_help("nub patch-remove"),
            ),
        ] {
            assert!(
                !help.to_lowercase().contains("aube"),
                "nub {typed} help must be brand-clean: {help}"
            );
            assert!(
                help.contains(&format!("nub {typed}")),
                "usage names nub {typed}: {help}"
            );
        }
    }

    /// The pnpm lockfile version is read from every shape pnpm has shipped,
    /// past pnpm 11's leading document, whose own version says nothing about
    /// the project's. Missing or garbage returns None (the engine diagnoses
    /// those).
    #[test]
    fn pnpm_lockfile_version_is_read_from_every_shape_pnpm_writes() {
        for (content, version) in [
            ("lockfileVersion: '9.0'\nimporters:\n", Some("9.0")),
            ("lockfileVersion: '6.0'\ndependencies:\n", Some("6.0")),
            ("lockfileVersion: 5.4\ndependencies:\n", Some("5.4")),
            (
                "---\nlockfileVersion: '9.0'\n\n---\n{\n\t\"lockfileVersion\": \"13.0\",\n",
                Some("13.0"),
            ),
            ("importers:\n  .: {}\n", None),
        ] {
            assert_eq!(parse_pnpm_lockfile_version(content), version, "{content}");
        }
    }

    /// The refusal names the detected version, the pnpm era that wrote it,
    /// the v9 requirement, and the re-lock remedy — and carries the engine's
    /// stable unsupported-format code rewritten to nub's namespace (the
    /// contract scripts branch on).
    #[test]
    fn unsupported_lockfile_version_error_names_version_era_and_remedy() {
        let msg = unsupported_lockfile_version_error("6.0").to_string();
        assert!(msg.contains("lockfileVersion 6.0 (pnpm 8)"), "{msg}");
        assert!(msg.contains("nub reads v9 (pnpm 9+)"), "{msg}");
        assert!(msg.contains("Re-lock under pnpm 9+"), "{msg}");
        assert!(
            msg.contains("ERR_NUB_LOCKFILE_UNSUPPORTED_FORMAT") && !msg.contains("ERR_AUBE_"),
            "code must be rebranded to nub's namespace: {msg}"
        );

        let msg = unsupported_lockfile_version_error("13.0").to_string();
        assert!(msg.contains("lockfileVersion 13.0;"), "{msg}");
        assert!(msg.contains("Remove `format: v13`"), "{msg}");

        // An unrecognized version still refuses, just without the era hint.
        let msg = unsupported_lockfile_version_error("4.0").to_string();
        assert!(msg.contains("lockfileVersion 4.0;"), "{msg}");
    }

    /// The yarn gate names the verb it refused and a copy-pasteable yarn
    /// remedy (the daily mutating drivers each pass their own).
    #[test]
    fn yarn_gate_error_names_verb_and_remedy() {
        let err = yarn_gate_error(
            "add",
            "adding a dependency re-resolves and rewrites yarn.lock",
            &yarn_remedy("add", &["lodash".to_string()]),
        );
        let msg = err.to_string();
        assert!(
            msg.contains("nub add: refusing to modify yarn.lock"),
            "{msg}"
        );
        assert!(msg.contains("yarn add lodash"), "{msg}");
    }

    /// fd capture round-trips engine prints so the rewrite can reach raw
    /// println/eprintln sites (unix; the non-unix fallback is a documented
    /// pass-through). Writes at the fd level — libtest's output capture
    /// hooks Rust's `print!` machinery thread-locally, so a `println!` here
    /// would be swallowed before it ever reached fd 1 (the production
    /// engine prints run uncaptured and do reach the fd).
    #[cfg(unix)]
    #[test]
    fn fd_capture_round_trips_raw_prints() {
        let (value, captured) = crate::pm_engine::with_fd_captured(1, || {
            let line = b"Run `aube install` to execute their scripts.\n";
            // SAFETY: plain write(2) on fd 1, which the helper owns here.
            let wrote = unsafe { libc::write(1, line.as_ptr().cast(), line.len()) };
            assert_eq!(wrote, line.len() as isize, "raw write must not short");
            42
        });
        assert_eq!(value, 42);
        // `contains`, not `ends_with`/equality: fd 1 redirection is
        // process-global, so the libtest harness's own progress lines
        // ("test … ok") from parallel tests can land anywhere in the capture
        // window — before OR after our write — so neither a prefix nor a
        // suffix check is stable. The contract under test is narrow and fully
        // pinned by presence: the raw write survives the capture, the rewrite
        // reaches it (the rewritten `nub install` line is present), and the
        // rewrite neutralized the engine's `aube` brand (the un-rewritten
        // `aube install` form is absent).
        let rewritten = present::rewrite(&captured);
        assert!(
            rewritten.contains("Run `nub install` to execute their scripts.\n"),
            "captured+rewritten stream must contain the rewritten engine line, got: {rewritten:?}"
        );
        assert!(
            !rewritten.contains("Run `aube install`"),
            "rewrite must neutralize the engine's aube brand, got: {rewritten:?}"
        );
    }

    /// Seed nub's OWN canonical lockfile in `dir` so the stamp's "nub wrote its
    /// neutral format" gate passes. The profile has the lockfile's name, and a test beside
    /// this one can register it at any time.
    fn seed_nub_lockfile(dir: &Path) {
        super::super::identity::register();
        std::fs::write(
            dir.join(aube_lockfile::aube_lock_filename(dir)),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();
    }

    /// The virgin stamp writes the `devEngines.packageManager` caret range
    /// object, appended at the manifest tail (the `preserve_order` editor never
    /// reflows the user's existing keys), and NEVER the hard `packageManager`
    /// pin. Gating on virginity is the caller's job; this asserts the write
    /// itself.
    #[test]
    fn virgin_stamp_writes_dev_engines_range_at_tail() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "{\n  \"name\": \"app\",\n  \"version\": \"1.0.0\"\n}\n",
        )
        .unwrap();
        seed_nub_lockfile(dir.path());

        stamp_virgin_dev_engines(dir.path());

        let written = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(
            manifest.pointer("/devEngines/packageManager"),
            Some(&serde_json::json!({
                "name": "nub",
                "version": format!("^{}", env!("CARGO_PKG_VERSION")),
                "onFail": "ignore"
            })),
            "value must be the non-locking caret range on the running nub version"
        );
        assert!(
            manifest.get("packageManager").is_none(),
            "the virgin stamp must NOT write the hard packageManager pin: {written:?}"
        );
        // Tail-append + format preservation: the pre-existing keys keep their
        // order and the new key lands last, so the diff is one added block.
        assert!(
            written.contains("\"version\": \"1.0.0\",\n  \"devEngines\""),
            "stamp must append after the user's keys, not reflow them: {written:?}"
        );
    }

    /// The stamp NEVER overwrites an existing `devEngines.packageManager`. The
    /// `truly_fresh` gate keys on lockfiles + pnpm-named files, not on manifest
    /// declarations, so a hand-written foreign `devEngines.packageManager` can
    /// reach this path — and imposing nub's brand over it would break the
    /// symmetric brand boundary. A sibling `devEngines` entry is left intact.
    #[test]
    fn virgin_stamp_never_overwrites_an_existing_dev_engines_pin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"app","devEngines":{"packageManager":{"name":"pnpm","version":"^10"},"runtime":{"name":"node"}}}"#,
        )
        .unwrap();
        seed_nub_lockfile(dir.path());

        stamp_virgin_dev_engines(dir.path());

        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest.pointer("/devEngines/packageManager/name"),
            Some(&serde_json::json!("pnpm")),
            "a foreign devEngines.packageManager must not be clobbered by the nub stamp"
        );
        assert_eq!(
            manifest.pointer("/devEngines/runtime/name"),
            Some(&serde_json::json!("node")),
            "a sibling devEngines entry survives"
        );
    }

    /// A successful install in a directory with NO `package.json` must not fail
    /// or scaffold one — the stamp is best-effort and silently no-ops (nub never
    /// creates a manifest).
    #[test]
    fn virgin_stamp_is_silent_noop_without_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        // Hermeticity guard: the stamp walks UP for a manifest root, so if the
        // tempdir sits under a checkout (TMPDIR inside a repo) it could reach an
        // ancestor `package.json` and the no-op intent wouldn't hold. Assert the
        // precondition and skip rather than risk touching an unrelated manifest.
        if super::super::install_root(dir.path()).is_some() {
            return;
        }
        stamp_virgin_dev_engines(dir.path());
        assert!(
            !dir.path().join("package.json").exists(),
            "stamp must never scaffold a missing package.json"
        );
    }

    /// The shared gate every modifying verb (`install`/`add`/`remove`/`update`)
    /// routes through: stamp iff the op SUCCEEDED (`code == 0`) AND the project
    /// was virgin at session build (`truly_fresh`). A failed op or a non-virgin
    /// project never stamps — this is what makes `nub add <pkg>` as the first
    /// command stamp, while a 2nd op (or any incumbent PM) does not.
    #[test]
    fn stamp_if_virgin_gates_on_success_and_freshness() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("package.json");
        let seed = "{\n  \"name\": \"app\"\n}\n";
        let session = |truly_fresh: bool| EngineSession {
            detected: None,
            runtime: tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap(),
            truly_fresh,
            cwd: dir.path().to_path_buf(),
            root: dir.path().to_path_buf(),
            detached: false,
        };
        let stamped = |p: &Path| std::fs::read_to_string(p).unwrap().contains("devEngines");

        seed_nub_lockfile(dir.path());

        std::fs::write(&pkg, seed).unwrap();
        stamp_if_virgin(&session(true), 0);
        assert!(stamped(&pkg), "virgin + success must stamp");

        std::fs::write(&pkg, seed).unwrap();
        stamp_if_virgin(&session(true), 1);
        assert!(!stamped(&pkg), "a failed op (code != 0) must not stamp");

        std::fs::write(&pkg, seed).unwrap();
        stamp_if_virgin(&session(false), 0);
        assert!(!stamped(&pkg), "a non-virgin project must not stamp");
    }

    /// Stamp ONLY when nub wrote its own neutral lockfile. A virgin project that
    /// resolved to a FOREIGN lockfile format (e.g. `default_lockfile_format=pnpm`
    /// writes `pnpm-lock.yaml`, not nub's lockfile) is NOT stamped — that
    /// lockfile is already the PM signal, and a nub claim beside it would
    /// misrepresent the project.
    #[test]
    fn virgin_stamp_skips_when_nub_wrote_no_neutral_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "{\n  \"name\": \"app\"\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();

        stamp_virgin_dev_engines(dir.path());

        let written = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        assert!(
            !written.contains("devEngines"),
            "a foreign-format lockfile must not get a nub stamp: {written:?}"
        );
    }
}
