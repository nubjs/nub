//! Package-manager verbs through the embedded aube engine (vendor/aube,
//! linked as a library; no subprocess).
//!
//! This module is the shared plumbing; the verbs themselves live in four
//! per-family modules:
//!
//! - [`install_family`] — dependency-graph mutation and linking (`install`,
//!   `ci`, `add`, `remove`, `update`, `link`, `patch*`, …). All are wired to
//!   the embedded engine; `install`/`ci` dispatch via live parser verbs.
//! - [`info_family`] — read-only project/graph/registry queries (`list`,
//!   `why`, `outdated`, `audit`, `view`, …).
//! - [`publish_family`] — registry writes, packaging, and auth (`publish`,
//!   `pack`, `version`, `login`, `dist-tag`, …).
//! - [`store_config_family`] — store/cache forensics and settings
//!   (`store`, `cache`, `config`, `cat-file`, …).
//!
//! All engine output flows through [`present`]: miette reports are rendered
//! with the `ERR_AUBE_*` → `ERR_NUB_*` / `WARN_AUBE_*` → `WARN_NUB_*`
//! rewrite, engine doc URLs stripped, message-level `aube` verb spellings
//! rebranded, and exit codes mapped via the engine's own exit table.
//!
//! # Verb registry
//!
//! [`ENGINE_VERBS`] registers the complete aube verb surface (read from
//! `vendor/aube/crates/aube/src/lib.rs::Commands`) minus two exclusion sets:
//!
//! - **nub-reserved** (collision policy: nub verbs win): `run`
//!   (+`run-script`), `exec` (+`x`), `test` (+`t`), `start`, `stop`,
//!   `restart`, `install-test` (+`it`) — the script-runner family routes to
//!   nub's own runner or stays an error, exactly as today; `node`, `pm`,
//!   `watch`, `upgrade` are nub-native namespaces (so aube's `upgrade`
//!   alias on `update` is dropped — `nub update`/`up` is dependency update,
//!   `nub upgrade` is self-update). The `External` bare-script catch-all is
//!   also out: bare `nub <script>` stays banned.
//! - **tool-identity** (they describe the aube tool, not the project):
//!   `sponsors`, `diag`, `doctor`, `completion`, `usage`. The internal
//!   `__node-gyp-bootstrap` re-entry verb is also outside the registry but
//!   IS wired — as an early intercept in cli.rs dispatching to
//!   [`run_node_gyp_bootstrap`], because the engine's lazy node-gyp shims
//!   re-invoke `current_exe()` (= nub) with it mid-lifecycle-script.
//!
//! `install`/`i`/`ci` are *not* in the registry: they are live parser verbs
//! in `cli.rs` (SUBCOMMANDS) dispatching straight to
//! [`install_family::run_install`] / [`install_family::run_ci`]. `init` is
//! not in the registry either — the spelling is nub's own project scaffold,
//! a native subcommand (`src/init.rs`).
//! Every other registered verb is wired to the engine through its family
//! module, except the deliberate exclusions — `recursive` (no meta-verb;
//! use `-r`/`--filter` on the verb), `clean`/`purge` (nub doesn't delete
//! node_modules for you), `deploy` (not yet wired), and `sbom` (engine
//! branding in the document body — info_family module doc) — which error
//! with honest per-verb messages in their family dispatchers.

pub(crate) mod builds_move;
mod bun_config;
mod compat_db;
pub mod config_scope;
mod duplicate_home;
mod expo_compat;
pub(crate) mod git_checkout;
pub mod identity;
pub mod info_family;
pub mod install_family;
mod install_report;
pub mod log;
pub mod min_release_age;
pub mod output;
pub mod phantom_closure;
pub mod platform_flags;
pub(crate) mod pnpm_settings;
pub mod present;
pub mod publish_family;
mod remix_compat;
use nub_core::resource_limits;
pub mod store_config_family;
mod switch_patches;
pub mod unsupported_config;
pub mod use_align;
pub mod use_nub;
pub mod vite_compat;
mod yarn_patches;

pub(crate) use install_family::run_tool;
pub use install_family::{
    CiFlags, InstallFlags, WorkspaceFilterFlags, run_ci, run_dlx_for_nubx, run_install,
};
pub use min_release_age::{AgeGateFlags, ResolveAgeFlags};
pub use output::OutputFlags;
pub use platform_flags::PlatformFlags;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aube_lockfile::LockfileKind;
use aube_manifest::workspace::WorkspaceRule;
use aube_util::home::NpmrcHome;
use aube_util::overrides::OverrideSelection;
use aube_util::pkg::{MemberPick, PlainRanges};
use aube_util::{
    AddConvention, Allow, AllowedSources, CheckoutSettings, LockfilePlace, NamelessMembers,
    PackJson, PeerHoisting, RebuildHooks, TagStandIn, WorkspaceMembership,
};

/// Serializes tests that touch the process-global engine state — the
/// `aube_util` embedder profile (`set_embedder`, set-once) and the
/// `EngineContext` posture (`update_engine_context`, last-write-wins RwLock).
/// Any test that drives `engine_brand_preflight` / a family `run_verb`
/// (which registers `NUB` and writes `read_branded_pnpm_config` from the test
/// process's cwd) races a test that READS that posture
/// (e.g. the workspace-root walk, gated on `read_branded_pnpm_config`). Both
/// sides hold this guard so the global state is stable for the reader's
/// duration.
///
/// The posture is the default one when a turn starts and again when it ends, by
/// a panic too: a test that names the fields it cares about can't be read
/// through a field that another test left behind.
#[cfg(test)]
pub(crate) struct EngineGuard {
    _turn: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl EngineGuard {
    pub(crate) fn take() -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = LOCK.lock().unwrap_or_else(|error| error.into_inner());
        aube_util::set_engine_context(aube_util::EngineContext::default());
        Self { _turn }
    }
}

#[cfg(test)]
impl Drop for EngineGuard {
    fn drop(&mut self) {
        aube_util::set_engine_context(aube_util::EngineContext::default());
    }
}

/// How the lifecycle scripts of an install that took over a typed `npm
/// install` or `npm ci` run, which is npm's contract for them. Set by the
/// npm-routing shim before the engine session opens.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct RoutedLifecycle {
    /// Run them under the Node on PATH: no pin lookup, no provisioning, no
    /// augmentation. The user typed `npm ci` / `npm install` (or the npm-ci
    /// GitHub Action did), so a project's `.nvmrc` pointing at a Node the
    /// machine lacks must neither download one nor build native addons against
    /// a different Node than the one the job's `node` is.
    pub node_from_path: bool,
    /// Environment for every script, on top of the runtime-augmentation overlay
    /// [`apply_lifecycle_augmentation`] builds: npm's `NODE_ENV=production`
    /// under an effective `omit=dev`. Per child, never the process environment
    /// (A19).
    pub env: Vec<(String, String)>,
}

static ROUTED_LIFECYCLE: std::sync::OnceLock<RoutedLifecycle> = std::sync::OnceLock::new();

impl RoutedLifecycle {
    pub fn apply(self) {
        let _ = ROUTED_LIFECYCLE.set(self);
    }

    fn current() -> Self {
        ROUTED_LIFECYCLE.get().cloned().unwrap_or_default()
    }
}

/// The four engine verb families. One module per family; each family module
/// owns the wiring (args parsing, options construction, output routing) for
/// its verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Install,
    Info,
    Publish,
    StoreConfig,
}

/// One registered engine verb: its canonical spelling, accepted aliases
/// (mirroring aube's own aliases), owning family, and the options it takes.
pub struct VerbSpec {
    pub canonical: &'static str,
    pub aliases: &'static [&'static str],
    pub family: Family,
    /// The table the verb's words are parsed against. `None` for a verb nub
    /// registers only to refuse.
    pub table: Option<fn() -> &'static usage_rs::Command<'static>>,
}

impl VerbSpec {
    /// Whether the arguments go to a program that the command starts, not to nub.
    pub(crate) fn runs_a_tool(&self) -> bool {
        matches!(self.canonical, "dlx" | "create")
    }
}

/// The registered aube verb surface, per the module doc's
/// exclusion rules. Spellings must be unique across canonicals + aliases and
/// disjoint from cli.rs's SUBCOMMANDS and PM_VERBS (asserted in tests here
/// and in cli.rs).
pub const ENGINE_VERBS: &[VerbSpec] = &[
    // ── install family: dependency-graph mutation + linking ────────────
    VerbSpec {
        canonical: "add",
        aliases: &["a"],
        family: Family::Install,
        table: Some(install_family::AddCli::command),
    },
    VerbSpec {
        canonical: "remove",
        aliases: &["rm", "uninstall", "un", "uni"],
        family: Family::Install,
        table: Some(install_family::RemoveCli::command),
    },
    // aube also aliases `upgrade` here; that spelling is nub's self-update.
    VerbSpec {
        canonical: "update",
        aliases: &["up"],
        family: Family::Install,
        table: Some(install_family::UpdateCli::command),
    },
    VerbSpec {
        canonical: "import",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::ImportCli::command),
    },
    VerbSpec {
        canonical: "dedupe",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::DedupeCli::command),
    },
    VerbSpec {
        canonical: "prune",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::PruneCli::command),
    },
    VerbSpec {
        canonical: "rebuild",
        aliases: &["rb"],
        family: Family::Install,
        table: Some(install_family::RebuildCli::command),
    },
    VerbSpec {
        canonical: "fetch",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::FetchCli::command),
    },
    VerbSpec {
        canonical: "link",
        aliases: &["ln"],
        family: Family::Install,
        table: Some(install_family::LinkCli::command),
    },
    VerbSpec {
        canonical: "unlink",
        aliases: &["dislink"],
        family: Family::Install,
        table: Some(install_family::UnlinkCli::command),
    },
    VerbSpec {
        canonical: "approve-builds",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::ApproveBuildsCli::command),
    },
    VerbSpec {
        canonical: "ignored-builds",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::IgnoredBuildsCli::command),
    },
    VerbSpec {
        canonical: "patch",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::PatchCli::command),
    },
    VerbSpec {
        canonical: "patch-commit",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::PatchCommitCli::command),
    },
    VerbSpec {
        canonical: "patch-remove",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::PatchRemoveCli::command),
    },
    VerbSpec {
        canonical: "clean",
        aliases: &[],
        family: Family::Install,
        table: None,
    },
    // `purge` is aube's alias-shaped variant of clean (commands::clean::run_purge).
    VerbSpec {
        canonical: "purge",
        aliases: &[],
        family: Family::Install,
        table: None,
    },
    VerbSpec {
        canonical: "deploy",
        aliases: &[],
        family: Family::Install,
        table: None,
    },
    // `x` is the short fetch-and-run spelling (the `x` in `nubx`/`bunx`; `bun x`
    // == `bunx` == dlx). It aliases dlx — NOT exec — so `nub x <tool>` fetches a
    // missing tool, matching the `nubx` standalone binary.
    VerbSpec {
        canonical: "dlx",
        aliases: &["x"],
        family: Family::Install,
        table: Some(install_family::DlxCli::command),
    },
    VerbSpec {
        canonical: "create",
        aliases: &[],
        family: Family::Install,
        table: Some(install_family::CreateCli::command),
    },
    // `init` is deliberately NOT registered: the spelling belongs to nub's
    // own project scaffold (src/init.rs, a native subcommand), not the engine's
    // npm-style manifest write — the fourth deliberate pnpm-compat exception
    // (AGENTS.md); design record in internal/commands/init.md.
    // Workspace fanout meta-verb. Registered so it errors with the honest
    // "use -r on the verb" message rather than the generic not-a-command
    // fallback (install_family::run_verb).
    VerbSpec {
        canonical: "recursive",
        aliases: &["multi", "m"],
        family: Family::Install,
        table: None,
    },
    // ── info family: read-only queries ──────────────────────────────────
    VerbSpec {
        canonical: "list",
        aliases: &["ls"],
        family: Family::Info,
        table: Some(info_family::ListCli::command),
    },
    // `la`/`ll` are aube's hidden list-long variants (ListArgs + long=true).
    VerbSpec {
        canonical: "la",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::ListCli::command),
    },
    VerbSpec {
        canonical: "ll",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::ListCli::command),
    },
    VerbSpec {
        canonical: "why",
        aliases: &["w"],
        family: Family::Info,
        table: Some(info_family::WhyCli::command),
    },
    VerbSpec {
        canonical: "outdated",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::OutdatedCli::command),
    },
    VerbSpec {
        canonical: "audit",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::AuditCli::command),
    },
    VerbSpec {
        canonical: "licenses",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::LicensesCli::command),
    },
    VerbSpec {
        canonical: "deprecations",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::DeprecationsCli::command),
    },
    VerbSpec {
        canonical: "peers",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::PeersCli::command),
    },
    VerbSpec {
        canonical: "query",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::QueryCli::command),
    },
    VerbSpec {
        canonical: "check",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::CheckCli::command),
    },
    VerbSpec {
        canonical: "bin",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::BinCli::command),
    },
    VerbSpec {
        canonical: "root",
        aliases: &[],
        family: Family::Info,
        table: Some(info_family::RootCli::command),
    },
    VerbSpec {
        canonical: "sbom",
        aliases: &[],
        family: Family::Info,
        table: None,
    },
    VerbSpec {
        canonical: "view",
        aliases: &["info", "show", "v"],
        family: Family::Info,
        table: Some(info_family::ViewCli::command),
    },
    // Native registry full-text search (formerly an npm-only fallback).
    VerbSpec {
        canonical: "search",
        aliases: &[],
        family: Family::Info,
        table: Some(publish_family::SearchCli::command),
    },
    // ── publish family: registry writes, packaging, auth ────────────────
    VerbSpec {
        canonical: "publish",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::PublishCli::command),
    },
    VerbSpec {
        canonical: "pack",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::PackCli::command),
    },
    VerbSpec {
        canonical: "version",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::VersionCli::command),
    },
    VerbSpec {
        canonical: "deprecate",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::DeprecateCli::command),
    },
    VerbSpec {
        canonical: "undeprecate",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::UndeprecateCli::command),
    },
    VerbSpec {
        canonical: "dist-tag",
        aliases: &["dist-tags"],
        family: Family::Publish,
        table: Some(publish_family::DistTagCli::command),
    },
    VerbSpec {
        canonical: "unpublish",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::UnpublishCli::command),
    },
    VerbSpec {
        canonical: "login",
        aliases: &["adduser"],
        family: Family::Publish,
        table: Some(publish_family::LoginCli::command),
    },
    VerbSpec {
        canonical: "logout",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::LogoutCli::command),
    },
    // Native account/registry verbs (formerly npm-only fallbacks upstream).
    // `stage` is intentionally absent: it is not a real npm/pnpm command, so
    // it falls through to the unknown-command path rather than being refused.
    VerbSpec {
        canonical: "whoami",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::WhoamiCli::command),
    },
    VerbSpec {
        canonical: "owner",
        aliases: &["owners"],
        family: Family::Publish,
        table: Some(publish_family::OwnerCli::command),
    },
    VerbSpec {
        canonical: "token",
        aliases: &[],
        family: Family::Publish,
        table: Some(publish_family::TokenCli::command),
    },
    // ── store/config family: store + cache forensics, settings ──────────
    VerbSpec {
        canonical: "store",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(store_config_family::StoreCli::command),
    },
    VerbSpec {
        canonical: "cache",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(store_config_family::CacheCli::command),
    },
    VerbSpec {
        canonical: "cat-file",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(store_config_family::CatFileCli::command),
    },
    VerbSpec {
        canonical: "cat-index",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(store_config_family::CatIndexCli::command),
    },
    VerbSpec {
        canonical: "find-hash",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(store_config_family::FindHashCli::command),
    },
    VerbSpec {
        canonical: "config",
        aliases: &["c"],
        family: Family::StoreConfig,
        table: Some(store_config_family::ConfigCli::command),
    },
    // hidden config get/set shorthands upstream.
    VerbSpec {
        canonical: "get",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(|| store_config_family::config_shorthand("get")),
    },
    VerbSpec {
        canonical: "set",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(|| store_config_family::config_shorthand("set")),
    },
    // Native package.json editors (formerly npm-only fallbacks).
    VerbSpec {
        canonical: "pkg",
        aliases: &[],
        family: Family::StoreConfig,
        table: Some(store_config_family::PkgCli::command),
    },
    VerbSpec {
        canonical: "set-script",
        aliases: &["ss"],
        family: Family::StoreConfig,
        table: Some(store_config_family::SetScriptCli::command),
    },
];

/// Resolve a typed verb (canonical or alias) to its registry entry.
pub fn lookup_verb(name: &str) -> Option<&'static VerbSpec> {
    ENGINE_VERBS
        .iter()
        .find(|spec| spec.canonical == name || spec.aliases.contains(&name))
}

/// Dispatch a registered engine verb to its family module. `typed` is the
/// spelling the user actually wrote (echoed in errors and the PM-fallback
/// hint); `pm_hint` is the project's detected package manager.
pub fn dispatch_verb(
    spec: &'static VerbSpec,
    typed: &str,
    args: &[String],
    pm_hint: &str,
) -> Result<i32> {
    match spec.family {
        Family::Install => install_family::run_verb(spec, typed, args, pm_hint),
        Family::Info => info_family::run_verb(spec, typed, args, pm_hint),
        Family::Publish => publish_family::run_verb(spec, typed, args, pm_hint),
        Family::StoreConfig => store_config_family::run_verb(spec, typed, args, pm_hint),
    }
}

/// The engine's hidden node-gyp re-entry verb: `__node-gyp-bootstrap
/// <project-dir>` resolves (bootstrapping on first use) the cached
/// node-gyp and prints its executable path on stdout. The lazy shims the
/// engine drops into a project's `.bin` re-invoke `current_exe()` with
/// this verb mid-lifecycle-script — and under nub, `current_exe()` IS
/// nub — so cli.rs intercepts the spelling before the parser and lands here.
/// The printed path is data for the shim (it lands under nub's own cache
/// root, which the identity profile's `cache_namespace` carries), so stdout
/// is passed through; failures route through the brand rewrite like every
/// other engine report.
pub(crate) fn run_node_gyp_bootstrap(args: &[String]) -> Result<i32> {
    let [project_dir] = args else {
        anyhow::bail!("usage: nub __node-gyp-bootstrap <project-dir>");
    };
    // Register nub's static identity FIRST so the bootstrap's cache lands under
    // nub's namespace (`$XDG_CACHE/nub/pm/tools/node-gyp`, via the identity's
    // `cache_namespace`) rather than aube's. This re-entry runs as a fresh
    // child process spawned by the engine's lazy shim (`AUBE_NODE_GYP_EXE
    // __node-gyp-bootstrap <dir>`, where `current_exe()` is nub) before any other
    // preflight, so the namespace registration has to happen here. Whose rules hold goes by
    // the working directory, which is the built package's folder or wherever a script went.
    let project = std::path::Path::new(project_dir);
    std::env::set_current_dir(project)
        .with_context(|| format!("could not enter {}", project.display()))?;
    engine_brand_preflight();
    // The embed facade's bootstrap entry resolves/bootstraps the cached
    // node-gyp and returns its executable, which is printed on stdout for the
    // shim to exec. Drive it on a fresh runtime; route any failure through the
    // brand rewrite like every other engine report.
    let rt = build_runtime()?;
    match rt.block_on(aube::embed::bootstrap_node_gyp(project)) {
        Ok(binary) => {
            // node-gyp runs next, under the project's Node, so put that Node's
            // headers where node-gyp looks before it downloads them
            // (`nub_core::node::headers`). Nub's own `node` does it too, but with
            // `--node` a script's `node` isn't Nub. Plain discovery, never provisioning:
            // the version logic fires only where node-version-management puts
            // it. Best effort, since node-gyp's own download stays the fallback.
            if let Ok(node) = nub_core::node::discovery::discover_node(project) {
                nub_core::node::headers::seed_node_gyp_cache(
                    node.path.as_std_path(),
                    &node.version.to_string(),
                    &[],
                );
            }
            println!("{}", binary.display());
            Ok(0)
        }
        Err(report) => Ok(present::emit_report(&report)),
    }
}

/// Where `lockfileDir` moves the lockfile of the project at `dir`. An engine session sets
/// [`EngineContext::lockfile_place`](aube_util::EngineContext), and this is for the commands
/// that have none.
fn moved_lockfile(dir: &Path) -> Option<LockfilePlace> {
    aube::lockfile_place(dir).filter(|place| matches!(place, LockfilePlace::Moved { .. }))
}

/// The env document of the `pnpm-lock.yaml` of the project at `dir`, which records the
/// pinned pnpm. Only this leading document is read.
fn pnpm_env_lockfile(dir: &Path) -> Option<aube_lockfile::pnpm::EnvLockfile> {
    // `lockfileDir` can keep the lockfile elsewhere, and no session has said so yet.
    ensure_engine_config_policy();
    let dir = match moved_lockfile(dir) {
        Some(LockfilePlace::Moved { dir, .. }) => dir,
        _ => dir.to_path_buf(),
    };
    let file = std::fs::File::open(dir.join("pnpm-lock.yaml")).ok()?;
    let env = aube_lockfile::pnpm::read_env_document(file).ok()??;
    aube_lockfile::pnpm::EnvLockfile::parse(&env)
}

/// The integrity the lockfile of the project at `dir` records for the pinned
/// `pnpm` at `version` — the digest a cold pnpm 11+ download is checked against
/// when the pin carries no `+sha512` hash of its own.
pub(crate) fn pnpm_lockfile_integrity(dir: &Path, version: &str) -> Option<String> {
    pnpm_env_lockfile(dir)?
        .package_manager_integrity("pnpm", version)
        .map(str::to_string)
}

/// The pnpm version the lockfile of the project at `dir` records — what a
/// pnpm 11.1.3+ `devEngines.packageManager` range runs when it allows it.
pub(crate) fn pnpm_lockfile_version(dir: &Path) -> Option<String> {
    pnpm_env_lockfile(dir)?
        .package_manager_dependencies()?
        .get("pnpm")
        .map(|dep| dep.version.clone())
}

/// Record the pnpm a project now pins in `pnpm-lock.yaml`'s env document —
/// the last step of `nub pm use pnpm`, whose lockfile alignment (keep,
/// convert, rename) writes only the project document. Returns the version
/// recorded, `None` when the lockfile already pins it or the pin is one
/// pnpm does not record (pnpm 10 and below).
pub(crate) fn sync_pnpm_package_manager_pin(root: &Path) -> Result<Option<String>> {
    record_pnpm_package_manager_pin(root, None)
}

/// [`sync_pnpm_package_manager_pin`], moving a range pin's record to `target`
/// (`nub pm update`) instead of keeping the version already recorded.
pub(crate) fn record_pnpm_package_manager_pin(
    root: &Path,
    target: Option<&str>,
) -> Result<Option<String>> {
    let session = engine_session_quiet(Some(root))?;
    session
        .runtime
        .block_on(aube::package_manager_pin::record_pnpm_env_lockfile(
            root,
            target,
            aube_registry::NetworkMode::Online,
        ))
        .map_err(|report| anyhow::anyhow!("{}", present::render_report(&report)))
}

/// The shared stub error for registered-but-unwired verbs: names the verb
/// and gives the user's real-PM command so nobody is left stranded. Every
/// *current* registration has an explicit arm (wired or an honest per-verb
/// exclusion message), so this only fires for a future verb added to the
/// registry before its family arm — a safety net, not a backlog marker.
pub(crate) fn stub_error(typed: &str, args: &[String], pm_hint: &str) -> anyhow::Error {
    let fallback = std::iter::once(format!("{pm_hint} {typed}"))
        .chain(args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    anyhow::anyhow!(
        "nub {typed}: not wired to the embedded engine yet\n\
         \x20\x20run it with your package manager for now:\n\
         \x20\x20\x20\x20{fallback}"
    )
}

/// One prepared engine invocation: the project's resolved PM identity
/// (layout-policy input) plus the tokio runtime the command runs on. Every
/// family verb starts by calling [`engine_session`] instead of re-deriving
/// the preflight/runtime recipe.
pub(crate) struct EngineSession {
    pub(crate) detected: Option<DetectedLockfile>,
    pub(crate) runtime: tokio::runtime::Runtime,
    /// No PM-preference lockfile signal at session-build time — no lockfile of
    /// ANY package manager (npm/pnpm/yarn/bun, NOR nub's own canonical lockfile)
    /// and no pnpm-named file (`is_truly_fresh_project` keys on those, not on the
    /// manifest's declaration fields). Captured BEFORE the engine writes
    /// anything, so it reflects the pre-install state: the FIRST install in a
    /// virgin project sees `true`; every subsequent install (nub's lockfile now
    /// present ⇒ `detected` is `Some`) sees `false`. The install family reads
    /// this to stamp the `devEngines.packageManager` caret range exactly once,
    /// on the virgin install (and never over an existing `devEngines` pin).
    /// Always `false` on a detached session, which has no project to stamp.
    pub(crate) truly_fresh: bool,
    /// The resolved working directory the session ran in (after `--dir`).
    pub(crate) cwd: PathBuf,
    /// The project the command acts on ([`install_root`]), or `cwd` with none around
    /// it. What the install family writes itself, it writes here.
    pub(crate) root: PathBuf,
    /// Built by [`engine_session_global_install`] or [`engine_session_scratch`]:
    /// the command installs or links into a directory nub owns, never the project at `cwd`, so the install
    /// family's post-steps that write the project (the engine stamp, the
    /// release-age exclusions, the Vite compat files) skip.
    pub(crate) detached: bool,
}

/// Build the shared engine context for one verb invocation: apply `--dir`,
/// register the brand/seam toggles, resolve the project's PM identity
/// (declared-first, walking up), push the embedder setting defaults, and
/// construct the runtime. Idempotent at the seam level (every seam is a
/// `OnceLock`), which fits nub's one-command-per-process CLI shape.
///
/// Identity resolution is the engine's declaration-aware policy
/// (`aube_lockfile::resolve_project_lockfile_kind` — pin-over-inference per
/// `identity-policy` (no such document), Axiom 1), so a declared PM outranks
/// stray lockfiles, a declared-but-contradicted project errors loudly here
/// (rendered through [`present`], with the `nub pm use` remedy), and an
/// undeclared multi-lockfile project errors as ambiguous instead of
/// silently picking by filename precedence.
///
/// Ordering is load-bearing: the brand preflight must run before *any*
/// engine code touches project config — even identity resolution reads the
/// workspace yaml transitively (`resolve_project_lockfile_kind` →
/// `aube_lock_filename` → `git_branch_lockfile_enabled` → workspace-config
/// load), and the toggled getters freeze on first read. The embedder
/// defaults are the one seam that *needs* the resolution result, so they
/// land after it (they feed settings resolution, which no detection-path
/// code consults).
pub(crate) fn engine_session(dir: Option<&Path>) -> Result<EngineSession> {
    engine_session_inner(
        dir,
        ConfigScopeNoise::Warn,
        IdentityStrictness::Strict,
        VirtualStoreLocality::Default,
        InstallConfig::Project,
        SessionTarget::Project,
    )
}

/// [`engine_session`] for `nub ci` — identical resolution (Warn + Strict, it
/// writes/reads the project lockfile) but forces a PROJECT-LOCAL virtual store
/// (GVS off, isolation kept). `nub ci` is the frozen, ephemeral, deploy-oriented
/// install; its `node_modules` is almost always COPY-relocated (multi-stage
/// Docker) or thrown away, and a machine-global virtual store makes that tree
/// non-relocatable — every `.store/<dep>` becomes an absolute symlink into
/// `~/.cache/nub/pm/store` that a `COPY --from` leaves dangling (#241).
/// Forcing the store project-local yields the self-contained, COPY-safe tree
/// `CI=1 nub install` already produces, while keeping the isolated layout's
/// phantom-dep protection. An explicit user `enableGlobalVirtualStore`/
/// `nodeLinker` still wins — this is an embedder-tier default (mirrors how
/// `aube dlx` defaults GVS off for its scratch installs).
// @lat: [[research/gvs-in-ci#7. Recommendation]]
pub(crate) fn engine_session_ci(dir: Option<&Path>) -> Result<EngineSession> {
    engine_session_inner(
        dir,
        ConfigScopeNoise::Warn,
        IdentityStrictness::Strict,
        VirtualStoreLocality::ProjectLocal,
        InstallConfig::Project,
        SessionTarget::Project,
    )
}

/// [`engine_session`] for the GLOBAL forms of `add`/`remove`/`update` (one
/// install dir per global package), bare `link` and `unlink -g` (the
/// global-links registry): commands that install or link into a directory nub
/// owns rather than the CWD project. The `-g` forms that read those
/// directories (`list`, `outdated`, `root`, `bin`, `approve-builds`,
/// `ignored-builds`) take it too, so each finds them where `add -g` put them.
///
/// pnpm runs a global install with no root project manifest and no workspace
/// (`globalAdd.ts` passes `rootProjectManifest: undefined`, `workspaceDir:
/// undefined`), and so does this session: the CWD project's identity is never
/// resolved, so a multi-lockfile, contradicted or Plug'n'Play project cannot
/// block the command; its `overrides`/`packageExtensions` are not the override
/// sources (the engine applies whatever source is registered to every manifest
/// it installs, the global one included); and the embedder defaults are a fresh
/// Nub directory's, with no project scanned. The registry config is the one a
/// run from a fresh directory reads, user and global rc only, as npm reads no
/// project config in global mode. The Node that runs lifecycle scripts still
/// follows the CWD, as it would for any package manager a shell there runs, but
/// without the caller's Plug'n'Play loader.
pub(crate) fn engine_session_global_install(dir: Option<&Path>) -> Result<EngineSession> {
    engine_session_inner(
        dir,
        ConfigScopeNoise::Silent,
        IdentityStrictness::Lenient,
        VirtualStoreLocality::Default,
        InstallConfig::User,
        SessionTarget::Global,
    )
}

/// [`engine_session_global_install`] for the TRANSIENT families (`nubx`/`dlx`,
/// plain `exec` dlx-fallback, `create`), which fetch into a scratch project.
/// Detached the same way, with one difference: the scratch install keeps the
/// CWD project's registry config and its policy on what may be fetched, as
/// `pnpm dlx` does (the engine copies both into the scratch project).
pub(crate) fn engine_session_scratch(dir: Option<&Path>) -> Result<EngineSession> {
    engine_session_inner(
        dir,
        ConfigScopeNoise::Silent,
        IdentityStrictness::Lenient,
        VirtualStoreLocality::Default,
        InstallConfig::Scratch,
        SessionTarget::Scratch,
    )
}

/// [`engine_session`] for a git dependency's checkout, in the process that
/// installs it ([`git_checkout`]). The checkout is a project of its own, but not
/// one the user keeps: nothing it says about itself warns or refuses, a Yarn
/// Plug'n'Play repository included, whose `prepare` runs from a `node_modules`
/// tree here.
fn engine_session_git_checkout(dir: &Path) -> Result<EngineSession> {
    engine_session_inner(
        Some(dir),
        ConfigScopeNoise::Silent,
        IdentityStrictness::Lenient,
        VirtualStoreLocality::Default,
        InstallConfig::Project,
        SessionTarget::Checkout,
    )
}

/// [`engine_session`] for the read-only PROJECT-GRAPH families that resolve
/// the project's dependency tree from its lockfile (`list`, `why`, `outdated`,
/// `query`, `audit`, `licenses`, `deprecations`, `peers`, `check`). The
/// config-scoping FILTER still applies — `why` / `outdated` should reflect the
/// same effective override set a real install would — but the user-facing
/// scoping *warnings* and the `catalog:`-under-the-wrong-PM hard error are
/// suppressed: those are install-time UX, and surfacing them on a `nub why`
/// would be noise. Identity resolution stays STRICT: these commands READ the
/// project lockfile, so a multi-lockfile ambiguity must be a loud error — a
/// silent degrade to no-identity would yield an empty/wrong graph. See the
/// config-scoping policy ([`config_scope`]).
pub(crate) fn engine_session_quiet(dir: Option<&Path>) -> Result<EngineSession> {
    engine_session_inner(
        dir,
        ConfigScopeNoise::Silent,
        IdentityStrictness::Strict,
        VirtualStoreLocality::Default,
        InstallConfig::Project,
        SessionTarget::Project,
    )
}

/// [`engine_session_quiet`] for GLOBAL-SCOPE commands that never read or write
/// the project's lockfile: the global store/cache forensics (`store`, `cache`,
/// `cat-file`, `cat-index`, `find-hash`), config get/set, the registry/auth
/// surface (`publish`, `pack`, `version`, `deprecate`/`undeprecate`,
/// `dist-tag`, `unpublish`, `login`/`logout`, `whoami`, `owner`, `token`),
/// package.json edits (`pkg`, `set-script`), and the pure registry-query /
/// path-print verbs (`view`, `search`, `bin`, `root`). Because none of these
/// consume the project's resolved PM identity, a multi-lockfile /
/// declaration-contradiction project must NOT block them — identity resolution
/// runs LENIENT (degrades to no-identity instead of hard-erroring
/// `ERR_NUB_LOCKFILE_AMBIGUOUS`), exactly like the transient dlx path (#197).
/// This is the same `IdentityStrictness` machinery, applied to the global-scope
/// read class rather than the transient fetch-and-run class. The STRICT
/// ambiguity guard remains for the mutating install family (writes the
/// lockfile) and the project-graph readers above (see [`engine_session_quiet`]).
/// A command's `-g` form (`add -g`, `root -g`) takes
/// [`engine_session_global_install`] instead: this session still derives its
/// defaults, override sources and config policy from the CWD project, which is
/// what `nub config` should report and what a global install must not inherit.
pub(crate) fn engine_session_global(dir: Option<&Path>) -> Result<EngineSession> {
    engine_session_inner(
        dir,
        ConfigScopeNoise::Silent,
        IdentityStrictness::Lenient,
        VirtualStoreLocality::Default,
        InstallConfig::None,
        SessionTarget::Project,
    )
}

/// Whether an identity-resolution failure (multi-lockfile ambiguity, declared
/// PM contradicted by the on-disk lockfile) is a HARD ERROR or degrades to
/// no-identity. `Strict` — the default for every project-reading/-writing
/// family — surfaces the loud diagnostic with the `nub pm use` remedy.
/// `Lenient` — the global-scope read class (store/cache/config/registry/path,
/// see [`engine_session_global`]) — swallows it and proceeds with no resolved
/// identity, because those commands never read or write the CWD project's
/// lockfile. A detached session resolves no identity at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityStrictness {
    Strict,
    Lenient,
}

/// Whether [`engine_session_inner`] emits the config-scoping warnings and
/// the catalog hard-error (install-family) or stays silent (read-only
/// families) while still applying the scoping filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigScopeNoise {
    Warn,
    Silent,
}

/// Where the isolated layout's virtual store materializes. `Default` engages
/// the machine-global virtual store (the shared, cross-project fast path) per
/// the embedder default; `ProjectLocal` forces GVS off so the store lands
/// inside `node_modules/.store` (real dirs + relative symlinks) — a self-
/// contained, COPY-relocatable tree. Only `nub ci` requests `ProjectLocal`
/// (see [`engine_session_ci`]); isolation/phantom-dep protection is preserved
/// either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualStoreLocality {
    Default,
    ProjectLocal,
}

/// Which nub-native `install` block this command consumes. `Project` is the
/// CWD project's file over the user's own. `User` is the user's alone, for a
/// global install. `Scratch` splits the block: the layout is the user's, since
/// the scratch project's tree is not the project's, while release age is the
/// project's policy on what may be fetched and applies to a fetched tool too.
/// `None` is for commands that install nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallConfig {
    Project,
    User,
    Scratch,
    None,
}

/// What the session installs into. `Global` ([`engine_session_global_install`])
/// and `Scratch` ([`engine_session_scratch`]) are detached from the CWD
/// project: no identity, no project override sources, a fresh Nub directory's
/// defaults, no project Plug'n'Play loader. Only `Scratch` keeps the project's
/// registry config. `Checkout` ([`engine_session_git_checkout`]) is a project,
/// except for what it takes from the one that asked for it
/// ([`git_checkout::Requester`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionTarget {
    Project,
    Global,
    Scratch,
    Checkout,
}

fn engine_session_inner(
    dir: Option<&Path>,
    noise: ConfigScopeNoise,
    strictness: IdentityStrictness,
    store_locality: VirtualStoreLocality,
    install_config: InstallConfig,
    target: SessionTarget,
) -> Result<EngineSession> {
    // Register the embedder profile BEFORE initializing diagnostics: the diag
    // recorder reads its toggles through the active profile's `diag_env_prefix`
    // (`NUB` under nub), so it must see NUB — not the AUBE fallback — at init,
    // or `NUB_DIAG_*` is missed and `AUBE_DIAG_*` wrongly read. `register()` is
    // an idempotent set-once OnceLock, so the later `engine_brand_preflight()`
    // (which calls it again as its first step, alongside the project-state-
    // dependent config surface) is a no-op for the registration.
    identity::register();
    // Install nub's selective-subtree disk-materialize expansion hook
    // (unconditionally on for users). It expands the disk-materialize seed to its
    // ancestor-closure + phantom-target hoists at link time; under the internal A/B
    // seam it's a no-op and the install path is byte-identical (pure symlink).
    // Idempotent set-once, like `identity::register()`.
    phantom_closure::register();
    // Arm the dynamic per-version phantom PRODUCER: an extract-time store hook
    // that scans each fetched package and writes a per-content verdict sidecar
    // (`phantom_closure`, above, is the CONSUMER that reads those sidecars to seed
    // the closure). On for users; a no-op only under the same internal A/B seam.
    // Idempotent set-once.
    crate::dynamic_phantom::register();
    git_checkout::register();
    // Initialize the diagnostics recorder from NUB_DIAG_* env vars so that
    // `NUB_DIAG_SUMMARY=1 nub install` surfaces the same per-phase/per-op
    // spans + summary table that `AUBE_DIAG_SUMMARY=1 aube install` does. The
    // OnceLock inside diag::init() makes this idempotent.
    aube_util::diag::init();
    // Raise the open-file-descriptor soft limit toward the hard ceiling. The aube
    // engine does this in its own startup, but nub dispatches the command impls
    // directly and never runs that path — without this a large concurrent install
    // exhausts macOS's stingy default soft limit (256) and dies with
    // `Too many open files (os error 24)`.
    resource_limits::raise_nofile_limit();
    if let Some(on) = crate::cli::color_choice() {
        aube::set_color(on);
    }
    apply_dir(dir)?;
    // Install-family `-C/--dir` is verb-local, so this is the first point at
    // which its final effective cwd is known. Initialize exactly one project
    // snapshot here; the ordinary CLI routes have already initialized theirs,
    // making this call an inert OnceLock read on those paths.
    crate::cli::initialize_config_snapshot(false, false)?;
    if target == SessionTarget::Global {
        apply_engine_config_policy_for(SessionTarget::Global);
    } else {
        engine_brand_preflight();
    }
    aube_registry::config::check_saved_logins().map_err(|why| {
        present::carry(miette::miette!(
            code = aube_codes::errors::ERR_AUBE_INVALID_AUTH_SETTING,
            "{why}"
        ))
    })?;
    let cwd = std::env::current_dir()?;
    let root = install_root(&cwd).unwrap_or_else(|| cwd.clone());
    let detached = matches!(target, SessionTarget::Global | SessionTarget::Scratch);
    let detected = if detached {
        None
    } else {
        resolve_project_identity(&cwd, strictness)?
    };
    // Role-first lifecycle UA (two-mode model, the maintainer 2026-06-10): in compat
    // mode nub plays the incumbent PM's role completely, so the UA dep
    // postinstalls sniff leads with that PM's token (`pnpm/<ver> nub/<ver>
    // node/v<ver> …`, nub always second); under nub identity or in a fresh
    // project the first token is nub's. Lifecycle-only — the registry UA and
    // stream-time tool naming stay on the `nub/<ver>` product identity set in
    // [`engine_brand_preflight`] (telemetry never lies).
    let requester = git_checkout::requester().filter(|_| target == SessionTarget::Checkout);
    let node_from = requester.map_or(cwd.as_path(), |requester| &requester.node_from);
    let lifecycle_ua = lifecycle_ua_product(detected.as_ref(), &cwd, node_from, target);
    aube_util::update_engine_context(|c| c.lifecycle_user_agent_product = Some(lifecycle_ua));
    // Config-scoping policy (CP-3): mirror the active PM's graph-shaping
    // config (pins/catalogs), never silently. Computed AFTER identity
    // resolves (it needs the role) and BEFORE the embedder defaults / engine
    // run so the scoped override source and trusted-deps toggle are in place
    // when the resolver reads them. Filter applies in every family; warnings
    // + the catalog hard-error are install-family only (see `noise`).
    if detached {
        apply_detached_config_scope();
    } else {
        apply_config_scope(detected.as_ref(), &root, noise)?;
    }
    // Abort the install when the project requests Plug'n'Play (nodeLinker: pnp
    // in .yarnrc.yml, or Yarn Berry's default): nub installs a node_modules
    // tree, so honoring the lockfile under PnP would silently produce a
    // materially different on-disk layout than yarn's. Install-family only
    // (`noise == Warn`); read-only PM commands don't reach here.
    if noise == ConfigScopeNoise::Warn {
        pnp_fatal_if_requested(detected.as_ref(), &cwd)?;
    }
    // Truly-fresh = no PM-preference signal anywhere (no lockfile, no
    // declaration, no pnpm-named file). On this path nub claims identity via the
    // neutral lockfile: the embedder default flips to `nub.lock`, the quiet
    // identity marker the classifier reads back as nub. Any incumbent signal
    // makes the project pnpm-shaped/compat and is respected untouched. On a
    // virgin install the install family ALSO stamps the non-locking
    // `devEngines.packageManager` caret range (see
    // `install_family::stamp_virgin_dev_engines`) — safe ONLY because
    // `truly_fresh` proves no other PM owns the project (the symmetric brand
    // boundary). `nub pm use nub@<exact>` remains the explicit opt-in for the
    // hard `packageManager: nub@<v>` pin.
    let truly_fresh = !detached && is_truly_fresh_project(&root, detected.as_ref());
    // Set-unless-user-set: ranks below CLI flags, env vars, and every
    // config file in the engine's settings precedence. A detached session's
    // target is a directory nub made, so it gets a fresh Nub directory's.
    let mut setting_defaults = if detached {
        setting_defaults_for(None, "nub", store_locality)
    } else {
        nub_setting_defaults(detected.as_ref(), truly_fresh, &root, store_locality)
    };
    // A detached session installs into a directory nub made, so nub owns it.
    let native_mode = detached || native_pm_mode(detected.as_ref(), truly_fresh, &root);
    // The `nub.jsonc` layout fields apply under every identity. Resolution
    // fields remain Nub-identity-only in `scoped_install_settings`. Quiet
    // project-graph readers apply the same split without warning.
    let config = crate::project_config::effective_config();
    let project = config.map(|config| &config.values.install);
    let user = config
        .and_then(|config| config.global.as_ref())
        .map(|user| &user.values.install);
    let nub_manages_caller = install_config == InstallConfig::Scratch && nub_manages(&cwd);
    let release_age = if nub_manages_caller { project } else { user };
    let scratch = crate::project_config::InstallConfig {
        linker: user.and_then(|user| user.linker.clone()),
        public_hoist: user.and_then(|user| user.public_hoist.clone()),
        ..release_age.cloned().unwrap_or_default()
    };
    let install = match install_config {
        InstallConfig::Project => project,
        InstallConfig::User => user,
        InstallConfig::Scratch => Some(&scratch),
        InstallConfig::None => None,
    };
    let mut native_install = lower_native_install_settings_for_mode(install, &setting_defaults)?;
    // In another package manager's project the release age is that project's own
    // to set, in its own files, so the user's `nub.jsonc` is only the default.
    if install_config == InstallConfig::Scratch && !nub_manages_caller {
        setting_defaults.append(&mut native_install.resolution);
    }
    if !native_mode
        && noise == ConfigScopeNoise::Warn
        && let Some(install) = install
    {
        warn_install_config_scoped_out(install, detected.as_ref(), &root);
    }
    let mut scoped = scoped_install_settings(&native_install, native_mode, store_locality);
    if let Some(requester) = requester {
        requester.apply_release_age(&mut scoped);
    }
    git_checkout::set_requester(node_from, &scoped);
    aube_settings::set_embedder_defaults(setting_defaults);
    aube_util::update_engine_context(move |c| {
        c.project_config_settings = scoped;
        // Not before the settings above, which decide it.
        c.lockfile_place = Some(aube::lockfile_place);
    });
    // `runtimeOnFail`, new in pnpm 11, is read here and not as a setting: Nub doesn't
    // act on it, but it decides which runtimes pnpm's lockfile holds. Nub itself
    // downloads any Node a project declares, so a `nub.lock` keeps every one.
    let runtime_downloads = match &detected {
        Some(DetectedLockfile {
            kind: LockfileKind::Pnpm,
            dir,
            ..
        }) => {
            let has_setting = declared_pnpm_major_in(dir).is_none_or(|major| major >= 11);
            let yaml = aube_manifest::workspace::load_raw(dir).unwrap_or_default();
            let on_fail = yaml.get("runtimeOnFail").filter(|_| has_setting);
            on_fail.map(|on_fail| on_fail.as_str() == Some("download"))
        }
        _ => Some(true),
    };
    aube_util::update_engine_context(|c| c.runtime_downloads = runtime_downloads);
    phantom_closure::set_native_config_seed(native_install.eject);
    // Route the engine's lifecycle scripts through nub's runtime augmentation
    // (project-pinned + augmented Node, shim on PATH, preload) — the SAME
    // augmentation `nub run` / `nub exec` apply, so run / exec / lifecycle
    // share one source. Closes the ABI bug where dep build scripts (node-gyp)
    // compiled against ambient Node instead of the project's. Default-empty
    // overlay when augmentation can't engage ⇒ behavior preserved.
    let detached_scripts = detached || target == SessionTarget::Checkout;
    apply_lifecycle_augmentation(node_from, detached_scripts)?;
    let extra = RoutedLifecycle::current().env;
    let extra: Vec<_> = extra
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    if !extra.is_empty() {
        aube_util::update_engine_context(move |c| c.env_overlay.extend(extra));
    }
    apply_lifecycle_script_shell();
    Ok(EngineSession {
        detected,
        runtime: build_runtime()?,
        truly_fresh,
        cwd,
        root,
        detached,
    })
}

/// The project `install` block, lowered into layout and resolution settings.
/// Keeping the groups explicit lets CI override store locality and keeps the
/// linker eject seed separate from ordinary engine settings.
#[derive(Debug, Default, PartialEq, Eq)]
struct NativeInstallSettings {
    /// How `node_modules` is arranged.
    layout: Vec<(String, String)>,
    /// Which version a range selects. The compatibility guarantee.
    resolution: Vec<(String, String)>,
    /// `linker.eject` — layout, but also seeded into the phantom closure, which
    /// is why it is carried out of band rather than only as a lowered setting.
    eject: Vec<String>,
}

/// Compose the engine-visible settings, scoping the two groups differently.
/// Layout applies under every identity, while release-age resolution settings
/// apply only when Nub owns the project.
/// `nub ci` additionally keeps its virtual store project-local so its frozen
/// tree remains COPY-relocatable even when the project spells `linker: global`.
fn scoped_install_settings(
    lowered: &NativeInstallSettings,
    native_mode: bool,
    store_locality: VirtualStoreLocality,
) -> Vec<(String, String)> {
    // Release-age resolution follows the incumbent's lockfile and config, so a
    // Nub-native resolution field applies only once Nub is the project's own
    // manager. Layout applies under every identity, with `nub.jsonc` as its
    // canonical project file. Gating layout on
    // `native_mode` too would leave a pnpm 11 project with nowhere to write it,
    // since pnpm 11's `.npmrc` allowlist drops the neutral spelling as well.
    let mut settings = lowered.layout.clone();
    if native_mode {
        settings.extend(lowered.resolution.iter().cloned());
    }
    if store_locality == VirtualStoreLocality::ProjectLocal {
        settings.retain(|(key, value)| !(key == "enableGlobalVirtualStore" && value == "true"));
    }
    settings
}

/// Announce a nub-native `install` field dropped because the project has an
/// incumbent package manager. Named in nub's own vocabulary and dim-styled to
/// sit alongside the config-scoping warnings.
fn warn_install_config_scoped_out(
    install: &crate::project_config::InstallConfig,
    detected: Option<&DetectedLockfile>,
    cwd: &Path,
) {
    let written = install_fields_written(install);
    if written.is_empty() {
        return;
    }
    let pm = active_role(detected, cwd).display();
    let dim = scope_warning_uses_dim();
    for field in written {
        let line = format!(
            "nub: `{field}` ignored — it is nub-native install config, and this project resolves as \
             {pm}. Run `nub pm use nub` to make nub the project's package manager."
        );
        if dim {
            eprintln!("\x1b[2m{line}\x1b[0m");
        } else {
            eprintln!("{line}");
        }
    }
}

/// Which nub-native `install` fields the project actually wrote, in nub's vocabulary.
fn install_fields_written(install: &crate::project_config::InstallConfig) -> Vec<&'static str> {
    // Layout fields are absent on purpose: `install.linker` and
    // `install.publicHoist` apply under every identity, so announcing them as
    // dropped would be false. Only the resolution half is nub-identity-scoped.
    [
        (
            "install.minimumReleaseAge",
            install.minimum_release_age.is_some(),
        ),
        (
            "install.minimumReleaseAgeExclude",
            install.minimum_release_age_exclude.is_some(),
        ),
    ]
    .into_iter()
    .filter_map(|(field, written)| written.then_some(field))
    .collect()
}

/// The role of the project a command run from `cwd` acts on: the package manager it
/// declares, else its lockfile's. Without either it goes by what the first install will
/// write: `nub.lock` makes the project Nub's ([`is_truly_fresh_project`]), and a file of
/// another package manager keeps it that one's. So the next install goes by the same
/// settings.
fn role_or_surface(
    declared: Option<&str>,
    kind: Option<LockfileKind>,
    cwd: &Path,
) -> config_scope::Role {
    config_scope::role_of(declared, kind).unwrap_or_else(|| {
        let root = install_root(cwd);
        let root = root.as_deref().unwrap_or(cwd);
        if is_truly_fresh_project(root, None) {
            return config_scope::Role::Nub;
        }
        resolve_config_surface(root).role()
    })
}

/// [`role_or_surface`] by what the lockfile's project declares, else the one at `cwd`.
fn active_role(detected: Option<&DetectedLockfile>, cwd: &Path) -> config_scope::Role {
    let declared = detected
        .and_then(|detected| nub_core::pm::resolve::declared_pm_raw(&detected.dir))
        .or_else(|| nub_core::pm::resolve::declared_pm_raw(cwd));
    role_or_surface(
        declared.as_ref().map(|(name, _)| name.as_str()),
        detected.map(|detected| detected.kind),
        cwd,
    )
}

/// Whether Nub owns this project. Release-age fields in the `install` block use
/// this gate; layout fields apply under every identity.
fn native_pm_mode(detected: Option<&DetectedLockfile>, truly_fresh: bool, cwd: &Path) -> bool {
    if truly_fresh {
        return true;
    }
    // A project with no lockfile at all is not Nub's unless `truly_fresh` above
    // already said so — a lone `packageManager: nub` declaration does not make
    // an otherwise-unresolved tree nub-identity.
    detected.is_some() && active_role(detected, cwd) == config_scope::Role::Nub
}

/// [`native_pm_mode`] for the project at or above `cwd`, for a caller with no
/// session of its own for that project.
fn nub_manages(cwd: &Path) -> bool {
    let root = install_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let detected = resolve_project_identity(cwd, IdentityStrictness::Lenient).unwrap_or(None);
    let truly_fresh = is_truly_fresh_project(&root, detected.as_ref());
    native_pm_mode(detected.as_ref(), truly_fresh, &root)
}

/// The engine settings this project's own `nub.jsonc` supplies, plus whether
/// nub owns the project.
///
/// The config surface needs both to decide where a write belongs, and it runs
/// OUTSIDE the engine session that normally computes them — `nub config` builds
/// no install context, so `engine_context().project_config_settings` is empty
/// on that path and reading it would report "nothing is shadowed" for every
/// project. Resolved from the same lowering the session uses, so the answer
/// tracks the real injection instead of predicting it a second time.
///
/// The embedder defaults are resolved for real rather than passed empty. They
/// are not value-only: under `linker: global` an injected dependency puts
/// `hoist=true` in the defaults, and that SUPPRESSES the
/// `enableGlobalVirtualStore` push entirely. Passing `&[]` therefore invented a
/// supplied setting the real session never injects, and refused an `.npmrc`
/// write the install would have honored — a false refusal, which is the worst
/// failure this guard has, since it breaks a configuration that works.
pub(crate) fn project_supplied_settings(cwd: &Path) -> (Vec<String>, bool) {
    let root = install_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let detected = resolve_project_identity(cwd, IdentityStrictness::Lenient).unwrap_or(None);
    let truly_fresh = is_truly_fresh_project(&root, detected.as_ref());
    let native_mode = native_pm_mode(detected.as_ref(), truly_fresh, &root);
    let defaults = nub_setting_defaults(
        detected.as_ref(),
        truly_fresh,
        &root,
        VirtualStoreLocality::Default,
    );
    // The config verbs dispatch through `lookup_verb` and RETURN before the
    // parser match that initializes the snapshot for ordinary routes, so on this
    // path `effective_config` is unset unless it is asked for here. Without
    // this the whole check reported "nothing is shadowed" for every project —
    // inert, and silently so, because failing to recognize a shadow just lets
    // the write through.
    //
    // A failure reports "supplies nothing" rather than propagating: a
    // malformed `nub.jsonc` means we cannot know what it supplies, and refusing
    // every `config set` on the strength of an unparseable file would be a
    // worse answer than the `.npmrc` write this project already gets today.
    // Returning here rather than falling through also keeps that promise when
    // some earlier path in the same process already populated the snapshot.
    if crate::cli::initialize_config_snapshot(false, false).is_err() {
        return (Vec::new(), native_mode);
    }
    let Some(config) = crate::project_config::effective_config() else {
        return (Vec::new(), native_mode);
    };
    let mut supplied = Vec::new();
    if let Ok(lowered) =
        lower_native_install_settings_for_mode(Some(&config.values.install), &defaults)
    {
        supplied.extend(lowered.layout.iter().map(|(key, _)| key.clone()));
        // Release-age settings reach the engine only under nub's own identity
        // (`scoped_install_settings`), so under an incumbent they shadow
        // nothing and the `.npmrc` value is the one that gets read.
        if native_mode {
            supplied.extend(lowered.resolution.iter().map(|(key, _)| key.clone()));
        }
    }
    // `verifyDeps` is read by `crate::verify_deps` rather than through the
    // settings tier, and only an explicit value from a nub CONFIG FILE outranks
    // `.npmrc` there. `sources` also carries the CLI and environment overlays,
    // so testing "not defaulted" would let `NUB_VERIFY_DEPS` masquerade as a
    // `nub.jsonc` field: the write meant for runs WITHOUT that variable would be
    // refused, and the advice would name a field that still loses to the env.
    if config
        .sources
        .get(&crate::project_config::ConfigKey::VerifyDeps)
        .is_some_and(|s| {
            matches!(
                s.kind,
                crate::project_config::ConfigSourceKind::Project
                    | crate::project_config::ConfigSourceKind::Global
            )
        })
    {
        supplied.push("verifyDepsBeforeRun".to_string());
    }
    (supplied, native_mode)
}

fn lower_native_install_settings(
    install: &crate::project_config::InstallConfig,
    embedder_defaults: &[(String, String)],
) -> Result<NativeInstallSettings> {
    use crate::project_config::{Hoist, LinkerConfig};

    // Only `pnp` still bails here. The pairings the old flat trio rejected at
    // install time — hoist under a shared store, eject under a project-local one
    // — are now unrepresentable in `linker`, so they fail at the line the user
    // wrote instead of after a resolve.
    if matches!(install.linker, Some(LinkerConfig::Pnp)) {
        anyhow::bail!(
            "nub: `install.linker: \"pnp\"` is reserved and not supported yet [ERR_NUB_CONFIG_UNSUPPORTED]"
        );
    }

    let mut layout: Vec<(String, String)> = Vec::new();
    let mut push = |key: &str, value: &str| layout.push((key.to_string(), value.to_string()));
    let mut eject_patterns: Option<Vec<String>> = None;
    if let Some(linker) = install.linker.as_ref() {
        // Both symlink layouts are aube's `isolated`; they differ only in where
        // the store lives, which is `enableGlobalVirtualStore`.
        push(
            "nodeLinker",
            match linker {
                LinkerConfig::Global { .. } | LinkerConfig::Isolated { .. } => "isolated",
                LinkerConfig::Hoisted => "hoisted",
                LinkerConfig::Pnp => unreachable!("pnp rejected above"),
            },
        );
        match linker {
            LinkerConfig::Isolated { hoist } => {
                push("enableGlobalVirtualStore", "false");
                match hoist {
                    Some(Hoist::Bool(enabled)) => {
                        push("hoist", &enabled.to_string());
                        if *enabled {
                            push("hoistPattern", "*");
                        }
                    }
                    Some(Hoist::Patterns(patterns)) => {
                        push("hoist", "true");
                        push("hoistPattern", &patterns.join(","));
                    }
                    None => {}
                }
            }
            LinkerConfig::Global { eject } => {
                // Injected dependencies require the hidden hoist tree, which in
                // turn requires a project-local store. That unconditional engine
                // default wins over a request for the ordinary global layout:
                // never emit an explicit GVS=true that would turn the compatible
                // combination into the engine's `hoist`/GVS contradiction.
                let injected = embedder_defaults
                    .iter()
                    .any(|(key, value)| key == "hoist" && value == "true");
                if !injected {
                    // Written explicitly rather than left to the engine default.
                    // The projectConfig tier outranks lower settings, so silence
                    // here could quietly turn an explicit global request local.
                    push("enableGlobalVirtualStore", "true");
                }
                eject_patterns = eject.clone();
            }
            LinkerConfig::Hoisted | LinkerConfig::Pnp => {}
        }
    }

    // One nub knob, two aube settings — so write BOTH. Writing only the pattern
    // leaves `shamefullyHoist` at whatever a lower tier resolved, which inverts
    // the request: `.npmrc` `shamefully-hoist=true` under a `publicHoist`
    // pattern list would hoist everything, the opposite of naming patterns.
    // Naming patterns is always a narrowing, so the blanket flag goes off.
    if let Some(patterns) = install.public_hoist.as_ref() {
        push("shamefullyHoist", "false");
        push("publicHoistPattern", &patterns.join(","));
    }

    // ADDITIVE, deliberately: the merge seeds from the embedder's own ejects —
    // the packages known to break when their realpath is outside the project —
    // and only appends. A project can grow that set, never shrink it, so an
    // explicit `[]` writes the embedder's value back rather than clearing it.
    if let Some(patterns) = eject_patterns.as_ref() {
        for key in [
            "disableGlobalVirtualStoreForPackages",
            "diskMaterializePackages",
        ] {
            let mut merged = embedder_defaults
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| {
                    value
                        .split(',')
                        .filter(|entry| !entry.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            for pattern in patterns {
                if !merged.contains(pattern) {
                    merged.push(pattern.clone());
                }
            }
            push(key, &merged.join(","));
        }
    }

    // Everything above shapes the TREE; everything below shapes the RESOLVE.
    let mut resolution = Vec::new();
    if let Some(age) = install.minimum_release_age {
        let seconds = age.as_secs();
        // Round UP: a sub-minute remainder must not weaken the configured gate.
        let minutes = seconds / 60 + u64::from(seconds % 60 != 0);
        resolution.push(("minimumReleaseAge".to_string(), minutes.to_string()));
        resolution.push(("minimumReleaseAgeStrict".to_string(), "true".to_string()));
    }
    if let Some(exclude) = install.minimum_release_age_exclude.as_ref() {
        resolution.push(("minimumReleaseAgeExclude".to_string(), exclude.join(",")));
    }

    Ok(NativeInstallSettings {
        layout,
        resolution,
        eject: eject_patterns.unwrap_or_default(),
    })
}

/// Lower the project `install` block under every identity. The downstream
/// [`scoped_install_settings`] keeps layout everywhere and admits release-age
/// settings only under Nub's own identity.
///
/// Lowering unconditionally also means a malformed layout value is now rejected
/// in a compat project rather than silently skipped: a field Nub honors is a
/// field Nub validates.
fn lower_native_install_settings_for_mode(
    install: Option<&crate::project_config::InstallConfig>,
    embedder_defaults: &[(String, String)],
) -> Result<NativeInstallSettings> {
    match install {
        Some(install) => lower_native_install_settings(install, embedder_defaults),
        None => Ok(NativeInstallSettings::default()),
    }
}

/// The config-derived install knobs the IMPLEMENT-wins resolve from the active
/// PM's persistent config: a dependency-selection pin, a frozen-install
/// request, and the yarn block-all-scripts opt-out. Composed onto the install
/// args by [`install_family::run_install`] / `run_ci`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct InstallConfigSignals {
    pub(crate) dep_selection: unsupported_config::DepSelectionConfig,
    pub(crate) frozen: bool,
    pub(crate) scripts_disabled: bool,
    /// yarn `enableNetwork: false` (Berry) — forces an offline install. OR'd
    /// onto the `--offline` CLI flag in `run_install`/`run_ci`.
    pub(crate) offline: bool,
}

/// Resolve the config-derived install knobs for one install/ci invocation from
/// the resolved session identity. Reads the active PM's persistent config
/// (npm `.npmrc` `omit`/`include`, bun bunfig `production`/`frozenLockfile`,
/// yarn `.yarnrc.yml` `enableImmutableInstalls`/`immutablePatterns`/
/// `enableScripts`). Returns all-default when no identity resolves.
pub(crate) fn install_config_signals(session: &EngineSession) -> InstallConfigSignals {
    let Some((role, root)) = session_role_root(session) else {
        return InstallConfigSignals::default();
    };
    let root = root.as_path();
    InstallConfigSignals {
        dep_selection: unsupported_config::dep_selection_from_config(role, root)
            .unwrap_or_default(),
        frozen: unsupported_config::frozen_from_config(role, root),
        scripts_disabled: unsupported_config::yarn_scripts_disabled(role, root),
        offline: unsupported_config::yarn_network_disabled(role, root),
    }
}

/// Resolve the active-PM [`Role`] + project root for a session, mirroring
/// [`install_config_signals`]'s identity resolution. `None` when no lockfile /
/// identity resolves (an undetected session has no PM config to read).
pub(crate) fn session_role_root(
    session: &EngineSession,
) -> Option<(config_scope::Role, std::path::PathBuf)> {
    let detected = session.detected.as_ref()?;
    let declared = nub_core::pm::resolve::declared_pm_raw(&detected.dir);
    let role = config_scope::role_of(
        declared.as_ref().map(|(n, _)| n.as_str()),
        Some(detected.kind),
    )
    .unwrap_or(config_scope::Role::Nub);
    Some((role, detected.dir.clone()))
}

/// Per-process, mtime-validated cache of parsed `aube_manifest::PackageJson`
/// keyed by file path. The PM-engine config phase parses the root manifest
/// through aube's parser several times per command — `apply_config_scope`, the
/// scan's `manifest_has_pnpm_overrides`, and `injected_deps_present`'s
/// `manifest_has_injected` — and `first_catalog_specifier` parses every member
/// manifest. This collapses repeat parses of one path to a single read. mtime
/// validation keeps it stale-proof (a mid-command engine rewrite re-reads).
///
/// A parse ERROR (or missing file) yields `None` and is NOT cached, matching
/// every call site's existing `let Ok(..) = .. else { skip }` handling exactly.
static AUBE_MANIFEST_CACHE: nub_core::config_cache::MtimeCache<aube_manifest::PackageJson> =
    nub_core::config_cache::MtimeCache::new();

/// Read + parse `path` as an `aube_manifest::PackageJson` through
/// [`AUBE_MANIFEST_CACHE`]. `None` on a missing/unparseable manifest (never
/// cached) — behavior-identical to a direct `PackageJson::from_path(path).ok()`,
/// just deduplicated across the repeat parses one command makes of the same path.
pub(crate) fn cached_aube_manifest(
    path: &Path,
) -> Option<std::sync::Arc<aube_manifest::PackageJson>> {
    AUBE_MANIFEST_CACHE.get_or_read(path, || aube_manifest::PackageJson::from_path(path).ok())
}

/// The config-scoping seams for a detached session: empty override and
/// `packageExtensions` sources and no `legacy-peer-deps`, so nothing the CWD
/// project declares reaches the install, and a fresh Nub directory's
/// trusted-deps toggle.
fn apply_detached_config_scope() {
    let trusted = config_scope::honors_trusted_dependencies(config_scope::Role::Nub);
    aube_util::update_engine_context(|c| {
        c.embedder_overrides = Some(Default::default());
        c.trusted_dependencies_honored = trusted;
        c.embedder_package_extensions = Some(Default::default());
        c.database_extends_first = false;
        c.manifest_extensions = None;
        c.legacy_peer_deps = false;
        c.npm_copies_folders = false;
        c.pnpm_only_settings = &[];
        c.root_path_peers = Default::default();
    });
}

/// [`apply_config_scope`] for a project whose pin was just written. The lockfiles
/// beside it are still those of the package manager it had before.
pub(crate) fn scope_config_to_pin(root: &Path) -> Result<()> {
    apply_config_scope(None, root, ConfigScopeNoise::Silent)
}

/// Whether the package manager of the project at `root` applies its `resolutions`.
fn reads_resolutions(root: &Path) -> bool {
    let detected = resolve_project_identity(root, IdentityStrictness::Lenient).unwrap_or(None);
    let role = active_role(detected.as_ref(), root);
    let version = nub_core::pm::resolve::declared_pm_version(root, role.display());
    let major = version.and_then(|version| parse_major_minor(&version).0);
    cached_aube_manifest(&root.join("package.json"))
        .is_some_and(|manifest| config_scope::reads_resolutions(role, major, &manifest))
}

/// [`apply_config_scope`] for the `pnpm-lock.yaml` that `nub import` writes. pnpm's is
/// the config it goes with, unless the project is pinned to Nub: the lockfile being
/// read still makes it a project of the package manager it leaves. The defaults are
/// those of an install, since an import picks versions too.
pub(crate) fn scope_config_to_import(root: &Path) -> Result<()> {
    use nub_core::pm::resolve::{declared_pm_raw, declared_pm_version};
    let defaults = setting_defaults_for(Some(root), "pnpm", VirtualStoreLocality::Default);
    aube_settings::set_embedder_defaults(defaults);
    if declared_pm_raw(root).is_some_and(|(name, _)| name == "nub") {
        return scope_config_to_pin(root);
    }
    let version = declared_pm_version(root, "pnpm");
    let selections = version.as_deref().and_then(override_selections_of);
    aube_util::update_engine_context(|c| {
        c.read_branded_pnpm_config = true;
        c.override_selections = selections.unwrap_or(&OverrideSelection::ALL);
        // An npm project's `min-release-age` says nothing to pnpm.
        c.npm_release_age = false;
        c.legacy_peer_deps = false;
        c.npm_copies_folders = false;
        c.pnpm_only_settings = &[];
    });
    apply_config_scope_as(config_scope::Role::Pnpm, root, ConfigScopeNoise::Silent)
}

/// Apply the config-scoping policy for one verb invocation: resolve the
/// active-PM role, scope the manifest's graph-shaping override fields to
/// that role's dialect, register the scoped source + trusted-deps toggle on
/// the aube seam, and — for install-family verbs (`noise == Warn`) — emit
/// the dim per-field ignore warnings and hard-error on a `catalog:`
/// specifier under a role that doesn't honor catalogs.
///
/// The override FILTER applies in every family (so read-only queries see the
/// same effective set an install would); only the warning/error surface is
/// gated by `noise`. A missing or unparseable root manifest is not an error
/// here — the engine surfaces that on its own path; we just leave the seams
/// at their upstream defaults.
fn apply_config_scope(
    detected: Option<&DetectedLockfile>,
    root: &Path,
    noise: ConfigScopeNoise,
) -> Result<()> {
    let declared = nub_core::pm::resolve::declared_pm_raw(root);
    let role = role_or_surface(
        declared.as_ref().map(|(n, _)| n.as_str()),
        detected.map(|d| d.kind),
        root,
    );
    // The nearest lockfile is the project's own in a workspace that keeps one per
    // project, whose graph-shaping config is still the root's.
    let dir = detected.map(|d| d.dir.as_path()).unwrap_or(root);
    let workspace = aube::commands::install::unshared_lockfile_workspace_root(dir);
    apply_config_scope_as(role, workspace.as_deref().unwrap_or(dir), noise)
}

/// [`apply_config_scope`] for the project at `root` as one of `role`'s package manager.
fn apply_config_scope_as(
    role: config_scope::Role,
    root: &Path,
    noise: ConfigScopeNoise,
) -> Result<()> {
    use config_scope::Role;

    let manifest = cached_aube_manifest(&root.join("package.json"));
    let overrides_home = config_scope::overrides_home(role, manifest.as_deref());
    let extensions = (manifest.as_deref()).and_then(|m| manifest_extensions(role, root, m));
    let applies_extensions = extensions.is_some();
    aube_util::update_engine_context(|c| {
        c.overrides_home = overrides_home;
        c.database_extends_first = matches!(role, Role::Pnpm | Role::Yarn);
        c.manifest_extensions = extensions;
        c.npm_ci_adds_optionals = role == Role::Npm && pins_npm_since(root, NPM_11_6_2);
        c.pack_json = match role {
            Role::Pnpm | Role::Nub => PackJson::OneOrList,
            Role::Npm if pins_npm_since(root, NPM_12) => PackJson::ByName,
            // Yarn prints events and Bun has no `--json`, so a script there expects npm's.
            Role::Npm | Role::Yarn | Role::Bun => PackJson::List,
        };
        c.rebuild_hooks = match role {
            Role::Pnpm if !c.pnpm_reaches((12, 0, 0)) => RebuildHooks::Covered,
            Role::Npm => RebuildHooks::Npm {
                with_root: !pins_npm_since(root, NPM_12),
            },
            Role::Pnpm | Role::Nub | Role::Yarn | Role::Bun => RebuildHooks::LeftOut,
        };
        c.root_path_peers = match role {
            Role::Pnpm => c.pnpm_root_path_peers(),
            _ => Default::default(),
        };
    });
    // A pnpm workspace root can do without a `package.json`.
    let Some(manifest) = manifest else {
        return Ok(());
    };
    // The version declared for the role's own tool, so a multi-tool `devEngines`
    // array (no single pin; the lockfile picked the role) still gives a major.
    let (major, minor) = nub_core::pm::resolve::declared_pm_version(root, role.display())
        .map(|v| parse_major_minor(&v))
        .unwrap_or((None, None));

    // Scope the override sources to the role's dialect.
    let (effective, ignored) = if role == Role::Bun {
        config_scope::scope_bun_overrides(&manifest, bun_scopes_overrides(root))
    } else {
        let mut tagged = config_scope::gather_tagged_overrides(&manifest);
        let mut entries = Vec::new();
        if role == Role::Yarn {
            let is_berry = aube_lockfile::yarn::is_berry_path(&root.join("yarn.lock"));
            entries = config_scope::drop_what_yarn_ignores(&mut tagged, is_berry);
        }
        let (effective, fields) = config_scope::scope_overrides(role, major, minor, &tagged);
        entries.extend(fields);
        (effective, entries)
    };
    // Scope packageExtensions the same way: the top-level home is nub's neutral
    // surface, honored only under nub identity and dropped under a compat role
    // whose incumbent ignores it (see `scope_package_extensions`).
    let (effective_pe, pe_ignored) = config_scope::scope_package_extensions(role, major, &manifest);

    // Register the scoped sources as the engine's sole override / packageExtensions
    // sources, and the trusted-deps toggle (only bun honors `trustedDependencies`).
    let trusted = config_scope::honors_trusted_dependencies(role);
    aube_util::update_engine_context(|c| {
        c.embedder_overrides = Some(effective.clone());
        c.trusted_dependencies_honored = trusted;
        c.embedder_package_extensions = Some(effective_pe);
    });

    if noise == ConfigScopeNoise::Warn {
        // Renamed-field hard-error. The build allowlist moved from a top-level
        // `allowBuilds` map to `allowScripts`, the field npm 12 gates its own
        // install scripts on. Proceeding would silently drop every approval AND
        // every explicit `false` denial the old map records — a security-
        // relevant miss in the permissive direction for the denials — so refuse
        // instead. Role-independent: the top-level map is nub's own key, read on
        // every surface, and no other PM reads it either.
        if manifest.has_legacy_root_allow_builds() {
            return Err(legacy_allow_builds_error());
        }
        warn_dropped_root_install_fields(&manifest);
        // Catalog hard-error: a role that doesn't honor `catalog:` specifiers
        // (npm/yarn/bun, pnpm<9) must mirror the real PM and refuse, rather
        // than silently mis-resolve. nub-branded, role-named.
        if !role_honors_catalog(role, major, minor)
            && let Some(spec) = first_catalog_specifier(&manifest, &effective, root)
        {
            return Err(catalog_unsupported_error(role, &spec));
        }
        let mut ignored = ignored;
        ignored.extend(pe_ignored.filter(|_| !applies_extensions));
        let mut pm = role.display().to_string();
        if role == Role::Pnpm {
            let workspace = |key: &str| {
                let raw = aube_manifest::workspace::load_raw(root).ok()?;
                serde_json::to_value(raw.get(key)?).ok()
            };
            config_scope::drop_fields_the_workspace_repeats(&mut ignored, &manifest, &workspace);
            ignored.extend(config_scope::pnpm_manifest_settings_ignored(
                role, major, &manifest, &workspace,
            ));
            // pnpm 10 applied some of these.
            if let Some(major) = major.filter(|m| *m >= 11) {
                pm = format!("pnpm {major}");
            }
        }
        emit_scope_warnings(&pm, &ignored);
        if role == Role::Pnpm
            && let Some(release) = nub_core::pm::resolve::declared_pm_version(root, "pnpm")
        {
            let ignored = config_scope::pnpm_yaml_settings_ignored(root, &manifest);
            emit_scope_warnings(&format!("pnpm {release}"), &ignored);
        }

        // Runs last so the override scoping above is already applied.
        emit_scope_warnings(
            role.display(),
            &unsupported_config::scan_unsupported_config(role, root),
        );
        for missing in unsupported_config::missing_settings(role, root) {
            eprint_dim(&format!(
                "nub: `{}` ignored — {}.",
                missing.field, missing.note
            ));
        }
    }
    Ok(())
}

/// Does the active PM honor `catalog:` specifiers? pnpm@9+, bun@1.2+, and
/// yarn-berry (v2+) implement catalogs; npm and yarn-classic (v1) do not. nub
/// identity honors catalogs (an un-branded cross-tool field, like
/// `workspaces`). aube resolves every dialect: pnpm's `pnpm.catalog(s)` /
/// `pnpm-workspace.yaml`, bun's `workspaces.catalog(s)` in `package.json`, and
/// yarn's `catalog(s)` in `.yarnrc.yml` (see aube's `discover_catalogs`), so
/// honoring a PM here resolves the real catalog rather than mis-failing a
/// project that works under that PM.
fn role_honors_catalog(role: config_scope::Role, major: Option<u64>, minor: Option<u64>) -> bool {
    use config_scope::Role;
    match role {
        // pnpm gained catalogs in 9.0.
        Role::Pnpm => major.map(|m| m >= 9).unwrap_or(true),
        // bun gained catalogs in 1.2.0. Absent/unparseable version → assume a
        // modern bun and honor (matching the pnpm "assume modern" default).
        Role::Bun => match (major, minor) {
            (Some(m), Some(mi)) => (m, mi) >= (1, 2),
            (Some(m), None) => m >= 2,
            _ => true,
        },
        // yarn shipped catalogs in 4.10.0 (catalog plugin bundled by default).
        // We honor them on ALL yarn-berry (v2+) rather than gating on a parsed
        // 4.10: nub's yarn-minor detection isn't granular enough to reliably
        // distinguish 4.10 from earlier berry, and resolving a `catalog:` on an
        // older berry costs nothing — a project only carries `catalog:`
        // specifiers (+ a `.yarnrc.yml` catalog block) if it's actually using
        // the feature, so there is nothing to mis-resolve. Classic yarn v1 has
        // no catalogs, so a `1.x` pin correctly refuses. Absent/unparseable
        // version → assume modern berry and honor (the "assume modern" default).
        Role::Yarn => major.map(|m| m >= 2).unwrap_or(true),
        Role::Nub => true,
        Role::Npm => false,
    }
}

/// Find the first `catalog:`-prefixed specifier anywhere the resolver would
/// seed one, returning `"<name>: <spec>"` for the error message. Pre-resolve
/// scan — the resolver would reach the same specifier later, but mirroring the
/// PM means refusing up front with a clear, role-named message instead of
/// silently dropping the dep from the written lockfile.
///
/// The resolver seeds `catalog:` refs from THREE places, all covered here:
///   1. the root manifest's `dependencies` / `devDependencies` /
///      `optionalDependencies` (NOT `peerDependencies` — the seed never reads a
///      peer range, see `aube-resolver/src/resolve/seed.rs`);
///   2. EVERY workspace-member manifest's same three dep maps (the seed iterates
///      all importers);
///   3. the VALUES of the `overrides` in force, like `{"pkg": "catalog:"}`
///      (root-level; handled by the override path in `aube-resolver/src/catalog.rs`).
fn first_catalog_specifier(
    manifest: &aube_manifest::PackageJson,
    overrides: &aube_util::overrides::OverrideMap,
    root: &Path,
) -> Option<String> {
    // (1) root manifest dep maps.
    if let Some(hit) = first_catalog_in_dep_maps(manifest) {
        return Some(hit);
    }

    // (3) override values (root only — npm/pnpm/bun read overrides from the root
    // manifest). A `catalog:`-valued override is a real catalog reference.
    for (key, value) in overrides {
        if value.starts_with("catalog:") {
            return Some(format!("override {key}: {value}"));
        }
    }

    // (2) workspace-member manifests' dep maps. Each importer is seeded
    // independently, so a member-only `catalog:` ref must refuse too.
    if let Ok(members) = aube_workspace::find_workspace_packages(root) {
        for dir in members {
            let Some(member) = cached_aube_manifest(&dir.join("package.json")) else {
                continue;
            };
            if let Some(hit) = first_catalog_in_dep_maps(&member) {
                let label = member.name.as_deref().unwrap_or_else(|| {
                    dir.file_name().and_then(|n| n.to_str()).unwrap_or("member")
                });
                return Some(format!("{label} → {hit}"));
            }
        }
    }

    None
}

/// First `catalog:` specifier in a manifest's `dependencies` /
/// `devDependencies` / `optionalDependencies` (peerDependencies excluded — the
/// resolver never seeds catalog from it).
fn first_catalog_in_dep_maps(manifest: &aube_manifest::PackageJson) -> Option<String> {
    let maps = [
        &manifest.dependencies,
        &manifest.dev_dependencies,
        &manifest.optional_dependencies,
    ];
    for map in maps {
        for (name, spec) in map.iter() {
            if spec.starts_with("catalog:") {
                return Some(format!("{name}: {spec}"));
            }
        }
    }
    None
}

/// The refusal for a project still carrying the pre-cutover top-level
/// `allowBuilds` map. Names the mechanical fix, because that is the whole
/// migration: the key is renamed and the entries are unchanged.
fn legacy_allow_builds_error() -> anyhow::Error {
    anyhow::anyhow!(
        "nub: package.json sets a top-level `allowBuilds` map — that field was renamed to \
         `allowScripts`, which is also the field npm reads. Rename the key in package.json; \
         the entries are unchanged. (`pnpm.allowBuilds` and a `pnpm-workspace.yaml` \
         `allowBuilds:` block are pnpm's own surface and still read as-is.) \
         [ERR_NUB_ALLOW_BUILDS_RENAMED]"
    )
}

/// Manifest-ROOT install keys nub used to read and no longer does, each with
/// the surface that replaces it.
///
/// All three were nub-only. No package manager reads a top-level `auditConfig`,
/// `allowUnusedPatches` or `allowNonAppliedPatches`: npm 12 ships
/// `patchedDependencies` but makes its relax flag CLI-ONLY on purpose (ignored
/// in `.npmrc` and env, rejected by `npm ci`, so it cannot become project
/// policy) and has no audit-ignore mechanism at all; bun's is `bun audit
/// --ignore <CVE>`; pnpm keeps both under `pnpm.*` or the workspace yaml, which
/// nub still reads under a pnpm incumbent. So the root spellings were three
/// un-namespaced `package.json` names held on the strength of nobody having
/// claimed them yet — the position `allowBuilds` was in when npm 12 shipped
/// `allowScripts` into the same slot.
const DROPPED_ROOT_INSTALL_FIELDS: [(&str, &str); 3] = [
    (
        "auditConfig",
        "pass `nub audit --ignore <id>`, which takes advisory numbers, GHSA ids and CVE ids",
    ),
    (
        "allowUnusedPatches",
        "remove the `patchedDependencies` entry that matches no installed package",
    ),
    (
        "allowNonAppliedPatches",
        "remove the `patchedDependencies` entry that matches no installed package",
    ),
];

/// Tell a project still carrying one of those keys that it does nothing.
///
/// A warning rather than the hard error `allowBuilds` gets: both of these fail
/// SAFE when unread — advisories the project had muted come back, and an
/// unmatched patch fails an install that used to warn — where a dropped
/// `allowBuilds: false` would RUN a script the project denied. Silence is still
/// the wrong answer, because the key looks like it is doing something.
///
/// Says nothing about the branded `pnpm.*` spellings: those are pnpm's own
/// surface, read under a pnpm incumbent exactly as before.
fn warn_dropped_root_install_fields(manifest: &aube_manifest::PackageJson) {
    let dim = scope_warning_uses_dim();
    for (root, remedy) in DROPPED_ROOT_INSTALL_FIELDS {
        if !manifest.extra.contains_key(root) {
            continue;
        }
        let line = format!(
            "nub: package.json sets a top-level `{root}` — no package manager reads that key \
             there, and nub no longer does either. Instead, {remedy}."
        );
        if dim {
            eprintln!("\x1b[2m{line}\x1b[0m");
        } else {
            eprintln!("{line}");
        }
    }
}

/// Hard error mirroring the active PM's refusal of a `catalog:` specifier —
/// nub-branded, role-named, with the remedy.
fn catalog_unsupported_error(role: config_scope::Role, spec: &str) -> anyhow::Error {
    let pm = role.display();
    anyhow::anyhow!(
        "nub: `catalog:` specifier ({spec}) is not supported — this project uses {pm}, \
         which doesn't implement catalogs (pnpm@9+, bun@1.2+, and yarn-berry do). Inline the \
         version, or switch the project to a PM that supports catalogs (`nub pm use pnpm`)."
    )
}

/// Parse the leading `<major>.<minor>` out of a declared `packageManager`
/// version token. Tolerant of ranges/dist-tags (`^9`, `latest`) — returns
/// `None` for any component it can't read, which the matrix treats as
/// "assume modern/honoring".
pub(crate) fn parse_major_minor(version: &str) -> (Option<u64>, Option<u64>) {
    let trimmed = version.trim_start_matches(['^', '~', '>', '=', '<', 'v', ' ']);
    let mut parts = trimmed.split('.');
    let major = parts.next().and_then(|p| {
        let digits: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    });
    let minor = parts.next().and_then(|p| {
        let digits: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    });
    (major, minor)
}

/// The release an exact pin names. A partial version or a range names none, and gets
/// the current behavior.
fn pinned_release(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    let mut next = || parts.next().flatten();
    Some((next()?, next()?, next()?))
}

/// Whether an exact pin is older than `release`.
fn predates(version: &str, release: (u64, u64, u64)) -> bool {
    pinned_release(version).is_some_and(|pinned| pinned < release)
}

/// Whether this pnpm installs a project its workspace doesn't list by itself, with a
/// lockfile of its own: from 11.27.1 and 12.6.0 on (each release measured). pnpm 10
/// installs the workspace around it.
fn pnpm_leaves_out_unlisted_projects(version: &str) -> bool {
    match pinned_release(version) {
        Some(release) if release.0 == 11 => release >= (11, 27, 1),
        Some(release) => release >= (12, 6, 0),
        None => parse_major_minor(version)
            .0
            .is_some_and(|major| major >= 11),
    }
}

/// Whether the workspace root at `dir` counts among its members, since `workspaces` lists
/// it as `.`. npm, Yarn 1 and pnpm link such a root like the others, Bun never does.
fn root_is_member(surface: &ConfigSurface, dir: Option<&Path>) -> bool {
    if matches!(surface, ConfigSurface::NonPnpmCompat { role: "bun", .. }) {
        return false;
    }
    let manifest = dir.and_then(|dir| cached_aube_manifest(&dir.join("package.json")));
    let workspaces = manifest.as_ref().and_then(|it| it.workspaces.as_ref());
    workspaces.is_some_and(|it| it.lists_root())
}

/// Whether an exact Bun pin is older than 1.4.
fn predates_bun_1_4(version: &str) -> bool {
    node_semver::Version::parse(version).is_ok_and(|bun| (bun.major, bun.minor) < (1, 4))
}

/// The YAML writer the declared pnpm writes `pnpm-lock.yaml` with: pnpm
/// 10.34.10 left the js-yaml fork for js-yaml 4, 11.29.0 for a writer of its
/// own, and 12.23.0 changed pnpm 12's port of the fork. A version that is not
/// exact gets its line's current writer, and no pin the newest.
fn pnpm_yaml_writer(major: Option<u64>, version: Option<&str>) -> aube_util::PnpmYamlWriter {
    use aube_util::PnpmYamlWriter::{JsYaml4, JsYamlFork, Pnpm11, Pnpm12};
    let before = |release| version.is_some_and(|version| predates(version, release));
    match major {
        Some(major) if major <= 9 => JsYamlFork,
        Some(10) if before((10, 34, 10)) => JsYamlFork,
        Some(10) => JsYaml4,
        Some(11) if before((11, 29, 0)) => JsYamlFork,
        Some(11) => Pnpm11,
        Some(12) if before((12, 23, 0)) => JsYamlFork,
        _ => Pnpm12,
    }
}

/// Whether the pnpm of the project at `root` makes the checksums in its lockfile as
/// pnpm 9 and older do. A pin that admits those and a later one, or no pin, leaves it to
/// the lockfile.
fn has_pnpm_9_checksums(declared: Option<&aube_semver::Range>, root: &Path) -> bool {
    let admits = |range| {
        let range = aube_semver::Range::parse(range).expect("a valid range");
        declared.is_none_or(|declared| declared.intersects(&range))
    };
    match (admits("<10.0.0-0"), admits(">=10.0.0-0")) {
        (older, later) if older != later => older,
        _ => aube_lockfile::pnpm::has_pnpm_9_checksums(&root.join("pnpm-lock.yaml")),
    }
}

/// How the exact pnpm pin `version` selects among overlapping overrides, or
/// `None` for a range, which pins no one release.
fn override_selections_of(version: &str) -> Option<&'static [OverrideSelection]> {
    let version = node_semver::Version::parse(version).ok()?;
    let release = (version.major, version.minor, version.patch);
    Some(OverrideSelection::of_pnpm(release))
}

/// Whether the Bun of the project at `dir` applies override rules that have a range
/// or a parent, as 1.4 and later do. Only an exact pin says that it is older, and not
/// beside a `bun.lock` such a version fails on.
fn bun_scopes_overrides(dir: &Path) -> bool {
    let older = nub_core::pm::resolve::declared_pm_version(dir, "bun")
        .and_then(|version| node_semver::Version::parse(version).ok())
        .is_some_and(|version| (version.major, version.minor) < (1, 4));
    !older || aube_lockfile::bun::written_since_1_4(&dir.join("bun.lock"))
}

/// npm 12 and later, which patch packages and read `packageExtensions`.
const NPM_12: &str = ">=12.0.0-0";

/// npm 11.6.2 and later, which look for optional packages that the lockfile lacks.
const NPM_11_6_2: &str = ">=11.6.2-0";

/// Whether the project at `dir` declares an npm of the range `since`, whichever release of
/// that it is. An older one can be in use where it declares none.
fn pins_npm_since(dir: &Path, since: &str) -> bool {
    let since = aube_semver::Range::parse(since).expect("a valid range");
    nub_core::pm::resolve::declared_pm_version(dir, "npm")
        .and_then(|version| aube_semver::Range::parse(&version))
        .is_some_and(|declared| since.covers(&declared))
}

fn is_npm_12(version: &str) -> bool {
    aube_semver::satisfies(version, NPM_12)
}

/// What `allow-git` and its siblings are in the npm project at `dir` that sets none of
/// them. npm 12 stopped taking anything from git or a URL. A range that an older npm is
/// in keeps the older rule.
fn npm_source_defaults(dir: &Path) -> AllowedSources {
    if pins_npm_since(dir, NPM_12) {
        AllowedSources {
            git: Allow::None,
            remote: Allow::None,
            ..Default::default()
        }
    } else {
        AllowedSources::default()
    }
}

/// The `packageExtensions` in the `package.json` of the project at `dir`, where its npm or
/// Bun reads them there, as npm 12, Bun 1.4.4, and later do. Only a declared version says
/// that it is older, and not beside a lockfile that has a newer one's record of them.
fn manifest_extensions(
    role: config_scope::Role,
    dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> Option<aube_util::ManifestExtensions> {
    use aube_lockfile::{bun, npm};
    use aube_semver::Range;
    use aube_util::ExtensionDialect;
    use config_scope::Role;

    let (dialect, since) = match role {
        Role::Npm => (ExtensionDialect::Npm, NPM_12),
        Role::Bun => (ExtensionDialect::Bun, ">=1.4.4-0"),
        Role::Pnpm | Role::Yarn | Role::Nub => return None,
    };
    let since = Range::parse(since)?;
    let declared = nub_core::pm::resolve::declared_pm_version(dir, role.display())
        .and_then(|version| Range::parse(&version));
    let is_older = declared.as_ref().is_some_and(|d| !d.intersects(&since));
    let has_newer_lockfile = || match dialect {
        ExtensionDialect::Npm => ["npm-shrinkwrap.json", "package-lock.json"]
            .iter()
            .any(|name| npm::is_from_npm_12(&dir.join(name))),
        ExtensionDialect::Bun => bun::records_extensions(&dir.join("bun.lock")),
    };
    if is_older && !has_newer_lockfile() {
        return None;
    }
    Some(aube_util::ManifestExtensions {
        dialect,
        field: manifest.extra.get("packageExtensions").cloned(),
        is_pinned: declared.is_some_and(|declared| since.covers(&declared)),
    })
}

/// The declared incumbent pnpm major, or `None` when the project does not
/// declare pnpm as its package manager (a non-pnpm/unknown/absent
/// `packageManager`/`devEngines` name, or an undeclared/unparseable version).
/// Reads the version declared for pnpm itself (`declared_pm_version`: the pin
/// when it names pnpm, else the pnpm entry of a multi-tool `devEngines` array)
/// — the shared major detection behind [`pnpm_npmrc_key_policy`] and
/// [`workspace_npmrc_model`].
fn declared_pnpm_major() -> Option<u64> {
    declared_pnpm_major_in(&std::env::current_dir().ok()?)
}

/// [`declared_pnpm_major`] for the project at `dir`.
fn declared_pnpm_major_in(dir: &Path) -> Option<u64> {
    nub_core::pm::resolve::declared_pm_version(dir, "pnpm").and_then(|v| parse_major_minor(&v).0)
}

/// Hand nub-core this crate's incumbent detection, so its own `.npmrc` readers
/// and pnpm-named-file gates ask the same functions the engine posture is built
/// from rather than a second detector. Called once from `main`; set-once.
pub(crate) fn register_incumbent_probe() {
    nub_core::incumbent::register(nub_core::incumbent::IncumbentProbe {
        declared_pm_name: |dir| aube_lockfile::declared_package_manager(dir).map(|d| d.name),
        member_npmrc: |dir| {
            workspace_npmrc_model(&resolve_config_surface(dir), declared_pnpm_major_in(dir))
        },
        install_root,
        enclosing_workspace: |dir| {
            workspace_rule(&resolve_config_surface(dir), dir).enclosing_workspace(dir)
        },
        npmrc_home,
        user_npmrc: || {
            ensure_engine_config_policy();
            aube_registry::config::user_npmrc_path()
        },
        env_config: || {
            ensure_engine_config_policy();
            aube_registry::config::env_config_entries()
        },
        pnpm_lockfile_integrity,
        pnpm_lockfile_version,
    });
}

/// How a detected pnpm major reads project/user `.npmrc` for *settings*. pnpm
/// reversed this at v11: v9/v10 (and the unknown-major default) read the open
/// key space — every setting is readable from `.npmrc`; v11's base policy reads
/// only the auth/registry/network allowlist there. Nub later re-admits layout
/// keys because it does not take layout from branded YAML. Keyed on the major so
/// a future major slots in as one more arm rather than a new special case.
enum NpmrcKeyPolicy {
    /// pnpm ≤10 / npm / unknown-major default: the open `.npmrc` key space.
    Open,
    /// pnpm 11+: the auth/registry/network allowlist only (pnpm 11's
    /// `isNpmrcReadableKey`); layout/behavior keys are dropped.
    Pnpm11Allowlist,
}

/// Map a detected incumbent pnpm major to its [`NpmrcKeyPolicy`]. An unknown
/// major (`None`) defaults to `Open` — the dominant/most-compatible model per
/// AGENTS ("unknown major → the v10 open-`.npmrc` model").
fn pnpm_npmrc_key_policy(major: Option<u64>) -> NpmrcKeyPolicy {
    match major {
        Some(m) if m >= 11 => NpmrcKeyPolicy::Pnpm11Allowlist,
        _ => NpmrcKeyPolicy::Open,
    }
}

/// Emit one dim warning line per graph-shaping field nub ignored under the
/// active PM's dialect. Suppressed entirely when nothing was ignored (the
/// common, portable case).
fn emit_scope_warnings(pm: &str, ignored: &[config_scope::IgnoredField]) {
    for f in ignored {
        eprint_dim(&format!(
            "nub: `{}` ignored — this project uses {pm}, which doesn't apply it. {}.",
            f.field, f.fix
        ));
    }
}

/// One line on stderr, dim only when stderr is a terminal (or `FORCE_COLOR` set)
/// and `NO_COLOR` is unset; otherwise plain.
fn eprint_dim(line: &str) {
    if scope_warning_uses_dim() {
        eprintln!("\x1b[2m{line}\x1b[0m");
    } else {
        eprintln!("{line}");
    }
}

/// Whether the scoping warning should be dim-styled. Delegates to the CLI's single
/// color predicate so an explicit `--color`/`--no-color` governs the engine's
/// warnings too, and so `FORCE_COLOR=0` reads as OFF rather than as merely set.
pub(crate) fn scope_warning_uses_dim() -> bool {
    use std::io::IsTerminal;
    crate::cli::color_enabled(std::io::stderr().is_terminal())
}

/// The pnpm version the role-first UA advertises for a pnpm-role project with
/// no pinned version — the engine's parity claim (full pnpm-v11 settings
/// catalog + v11 build-policy posture; see the pnpm-11 compat decision,
/// epics/v0.2-aube). A `packageManager`/`devEngines` pin always outranks this:
/// the UA impersonates the pinned version when one exists.
pub(crate) const PNPM_PARITY_VERSION: &str = "11.3.0";

/// The project-local virtual-store directory leaf under `node_modules/`.
/// `.store` is the vendor-neutral isolated-store convention (npm isolated-mode
/// RFC-0042, Yarn-berry's pnpm-linker `pnpmStoreFolder`, cnpm), so tools that
/// walk `node_modules` for a project root — simple-git-hooks and its class —
/// recognize it as an install marker; the former `.nub` leaf was invisible to
/// them. Single source of truth for the name: `nub_setting_defaults` sets
/// `virtualStoreDir`/`stateDir` to `node_modules/<leaf>`, and vite_compat scans
/// it. Standalone aube is unaffected — its default stays `.aube`; this is a
/// nub-embedder value.
// @lat: [[research/store-marker-hardcoding#Synthesis / recommendation (recommend-only)]]
pub(crate) const PROJECT_VIRTUAL_STORE_LEAF: &str = ".store";

/// `virtualStoreDir` and `stateDir` as Nub sets them, relative to the project.
pub(crate) fn project_store_dir() -> String {
    format!("node_modules/{PROJECT_VIRTUAL_STORE_LEAF}")
}

/// Compose the lifecycle-script UA product tokens for the resolved role —
/// everything before the `<os> <arch>` tail the engine appends. The dialect is
/// the runner's (`crates/nub-core/src/workspace/scripts.rs`): pnpm's UA shape,
/// `node/v<ver>` included, so postinstall sniffers parse one format whether a
/// script ran under `nub run` or an engine verb.
///
/// Role resolution mirrors identity (declaration first, lockfile kind second,
/// fresh last): the declared name wins even when its pin is unusable for
/// provisioning — the project *said* who manages it — and the version token is
/// the pinned version when declared, else the engine's parity version for
/// pnpm and `?` (pnpm's own convention for an unknown version) for the roles
/// whose real tool nub does not embed.
///
/// A scratch install belongs to no project, but the tool it launches works in
/// the caller's: a scaffolder reads this to pick the package manager it runs
/// there. So it reports the caller's role, as `nubx` does for an installed bin.
/// A global install has no caller, and leads with nub.
fn lifecycle_ua_product(
    detected: Option<&DetectedLockfile>,
    cwd: &Path,
    node_from: &Path,
    target: SessionTarget,
) -> String {
    let node_version = nub_core::node::discovery::discover_node(node_from)
        .map(|n| n.version.to_string())
        .unwrap_or_else(|_| "?".to_string());
    match target {
        SessionTarget::Project | SessionTarget::Checkout => {
            project_ua_product(cwd, detected.map(|d| d.kind), &node_version)
        }
        SessionTarget::Scratch => run_lifecycle_ua_product(cwd, &node_version),
        SessionTarget::Global => compose_lifecycle_ua(None, config_scope::Role::Nub, &node_version),
    }
}

/// Role-aware lifecycle UA *product tokens* for the `nub run` / `nub exec`
/// script path (`crates/nub-cli/src/cli.rs::build_script_command`), so a
/// run-script reports the same incumbent-first UA the engine's lifecycle path
/// already sends (`pnpm/<ver> nub/<ver> node/v<ver>` in compat mode, `nub/...`
/// first under nub identity / fresh). Resolves the project's PM identity by
/// walking up from `cwd` exactly as the engine does, then defers to the shared
/// composer — there is no second hardcoded UA. The caller (`npm_env`) appends
/// the `<os> <arch>` platform tail in the runner's vocabulary. `node_version`
/// is threaded in from the run path's single Node discovery so this does not
/// re-discover. Falls back to the nub-first product on an identity error
/// (a malformed/ambiguous lockfile is surfaced loudly elsewhere; the UA must
/// never panic a script spawn).
pub(crate) fn run_lifecycle_ua_product(cwd: &Path, node_version: &str) -> String {
    // A lockfile's name can depend on `pnpm-workspace.yaml`, which only a pnpm
    // project has read.
    ensure_engine_config_policy();
    let detected = resolve_project_identity(cwd, IdentityStrictness::Lenient)
        .ok()
        .flatten();
    project_ua_product(cwd, detected.map(|d| d.kind), node_version)
}

fn project_ua_product(cwd: &Path, kind: Option<LockfileKind>, node_version: &str) -> String {
    let declared = nub_core::pm::resolve::declared_pm_raw(cwd);
    let role = role_or_surface(declared.as_ref().map(|(n, _)| n.as_str()), kind, cwd);
    compose_lifecycle_ua(declared, role, node_version)
}

/// Pure core of [`lifecycle_ua_product`] (unit-tested without a fixture).
///
/// The leading token is the contested part: a `nub/`-first string is honest but
/// unrecognized by the whitelist detectors (`package-manager-detector`,
/// create-next-app), which fall back to npm and print npm commands. That cost
/// was weighed against masquerading as the incumbent, and honesty won.
// @lat: [[research/npm-config-user-agent#Current behavior]]
fn compose_lifecycle_ua(
    declared: Option<(String, Option<String>)>,
    role: config_scope::Role,
    node_version: &str,
) -> String {
    let nub_version = env!("CARGO_PKG_VERSION");
    match role {
        // Nub identity or a fresh project: nub first, byte-identical to the
        // runner's dialect (`nub/<v> npm/? node/v<ver>`).
        config_scope::Role::Nub => format!("nub/{nub_version} npm/? node/v{node_version}"),
        // Compat mode: the incumbent's token first, nub always second. The
        // version is the pin when the declaration supplied one, else the
        // engine's parity version (pnpm) or `?` (roles nub doesn't embed).
        role => {
            let role = role.display();
            let version = declared
                .filter(|(name, _)| name == role)
                .and_then(|(_, version)| version)
                .unwrap_or_else(|| match role {
                    "pnpm" => PNPM_PARITY_VERSION.to_string(),
                    _ => "?".to_string(),
                });
            format!("{role}/{version} nub/{nub_version} node/v{node_version}")
        }
    }
}

/// Convert nub's runtime augmentation into the generic `(env_overlay,
/// path_prepends)` that aube applies to every lifecycle-script spawn. This is
/// the ONE augmentation source `nub run` / `nub exec` already use — feeding it
/// to the engine's lifecycle path makes run / exec / lifecycle scripts share
/// identical augmentation and closes the ABI bug where dep build scripts
/// (node-gyp) compiled against the *ambient* Node instead of the project's
/// provisioned one.
///
/// `node_execpath` is the resolved/provisioned Node binary; it pins
/// `npm_node_execpath` so node-gyp builds against the project's Node even when
/// no shim is set up (re-entrant / broken install). The shim dir (when present)
/// fronts PATH and backs `$NODE` so a bare `node` or `$NODE child.js` in a
/// build script re-enters nub augmented — identical to `nub run`'s spawn env.
fn augmentation_to_lifecycle_overlay(
    aug: &nub_core::node::spawn::AugmentationEnv,
    node_execpath: &str,
    runtime_json: Option<&str>,
) -> (Vec<(std::ffi::OsString, std::ffi::OsString)>, Vec<PathBuf>) {
    use std::ffi::OsString;
    let mut overlay: Vec<(OsString, OsString)> = Vec::new();
    // $NODE → the shim (→ nub) so userland `$NODE child.js` / `spawn(env.NODE)`
    // in a build script stays augmented, exactly as build_script_command sets it.
    let node_shim = aug.node_shim_exe();
    if let Some(node_shim) = &node_shim {
        overlay.push((OsString::from("NODE"), node_shim.clone()));
    }
    if let Some(opts) = &aug.node_options {
        overlay.push((OsString::from("NODE_OPTIONS"), OsString::from(opts)));
    }
    if let Some(node_path) = &aug.node_path {
        overlay.push((OsString::from("NODE_PATH"), node_path.clone()));
    }
    let mut set_env = |key: &str, value: &std::ffi::OsStr| {
        overlay.push((OsString::from(key), value.to_os_string()));
    };
    aug.apply_restore_markers(&mut set_env);
    let ambient_node = std::env::var_os("NODE");
    nub_core::node::spawn::apply_expected_augmentation_marker(
        "NODE",
        node_shim.as_deref().or(ambient_node.as_deref()),
        &mut set_env,
    );
    // Aube composes its lifecycle `.bin` chain after this overlay, so the exact
    // final PATH is not available here. Mark the ambient baseline: a fresh
    // boundary will then remove only Nub's exact shim component and preserve
    // both lifecycle `.bin` entries and any later user additions.
    let ambient_path = std::env::var_os("PATH");
    nub_core::node::spawn::apply_expected_augmentation_marker(
        "PATH",
        ambient_path.as_deref(),
        &mut set_env,
    );
    if let Some(runtime_json) = runtime_json {
        overlay.push((
            OsString::from(crate::project_config::RUNTIME_CONFIG_ENV),
            OsString::from(runtime_json),
        ));
    }
    // The script's `node` re-enters nub and re-derives its options; this is what
    // keeps it on the tolerant tsconfig gate the PM verb itself used.
    overlay.push((
        OsString::from(crate::cli::LIFECYCLE_ENV),
        OsString::from("1"),
    ));
    // The build jail clears the environment before this overlay lands; without
    // this, a chain through dependency scripts would restart nub's recursion
    // count at every link.
    if let Some(depth) = std::env::var_os(nub_core::node::nesting::NESTING_ENV) {
        overlay.push((OsString::from(nub_core::node::nesting::NESTING_ENV), depth));
    }
    // localStorage-neutralize signal for dependency build scripts' node children
    // (webstorage flag-needed band, no user --localstorage-file); preload reads + deletes.
    aug.apply_localstorage_env(|k, v| {
        overlay.push((OsString::from(k), OsString::from(v)));
    });
    aug.apply_threadpool_size(|k, v| {
        overlay.push((OsString::from(k), v.to_os_string()));
    });
    // Pin npm_node_execpath to the provisioned Node — the ABI fix. Independent
    // of the shim: it flows even on the no-shim path so node-gyp never falls
    // back to ambient. (npm_node_execpath stays the REAL binary, not the shim:
    // tooling derives Node's install prefix from it.)
    overlay.push((
        OsString::from("npm_node_execpath"),
        OsString::from(node_execpath),
    ));

    let prepends = aug
        .shim_dir
        .as_deref()
        .map(|d| vec![PathBuf::from(d)])
        .unwrap_or_default();
    (overlay, prepends)
}

/// The directory lifecycle Node discovery is anchored at: the workspace root
/// when `cwd` sits in a member, else the project root, else `cwd` itself.
///
/// aube keys its install state and virtual store at the workspace root
/// (`dirs::workspace_or_project_root`), and an install from a member
/// materializes the ONE shared tree for the whole workspace — so the Node its
/// build scripts compile against, which is also the engine that keys the ABI
/// caches, must be the root's pin rather than whichever member the shell sits
/// in. Anchoring at the raw cwd instead lets a member's own `.nvmrc` flip the
/// engine key against a root-anchored state file, thrashing the warm path.
/// [`install_root`] is that root, and the engine stamp an install records sits there
/// too. A project its workspace doesn't list has a tree of its own, built for the
/// Node its own scripts run on.
fn lifecycle_node_anchor(cwd: &Path) -> PathBuf {
    install_root(cwd).unwrap_or_else(|| cwd.to_path_buf())
}

/// What a dependency's script needs for its `node`, a shim that looks for the pin from
/// the script's own folder, to end up at the pin of the project at `anchor`.
fn installed_for(anchor: &Path) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    use nub_core::node::discovery::{INSTALLED_FOR_ENV, pin_folder};
    vec![(INSTALLED_FOR_ENV.into(), pin_folder(anchor).into())]
}

/// The Node of a pin that isn't downloaded yet, for the engine. A range or an alias could
/// come out at more than one major, so its builds go by its text, which never reads as a
/// version. The next install finds the Node and builds for its major.
fn pending_node(pin: &str) -> aube_util::PendingNode {
    use nub_core::node::version::VersionPin;
    let part = |c: char| if c.is_ascii_alphanumeric() { c } else { '-' };
    let (version, engine) = match pin.parse() {
        Ok(VersionPin::Exact(version)) => (Some(version.to_string()), version.to_string()),
        Ok(VersionPin::Major(major) | VersionPin::MajorMinor(major, _)) => {
            (None, major.to_string())
        }
        _ => (None, pin.chars().map(part).collect()),
    };
    aube_util::PendingNode { version, engine }
}

/// The Node for scripts in the build jail ([`aube_util::EngineContext::jail_env`]). From
/// their temporary `HOME` Nub's `node` finds none that Nub or nvm installed, and without
/// the network it can't download one, nor the headers that node-gyp wants for it. Nothing
/// when this fails too: a script that runs `node` then says why.
fn jail_env(project: &Path) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let node =
        nub_core::node::discovery::discover_or_provision_node(&lifecycle_node_anchor(project));
    node.into_iter()
        .flat_map(|node| {
            [
                ("NODE_EXECUTABLE".into(), node.path.into_string().into()),
                (
                    nub_core::node::headers::TEMPORARY_HOME_ENV.into(),
                    "1".into(),
                ),
            ]
        })
        .collect()
}

/// Install nub's runtime augmentation onto the engine's lifecycle-script spawn
/// env (via aube's generic [`aube::set_script_settings`] overlay), so dependency
/// build scripts run under the project's provisioned + augmented Node — the same
/// env `nub run` / `nub exec` give scripts. The overlay stays default-empty
/// (behavior preserved) when augmentation can't be computed (compat /
/// re-entrant / broken install); the resolved Node *version* is published to the
/// engine either way. Called once per command from [`engine_session`].
fn apply_lifecycle_augmentation(cwd: &Path, detached: bool) -> Result<()> {
    use nub_core::node::discovery::DiscoveryError;
    let anchor = lifecycle_node_anchor(cwd);
    let dep_env = installed_for(&anchor);
    aube_util::update_engine_context(|c| c.dep_env = dep_env);
    if RoutedLifecycle::current().node_from_path {
        return apply_lifecycle_path_node(&anchor);
    }
    aube_util::update_engine_context(|c| c.jail_env = Some(jail_env));
    // The project's Node — pin-aware (`.nvmrc`/`.node-version`/`engines`), NOT
    // the ambient PATH node. This resolved version drives flag injection and its
    // path pins npm_node_execpath. Mirrors build_script_command's discovery.
    let discovered = nub_core::node::discovery::discover_node(&anchor);
    // Published ABOVE the early returns: the engine keys its GVS virtual-store
    // paths — and validates `engines.node` — off this version, so it has to name
    // the Node dependency build scripts actually compile against. That stays the
    // project's pin under `--node` / NODE_COMPAT, which disable augmentation but
    // not version provisioning. Otherwise aube probes the ambient PATH node and
    // two majors silently share one store entry. Deliberately left unset when
    // discovery FAILS: build scripts then fall back to a bare `node`, so the
    // PATH probe is the honest answer and a fabricated version would not be.
    // A pin that isn't downloaded yet is still what the project and the scripts will
    // run on, so the `engines` checks and the builds take that.
    match &discovered {
        Ok(node) => {
            let version = node.version.to_string();
            aube_util::update_engine_context(|c| {
                c.runtime_node_version = Some(version);
                c.pending_node = None;
            });
        }
        Err(DiscoveryError::PinnedNotFound { pin, .. }) => {
            let node = pending_node(pin);
            aube_util::update_engine_context(|c| c.pending_node = Some(node));
        }
        Err(_) => {}
    }
    let Ok(nub_binary) = nub_core::node::spawn::current_nub_binary() else {
        return Ok(());
    };
    let node = discovered.unwrap_or_else(|_| nub_core::node::discovery::ResolvedNode::fallback());
    let mut runtime = crate::project_config::runtime_config()?;
    let runtime_node_options =
        crate::cli::runtime_node_options(&mut runtime, &node, crate::cli::TsconfigGate::Quiet)?;
    let runtime_json = crate::cli::runtime_config_json(&runtime)?;
    // A detached install's packages are not the caller's Yarn project, so its
    // dependency scripts must not load that project's Plug'n'Play runtime.
    let pnp_ctx = (!detached).then(|| nub_core::pnp::detect(cwd)).flatten();
    let Some(mut aug) = nub_core::node::spawn::compute_augmentation_env(
        &nub_binary,
        node.version.clone(),
        // Lifecycle scripts are never compat: PM verbs run augmented (there is
        // no `--node` lifecycle path).
        false,
        pnp_ctx.as_ref().map(|c| c.pnp_cjs.as_path()),
        &runtime_node_options,
    ) else {
        return Ok(());
    };
    // npm/pnpm parity: `npm_config_node_options` seeds a lifecycle script's
    // NODE_OPTIONS only when the ambient env carries none of its own.
    if std::env::var_os("NODE_OPTIONS").is_none()
        && let Some(configured) = std::env::var("NPM_CONFIG_NODE_OPTIONS")
            .or_else(|_| std::env::var("npm_config_node_options"))
            .ok()
            .filter(|value| !value.is_empty())
    {
        match &mut aug.node_options {
            Some(options) => {
                options.push(' ');
                options.push_str(&configured);
            }
            None => aug.node_options = Some(configured),
        }
    }
    // Lifecycle scripts need nothing env-owner-specific here. A script's `node`
    // resolves through nub's PATH shim and re-enters nub, which detects the owner
    // and puts the loader in front of that Node itself — so the environment
    // arrives by the same route as every other nub-launched process.
    let (env_overlay, path_prepends) =
        augmentation_to_lifecycle_overlay(&aug, node.path.as_str(), Some(&runtime_json));
    // The shim dir + provisioned node for the engine's runtime spawn helpers —
    // the boundary the transient bin-exec paths (dlx / create / `nubx <tool>`)
    // read but the lifecycle overlay above never reaches. `runtime_switching`
    // is off (nub owns provisioning), so aube's resolver stays inert and
    // `runtime::path_entries()` / `apply_child_env` would otherwise surface no
    // node — a fetched bin's `exec node` shebang then dies with `node: not
    // found` on a machine with no system node (#303). Supplying the shim dir
    // fronts PATH so `exec node` re-enters nub-as-node; pinning the real
    // provisioned node keeps NODE / npm_node_execpath valid for node-gyp-style
    // re-spawners. Both default to None for standalone aube, so its bin-exec
    // paths are byte-identical.
    let runtime_node_dir = aug.shim_dir.as_deref().map(PathBuf::from);
    let runtime_node_bin = Some(PathBuf::from(node.path.as_str()));
    // Hand the overlay to the engine via the runtime context. aube copies
    // `env_overlay` / `path_prepends` from `engine_context()` into its
    // `ScriptSettings` at settings-resolution time (the spawn path composes them
    // onto PATH/env); aube's own ScriptSettings fields (node_options, the UA,
    // etc.) are filled by the engine separately, so setting just these two here
    // is the equivalent of the old snapshot-merge.
    aube_util::update_engine_context(|c| {
        c.env_overlay = env_overlay;
        c.path_prepends = path_prepends;
        c.runtime_node_dir = runtime_node_dir;
        c.runtime_node_bin = runtime_node_bin;
    });
    Ok(())
}

/// The npm-routed install's lifecycle Node ([`RoutedLifecycle::node_from_path`]):
/// the `node` on PATH, as npm hands it to scripts. No shim dir goes on PATH, so
/// a script's `node` is the same binary the shell's `node` is, and nothing is
/// provisioned. The version is still published so the engine keys its build
/// artifacts, and stamps the tree, on the Node that actually ran the scripts;
/// `npm_node_execpath` names it as npm does. With no `node` on PATH at all the
/// engine probes for itself, exactly as when pin discovery fails above.
///
/// When the shell's `node` is Nub's own persistent shim (`nub node shim`), PATH
/// semantics are the project's pin — every `node` a script runs resolves it, as
/// it does under npm on that machine — so what is recorded is what the shim
/// resolves, never the real binary the shim hides. An unsatisfied pin then
/// records nothing, and the engine's own probe through the shim is the truth.
fn apply_lifecycle_path_node(anchor: &Path) -> Result<()> {
    use nub_core::node::discovery;
    let node = if discovery::shell_node_is_nub_shim() {
        aube_util::update_engine_context(|c| c.jail_env = Some(jail_env));
        discovery::discover_node(anchor)
    } else {
        discovery::discover_shell_node()
    };
    let Ok(node) = node else {
        return Ok(());
    };
    let version = node.version.to_string();
    let execpath = std::ffi::OsString::from(node.path.as_str());
    aube_util::update_engine_context(move |c| {
        c.runtime_node_version = Some(version);
        c.env_overlay
            .push((std::ffi::OsString::from("npm_node_execpath"), execpath));
    });
    Ok(())
}

/// Replace the engine's Windows default lifecycle shell with nub's bundled
/// busybox-w32 `sh`, so a dependency's `postinstall` gets the same POSIX shell
/// `nub run` already uses (`crate::cli::resolve_bundled_busybox`) instead of
/// `cmd.exe`. No-op on Unix, where the engine default is already `sh`.
///
/// Three reasons:
///
/// 1. ONE SHELL. `nub run` already defaults to busybox on Windows, so leaving
///    the lifecycle path on `cmd.exe` meant one POSIX script body behaved
///    differently depending on which nub surface ran it. This removes a
///    divergence rather than creating one.
/// 2. NO COMPATIBILITY COST, AND TWO FIXES. A sweep of the 344 widely-used
///    packages that run install scripts found ZERO of 363 script bodies using
///    cmd-only syntax (no `%VAR%`, `%~dp0`, `if exist`, `copy`/`del`/`rd`,
///    `>nul`, `call`, `set VAR=`, caret escapes, `.cmd`/`.bat` invocation) —
///    `sh` parses all 363. Two (`detox-recorder`, `svf-lib`) invoke `./*.sh`
///    and only work under `sh`.
/// 3. ROBUSTNESS UNDER THE SANDBOX. Confined in an AppContainer with no
///    ancestor repair at all, busybox's `cd`, globbing, redirection, reads and
///    whole spawn battery are byte-identical to unconfined. `cmd.exe` instead
///    depends on the sandbox's ancestor repair (`nub-sandbox`'s traverse ACEs
///    plus the capability SIDs it harvests off each ancestor's DACL) to report
///    the filesystem correctly — and that repair is best-effort BY DESIGN: a
///    refused ACE write is skipped rather than fatal, and an ancestor whose
///    DACL names no harvestable capability yields nothing to request. A shell
///    that needs no repair cannot be degraded by one that partially failed.
///
/// A user's explicit `script-shell` still wins — aube consults this only when
/// that is unset. A missing sidecar (a broken install; `nub run` is equally
/// dead in that state) warns and leaves the engine on `cmd.exe` rather than
/// failing read-only verbs like `nub list` that never spawn a script.
fn apply_lifecycle_script_shell() {
    if !cfg!(windows) {
        return;
    }
    match crate::cli::resolve_bundled_busybox() {
        Ok(busybox) => aube_util::update_engine_context(|c| {
            c.default_script_shell = Some(busybox_script_shell(&busybox));
        }),
        Err(err) => tracing::warn!(
            "{err:#}\ndependency lifecycle scripts will run under cmd.exe, which does not \
             support POSIX script bodies"
        ),
    }
}

/// busybox is a multi-call binary: it dispatches on `argv[0]`, or on a leading
/// applet name. Spawned as `busybox.exe` the applet name must LEAD, so a bare
/// `-c` would not select `sh` at all. Split out of the Windows-gated caller so
/// the form is pinned by a test on every platform — dropping `"sh"` breaks only
/// Windows, where no other test in this suite would see it.
fn busybox_script_shell(busybox: &str) -> aube_util::ScriptShell {
    aube_util::ScriptShell {
        program: PathBuf::from(busybox),
        args: crate::cli::BUSYBOX_SH_ARGS.map(str::to_string).to_vec(),
        busybox: true,
    }
}

/// `--dir` / `-C` (and the global `--cwd`, which dispatch applies earlier):
/// chdir before anything reads the project. Mirrors aube's global `-C`.
/// `pub(crate)` for the verbs that deliberately skip [`engine_session`]'s
/// identity resolution (`import` — see its module note).
pub(crate) fn apply_dir(dir: Option<&Path>) -> Result<()> {
    if let Some(dir) = dir {
        std::env::set_current_dir(dir)
            .with_context(|| format!("failed to change directory to {}", dir.display()))?;
    }
    Ok(())
}

pub(crate) struct DetectedLockfile {
    pub(crate) kind: LockfileKind,
    /// The project the command acts on ([`install_root`]), or from
    /// [`resolve_identity_walk_up`] the directory that names the kind.
    pub(crate) dir: PathBuf,
    /// True when `dir` holds no lockfile yet: the kind comes from the
    /// manifest declaration alone (`ResolvedLockfileKind::DeclaredFresh`),
    /// from a `.yarnrc.yml` beside `package.json`, or from a project around this
    /// one. The yarn write gate branches on this: a fresh Yarn install would
    /// *create* yarn.lock, which is gated.
    pub(crate) fresh: bool,
}

/// The project a package-manager command run from `cwd` acts on: its workspace's root,
/// or the nearest `package.json`, which is also where a project the workspace doesn't
/// list installs by itself. `None` with no project around `cwd`.
///
/// Read from the files alone, so it can be asked before the engine's policy is applied.
/// Node discovery, `nub.jsonc` and `nub run` keep asking
/// [`nub_core::workspace::detect::detect_project`]: they take what the enclosing
/// workspace configures, listed or not.
pub(crate) fn install_root(cwd: &Path) -> Option<PathBuf> {
    workspace_rule(&resolve_config_surface(cwd), cwd).find_install_root(cwd)
}

/// The folder of the user's `.npmrc` for a command run from `cwd`, read from the files
/// alone. The engine has it as `aube_registry::config::npmrc_home`.
pub(crate) fn npmrc_home(cwd: &Path) -> Option<PathBuf> {
    NpmrcHome::dir_by(|| {
        let root = install_root(cwd);
        npmrc_home_rule(&resolve_config_surface(root.as_deref().unwrap_or(cwd)))
    })
}

/// Whose rule finds the user's `.npmrc` for a project of `surface`.
fn npmrc_home_rule(surface: &ConfigSurface) -> NpmrcHome {
    match surface {
        ConfigSurface::NonPnpmCompat { role: "bun", .. } => NpmrcHome::Bun,
        ConfigSurface::NonPnpmCompat { role: "yarn", .. } | ConfigSurface::PnpmOrFresh => {
            NpmrcHome::Node
        }
        _ => NpmrcHome::Npm,
    }
}

/// Set by `--ignore-workspace`, for the whole process.
static IGNORES_WORKSPACE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn ignore_workspace() {
    IGNORES_WORKSPACE.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn ignores_workspace() -> bool {
    IGNORES_WORKSPACE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Which folders below a workspace the package manager of `surface` counts as its
/// projects. Read from single directories: [`nub_core::pm::resolve`] asks
/// [`install_root`] where to look for a declaration.
fn workspace_rule(surface: &ConfigSurface, cwd: &Path) -> WorkspaceRule {
    use WorkspaceMembership::{
        EveryProject, ListedByAny, ListedByNearest, ListedInTurn, NoProject,
    };
    let is_yarn_1 = matches!(surface, ConfigSurface::NonPnpmCompat { role: "yarn", dir }
        if yarn_surface_is_classic(dir));
    let membership = match surface {
        _ if ignores_workspace() => NoProject,
        ConfigSurface::NonPnpmCompat { role: "bun", .. } => ListedByNearest,
        _ if is_yarn_1 => ListedByNearest,
        ConfigSurface::NonPnpmCompat { role: "yarn", .. } => ListedInTurn,
        ConfigSurface::NonPnpmCompat { .. } | ConfigSurface::NubIdentity(_) => ListedByAny,
        ConfigSurface::PnpmOrFresh => {
            let version = cwd
                .ancestors()
                .take(16)
                .filter(|dir| speaks_for_project(dir, cwd))
                .find_map(|dir| aube_lockfile::declared_version_for(dir, "pnpm"));
            match version {
                Some(version) if pnpm_leaves_out_unlisted_projects(&version) => ListedByNearest,
                _ => EveryProject,
            }
        }
    };
    WorkspaceRule {
        pnpm_yaml: matches!(surface, ConfigSurface::PnpmOrFresh),
        exclusions: !is_yarn_1,
        membership,
    }
}

/// The package manager of the project a command run from `cwd` acts on. Which project
/// comes first: a member's stray lockfile doesn't speak for its workspace, and a lockfile
/// above the project names its package manager without being its lockfile.
fn resolve_project_identity(
    cwd: &Path,
    strictness: IdentityStrictness,
) -> Result<Option<DetectedLockfile>> {
    let Some(root) = install_root(cwd) else {
        return resolve_identity_walk_up(cwd, strictness);
    };
    let found = match resolve_identity_walk_up(&root, strictness)? {
        // A workspace that keeps a lockfile per project can have none that says it.
        None if aube::commands::install::unshared_lockfile_workspace_root(cwd).is_some() => {
            resolve_identity_walk_up(cwd, strictness)?
        }
        found => found,
    };
    Ok(found.map(|found| DetectedLockfile {
        fresh: found.fresh || found.dir != root,
        dir: root,
        ..found
    }))
}

/// Resolve the project's PM identity, walking up like the PM-redirect
/// detector does (a member dir inside a workspace has no lockfile or
/// declaration of its own; the root's governs the layout). Per level the
/// engine's declaration-aware policy applies — declaration first, lockfile
/// inference second; contradiction/ambiguity are loud errors carrying the
/// `nub pm use` remedy.
fn resolve_identity_walk_up(
    cwd: &Path,
    strictness: IdentityStrictness,
) -> Result<Option<DetectedLockfile>> {
    use aube_lockfile::ResolvedLockfileKind;
    // The walk never escapes nub's own PM cache root. Installs running inside
    // it are nub-internal by construction (the node-gyp bootstrap's recursive
    // install, dlx scratch dirs) and must not inherit identity from whatever
    // sits above the cache — unbounded, a first-run bootstrap dir (manifest,
    // no lockfile yet) walked into $HOME and hard-failed the outer install on
    // unrelated-lockfile ambiguity (#489). The root is kept in whichever
    // spelling is an ancestor of `cwd` (raw, or canonicalized for the
    // symlinked-temp-dir case) so the containment test stays consistent as
    // `dir` pops.
    let clamp = aube_store::dirs::cache_dir().and_then(|root| {
        if cwd.starts_with(&root) {
            return Some(root);
        }
        let canon = std::fs::canonicalize(&root).ok()?;
        cwd.starts_with(&canon).then_some(canon)
    });
    let mut dir = cwd.to_path_buf();
    // The nearest Yarn config root passed on the way up. It decides only when
    // no lockfile or declaration does anywhere above it, the precedence a
    // pnpm-named file has in `is_truly_fresh_project`.
    let mut yarn_config_root = None;
    for _ in 0..16 {
        let level = if speaks_for_project(&dir, cwd) {
            resolve_level(&dir)
        } else {
            Ok(ResolvedLockfileKind::Fresh)
        };
        match level {
            Ok(ResolvedLockfileKind::Existing(kind)) => {
                return Ok(Some(DetectedLockfile {
                    kind,
                    dir,
                    fresh: false,
                }));
            }
            Ok(ResolvedLockfileKind::DeclaredFresh(kind)) => {
                return Ok(Some(DetectedLockfile {
                    kind,
                    dir,
                    fresh: true,
                }));
            }
            // Nothing at this level decides the identity — keep walking.
            Ok(ResolvedLockfileKind::Fresh) => {
                if yarn_config_root.is_none() && is_yarn_config_root(&dir) {
                    yarn_config_root = Some(dir.clone());
                }
            }
            // An ambiguity / declaration-contradiction is a HARD error only
            // for the project-touching families (Strict). The transient
            // fetch-and-run families (Lenient) never read or write the CWD
            // lockfile, so the ambiguity is irrelevant — degrade to
            // no-identity and let the engine's fresh-project defaults stand.
            Err(_) if strictness == IdentityStrictness::Lenient => return Ok(None),
            Err(err) => return Err(identity_error(err)),
        }
        if !dir.pop() {
            break;
        }
        if let Some(root) = &clamp
            && !dir.starts_with(root)
        {
            break;
        }
    }
    // A Yarn project before its first `yarn install`: an install would create
    // yarn.lock, so the yarn write gate refuses it exactly as it refuses a
    // declared-yarn project with no yarn.lock yet.
    Ok(yarn_config_root.map(|dir| DetectedLockfile {
        kind: LockfileKind::YarnBerry,
        dir,
        fresh: true,
    }))
}

/// The package manager that the project in `dir` belongs to. If `lockfileDir` keeps the
/// lockfile that it declares elsewhere, another one in the project isn't in its place.
fn resolve_level(
    dir: &Path,
) -> std::result::Result<aube_lockfile::ResolvedLockfileKind, aube_lockfile::Error> {
    use aube_lockfile::{Error, ResolvedLockfileKind};
    let resolved = aube_lockfile::resolve_project_lockfile_kind(dir);
    if let Err(Error::DeclarationMismatch { expected, .. }) = &resolved
        && *expected == LockfileKind::Pnpm.filename()
        && let Some(LockfilePlace::Moved { dir, .. }) = moved_lockfile(dir)
        && dir.join(expected).is_file()
    {
        return Ok(ResolvedLockfileKind::DeclaredFresh(LockfileKind::Pnpm));
    }
    resolved
}

/// Whether `dir`, reached walking up from `cwd`, can speak for a project's
/// package manager. The directory a command runs in always can: `nub fetch`
/// reads a lockfile with no `package.json` beside it (a Docker layer that
/// copies the lockfile first). An ancestor can only as a project directory,
/// holding a `package.json` or a `pnpm-workspace.yaml`: the two roots the
/// engine installs at (`aube::dirs::find_project_root` /
/// `find_workspace_root`). A lockfile or rc file in any other ancestor belongs
/// to no project, and reading it as one let a stray `~/nub.lock` turn every
/// fresh project below it pnpm-shaped and a user-global `~/.yarnrc.yml`
/// withhold the first install's declaration. Every identity walk filters its
/// levels through this, so they agree on which directories count. The yaml is
/// matched by name, not through `workspace_yaml_existing`, whose answer
/// depends on the config surface these walks feed.
fn speaks_for_project(dir: &Path, cwd: &Path) -> bool {
    dir == cwd || dir.join("package.json").is_file() || dir.join("pnpm-workspace.yaml").is_file()
}

/// A Yarn Berry project by its config alone: `.yarnrc.yml` beside the
/// project's `package.json`, as `yarn init -2` writes it. Berry cascades rc
/// files from every ancestor, so one with no manifest beside it is the user's
/// own config, never a project marker; Berry's project root is likewise a
/// manifest directory (`Configuration.findProjectCwd`).
fn is_yarn_config_root(dir: &Path) -> bool {
    dir.join(".yarnrc.yml").is_file() && dir.join("package.json").is_file()
}

/// Render the engine's structured identity errors (contradiction /
/// ambiguity) for nub's surface: same message and stable code (rewritten
/// `ERR_AUBE_*` → `ERR_NUB_*` by [`present`]), with nub's remedy in place
/// of the engine's (`aube import` is not the verb nub users reach for —
/// `nub pm use` is the one-command fix for both states). Exit code is the
/// generic 1 (the session-build path has no per-code exit channel); the
/// stable code string in the output is the contract scripts can branch on.
///
/// The two states get DIFFERENT remedies because "set the declaration" is a
/// dead end for one of them. A declaration naming nub is a self-name: the
/// engine reads it as "preserve whatever format this project already uses"
/// (`aube-lockfile`'s `is_self_name` carve-out), which resolves nothing when
/// two candidate lockfiles are present. Since `nub install` WRITES that
/// declaration itself, telling an ambiguous project to declare its manager
/// sends the common case in a circle — the state a hosted builder manufactures
/// when it runs its own install beside nub's lockfile.
fn identity_error(err: aube_lockfile::Error) -> anyhow::Error {
    use aube_lockfile::Error as E;
    const MISMATCH_REMEDY: &str =
        "set the declaration: nub pm use <pm> — or remove the stale lockfile";
    const AMBIGUITY_REMEDY: &str =
        "remove the stale lockfile, or run nub pm use <pm> naming a specific manager";
    let report = match &err {
        E::DeclarationMismatch {
            declared,
            field,
            expected,
            found,
        } => miette::miette!(
            code = aube_codes::errors::ERR_AUBE_LOCKFILE_DECLARATION_MISMATCH,
            help = MISMATCH_REMEDY,
            "package.json declares `{declared}` (via `{field}`), but {expected} is missing — \
             found {found} instead"
        ),
        E::AmbiguousLockfiles { found } => miette::miette!(
            code = aube_codes::errors::ERR_AUBE_LOCKFILE_AMBIGUOUS,
            help = AMBIGUITY_REMEDY,
            "multiple lockfiles found: {found} — cannot tell which package manager owns this \
             project"
        ),
        // Any other detection failure (unreadable lockfile, parse error)
        // renders as-is through the same brand rewrite.
        other => miette::miette!("{other}"),
    };
    anyhow::anyhow!("{}", present::render_report(&report))
}

/// Register nub's brand/seam toggles on the engine's process-wide embedder
/// seams. Called once per command (via [`engine_session`]) **before any
/// engine code reads project state** — the getters behind these setters are
/// freeze-on-first-read `OnceLock`s, and even lockfile detection reads the
/// workspace config transitively (see the ordering note on
/// [`engine_session`]). Every seam is idempotent.
pub(crate) fn engine_brand_preflight() {
    let surface = apply_engine_config_policy();
    warn_on_ignored_config(surface);
}

/// Set once [`apply_engine_config_policy`] has run in this process.
static CONFIG_POLICY_APPLIED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The project's config policy for a read outside any engine verb: a
/// package-manager download (`nub pm which`, `nub pm update`, a cold shim), or
/// what `nub run` starts a script with. It sets the engine context
/// [`engine_brand_preflight`] does, so the read takes the registry and user rc
/// an install in this project would, without the preflight's ignored-config
/// warnings. A no-op once the policy is applied.
pub(crate) fn ensure_engine_config_policy() {
    if !CONFIG_POLICY_APPLIED.load(std::sync::atomic::Ordering::Acquire) {
        apply_engine_config_policy();
    }
}

/// [`ensure_engine_config_policy`] for a global install, which no project shapes.
pub(crate) fn apply_global_config_policy() {
    apply_engine_config_policy_for(SessionTarget::Global);
}

/// The context half of [`engine_brand_preflight`]: registers the identity and
/// sets the config-surface fields of the engine context for the cwd's project.
/// Returns the surface for the caller's warnings.
fn apply_engine_config_policy() -> ConfigSurface {
    apply_engine_config_policy_for(SessionTarget::Project)
}

/// [`apply_engine_config_policy`] for a session target. A global install
/// belongs to no project, so it takes the surface a run from a fresh directory
/// gets: user and global rc, and none of the config the CWD project keeps for
/// its own installs (its Bun or Yarn registries, its pnpm major's rules).
fn apply_engine_config_policy_for(target: SessionTarget) -> ConfigSurface {
    // Static identity FIRST, before anything reads project state or branding.
    // The whole compile-time profile — name, `nub/<ver>` UA, `nub.lock`
    // canonical lockfile, `["nub"]`/`["pnpm"]` detection names, and the five
    // embedder-fixed toggles (engines-self check OFF, runtime-switching OFF,
    // warm-store-verify OFF, canonical-lockfile-always-wins OFF, self-update
    // OFF) — lives on [`identity::NUB`] and is registered once here (set-once
    // OnceLock; idempotent). This replaces the old scatter of
    // `set_user_agent_product` / `set_aube_lock_base_filename` /
    // `set_detection_self_names` / `set_canonical_lockfile_always_wins` /
    // `set_aube_engine_check` / `set_runtime_switching_enabled` /
    // `set_warm_store_verify` / `set_package_manager_names` seam calls. It also
    // carries the cache/data namespaces (`nub/pm`, `nub`), reproducing the old
    // `set_cache_root($XDG_CACHE/nub/pm)` for the packument / git-clone /
    // node-gyp caches that derive from `aube_store::dirs::cache_dir()`.
    //
    // Env contract: the Nub profile does not read aube-branded settings env.
    // Standalone aube keeps `AUBE_*`; Nub resolves user-facing PM knobs through
    // neutral npm config env (`npm_config_*`) or Nub-owned env where the
    // embedder profile defines one. This preserves the public brand boundary
    // while keeping aube's standalone surface intact.
    identity::register();
    // Config surface follows role (two-mode model, the maintainer 2026-06-10): under
    // NUB identity the pnpm surface is OFF — `pnpm-workspace.yaml` unread and
    // the `package.json#pnpm.*` namespace not consulted (the `manifest_namespace
    // = ""` root carries top-level `workspaces` (+ catalogs), `overrides`,
    // `patchedDependencies`, and the three-state `allowBuilds` map; the engine's
    // own branded YAML/namespace are `None`/`""` so they never apply). In compat
    // mode (any other role, incl. fresh) nub plays the incumbent completely:
    // `pnpm-workspace.yaml` + `pnpm.*` stay live. The pnpm-branded read-sites now
    // move together behind the same ConfigSurface decision: `read_branded_pnpm_config`
    // gates the project-local `pnpm-workspace.yaml` candidate and `pnpm`
    // package.json namespace; `read_pnpm_global_config` separately gates pnpm's
    // global `config.yaml` and `~/.config/pnpm/auth.ini`. The project-local gate
    // remains true on the conservative PnpmOrFresh surface, while the global
    // gate additionally requires a provable pnpm-v11+ incumbent because both
    // global files were introduced by pnpm 11; an unknown major follows the
    // dominant v10 model and leaves them unread.
    // `read_manifest_root_config` is true only under nub identity, where
    // root-level config migrated by `nub pm use nub` is the native surface.
    // `pnpmfile_default_enabled` gates the cwd-default `.pnpmfile` and the
    // `pnpmfile`/`globalPnpmfile` settings; true only in the PnpmOrFresh arm.
    // The probe is engine-free (plain manifest/lockfile-presence reads), with
    // ONE `current_dir()` read (see [`resolve_config_surface`]). The package
    // manager named nearest to the cwd says which project the command acts on
    // ([`install_root`]), and that project then speaks for itself.
    let cwd = std::env::current_dir().ok();
    let mut surface = match (target, cwd.as_deref()) {
        (SessionTarget::Global, _) => ConfigSurface::NubIdentity(cwd.clone().unwrap_or_default()),
        (_, Some(cwd)) => resolve_config_surface(cwd),
        (_, None) => ConfigSurface::PnpmOrFresh,
    };
    let rule = workspace_rule(&surface, cwd.as_deref().unwrap_or(Path::new("")));
    let root = cwd.as_deref().and_then(|cwd| rule.find_install_root(cwd));
    if let Some(root) = root.as_deref().filter(|_| target != SessionTarget::Global) {
        surface = resolve_config_surface(root);
    }
    let read_branded_pnpm_config = matches!(surface, ConfigSurface::PnpmOrFresh);
    let pnpm_v11_incumbent = cwd
        .as_deref()
        .is_some_and(|cwd| pnpm_v11_surface(&surface, cwd));
    // pnpm REVERSED its env-var convention at v11: pnpm ≤10 reads `npm_config_*`
    // registry-client env vars and IGNORES `pnpm_config_*`; pnpm 11 reads
    // `pnpm_config_*` / `PNPM_CONFIG_*` and IGNORES `npm_config_*`. Honor bare
    // `pnpm_config_<registry-client-key>` (registry, proxies, TLS knobs) only
    // under a provable pnpm-v11+ incumbent, so nub mirrors the project's actual
    // pnpm. What counts is the declared `packageManager`/`devEngines` pin, name
    // LITERALLY "pnpm", major ≥ 11. Unknown/undeclared version → off (the dominant v9/v10 base ignores
    // `pnpm_config_*`); the installed-PM `--version` probe and lockfile signal
    // are intentionally not consulted (they'd only move an unknown off its
    // already-correct default). `npm_config_*` keeps working universally.
    let read_pnpm_config_env_registry = pnpm_v11_incumbent;
    // Start from pnpm 11's project/user `.npmrc` allowlist; pnpm ≤10 reads the
    // open key space. The layout exception is paired below through
    // `read_layout_from_workspace_yaml = false`, which makes the loader retain
    // `.npmrc` layout keys. Mirror the detected pnpm major (the per-major compat rule),
    // architected as the `major → policy` map in [`pnpm_npmrc_key_policy`].
    // Gated on `read_branded_pnpm_config` so it engages only under a pnpm
    // incumbent — a fresh/unknown-major project keeps the open v10 model.
    let npmrc_settings_allowlist = read_branded_pnpm_config
        && matches!(
            pnpm_npmrc_key_policy(declared_pnpm_major()),
            NpmrcKeyPolicy::Pnpm11Allowlist
        );
    // An unset `${VAR}` in a user `.npmrc`: npm and pnpm 10 keep the
    // placeholder, pnpm 11 reads it as empty and takes `${VAR:-default}`. A
    // pnpm project with no major takes the v10 model. Every other project
    // (nub identity, Yarn, Bun) reads it as pnpm 11 does, the model the CLI
    // follows, so a `${NPM_TOKEN}` left unset fetches anonymously rather than
    // sending the placeholder as a token.
    let npmrc_lossy_env = match &surface {
        ConfigSurface::NonPnpmCompat { role: "npm", .. } => false,
        ConfigSurface::PnpmOrFresh => pnpm_v11_incumbent,
        ConfigSurface::NubIdentity(_) | ConfigSurface::NonPnpmCompat { .. } => true,
    };
    let pnpm_10_or_older =
        read_branded_pnpm_config && declared_pnpm_major().is_some_and(|major| major <= 10);
    let pnpm_12_or_newer =
        read_branded_pnpm_config && declared_pnpm_major().is_some_and(|major| major >= 12);
    let nameless_members = match &surface {
        ConfigSurface::NonPnpmCompat { role: "npm", .. } => NamelessMembers::NamedByFolder,
        ConfigSurface::NonPnpmCompat { role: "bun", .. } => NamelessMembers::LeftOut,
        _ => NamelessMembers::Kept,
    };
    let pnpm_version = read_branded_pnpm_config
        .then(|| nub_core::pm::resolve::declared_pm_version(cwd.as_deref()?, "pnpm"))
        .flatten();
    let pnpm_predates = |release| {
        let version = pnpm_version.as_deref();
        version.is_some_and(|version| predates(version, release))
    };
    // Only a declared pnpm selects older rules, so an unpinned project keeps the
    // current ones.
    let peer_hoisting = match &surface {
        ConfigSurface::NonPnpmCompat { role: "npm", .. } => PeerHoisting::Npm,
        ConfigSurface::NonPnpmCompat { role: "bun", .. } => PeerHoisting::Bun,
        ConfigSurface::NonPnpmCompat { .. } => PeerHoisting::Placed,
        _ if pnpm_10_or_older => PeerHoisting::Pnpm10,
        _ if pnpm_predates((11, 18, 0)) => PeerHoisting::EarlyPnpm11,
        ConfigSurface::PnpmOrFresh | ConfigSurface::NubIdentity(_) => PeerHoisting::Pnpm11,
    };
    let checkout_settings = match &surface {
        ConfigSurface::NonPnpmCompat { role: "npm", .. } => CheckoutSettings::Set,
        _ if pnpm_10_or_older => CheckoutSettings::SetAndRegistry,
        _ => CheckoutSettings::None,
    };
    let frozen_accepts_local_drift = pnpm_10_or_older || pnpm_predates((11, 28, 7));
    // pnpm 11.19.0 stopped recording a declared empty `bundledDependencies`.
    let records_empty_bundled_dependencies = pnpm_10_or_older || pnpm_predates((11, 19, 0));
    let bun_predates_1_4_4 = match &surface {
        ConfigSurface::NonPnpmCompat { role: "bun", dir } => {
            nub_core::pm::resolve::declared_pm_version(dir, "bun")
                .is_some_and(|version| predates(&version, (1, 4, 4)))
        }
        _ => false,
    };
    // Nub limits the age by default, so by pnpm's rule a project that set nothing
    // would get a prerelease of a major that came out today.
    let tag_stand_in = match &surface {
        ConfigSurface::NonPnpmCompat { role: "npm", .. } => TagStandIn::Npm,
        ConfigSurface::NonPnpmCompat { role: "bun", .. } | ConfigSurface::NubIdentity(_) => {
            TagStandIn::Bun
        }
        ConfigSurface::NonPnpmCompat { .. } => TagStandIn::Yarn,
        _ if pnpm_10_or_older || pnpm_predates((11, 28, 3)) => TagStandIn::Pnpm10,
        ConfigSurface::PnpmOrFresh => TagStandIn::Pnpm,
    };
    let declared_pnpm = pnpm_version.as_deref().and_then(aube_semver::Range::parse);
    let pnpm_9_checksums = read_branded_pnpm_config
        && (root.as_deref().or(cwd.as_deref()))
            .is_some_and(|root| has_pnpm_9_checksums(declared_pnpm.as_ref(), root));
    // pnpm 9 turned `linkWorkspacePackages` off by default.
    let from_9 = aube_semver::Range::parse(">=9.0.0-0").expect("a valid range");
    let reaches_9 = (declared_pnpm.as_ref()).is_none_or(|pin| pin.intersects(&from_9));
    let plain_ranges = match read_branded_pnpm_config {
        true if reaches_9 => PlainRanges::Registry,
        true => PlainRanges::Projects,
        false if root_is_member(&surface, root.as_deref()) => PlainRanges::Projects,
        false => PlainRanges::Members,
    };
    let member_pick = match declared_pnpm_major() {
        _ if !read_branded_pnpm_config => MemberPick::Member,
        Some(12..) => MemberPick::Pnpm12,
        Some(11) => MemberPick::Pnpm11,
        Some(_) | None => MemberPick::Pnpm10,
    };
    // Only a pnpm project's lockfile can hold an older pnpm's selection.
    let override_selections: &'static [OverrideSelection] = match &surface {
        ConfigSurface::PnpmOrFresh => pnpm_version
            .as_deref()
            .and_then(override_selections_of)
            .unwrap_or(&OverrideSelection::ALL),
        ConfigSurface::NubIdentity(_) => &[OverrideSelection::NUB],
        ConfigSurface::NonPnpmCompat { role: "bun", dir } => {
            if bun_scopes_overrides(dir) {
                &[OverrideSelection::BUN]
            } else {
                &[OverrideSelection::BUN_NAMES]
            }
        }
        ConfigSurface::NonPnpmCompat { .. } => &[OverrideSelection::NPM],
    };
    let workspace_npmrc = match workspace_npmrc_model(&surface, declared_pnpm_major()) {
        nub_core::workspace::npmrc::MemberNpmrc::Ignored => aube_util::WorkspaceNpmrc::RootOnly,
        nub_core::workspace::npmrc::MemberNpmrc::Layered => {
            aube_util::WorkspaceNpmrc::RootBeneathMember
        }
    };
    let read_yarn_config = read_yarn_config_for_surface(&surface);
    // Classic Yarn (v1) reads `.yarnrc`; Yarn Berry (v2+) abandoned it for
    // `.yarnrc.yml` and ignores a stray legacy `.yarnrc`. Gate the engine's
    // classic-`.yarnrc` reader to provably-classic projects so a Berry project's
    // leftover `.yarnrc` doesn't silently override registry/auth. Only meaningful
    // under a yarn surface (where `read_yarn_config` is already true).
    let yarn_is_classic = match &surface {
        ConfigSurface::NonPnpmCompat { role: "yarn", dir } => yarn_surface_is_classic(dir),
        _ => false,
    };
    let yarn_links_as_pnpm = match &surface {
        ConfigSurface::NonPnpmCompat { role: "yarn", dir } => {
            effective_yarn_node_linker(dir, cwd.as_deref().unwrap_or(dir), false).as_deref()
                == Some("pnpm")
        }
        _ => false,
    };
    let bunfig = match &surface {
        ConfigSurface::NonPnpmCompat { role: "bun", dir } => {
            let project = root.as_deref().unwrap_or(dir);
            let around = rule.enclosing_workspace(project);
            bun_config::load_bunfig_npmrc_entries(project, dir, around.as_deref())
        }
        _ => bun_config::BunfigNpmrcEntries::default(),
    };
    // Bun 1.4 turned the order around: every `bunfig.toml` outranks every
    // `.npmrc`, the project's included. Only an exact older pin has it the old way.
    let bunfig_wins = read_bun_config_for_surface(&surface)
        && !cwd
            .as_deref()
            .and_then(|cwd| nub_core::pm::resolve::declared_pm_version(cwd, "bun"))
            .is_some_and(|version| predates_bun_1_4(&version));
    let npmrc_home = npmrc_home_rule(&surface);
    let read_manifest_root_config = matches!(surface, ConfigSurface::NubIdentity(_));
    let pnpmfile_default_enabled = matches!(surface, ConfigSurface::PnpmOrFresh);
    // Honor Bun's `BUN_CONFIG_REGISTRY` / `BUN_CONFIG_TOKEN` only under a Bun
    // incumbent; under any other surface those Bun-named env vars are another
    // tool's state and must not be read (name-based policy, like `read_yarn_config`).
    let read_bun_config = read_bun_config_for_surface(&surface);
    let add_convention = match &surface {
        ConfigSurface::NonPnpmCompat { role: "npm", .. } => AddConvention::Npm,
        ConfigSurface::NonPnpmCompat { .. } => AddConvention::Bun,
        ConfigSurface::PnpmOrFresh | ConfigSurface::NubIdentity(_) => AddConvention::Pnpm,
    };
    let npm_sources = match &surface {
        ConfigSurface::NonPnpmCompat { role: "npm", dir } => Some(npm_source_defaults(dir)),
        _ => None,
    };
    // Both install the peers that are missing and refuse a lockfile without them. pnpm's
    // other peer settings are read: the lockfiles they lead to are accepted. And both look
    // for their lockfile in the project.
    let pnpm_only_settings: &[&str] = match &surface {
        ConfigSurface::NonPnpmCompat {
            role: "npm" | "bun",
            ..
        } => &["autoInstallPeers", "lockfileDir"],
        _ => &[],
    };
    aube_util::update_engine_context(|c| {
        c.read_branded_pnpm_config = read_branded_pnpm_config;
        c.pnpm_reads_manifest = !pnpm_v11_incumbent;
        c.plain_ranges = plain_ranges;
        c.member_pick = member_pick;
        c.nameless_members = nameless_members;
        c.checks_locked_versions = pnpm_v11_incumbent;
        c.ci_freezes_preferred_lockfile = pnpm_v11_incumbent;
        c.vendor_variables_mean_ci = read_branded_pnpm_config;
        c.npmrc_settings_allowlist = npmrc_settings_allowlist;
        c.pnpm_only_settings = pnpm_only_settings;
        c.npmrc_lossy_env = npmrc_lossy_env;
        c.peer_hoisting = peer_hoisting;
        c.weighs_versions = matches!(&surface, ConfigSurface::PnpmOrFresh);
        c.checkout_settings = checkout_settings;
        c.tag_stand_in = tag_stand_in;
        c.records_ssh_git_remote = !pnpm_12_or_newer;
        c.pins_github_tag_ids =
            matches!(&surface, ConfigSurface::NonPnpmCompat { role: "bun", .. });
        c.declared_pnpm = declared_pnpm;
        c.takes_deprecated_latest = bun_predates_1_4_4 || !c.pnpm_passes_deprecated();
        c.pnpm_9_checksums = pnpm_9_checksums;
        c.ignored_pnpmfile_keeps_checksum = !pnpm_10_or_older;
        c.patches_record_path = !pnpm_v11_incumbent;
        c.global_pnpmfile_duplicate_hashed = !pnpm_10_or_older;
        c.lockfile_dir_moves_named_pnpmfiles = !pnpm_12_or_newer;
        c.list_covers_workspace = !pnpm_10_or_older;
        // pnpm 11.28.7 began failing `--frozen-lockfile` when a `file:`
        // package's manifest moved on from the lockfile.
        c.frozen_accepts_local_drift = frozen_accepts_local_drift;
        c.bun_compares_folders = !bun_predates_1_4_4;
        // pnpm 12 records only the string ranges of a package's `engines`;
        // only a declared pnpm 9 to 11 pin selects the verbatim record.
        c.pnpm_engines_verbatim =
            read_branded_pnpm_config && declared_pnpm_major().is_some_and(|major| major <= 11);
        c.pnpm_records_empty_bundled_dependencies = records_empty_bundled_dependencies;
        c.pnpm_puts_dependencies_first =
            read_branded_pnpm_config && declared_pnpm_major().is_some_and(|major| major <= 9);
        c.pnpm_yaml_writer = pnpm_yaml_writer(
            read_branded_pnpm_config.then(declared_pnpm_major).flatten(),
            pnpm_version.as_deref(),
        );
        c.override_selections = override_selections;
        c.npmrc_lists_verbatim = read_branded_pnpm_config;
        c.workspace_npmrc = workspace_npmrc;
        c.npmrc_home = npmrc_home;
        c.workspace_membership = rule.membership;
        c.pnpm_yaml_marks_workspaces = rule.pnpm_yaml;
        c.invocation_dir = cwd.clone();
        // `config.yaml` and `auth.ini` are pnpm-NAMED global files. Read them
        // only for a provable pnpm-v11+ incumbent; unknown majors use the v10
        // model and never inherit pnpm global state. Global writes remain
        // neutral-only (`config set -g` never writes pnpm's files).
        c.read_pnpm_global_config = pnpm_v11_incumbent;
        // Nub chooses the `node_modules` layout under every identity; branded
        // config files do not direct the tree, including pnpm's workspace YAML.
        // Mirroring an incumbent's layout only reads coherently if its DEFAULT
        // is mirrored too — npm and bun default to hoisted, so honoring that
        // would end nub's isolated default — and honoring the written key while
        // ignoring the identical unwritten intent is a seam users cannot
        // predict. Dropping the whole category is the only version without one.
        //
        // Load-bearing pairing: this same `false` makes
        // `apply_npmrc_settings_allowlist` keep layout keys, so a pnpm 11
        // project still configures layout through `.npmrc` / `--node-linker`
        // rather than being left with no surface at all.
        c.read_layout_from_workspace_yaml = false;
        c.read_pnpm_config_env_registry = read_pnpm_config_env_registry;
        c.read_yarn_config = read_yarn_config;
        c.yarn_is_classic = yarn_is_classic;
        c.yarn_links_as_pnpm = yarn_links_as_pnpm;
        c.read_bun_config = read_bun_config;
        c.read_manifest_root_config = read_manifest_root_config;
        c.pnpmfile_default_enabled = pnpmfile_default_enabled;
        c.synthetic_user_npmrc_entries = bunfig.user;
        c.synthetic_project_npmrc_entries = bunfig.project;
        c.synthetic_npmrc_wins = bunfig_wins;
        c.add_convention = add_convention;
        let is_npm = matches!(&surface, ConfigSurface::NonPnpmCompat { role: "npm", .. });
        c.replaces_registry_host = is_npm;
        c.npm_release_age = is_npm;
        c.npm_sources = npm_sources;
        // nub treats packageExtensions as a checksummed, drift-enforced config
        // like pnpm: it stamps `packageExtensionsChecksum` on its own generic
        // lockfile (nub.lock) and re-resolves / frozen-fails on a mismatch.
        // Unconditional (not surface-gated) — harmless under lockfile kinds that
        // carry no checksum (npm/yarn/bun locks), where stored and computed both
        // resolve to `None`. Standalone aube leaves the default `false`.
        c.enforce_package_extensions_checksum = true;
        // The bundled compatibility database, on top of the vendored Yarn and
        // pnpm catalogs the engine already applies. Lowest precedence and purely
        // additive, so a curated upstream rule always wins on a key both carry —
        // and since extensions merge per DEPENDENCY NAME rather than per
        // selector, an entry this database extends beyond Yarn's still lands.
        //
        // Never read by the lockfile checksum, so refreshing the dataset cannot
        // drift an existing lockfile. Gated with
        // the vendored catalogs by the one `ignoreCompatibilityDb` escape hatch.
        c.bundled_package_extensions = Some(compat_db::DATABASE);
    });
    // Both of these read config files by the policy above: pnpm's global config can name
    // registries too.
    let named_registries = match &cwd {
        Some(cwd) if read_branded_pnpm_config => aube::commands::discover_named_registries(cwd),
        _ => Default::default(),
    };
    let is_npm = matches!(&surface, ConfigSurface::NonPnpmCompat { role: "npm", .. });
    let of_npm = root.as_deref().or(cwd.as_deref()).filter(|_| is_npm);
    let is_on = |setting| of_npm.is_some_and(|dir| npm_setting_is_on(dir, setting));
    let (legacy_peer_deps, copies_folders) = (is_on("legacy-peer-deps"), is_on("install-links"));
    aube_util::update_engine_context(|c| {
        c.named_registries = named_registries;
        c.legacy_peer_deps = legacy_peer_deps;
        c.npm_copies_folders = copies_folders;
    });
    CONFIG_POLICY_APPLIED.store(true, std::sync::atomic::Ordering::Release);
    surface
}

/// Whether npm's `setting`, which is off by default, is on in the project at `dir`.
fn npm_setting_is_on(dir: &Path, setting: &str) -> bool {
    let value = aube_registry::config::npm_setting(dir, setting);
    value.is_some_and(|value| !aube_registry::config::npm_reads_as_off(&value))
}

/// The one-line warnings for a project's config another tool owns: a stray
/// `pnpm-workspace.yaml` under nub identity, a default pnpmfile under a non-pnpm
/// incumbent.
fn warn_on_ignored_config(surface: ConfigSurface) {
    match surface {
        ConfigSurface::NubIdentity(dir) => {
            // A stray pnpm-workspace.yaml under nub identity (branch merge,
            // tutorial copy-paste) is ignore-with-warning, never read and never
            // silent: deterministic nub-pure behavior, one warning, remedies
            // named (the maintainer 2026-06-10, supersedes read-with-warning). The read
            // itself is already gated off by `read_branded_pnpm_config = false`.
            if dir.join("pnpm-workspace.yaml").is_file() {
                eprintln!(
                    "nub: pnpm-workspace.yaml is not read under nub identity — migrate it \
                 (`nub pm use nub`), delete it, or return to pnpm (`nub pm use pnpm`)."
                );
            }
        }
        ConfigSurface::NonPnpmCompat { role, .. } => {
            // Compat mode, but the incumbent is npm/yarn/bun — NOT pnpm. The
            // pnpm-specific config surface is theirs to ignore (gated off by
            // `read_branded_pnpm_config = false`): a stray `pnpm-workspace.yaml`,
            // a `package.json#pnpm.*` object, or pnpm's global `config.yaml` /
            // `auth.ini` in an npm/yarn/bun project is another tool's state. The cwd-default
            // `.pnpmfile.cjs`/`.mjs` is pnpm-proprietary too, and unlike a
            // workspace-yaml *it shapes resolution* — gated off here by
            // `pnpmfile_default_enabled = false`. Explicit
            // `--pnpmfile`/`--global-pnpmfile` overrides still load (a path named
            // on purpose). One dim warning when a present default file is
            // suppressed, matching the pnpm-workspace.yaml ignore-with-warning
            // pattern.
            if let Some(present) = std::env::current_dir()
                .ok()
                .filter(|_| !pnpmfile_choice_is_explicit())
                .and_then(|cwd| pnpmfile_default_path(&cwd))
            {
                let name = present
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(".pnpmfile.cjs");
                let line = format!(
                    "nub: `{name}` ignored — this project uses {role}, which doesn't apply pnpmfile hooks. \
                 Remove it, name it explicitly with `--pnpmfile`, or switch to pnpm (`nub pm use pnpm`)."
                );
                if scope_warning_uses_dim() {
                    eprintln!("\x1b[2m{line}\x1b[0m");
                } else {
                    eprintln!("{line}");
                }
            }
        }
        ConfigSurface::PnpmOrFresh => {
            // pnpm role (or fresh): play the incumbent completely.
            // `read_branded_pnpm_config = true` keeps `pnpm-workspace.yaml`, the
            // `pnpm` package.json namespace live. The separate global gate keeps
            // pnpm 11's `config.yaml`/`auth.ini` live only when that major is
            // provable. nub's own branded YAML/namespace are `None`/`""` on the
            // const, so an `aube-workspace.yaml` or `aube` manifest object some
            // other tool left on disk is neither read nor chosen as a
            // fresh-write target.
        }
    }
}

/// The cwd-default pnpmfile path if one exists, ignoring the engine's
/// detection gate. Lets the preflight discover that a default `.pnpmfile` is
/// present *before* the `pnpmfile_default_enabled = false` posture suppresses
/// it, so it can emit the one-line "ignored" warning naming the file.
/// Inlined here (the engine's `pnpmfile::default_path` is no longer re-exported
/// from the `aube` crate); mirrors aube's `.mjs`-over-`.cjs` precedence.
fn pnpmfile_default_path(cwd: &Path) -> Option<PathBuf> {
    for name in [".pnpmfile.mjs", ".pnpmfile.cjs"] {
        let p = cwd.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Set when the invocation named a pnpmfile decision on the command line
/// (`--pnpmfile` / `--global-pnpmfile` / `--ignore-pnpmfile`).
///
/// A process global rather than a parameter because the warning above is
/// emitted from [`engine_brand_preflight`], which takes no arguments and is
/// reached from a dozen call sites long before any verb's flags are read. The
/// warning's own remedy is "name it explicitly with `--pnpmfile`", so printing
/// it at a user who did exactly that would contradict the run they are looking
/// at.
static PNPMFILE_CHOICE_IS_EXPLICIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn note_explicit_pnpmfile_choice() {
    PNPMFILE_CHOICE_IS_EXPLICIT.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Set when the command goes by the project's lockfile whatever npm's `package-lock` says:
/// `nub ci`, `--frozen-lockfile` and `--lockfile-only`, as `npm ci` and
/// `--package-lock-only` do. A process global for the reason above: the settings are fixed
/// once the session is open.
static PROJECT_LOCKFILE_IS_NAMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn note_project_lockfile_is_named() {
    PROJECT_LOCKFILE_IS_NAMED.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn project_lockfile_is_named() -> bool {
    PROJECT_LOCKFILE_IS_NAMED.load(std::sync::atomic::Ordering::Relaxed)
}

fn pnpmfile_choice_is_explicit() -> bool {
    PNPMFILE_CHOICE_IS_EXPLICIT.load(std::sync::atomic::Ordering::Relaxed)
}

/// The role-gated config surface for a project, resolved by ONE engine-free
/// walk up the directory tree. This is the single source of truth for the
/// brand/config-surface decision in [`engine_brand_preflight`], replacing
/// three separate walks (`nub_identity_dir` / `non_pnpm_role` /
/// `non_pnpm_role_display`) that re-derived overlapping slices of the same
/// classification.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigSurface {
    /// Project is under NUB identity. The pnpm-specific surface is OFF and
    /// the manifest config home is the root (`""`); the carried directory is
    /// the deciding level, so the caller can warn about a stray
    /// `pnpm-workspace.yaml` sitting beside it.
    NubIdentity(PathBuf),
    /// Compat mode with a NON-pnpm incumbent (npm / yarn / bun). The
    /// pnpm-specific surface is OFF (it's another tool's state); the carried
    /// name is the incumbent for user-facing warning text.
    NonPnpmCompat { role: &'static str, dir: PathBuf },
    /// pnpm role, or a fresh project (Axiom 4 gives fresh projects
    /// pnpm-format artifacts): play the pnpm incumbent completely — the
    /// pnpm-specific surface stays live.
    PnpmOrFresh,
}

impl ConfigSurface {
    fn role(&self) -> config_scope::Role {
        match self {
            Self::NubIdentity(_) => Some(config_scope::Role::Nub),
            Self::NonPnpmCompat { role, .. } => config_scope::role_of(Some(role), None),
            Self::PnpmOrFresh => Some(config_scope::Role::Pnpm),
        }
        .expect("a role with a name")
    }
}

/// Whether the project is a provable pnpm-v11+ incumbent — the gate on the two
/// engine postures that pnpm 11 introduced together: the pnpm-NAMED global
/// files (`config.yaml` + `auth.ini`), and the `pnpm_config_*` registry-client
/// env vars. They stay SEPARATE EngineContext fields (the engine reads them by
/// different paths) but share one predicate, because they share one version
/// boundary.
///
/// Keyed on the declared major like the sibling env/npmrc policies: a lockfile
/// or a pnpm-named project file proves the incumbent's NAME but not its major,
/// so it correctly stays on the unknown-major v10 default. nub, npm, yarn, and
/// bun identities never reach either surface.
///
/// Takes `cwd` rather than reading it, so `engine_brand_preflight` keeps to its
/// one `current_dir()` read.
fn pnpm_v11_surface(surface: &ConfigSurface, cwd: &Path) -> bool {
    matches!(surface, ConfigSurface::PnpmOrFresh)
        && nub_core::pm::resolve::declared_pm_version(cwd, "pnpm")
            .and_then(|version| parse_major_minor(&version).0)
            .is_some_and(|major| major >= 11)
}

/// Whether an install of the project at `dir` reads pnpm's own files, for the
/// commands that start without the engine.
pub(crate) fn reads_pnpm_files(dir: &Path) -> bool {
    matches!(resolve_config_surface(dir), ConfigSurface::PnpmOrFresh)
}

/// Whether an install of the project at `dir` takes settings from `.npmrc`,
/// which pnpm 11 reads for registries, credentials and the network alone.
pub(crate) fn reads_npmrc_settings(dir: &Path) -> bool {
    !pnpm_v11_surface(&resolve_config_surface(dir), dir)
}

/// Engine-free, single-walk resolution of the project's [`ConfigSurface`]
/// for `cwd` (walking up, same 16-level budget as identity resolution).
/// Drives the role-gated config surface in [`engine_brand_preflight`], which
/// must decide BEFORE any engine code reads project state — the config
/// getters freeze on first read, and full identity resolution itself reads
/// workspace config transitively, so it can't be the input here. Plain
/// `package.json` and lockfile-presence reads only.
///
/// This unifies what used to be three independent walks. It is
/// behavior-identical to the old layered logic: the per-level decision below
/// is the provable merge of the old `nub_identity_dir` (NUB-first) and
/// `non_pnpm_role` / `non_pnpm_role_display` (compat-classification) passes.
/// The key equivalence: the only level a single pass keeps walking past is a
/// COMPLETELY empty one (no declaration, no `lock.yaml`, no pnpm/foreign
/// lockfile) — and that is exactly the level both old passes also walked
/// past, so deciding terminally at the first non-empty level reproduces both.
///
/// Per level:
/// - A declaration decides by name: `nub` → nub identity; `npm`/`yarn`/`bun`
///   → non-pnpm compat (named); `pnpm`/anything-else → pnpm-shaped surface
///   (conservative — an unknown declared tool keeps the full compat surface).
/// - Undeclared: a lone `lock.yaml` (no pnpm/foreign lockfile beside it) →
///   nub identity. A `pnpm-lock.yaml` (alone, or beside anything — the
///   ambiguity state the engine errors on loudly right after) keeps the pnpm
///   surface. A foreign npm/yarn/bun lockfile with no pnpm-lock → non-pnpm
///   compat (named after the lockfile). A `lock.yaml` BESIDE a foreign one is
///   the ambiguity state — surface follows the foreign lockfile, exactly as
///   the old probes resolved it.
/// - A completely empty level → keep walking. Nothing anywhere splits on
///   whether a pnpm-NAMED file (`pnpm-workspace.yaml`, `.pnpmfile.cjs/.mjs`,
///   `.pnpmrc`) was seen in the walk: a truly-fresh project (no pnpm-named
///   file, no PM-preference signal of any kind) becomes NUB identity — nub
///   owns a project it scaffolds from nothing; a `pnpm-workspace.yaml`-present
///   project (a genuine pnpm signal, no lockfile yet) stays pnpm-shaped.
fn resolve_config_surface(cwd: &Path) -> ConfigSurface {
    // npm/yarn/bun-owned lockfiles, paired with the incumbent name (order
    // mirrors the old `non_pnpm_role_display` precedence for the name pick).
    const FOREIGN_NON_PNPM: &[(&str, &str)] = &[
        ("package-lock.json", "npm"),
        ("npm-shrinkwrap.json", "npm"),
        ("yarn.lock", "yarn"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
    ];
    // A pnpm-NAMED file anywhere in the walk is a genuine pnpm signal even with
    // no lockfile yet, so the terminal default stays pnpm-shaped; absent any
    // such file the terminal default flips to NUB identity (truly-fresh).
    let mut saw_pnpm_named = false;
    let mut yarn_config_root = None;
    let truly_fresh_root = cwd.to_path_buf();
    let mut dir = cwd.to_path_buf();
    for _ in 0..16 {
        // A directory that is no project root carries no signal, the same
        // filter `resolve_identity_walk_up` applies.
        if speaks_for_project(&dir, cwd) {
            if !saw_pnpm_named && dir_has_pnpm_named_file(&dir) {
                saw_pnpm_named = true;
            }
            if yarn_config_root.is_none() && is_yarn_config_root(&dir) {
                yarn_config_root = Some(dir.clone());
            }
            if let Some(decl) = aube_lockfile::declared_package_manager(&dir) {
                return match decl.name.as_str() {
                    "nub" => ConfigSurface::NubIdentity(dir),
                    "npm" => ConfigSurface::NonPnpmCompat { role: "npm", dir },
                    "yarn" => ConfigSurface::NonPnpmCompat { role: "yarn", dir },
                    "bun" => ConfigSurface::NonPnpmCompat { role: "bun", dir },
                    // pnpm / unknown tool: keep the full pnpm-shaped surface.
                    _ => ConfigSurface::PnpmOrFresh,
                };
            }
            let nub_lock = nub_lockfile_present(&dir);
            let pnpm_lock = dir.join("pnpm-lock.yaml").is_file();
            let foreign = FOREIGN_NON_PNPM
                .iter()
                .find(|(f, _)| dir.join(f).is_file())
                .map(|(_, name)| *name);
            // A pnpm-lock.yaml present (even beside a foreign one — the
            // ambiguity the engine errors on) keeps the pnpm surface,
            // outranking everything.
            if pnpm_lock {
                return ConfigSurface::PnpmOrFresh;
            }
            // A foreign npm/yarn/bun lockfile (with or without a lock.yaml
            // beside it — the ambiguity state) → non-pnpm compat.
            if let Some(name) = foreign {
                return ConfigSurface::NonPnpmCompat { role: name, dir };
            }
            // No pnpm/foreign lockfile: a lone lock.yaml decides nub identity.
            if nub_lock {
                return ConfigSurface::NubIdentity(dir);
            }
        }
        // Completely empty level — keep walking.
        if !dir.pop() {
            break;
        }
    }
    // Nothing decided anywhere within the walk. A `.yarnrc.yml` beside a
    // manifest makes it a Yarn project before its first `yarn install`, and
    // identity resolution says Yarn too, so its config is read. A truly-fresh
    // project (no PM-preference signal of any kind, no pnpm-named file) becomes
    // NUB identity: the next install writes `nub.lock` and stamps the manifest,
    // and the project self-reinforces as nub-identity thereafter. A pnpm-named
    // file seen in the walk keeps the pnpm-shaped surface.
    if let Some(dir) = yarn_config_root {
        ConfigSurface::NonPnpmCompat { role: "yarn", dir }
    } else if saw_pnpm_named {
        ConfigSurface::PnpmOrFresh
    } else {
        ConfigSurface::NubIdentity(truly_fresh_root)
    }
}

/// Whether `dir` holds a pnpm-NAMED file — the name-based pnpm signal that
/// keeps a lockfile-less project pnpm-shaped (`resolve_config_surface`'s
/// terminal split). The `pnpm.*` package.json namespace is a pnpm signal too,
/// but it rides the `declared_package_manager` / lockfile checks already in
/// the walk; this covers the on-disk file names. Gates on NAME, not effect
/// (the brand-boundary rule): a generically-named field pnpm happens to read
/// is not a pnpm-named file.
fn dir_has_pnpm_named_file(dir: &Path) -> bool {
    const PNPM_NAMED: &[&str] = &[
        "pnpm-workspace.yaml",
        ".pnpmfile.cjs",
        ".pnpmfile.mjs",
        ".pnpmrc",
    ];
    PNPM_NAMED.iter().any(|name| dir.join(name).is_file())
}

fn read_yarn_config_for_surface(surface: &ConfigSurface) -> bool {
    matches!(surface, ConfigSurface::NonPnpmCompat { role: "yarn", .. })
}

/// Whether the engine should honor Bun's `BUN_CONFIG_REGISTRY` /
/// `BUN_CONFIG_TOKEN` environment variables — true only under a Bun incumbent.
/// Under any other surface those Bun-named env vars are another tool's state
/// (name-based policy, mirroring [`read_yarn_config_for_surface`]).
/// Whether a command run from a workspace member reads that member's `.npmrc`
/// on top of the workspace root's, or the root's alone, mirroring the
/// incumbent (each measured from a member dir with the registry set in one
/// file or the other). pnpm reversed this at v11 (`workspaceDir ?? localPrefix`
/// in its npmrc loader), so an undeclared pnpm major takes the dominant v10
/// model. Yarn 1 layers them; Yarn Berry reads no `.npmrc` at all and keeps the
/// layered default, as does a nub-identity project.
fn workspace_npmrc_model(
    surface: &ConfigSurface,
    pnpm_major: Option<u64>,
) -> nub_core::workspace::npmrc::MemberNpmrc {
    use nub_core::workspace::npmrc::MemberNpmrc::{Ignored, Layered};
    match surface {
        ConfigSurface::NonPnpmCompat {
            role: "npm" | "bun",
            ..
        } => Ignored,
        ConfigSurface::PnpmOrFresh => match pnpm_npmrc_key_policy(pnpm_major) {
            NpmrcKeyPolicy::Pnpm11Allowlist => Ignored,
            NpmrcKeyPolicy::Open => Layered,
        },
        ConfigSurface::NonPnpmCompat { .. } | ConfigSurface::NubIdentity(_) => Layered,
    }
}

fn read_bun_config_for_surface(surface: &ConfigSurface) -> bool {
    matches!(surface, ConfigSurface::NonPnpmCompat { role: "bun", .. })
}

/// Whether the yarn-incumbent project rooted at `dir` is *classic* (v1) — the
/// gate for the engine's classic-`.yarnrc` reader.
///
/// Classic Yarn (v1) reads `.yarnrc`; Yarn Berry (v2+) abandoned it for
/// `.yarnrc.yml` and ignores any stray legacy `.yarnrc`. So `.yarnrc` may only
/// be honored for a provably-classic project. The rule is conservative:
/// **any Berry signal forces not-classic** (default to Berry), and classic is
/// returned only on an affirmative classic signal with no Berry signal present.
///
/// Berry signals (any ⇒ NOT classic): the identity probe resolves Berry
/// (committed `yarnPath`, a pinned major ≥ 2, or a versionless `yarn` beside a
/// `.yarnrc.yml`); a `.yarnrc.yml` present; a `.yarn/` release/state dir; or a
/// Berry-format `yarn.lock` (the `__metadata:` header).
///
/// Classic signals: the identity probe resolves classic yarn (e.g.
/// `packageManager: yarn@1`), or a classic-format `yarn.lock` (the
/// `# yarn lockfile v1` header) with none of the Berry signals.
fn yarn_surface_is_classic(dir: &Path) -> bool {
    // Berry config file — present iff the project is (or was set up as) Berry.
    if dir.join(".yarnrc.yml").is_file() {
        return false;
    }
    // Berry's release/state directory (`.yarn/releases`, `.yarn/cache`, …).
    if dir.join(".yarn").is_dir() {
        return false;
    }
    let yarn_lock = dir.join("yarn.lock");
    if let Ok(head) = read_file_head(&yarn_lock, 4096) {
        // Berry-format lockfile carries a `__metadata:` block; classic carries
        // the `# yarn lockfile v1` banner.
        if head.contains("__metadata:") {
            return false;
        }
        if head.contains("yarn lockfile v1") {
            // Classic lockfile and no Berry signal above → classic.
            return true;
        }
    }
    // No lockfile signal: fall back to what this directory declares. Yarn with a
    // major below 2 or no usable version (`packageManager: yarn@1.22.x`) is classic;
    // an absent/ambiguous identity stays NOT classic (conservative — Berry-leaning).
    // Not the project's pin: that one is looked up by [`install_root`], which asks here.
    let major = aube_lockfile::declared_version_for(dir, "yarn")
        .and_then(|version| nub_core::pm::resolve::yarn_range_major(&version));
    aube_lockfile::declared_package_manager(dir).is_some_and(|it| it.name == "yarn")
        && major.is_none_or(|major| major < 2)
}

/// Read up to `max_bytes` from the start of `path` as UTF-8 (lossy). Used for a
/// cheap header peek that avoids slurping a large lockfile.
fn read_file_head(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; max_bytes];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Abort a mutating install when the Yarn project requests Plug'n'Play
/// (`nodeLinker: pnp` in `.yarnrc.yml`, or Yarn Berry's default). nub installs
/// a `node_modules` tree, so honoring the lockfile under PnP would silently
/// produce a materially different on-disk layout than the incumbent's —
/// exactly the silent partial the abort-eagerly policy refuses. Fatal at plan
/// time (before any `node_modules` write); gated to the install family via the
/// `noise == Warn` call site, so read-only PM commands are unaffected.
fn pnp_fatal_if_requested(detected: Option<&DetectedLockfile>, cwd: &Path) -> Result<()> {
    let Some(kind @ (LockfileKind::Yarn | LockfileKind::YarnBerry)) = detected.map(|d| d.kind)
    else {
        return Ok(());
    };
    // With no yarn.lock there is no Yarn layout to diverge from. The verbs that
    // would create one refuse in the yarn write gate, whose remedy is the right
    // one; this one's `nodeLinker` advice would only lead into it, and a verb
    // that never touches the lockfile (`add -g`, bare `link`) has nothing to refuse.
    if detected.is_some_and(|d| d.fresh) {
        return Ok(());
    }
    let root = detected.map(|d| d.dir.as_path()).unwrap_or(cwd);
    if effective_yarn_node_linker(root, cwd, kind == LockfileKind::YarnBerry).as_deref()
        == Some("pnp")
    {
        return Err(pnp_unsupported_error());
    }
    Ok(())
}

fn pnp_unsupported_error() -> anyhow::Error {
    anyhow::anyhow!(
        "nub: this project is configured for Yarn Plug'n'Play (nodeLinker: pnp, or Yarn Berry's \
         default) — nub installs a node_modules tree and doesn't support PnP yet, so the result \
         would diverge from yarn's. Install with yarn, or set `nodeLinker: node-modules` in \
         .yarnrc.yml. [ERR_NUB_PNP_UNSUPPORTED]"
    )
}

fn effective_yarn_node_linker(root: &Path, cwd: &Path, berry_default_pnp: bool) -> Option<String> {
    if let Ok(value) = std::env::var("YARN_NODE_LINKER")
        && !value.trim().is_empty()
    {
        return Some(value.trim().to_ascii_lowercase());
    }

    let mut value = nub_core::home::user_home()
        .as_deref()
        .and_then(yarnrc_node_linker);
    for dir in yarnrc_walk_dirs(root, cwd) {
        if let Some(next) = yarnrc_node_linker(&dir) {
            value = Some(next);
        }
    }
    value.or_else(|| berry_default_pnp.then(|| "pnp".to_string()))
}

fn yarnrc_walk_dirs(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut current = if cwd.starts_with(root) {
        cwd.to_path_buf()
    } else {
        root.to_path_buf()
    };
    loop {
        dirs.push(current.clone());
        if !current.pop() {
            break;
        }
    }
    dirs.reverse();
    dirs
}

/// Read the `nodeLinker:` key from `.yarnrc.yml` at a directory, returning the
/// lowercased scalar value when present. Uses the same hand line-scan idiom as
/// `nub_core::pm::resolve::committed_yarn_path` — nub-cli takes no YAML
/// dependency. Only top-level, unindented `nodeLinker:` entries are recognized;
/// nested or multi-document forms are not.
fn yarnrc_node_linker(root: &Path) -> Option<String> {
    let content = std::fs::read_to_string(root.join(".yarnrc.yml")).ok()?;
    for line in content.lines() {
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("nodeLinker:") {
            let value = nub_core::pm::resolve::strip_yaml_value(rest);
            if !value.is_empty() {
                return Some(value.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Nub's replacement setting defaults, fed to the engine's embedder-defaults
/// tier (below all user sources — a user's `--node-linker`,
/// `npm_config_node_linker`, `.npmrc`, or workspace yaml all win):
///
/// - `defaultLockfileFormat` — a TRULY-fresh project (no PM-preference signal
///   of any kind) writes nub's neutral `nub.lock` (`=nub`); every other
///   surface writes `pnpm-lock.yaml` (`=pnpm`) for drop-in interop. See
///   [`nub_setting_defaults`]'s `truly_fresh` arm.
/// - `virtualStoreDir` / `stateDir` = `node_modules/.store` — the isolated
///   store (and the engine's install-state sidecar) live under `.store`.
///   Corner: this replaces the engine's `<modulesDir>/.aube` derivation, so
///   a project that renames `modulesDir` without setting `virtualStoreDir`
///   gets the store at `node_modules/.store` rather than `<modulesDir>/.store`.
/// - `storeDir` = `$XDG_DATA_HOME/nub/store` (else `~/.local/share/nub/store`)
///   — the global CAS store lives in nub's own XDG namespace, not aube's
///   (the engine appends its `v1` schema suffix, so content lands at
///   `…/nub/store/v1`). Skipped when no home directory resolves — the
///   engine then falls back to its own default, which fails the same way
///   nub would.
/// - `cacheDir` is still NOT set here, and does not need to be: the DEFAULT
///   location comes from the identity profile's `cache_namespace`
///   (`$XDG_CACHE/nub/pm`), which is where the engine's own
///   `aube_store::dirs::cache_dir()` lands. The setting layers a user
///   OVERRIDE on top of that default and resolves through the full chain —
///   `NUB_CACHE_DIR` / `npm_config_cache_dir` / `.npmrc cache-dir` all reach
///   `resolved_cache_dir`, embedder defaults included. (Both halves of this
///   bullet used to say otherwise: an `.npmrc`-only presence gate in front of
///   the accessor made every other source inert until it was dropped by the
///   v1.35.0 engine sync (#621), and the host-branded `NUB_CACHE_DIR` did not
///   reach the PM cache until #654. `nub_setting_defaults` is pinned by
///   `pm_env_matrix::cache_dir_env_moves_the_pm_cache`.) The handful of
///   non-settings consumers that deliberately stay on the platform default
///   regardless — the OSV advisory mirror, the bootstrapped node-gyp, git
///   clones, and the global-links registry behind `link -g` — are documented
///   as such on the setting itself. This is the third copy of that list, after
///   `settings.toml`'s `cacheDir` docs and the install docs page; nothing
///   checks that they agree, so a consumer added to one belongs in all three.
/// - `defaultTrust=true` — the gated default-trust floor (curated list ∧
///   registry-resolved ∧ OSV MAL-* gate active ∧ past the cooling window)
///   is ON under nub in both modes; upstream aube keeps it off. Precedence
///   stays the settled chain (explicit `allowBuilds` true/false always wins
///   — `false` carves a package OUT of the floor; the map's *existence*
///   never disables it). Off-switch: `.npmrc default-trust=false` /
///   `npm_config_default_trust=false` — this is the embedder tier, below
///   every user source.
/// - Layout policy: EVERY project defaults to the isolated layout
///   (`nodeLinker=isolated`) — strict (no phantom deps) and GVS-fast; a project
///   that relies on phantom deps opts back into the flat tree with
///   `install.linker: "hoisted"`. Hoisting is left GVS-AWARE via the engine's
///   `gvs_over_default_hoist` profile: a NON-injected project leaves `hoist` at
///   the built-in default (`true`), and under that profile a DEFAULT hoist no
///   longer vetoes the shared store — so the global virtual store engages
///   wherever it's active (off-CI, no next/nuxt/parcel trigger, no explicit
///   `enableGlobalVirtualStore=false`) with NO hidden tree, and the pnpm-parity
///   hidden hoist tree (`node_modules/.store/node_modules/`) is built wherever GVS
///   is OFF (CI, `nub ci`, a trigger, an explicit GVS opt-out, dlx), restoring
///   ambient `@types/*` resolution for store-resident packages (#286). The ONE
///   carve-out is injected deps (`dependenciesMeta.*.injected`): they need the
///   hidden tree unconditionally, so nub pushes an EXPLICIT `hoist=true`, which
///   DOES veto GVS under the profile (per-project + hidden tree, always). A
///   higher-precedence CLI/environment values still win over native config;
///   incumbent projects keep resolving their own PM config unchanged.
/// - Fresh-write lockfile format ([`fresh_lockfile_format`]). A user-set
///   `defaultLockfileFormat` (env/.npmrc/yaml) still wins; this is only the
///   embedder-tier default.
fn nub_setting_defaults(
    detected: Option<&DetectedLockfile>,
    truly_fresh: bool,
    root: &Path,
    store_locality: VirtualStoreLocality,
) -> Vec<(String, String)> {
    let fresh_format = fresh_lockfile_format(detected.map(|d| d.kind), truly_fresh);
    let mut defaults = setting_defaults_for(Some(root), fresh_format, store_locality);
    let goes_by_it =
        project_lockfile_is_named() && active_role(detected, root) == config_scope::Role::Npm;
    if !goes_by_it && package_lock_is_off(detected, root) {
        defaults.push(("lockfile".to_string(), "false".to_string()));
    }
    defaults
}

/// Whether npm's `package-lock=false` turns off the lockfile of the project at `root`. It
/// does where the project's own package manager reads that line: npm, and pnpm up to 10,
/// which takes it for its own `lockfile=false`.
///
/// A pnpm of unknown version is one of 10 elsewhere. Not here, where that would stop
/// reading a `pnpm-lock.yaml` somebody committed: the file says that the project's pnpm
/// uses one, so the line is a leftover.
pub(crate) fn package_lock_is_off(detected: Option<&DetectedLockfile>, root: &Path) -> bool {
    let reads_as_off: fn(&str) -> bool = match active_role(detected, root) {
        config_scope::Role::Npm => aube_registry::config::npm_reads_as_off,
        config_scope::Role::Pnpm
            if declared_pnpm_major_in(root).is_some_and(|major| major <= 10) =>
        {
            |value| {
                let value = value.to_ascii_lowercase();
                matches!(&*value, "false" | "null" | "undefined" | "0" | "no")
            }
        }
        _ => return false,
    };
    aube_registry::config::npm_setting(root, "package-lock")
        .is_some_and(|value| reads_as_off(&value))
}

/// The format of the first lockfile a project gets, by the package manager that
/// [`resolve_project_identity`] found for it, perhaps in a project around it. A
/// TRULY-fresh project (no PM-preference signal of any kind) gets Nub's neutral
/// `nub.lock`; one with only a file named for pnpm gets `pnpm-lock.yaml`.
///
/// `nub`, not `aube`: same format, but the value is user-visible — `nub
/// config` lists it — so the engine's brand must not be the answer to "what
/// will the first install write". The engine accepts both spellings.
fn fresh_lockfile_format(kind: Option<LockfileKind>, truly_fresh: bool) -> &'static str {
    match kind {
        Some(LockfileKind::Aube) => "nub",
        Some(LockfileKind::Npm | LockfileKind::NpmShrinkwrap) => "npm",
        Some(LockfileKind::Bun) => "bun",
        Some(LockfileKind::Yarn | LockfileKind::YarnBerry) => "yarn",
        None if truly_fresh => "nub",
        Some(LockfileKind::Pnpm) | None => "pnpm",
    }
}

/// [`nub_setting_defaults`] for the project rooted at `project`, or, for a
/// detached session, for no project: then nothing is scanned and only the
/// defaults every Nub directory gets apply.
fn setting_defaults_for(
    project: Option<&Path>,
    fresh_format: &str,
    store_locality: VirtualStoreLocality,
) -> Vec<(String, String)> {
    // The phantom-adapter disk-materialize list is no longer hand-curated: the
    // dynamic per-version scanner (`dynamic_phantom` → `phantom_closure`, on by
    // default) detects undeclared-import phantoms per content-fingerprint and
    // ejects them through #319's ancestor-closure, subsuming the old 14-entry
    // const (incl. the singleton-hazard adapters the closure now makes sound). So
    // this embedder default carries ONLY the #315 vite eject; empty otherwise
    // (aube's `parse_string_list` drops the empty entry). nub exposes no direct
    // user-facing `diskMaterializePackages` knob: native
    // `install.linker.eject` contributes an explicit seed, while nub's
    // hook drops incumbent `.npmrc`/env/workspace seed names and retains only the
    // native seed plus this internal vite entry. Standalone aube installs no hook
    // and still honors its setting unchanged.
    //
    // Vite symlink-GVS compat (#315): eject the `vite` package project-local so
    // its dist can be patched with the backported fs.allow sniff (< 8.1) without
    // touching the shared CAS store. Scoped to a DIRECT-dep vite (a raw `vite`
    // app / `vite dev` CLI project) — that is the only shape whose loaded Vite is
    // the ejected project-local copy the backport reaches; a library-embedded
    // framework (Astro/SvelteKit) loads its Vite from the shared store via a
    // sibling symlink, so ejecting for it would be wasted dedup (Unit A's
    // `.modules.yaml` covers those for Vite ≥ 8.1). Only under the machine-global
    // store (`Default`) — `nub ci`'s project-local store is already under the
    // workspace root, so Vite serves it with no override. This seed also carries
    // #315 on the phantom-eject opt-out path, where the closure hook is not
    // installed. The post-install writer/patcher lives in [`vite_compat`]; this is
    // its materialization half.
    let disk_materialize = if store_locality == VirtualStoreLocality::Default
        && vite_compat::enabled()
        && project.is_some_and(vite_compat::manifest_declares_vite)
    {
        // Draw from the hook's allowlist so the embedder default and the seed the
        // hook keeps ([`phantom_closure::nub_internal_seed`]) can't drift.
        phantom_closure::NUB_INTERNAL_DISK_MATERIALIZE_SEED.join(",")
    } else {
        String::new()
    };
    // The whole-install GVS-off list. `next`/`react-native` eject unconditionally
    // (a resolver that canonicalizes node_modules by realpath — Turbopack, bare-RN
    // Metro — can't reach the machine-global store at any version). `expo` is
    // version-gated: it gained store-awareness only in SDK 56 (On-demand
    // Filesystem), so a project declaring `expo` below the floor is ejected while
    // 56+ keeps GVS. See [`expo_compat`]. `remix` is gated to the `3.0.0`
    // prereleases, whose asset server could serve npm packages to the browser only
    // from mounts relative to the project root; every stable Remix 3 mounts the
    // store named in `.modules.yaml`. See [`remix_compat`]. The list stays curated and small because there is no
    // manifest signal for "this tool canonicalizes symlinks"; it is unavoidably
    // a behavioral-property list.
    // Workspace discovery expands the member globs against the disk, so it
    // runs ONCE here and the three manifest scans below (the two version gates
    // and the injected-deps check) share the result.
    let workspace_members = project
        .map(|root| aube_workspace::find_workspace_packages(root).unwrap_or_default())
        .unwrap_or_default();
    let mut gvs_off: Vec<&str> = vec!["next", "react-native"];
    if project.is_some_and(|root| expo_compat::expo_below_gvs_floor(root, &workspace_members)) {
        gvs_off.push("expo");
    }
    if project
        .is_some_and(|root| remix_compat::remix_needs_project_local_store(root, &workspace_members))
    {
        gvs_off.push("remix");
    }
    let store_dir = project_store_dir();
    let mut defaults = vec![
        (
            "defaultLockfileFormat".to_string(),
            fresh_format.to_string(),
        ),
        ("defaultTrust".to_string(), "true".to_string()),
        // Nub advertises a real 24-hour trust floor, not an advisory one. Pin
        // both halves at Nub's embedder tier rather than inheriting the engine's
        // current built-in values: 1440 minutes, and fail closed when no mature
        // version satisfies the range. Explicit user config still wins.
        ("minimumReleaseAge".to_string(), "1440".to_string()),
        ("minimumReleaseAgeStrict".to_string(), "true".to_string()),
        ("virtualStoreDir".to_string(), store_dir.clone()),
        ("stateDir".to_string(), store_dir),
        (
            "disableGlobalVirtualStoreForPackages".to_string(),
            // The whole-install GVS-off last resort — reserved for a store-LOCALITY
            // break (a tool whose resolver can't reach the machine-global store),
            // NOT a phantom-dep class (those the dynamic detector + closure now
            // eject per-package). `nuxt` was DROPPED: its walk-up is only 2 phantom
            // edges (~2.3% closure), so it's closure-ejectable at rung 1 —
            // symlink-GVS works (see [[nuxt-gvs-unlock]]). `parcel` was DROPPED: its
            // real break was never `.parcelrc` walk-up but a GVS store-dir over-split
            // — the prewarm hashed the widened (all-platform) graph while the link
            // phase hashed the host-filtered one, so parcel's native subtree
            // materialized `@parcel/core` at two byte-identical store dirs; two
            // consumers loaded different copies → two serializer registries →
            // `DataCloneError` at worker-farm startup. Fixed at the source (the
            // prewarm now host-filters its graph to match the link phase), verified
            // green across parcel 2.9–2.13 + 2.16. What remains:
            // - `next` — Turbopack canonicalizes through symlinks and chroots to a
            //   single project root; irreducible, so the store must be project-local.
            //   (It hit the same store-split, now also fixed, but the chroot break is
            //   independent and keeps it here pending its own verification.)
            // - `react-native` — bare RN's Metro (`@react-native/metro-config`)
            //   crawls by realpath and only sees the project root, so the global
            //   store is out of scope and even DECLARED deps (`@babel/runtime`)
            //   report unresolved.
            // - `expo` — the SAME break, but ONLY below SDK 56. Expo's Metro fork
            //   became store-aware in SDK 56 (the On-demand Filesystem); pre-56
            //   Expo uses the eager realpath crawl and breaks under GVS, so it is
            //   ejected version-conditionally ([`expo_compat`]) rather than by a
            //   flat name — 56+ keeps GVS.
            gvs_off.join(","),
        ),
        ("diskMaterializePackages".to_string(), disk_materialize),
    ];
    if let Some(data) = nub_data_dir() {
        defaults.push((
            "storeDir".to_string(),
            data.join("store").to_string_lossy().into_owned(),
        ));
    }
    // Scan for injected deps at the same root, so a fresh project is still
    // excluded from the GVS default below if it declares injected deps.
    let injected = project
        .is_some_and(|root| unsupported_config::injected_deps_present(root, &workspace_members));
    // EVERY project defaults to isolated. Hoisting is left GVS-AWARE via the
    // engine's `gvs_over_default_hoist` profile (nub's identity sets it): a
    // NON-injected project pushes NO `hoist`, so it resolves to the built-in
    // default (true) which — under the profile — does NOT veto the shared store,
    // so GVS engages wherever active (no hidden tree) and the pnpm-parity hidden
    // hoist tree is built by the linker wherever GVS is off (CI/`nub ci`/a
    // next/nuxt/parcel trigger/explicit GVS opt-out/dlx) — restoring ambient
    // `@types/*` for store-resident packages (#286). Injected deps
    // (`dependenciesMeta.*.injected`) are the ONE carve-out: they need the
    // hidden tree unconditionally, so nub pushes an EXPLICIT `hoist=true`, which
    // DOES veto GVS under the profile (per-project + hidden tree, always) —
    // proven, where injected-under-GVS is not. Higher-precedence CLI/environment
    // values and native install config still override these defaults.
    defaults.push(("nodeLinker".to_string(), "isolated".to_string()));
    if injected {
        defaults.push(("hoist".to_string(), "true".to_string()));
    }
    // `nub ci` forces the virtual store PROJECT-LOCAL by pushing an explicit
    // `enableGlobalVirtualStore=false` (GVS off). With GVS off and the default
    // `hoist=true`, the isolated linker yields real `node_modules/.store/<dep>`
    // dirs + relative symlinks AND the pnpm-parity hidden hoist tree
    // (`node_modules/.store/node_modules/`) — a self-contained tree that survives a
    // multi-stage-Docker `COPY --from`, unlike the machine-global store the
    // default install engages (#241). Isolation (phantom-dep protection) is
    // unchanged; only the store LOCATION moves. Embedder-tier, so an explicit
    // user `enableGlobalVirtualStore`/`nodeLinker` still wins.
    if store_locality == VirtualStoreLocality::ProjectLocal {
        defaults.push(("enableGlobalVirtualStore".to_string(), "false".to_string()));
    }
    defaults
}

/// Whether the project at `cwd` is TRULY fresh — no package-manager preference
/// signal of any kind in the walk-up. `detected.is_none()` already establishes
/// that no lockfile the engine detects, no `packageManager`/`devEngines`
/// declaration and no Yarn `.yarnrc.yml` exists anywhere up the tree
/// (`resolve_identity_walk_up` returns `None` only then); this additionally
/// requires that no pnpm-NAMED file (`pnpm-workspace.yaml`, `.pnpmfile.*`,
/// `.pnpmrc`) and no binary `bun.lockb` (absent from the engine's candidate
/// list) sits in the walk — each is a genuine signal that the project belongs
/// to another manager, not nub's to claim. On the truly-fresh path nub writes
/// `nub.lock` and stamps the manifest with its own identity; any incumbent
/// signal is respected and left untouched. This is the ONE ownership predicate
/// the stamp, the lockfile format and the native-config gate all read.
fn is_truly_fresh_project(cwd: &Path, detected: Option<&DetectedLockfile>) -> bool {
    if detected.is_some() {
        return false;
    }
    let mut dir = cwd.to_path_buf();
    for _ in 0..16 {
        if speaks_for_project(&dir, cwd)
            && (dir_has_pnpm_named_file(&dir) || dir.join("bun.lockb").is_file())
        {
            return false;
        }
        if !dir.pop() {
            break;
        }
    }
    true
}

/// Whether `dir` holds nub's own canonical lockfile under EITHER the current
/// name (`nub.lock`) or the legacy name (`lock.yaml`) still honored through
/// the rename transition. The bespoke nub-side identity probes
/// (`resolve_config_surface`) check the file directly rather than through the
/// engine's candidate set, so they consult both names here.
fn nub_lockfile_present(dir: &Path) -> bool {
    dir.join(use_align::NUB_LOCKFILE).is_file()
        || dir.join(use_align::NUB_LEGACY_LOCKFILE).is_file()
}

/// Nub's XDG data root (`$XDG_DATA_HOME/nub`, `%LOCALAPPDATA%\nub` on Windows,
/// else `~/.local/share/nub`), the data-dir sibling of
/// `nub_core::node::discovery::cache_dir`.
///
/// The Windows `%LOCALAPPDATA%` branch mirrors the engine's own data-path
/// resolvers (`aube_store::dirs::store_dir`, `aube_runtime` `data_dir`): without
/// it the CAS `storeDir` default fell through to the Unix `.local/share` leaf on
/// Windows (`%USERPROFILE%\.local\share\nub\store`), split from the cache tier at
/// `%LOCALAPPDATA%\nub\pm` — #451. This feeds the `storeDir` embedder default and
/// the phantom scanner's store path; both stay consistent because both call here.
pub(crate) fn nub_data_dir() -> Option<PathBuf> {
    nub_data_dir_from(
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        nub_core::home::account_home(),
        cfg!(windows),
    )
}

/// Pure resolver for [`nub_data_dir`] — precedence: `$XDG_DATA_HOME/nub`; then,
/// on Windows, `%LOCALAPPDATA%\nub`; then `<home>/.local/share/nub`.
/// `local_app_data` is consulted only when `windows`, so the unix XDG
/// `.local/share` convention is preserved everywhere else. Split out
/// env-injected so the precedence is unit-testable off Windows (mirrors
/// `nub_core::node::discovery::windows_cache_dir`).
fn nub_data_dir_from(
    xdg_data_home: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    home: Option<PathBuf>,
    windows: bool,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_data_home {
        return Some(xdg.join("nub"));
    }
    if windows && let Some(local) = local_app_data {
        return Some(local.join("nub"));
    }
    home.map(|h| h.join(".local/share").join("nub"))
}

/// Process-env snapshot for `InstallOptions::env_snapshot`, read live. Not
/// `aube_settings::values::capture_env()`: that clones a snapshot frozen at its
/// first read in the process, which can predate variables this command set
/// itself (`npm_config_child_concurrency` in [`build_runtime`]).
pub(crate) fn env_snapshot() -> Vec<(String, String)> {
    aube_util::env::utf8_vars()
}

/// Multi-thread runtime mirroring aube's own `cli_main` shape
/// (`vendor/aube/crates/aube/src/lib.rs`): workers capped at 8 (the install
/// semaphore already gates network), blocking pool at 128 (tarball decode +
/// linker fan-out). The AUBE_TOKIO_* benchmark overrides are not honored here.
///
/// CONSTRAINT-AWARE sizing: on a resource-constrained box (a tight cgroup
/// `pids.max` or low `RLIMIT_NPROC`) the unbounded `128` blocking pool plus the
/// parallel native postinstalls can drive the total thread+process count past
/// the kernel ceiling; tokio then PANICS when `clone(2)` returns `EAGAIN` growing
/// its blocking pool, which under `panic = "abort"` aborts the whole install
/// (the `nub ci` exit-101). When [`resource_limits::spawn_headroom`] detects a
/// constraint we shrink BOTH pools to fit the headroom; on an unconstrained box
/// it returns `None` and we keep the full-speed defaults — so normal-box install
/// performance is untouched.
fn build_runtime() -> Result<tokio::runtime::Runtime> {
    // Use `resource_limits::available_cores()` (NOT a local `unwrap_or(4)`) so this
    // `raw_cpu` matches the `cores` the `cpu_budget()` gate compares against — the
    // two must agree on the same `unwrap_or(1)` fallback or the gate could disagree
    // with the pool sizing in the rare `available_parallelism()`-errors case.
    let raw_cpu = resource_limits::available_cores();
    // The effective CPU budget auto-detected from a cgroup CFS quota — `None` on an
    // unconstrained box, where we keep the full core count. This is the PROACTIVE
    // CPU axis, composed below with the REACTIVE PID headroom: a CPU-bound pool is
    // bounded by the smaller of the two.
    let cpu_budget = resource_limits::cpu_budget();
    let cpu = cpu_budget.unwrap_or(raw_cpu);
    let mut workers = cpu.min(8);
    let mut blocking = 128usize;
    // The rayon GLOBAL pool is sized off the most restrictive of the two axes and
    // capped EXACTLY ONCE below: `build_global` errors if the pool already exists,
    // so the first cap wins — computing the final value first lets the PID share
    // tighten rayon BELOW the CPU budget (and vice versa) instead of whichever cap
    // happened to run first sticking. Start from the CPU budget (None → raw cores).
    let mut rayon_target = cpu;

    // Captured for the diagnostic seam below, which cannot otherwise distinguish "no
    // constraint detected" from "detected, but every derived pool saturated its own cap".
    let detected_headroom = resource_limits::spawn_headroom();

    if let Some(headroom) = detected_headroom {
        // ONE headroom budget split across the four concurrent OS-thread/process
        // consumers (tokio workers + tokio blocking pool + rayon GLOBAL pool +
        // parallel build-scripts) so their SUM stays under the ceiling — capping
        // each independently at `min(headroom, …)` would let the sum blow past it.
        let (w, b, rayon_threads, child) = resource_limits::split_budget(headroom);
        workers = workers.min(w);
        blocking = blocking.min(b);
        // Compose with the CPU budget: rayon is bounded by the SMALLER of the
        // CPU-quota-derived and PID-headroom-derived shares (both feed the same
        // pool). Capped once after this block.
        rayon_target = rayon_target.min(rayon_threads);
        // Lower the parallel build-script count to match (single-threaded here, so
        // the env mutation is race-free, and it runs BEFORE the env_snapshot the
        // engine resolves settings from).
        apply_constrained_child_concurrency(child);
        tracing::debug!(
            headroom,
            cpu_budget = cpu,
            workers,
            blocking,
            rayon = rayon_target,
            child_concurrency = child,
            "constrained box detected: capping install runtime pools (tokio + rayon) + build-script concurrency under the PID/thread + CPU-quota ceilings"
        );
    } else if let Some(budget) = cpu_budget {
        // CPU-quota constraint with NO PID constraint: the box has a CFS quota but
        // generous PIDs. Size the CPU-bound pools
        // (workers + rayon, already set above) to the quota; the IO-bound blocking
        // pool and child concurrency keep their full defaults (PID headroom is fine).
        tracing::debug!(
            cpu_budget = budget,
            workers,
            rayon = rayon_target,
            "CPU-quota constraint detected: capping CPU-bound install pools (tokio workers + rayon) to the effective CPU budget"
        );
    }

    // Internal diagnostic seam (NOT a public knob — `__NUB_*` per the brand
    // boundary's internal exemption): when set, print the resolved pool sizing to
    // real stderr, BEFORE the install's fd-capture can swallow a `tracing` line.
    // Lets a constrained-box test assert the detected budget deterministically.
    //
    // `headroom` is printed RAW because the derived pool sizes are lossy: every one of
    // them saturates its own cap, so `blocking=128` means "no constraint detected" OR
    // "detected, with headroom >= 384" (`min(128, max(h/3, 4))`), and `workers`/`rayon`
    // clamp against the core count on top of that. Reading detection state off the
    // derived numbers alone is ambiguous above that band and cost a verification round
    // — a successful read of a large limit was briefly mistaken for lost detection, and
    // only strace resolved it. The raw value makes the seam self-sufficient.
    if std::env::var_os("__NUB_PRINT_CPU_BUDGET").is_some() {
        eprintln!(
            "__nub_cpu_budget raw_cpu={raw_cpu} cpu_budget={cpu_budget:?} headroom={detected_headroom:?} workers={workers} blocking={blocking} rayon={rayon_target}"
        );
    }

    // Size the rayon GLOBAL pool whenever EITHER axis constrains below the raw core
    // count. The embedded engine fans CAS writes / delta / fetch out over rayon's
    // IMPLICIT global pool, whose lazy init otherwise spins up
    // `available_parallelism()` threads (v1-quota-blind, PID-unbounded) and PANICS
    // on thread-create EAGAIN — the SAME exit-101 abort, relocated to rayon. Done
    // once here, before any engine `par_iter` touches the pool.
    if rayon_target < raw_cpu {
        cap_rayon_global_pool(rayon_target);
    }

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(blocking)
        .enable_all()
        .build()
        .context("failed to build the install engine's tokio runtime")
}

/// Fill in what a lockfile being converted doesn't record and its `target` needs
/// (a yarn v1 one has no peers or platforms, a yarn 2+ one no integrity, a pnpm
/// one no archive URLs), from the engine's store and registry, and refuse one
/// that lacks an entry it needs. `per_project` is for a lockfile in each project.
fn backfill_imported_graph(
    graph: &mut aube_lockfile::LockfileGraph,
    kind: aube_lockfile::LockfileKind,
    target: aube_lockfile::LockfileKind,
    root: &Path,
    per_project: bool,
) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build the lockfile conversion's tokio runtime")?
        .block_on(aube::commands::install::backfill_imported_graph(
            graph,
            kind,
            target,
            root,
            per_project,
        ))
        .map_err(present::carry)
}

/// Lower the parallel build-script process count (aube's `child_concurrency`,
/// default 5) so the native-postinstall fan-out — each spawning Go/Rust
/// grandchildren — stays under the PID ceiling. nub exports this through the
/// NEUTRAL `npm_config_child_concurrency` setting (which aube honors, same as
/// npm/pnpm), so standalone aube is UNCHANGED and no engine-brand var leaks; only
/// nub, on a detected constraint, asks for fewer parallel builds. A user/CI-set
/// value (any of the recognized keys) is left untouched.
///
/// SAFETY: called from `build_runtime` BEFORE the runtime is built and before any
/// engine work — single-threaded at that point, so the `set_var` doesn't race
/// other threads reading the environment.
fn apply_constrained_child_concurrency(capped: usize) {
    // Respect an explicit user/CI choice — never override a value they set. Only
    // the NEUTRAL keys are honored: nub respects ZERO AUBE_*-branded env vars
    // (AGENTS.md brand boundary), so `AUBE_CHILD_CONCURRENCY` is deliberately NOT
    // read here even to defer to it.
    const KEYS: [&str; 2] = [
        "npm_config_child_concurrency",
        "NPM_CONFIG_CHILD_CONCURRENCY",
    ];
    if KEYS.iter().any(|k| std::env::var_os(k).is_some()) {
        return;
    }
    // SAFETY: see the doc comment — single-threaded at call time.
    unsafe {
        std::env::set_var("npm_config_child_concurrency", capped.to_string());
    }
}

/// Size rayon's IMPLICIT GLOBAL thread pool under a detected PID/thread
/// constraint, so the engine's `par_iter` CAS/delta/fetch fan-out can't lazily
/// spin the pool up to `available_parallelism()` (which honors the cgroup CPU
/// quota, NOT the PID quota) and PANIC on a thread-create EAGAIN — the same
/// exit-101 abort the tokio cap closes, relocated to rayon.
///
/// `build_global` initializes the process-wide pool and ERRORS if it already
/// exists. We tolerate that: a prior install in the same process (or rayon
/// already lazily initialized) means the pool is set, and we can't resize it —
/// the cap is best-effort, applied the first time on a constrained box. Setting
/// `RAYON_NUM_THREADS` is NOT used (it only takes effect before first use and we
/// can't guarantee that across an embedder), so the explicit `build_global` is
/// the reliable lever when we own first-touch (pre-runtime, pre-engine here).
fn cap_rayon_global_pool(threads: usize) {
    // `build_global` errors if the global pool is already initialized — tolerate
    // it (can't resize an existing pool); the cap took effect on first touch.
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build_global();
}

// ───────────────────────── fd capture ──────────────────────────

/// Run `f` with OS-level fd `fd` (1 = stdout, 2 = stderr) redirected into a
/// pipe; returns `f`'s result plus everything written, so the caller can
/// re-emit it through the brand rewrite. Only used for verbs that spawn no
/// children and render no progress UI (the install family captures it for
/// the verbs that print engine branding; the config family borrows it for
/// `config get`'s registry-default substitution). Any setup failure degrades
/// to running `f` unredirected with an empty capture — output then reaches
/// the console directly (un-rewritten), which beats losing it.
///
/// Captures are serialized process-wide: the fd table is process-global, so
/// two concurrent dup2 swaps of the same fd interleave into a torn state
/// (writes landing on a closed pipe). Production runs one capture per
/// command, so the lock is free there; it exists for the unit-test binary,
/// where parallel tests genuinely raced it (flaky
/// `fd_capture_round_trips_raw_prints`).
#[cfg(unix)]
pub(crate) fn with_fd_captured<T>(fd: libc::c_int, f: impl FnOnce() -> T) -> (T, String) {
    use std::io::{Read as _, Write as _};
    use std::os::unix::io::FromRawFd as _;

    static FD_SWAP: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = FD_SWAP.lock().unwrap_or_else(|p| p.into_inner());

    let flush = |fd: libc::c_int| {
        // Rust's stdout is buffered; push pending bytes to whichever target
        // fd 1 currently points at. stderr is unbuffered.
        if fd == 1 {
            let _ = nub_output::stdout().flush();
        }
    };

    // SAFETY: plain POSIX fd plumbing on fds this function owns end-to-end.
    unsafe {
        let mut ends = [0 as libc::c_int; 2];
        if libc::pipe(ends.as_mut_ptr()) != 0 {
            return (f(), String::new());
        }
        let (read_end, write_end) = (ends[0], ends[1]);
        flush(fd); // pre-swap: drain pending bytes to the real target
        let saved = libc::dup(fd);
        if saved < 0 || libc::dup2(write_end, fd) < 0 {
            libc::close(read_end);
            libc::close(write_end);
            if saved >= 0 {
                libc::close(saved);
            }
            return (f(), String::new());
        }
        libc::close(write_end);
        // Drain concurrently so a full pipe buffer can never deadlock `f`.
        // `Builder::spawn` (returns `io::Result`) over `thread::spawn` (which
        // PANICS — and under `panic = "abort"` aborts the process — on
        // thread-create EAGAIN under thread/PID pressure). On spawn failure we
        // fall back to running `f` first and draining inline afterwards: this
        // capture path is `config get registry`, whose output is a few bytes
        // (well under the pipe buffer), so the post-`f` drain cannot deadlock.
        // Probe thread availability with a trivial throwaway thread BEFORE moving
        // the reader into a doomed spawn (`Builder::spawn` consumes its closure
        // even on `Err`, so we can't recover the reader after a failed spawn).
        let can_spawn = std::thread::Builder::new()
            .name("nub-fd-capture-probe".into())
            .spawn(|| {})
            .map(|p| {
                let _ = p.join();
            })
            .is_ok();
        if can_spawn {
            let mut reader = std::fs::File::from_raw_fd(read_end);
            let drain = std::thread::Builder::new()
                .name("nub-fd-capture".into())
                .spawn(move || {
                    let mut buf = Vec::new();
                    let _ = reader.read_to_end(&mut buf);
                    buf
                });
            match drain {
                Ok(drain) => {
                    let result = f();
                    flush(fd); // post-run: push f's buffered tail into the pipe
                    libc::dup2(saved, fd);
                    libc::close(saved);
                    // fd restored + our write end closed ⇒ the drain sees EOF.
                    let bytes = drain.join().unwrap_or_default();
                    (result, String::from_utf8_lossy(&bytes).into_owned())
                }
                Err(_) => {
                    // Probe passed but the real spawn raced to failure. The
                    // failed spawn dropped `reader`, closing the pipe's only
                    // read end, so a write to `fd` would now hit EPIPE: restore
                    // it BEFORE running `f` and skip the capture.
                    libc::dup2(saved, fd);
                    libc::close(saved);
                    (f(), String::new())
                }
            }
        } else {
            // No drain thread available. Run `f`, restore the fd, then drain the
            // (few-byte `config get registry`) capture inline — too small to fill
            // the pipe buffer, so a post-`f` drain cannot deadlock.
            let result = f();
            flush(fd);
            libc::dup2(saved, fd);
            libc::close(saved);
            let mut reader = std::fs::File::from_raw_fd(read_end);
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf);
            (result, String::from_utf8_lossy(&buf).into_owned())
        }
    }
}

/// Windows counterpart of the Unix [`with_fd_captured`]. This is load-bearing
/// for `config get registry`: its default-registry substitution detects the
/// engine's `undefined` print *from the capture*, so an empty capture (the old
/// no-op stub) silently dropped the substitution and surfaced `undefined`.
///
/// Two redirections are needed, because two distinct writer families have to
/// land in the pipe:
///
/// 1. **The Win32 std handle.** Rust's `println!`/`print!` (and so the engine's
///    `println!("undefined")`) do NOT go through CRT fd 1 on Windows — Rust's
///    `std::io::Stdout` writes to `GetStdHandle(STD_OUTPUT_HANDLE)` directly
///    via `WriteFile`/`WriteConsole`, bypassing the CRT fd table entirely. So
///    a CRT `_dup2` of fd 1 alone (the obvious mirror of the Unix path) would
///    capture nothing from `println!`. We must also point the std handle at the
///    pipe with `SetStdHandle`; Rust re-reads the handle on every write (it does
///    not cache it), so the swap takes effect immediately.
/// 2. **CRT fd 1.** Any engine code that writes via raw CRT fds (`libc::write`,
///    C stdio) goes through the fd table, which `SetStdHandle` does NOT affect.
///    The `_dup2` swap covers that family, mirroring the Unix path.
///
/// The captured payloads here are tiny (`undefined\n`, a registry URL, a short
/// hint), so — unlike the Unix path's concurrent drain — the pipe is given a
/// large buffer and read after `f` returns and the redirections are restored;
/// the small fixed payloads can't fill a 1 MiB pipe, so no deadlock. Any setup
/// failure degrades to running `f` unredirected with an empty capture, exactly
/// like the Unix path.
#[cfg(windows)]
pub(crate) fn with_fd_captured<T>(fd: i32, f: impl FnOnce() -> T) -> (T, String) {
    use std::io::Write as _;

    // Minimal kernel32 / msvcrt surface not exposed by the `libc` crate.
    // `_get_osfhandle` (CRT) maps a CRT fd to its underlying OS HANDLE so we
    // can hand the pipe's write end to `SetStdHandle`.
    type Handle = *mut core::ffi::c_void;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // -11
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // -12
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    unsafe extern "system" {
        fn GetStdHandle(nStdHandle: u32) -> Handle;
        fn SetStdHandle(nStdHandle: u32, hHandle: Handle) -> i32;
    }

    static FD_SWAP: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = FD_SWAP.lock().unwrap_or_else(|p| p.into_inner());

    let flush = |fd: libc::c_int| {
        if fd == 1 {
            let _ = nub_output::stdout().flush();
        } else if fd == 2 {
            let _ = nub_output::stderr().flush();
        }
    };
    let std_handle_id = match fd {
        1 => Some(STD_OUTPUT_HANDLE),
        2 => Some(STD_ERROR_HANDLE),
        _ => None,
    };

    // Generous pipe buffer: the payloads captured here are a few bytes, so a
    // 1 MiB buffer makes the read-after-restore approach deadlock-free.
    const PIPE_BUF: libc::c_uint = 1 << 20;
    // _O_BINARY (0x8000): no CRLF translation, so the capture is byte-exact.
    const O_BINARY: libc::c_int = 0x8000;

    // SAFETY: plain CRT/Win32 fd-and-handle plumbing on objects this function
    // owns end-to-end; the swaps are serialized by FD_SWAP and fully restored.
    unsafe {
        let mut ends = [0 as libc::c_int; 2];
        if libc::pipe(ends.as_mut_ptr(), PIPE_BUF, O_BINARY) != 0 {
            return (f(), String::new());
        }
        let (read_end, write_end) = (ends[0], ends[1]);

        // The pipe's write end as an OS HANDLE, for the std-handle swap.
        // `_get_osfhandle` returns -1 or -2 on a bad fd; `write_end` is a fresh
        // valid pipe fd, so this is real, but guard the sentinels regardless.
        let osf = libc::get_osfhandle(write_end);
        let write_handle = if osf == -1 || osf == -2 {
            INVALID_HANDLE_VALUE
        } else {
            osf as Handle
        };

        flush(fd); // pre-swap: drain pending bytes to the real target
        let saved = libc::dup(fd);
        if saved < 0 || libc::dup2(write_end, fd) < 0 {
            libc::close(read_end);
            libc::close(write_end);
            if saved >= 0 {
                libc::close(saved);
            }
            return (f(), String::new());
        }

        // Redirect the Win32 std handle too (this is what Rust's `println!`
        // actually targets). Save the prior handle so we can restore it.
        let saved_std = std_handle_id.map(|id| GetStdHandle(id));
        if let (Some(id), Some(h)) = (std_handle_id, saved_std) {
            // Only swap when we hold a usable handle and the pipe handle is
            // valid; on failure we still have the CRT fd swap (best effort).
            if h != INVALID_HANDLE_VALUE && write_handle != INVALID_HANDLE_VALUE {
                let _ = SetStdHandle(id, write_handle);
            }
        }

        let result = f();
        flush(fd); // push f's buffered tail into the pipe

        // Restore the std handle first (so subsequent prints during teardown go
        // to the real target), then the CRT fd, then close our write end so the
        // read sees EOF.
        if let (Some(id), Some(h)) = (std_handle_id, saved_std) {
            if h != INVALID_HANDLE_VALUE {
                let _ = SetStdHandle(id, h);
            }
        }
        libc::dup2(saved, fd);
        libc::close(saved);
        libc::close(write_end);

        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = libc::read(
                read_end,
                chunk.as_mut_ptr() as *mut libc::c_void,
                chunk.len() as libc::c_uint,
            );
            if n <= 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n as usize]);
        }
        libc::close(read_end);
        (result, String::from_utf8_lossy(&buf).into_owned())
    }
}

/// KNOWN GAP (neither unix nor windows): no fd capture — the engine's raw
/// prints reach the console un-rewritten. No such target exists in nub's
/// support matrix today; the stub keeps the build total.
#[cfg(not(any(unix, windows)))]
pub(crate) fn with_fd_captured<T>(_fd: i32, f: impl FnOnce() -> T) -> (T, String) {
    (f(), String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_config::{Hoist, InstallConfig, LinkerConfig};

    #[test]
    fn only_an_exact_pnpm_pin_names_an_override_selection() {
        assert_eq!(
            override_selections_of("11.28.12"),
            Some(OverrideSelection::of_pnpm((11, 28, 12)))
        );
        for range in ["11.28.10 || 11.29.1", "^11.28.0", "11.28", "11"] {
            assert_eq!(override_selections_of(range), None, "{range}");
        }
    }

    #[test]
    fn bun_scopes_overrides_unless_an_exact_pin_and_the_lockfile_are_older() {
        let flat = r#"{"lockfileVersion": 1, "overrides": {"a": "1", "b@^1": "2"},}"#;
        let grouped = r#"{"lockfileVersion": 1, "overrides": {"a": {"b": "1"}}}"#;
        let version_2 = r#"{"lockfileVersion": 2}"#;
        for (pin, lockfile, scoped) in [
            ("bun@1.3.14", None, false),
            ("bun@1.3.14", Some(flat), false),
            ("bun@1.3.14", Some(grouped), true),
            ("bun@1.3.14", Some(version_2), true),
            ("bun@1.4.0", Some(flat), true),
            ("bun@1.3", None, true),
            ("bun", None, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let manifest = format!(r#"{{"packageManager": "{pin}"}}"#);
            std::fs::write(dir.path().join("package.json"), manifest).unwrap();
            if let Some(lockfile) = lockfile {
                std::fs::write(dir.path().join("bun.lock"), lockfile).unwrap();
            }
            let read = bun_scopes_overrides(dir.path());
            assert_eq!(read, scoped, "{pin} with {lockfile:?}");
        }
    }

    #[test]
    fn npm_12_and_bun_1_4_4_have_package_extensions_of_their_own() {
        use config_scope::Role;
        let npm = |root: &str| {
            let content = format!(r#"{{"lockfileVersion": 4, "packages": {{"": {root}}}}}"#);
            Some(("package-lock.json", content))
        };
        let npm_11 = npm(r#"{"name": "app"}"#);
        let npm_12 = npm(r#"{"name": "app", "packageExtensionsHash": "sha512-"}"#);
        let recorded = r#"{"lockfileVersion": 2, "packageExtensions": {"a@1.0.0": {}},}"#;
        // Whether they apply, and whether the version is known to have them.
        for (role, pin, lockfile, expected) in [
            (Role::Npm, "npm@12.0.0", None, Some(true)),
            (Role::Npm, "npm@^12.1.0", None, Some(true)),
            (Role::Npm, "npm@>=11", npm_11.clone(), Some(false)),
            (Role::Npm, "npm", None, Some(false)),
            (Role::Npm, "npm@11.21.3", npm_11, None),
            (Role::Npm, "npm@11.21.3", npm_12, Some(false)),
            (Role::Bun, "bun@1.4.4", None, Some(true)),
            (Role::Bun, "bun@^1.4.0", None, Some(false)),
            (Role::Bun, "bun@1.4.3", None, None),
            (
                Role::Bun,
                "bun@1.4.3",
                Some(("bun.lock", recorded.to_string())),
                Some(false),
            ),
            (Role::Pnpm, "pnpm@12.30.1", None, None),
            (Role::Yarn, "yarn@4.19.0", None, None),
            (Role::Nub, "nub", None, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let manifest = format!(r#"{{"packageManager": "{pin}", "packageExtensions": {{}}}}"#);
            std::fs::write(dir.path().join("package.json"), &manifest).unwrap();
            if let Some((name, content)) = &lockfile {
                std::fs::write(dir.path().join(name), content).unwrap();
            }
            let manifest = serde_json::from_str(&manifest).unwrap();
            let read = manifest_extensions(role, dir.path(), &manifest);
            let is_pinned = read.map(|extensions| extensions.is_pinned);
            assert_eq!(is_pinned, expected, "{pin} with {lockfile:?}");
        }
    }

    fn get<'a>(defaults: &'a [(String, String)], key: &str) -> Option<&'a str> {
        defaults
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    // #451: the Windows data root must be %LOCALAPPDATA%\nub, never the Unix
    // `.local/share` leaf — otherwise the CAS store splits from the cache tier.
    #[test]
    fn nub_data_dir_precedence() {
        let xdg = PathBuf::from("/xdg-data");
        let lad = PathBuf::from(r"C:\Users\u\AppData\Local");
        let home = PathBuf::from("/home/u");
        let call = |x, l, windows| nub_data_dir_from(x, l, Some(home.clone()), windows);

        // XDG_DATA_HOME wins on every platform.
        assert_eq!(
            call(Some(xdg.clone()), Some(lad.clone()), true),
            Some(xdg.join("nub"))
        );
        assert_eq!(call(Some(xdg.clone()), None, false), Some(xdg.join("nub")));

        // Windows, no XDG → %LOCALAPPDATA%\nub, never `.local/share`.
        assert_eq!(call(None, Some(lad.clone()), true), Some(lad.join("nub")));

        // Unix, no XDG → <home>/.local/share/nub; LOCALAPPDATA ignored.
        assert_eq!(
            call(None, Some(lad.clone()), false),
            Some(home.join(".local/share").join("nub"))
        );

        // Windows with neither XDG nor LOCALAPPDATA → the home fallback.
        assert_eq!(
            call(None, None, true),
            Some(home.join(".local/share").join("nub"))
        );
    }

    fn lower(install: InstallConfig, defaults: &[(String, String)]) -> NativeInstallSettings {
        lower_native_install_settings(&install, defaults).unwrap()
    }

    fn with_linker(linker: LinkerConfig) -> InstallConfig {
        InstallConfig {
            linker: Some(linker),
            ..InstallConfig::default()
        }
    }

    #[test]
    fn global_linker_yields_to_injected_deps_hidden_tree() {
        let injected = [("hoist".to_string(), "true".to_string())];
        let injected = lower_native_install_settings(
            &with_linker(LinkerConfig::Global { eject: None }),
            &injected,
        )
        .expect("injected deps must not make the documented global linker fail");
        assert_eq!(get(&injected.layout, "nodeLinker"), Some("isolated"));
        assert_eq!(
            get(&injected.layout, "enableGlobalVirtualStore"),
            None,
            "the injected-deps hidden tree must keep the store project-local"
        );

        let clean = lower(with_linker(LinkerConfig::Global { eject: None }), &[]);
        assert_eq!(
            get(&clean.layout, "enableGlobalVirtualStore"),
            Some("true"),
            "without injected deps the same layout pins the shared store"
        );
    }

    #[test]
    fn linker_strategy_lowers_to_a_layout_plus_a_store_location() {
        // Both symlink strategies are aube's `isolated` layout — they differ
        // only in WHERE the store lives, so each must PIN that half rather than
        // inherit it. Leaving the `Global` arm silent would let a lower-tier
        // `enableGlobalVirtualStore=false` win over an explicit request.
        for (linker, node_linker, gvs) in [
            (
                LinkerConfig::Global { eject: None },
                "isolated",
                Some("true"),
            ),
            (
                LinkerConfig::Isolated { hoist: None },
                "isolated",
                Some("false"),
            ),
            (LinkerConfig::Hoisted, "hoisted", None),
        ] {
            let lowered = lower(with_linker(linker.clone()), &[]);
            assert_eq!(
                get(&lowered.layout, "nodeLinker"),
                Some(node_linker),
                "{linker:?}"
            );
            assert_eq!(
                get(&lowered.layout, "enableGlobalVirtualStore"),
                gvs,
                "{linker:?}"
            );
        }
    }

    #[test]
    fn isolated_hoist_lowers_to_the_pnpm_hoist_pattern_pair() {
        for (hoist, enabled, pattern) in [
            (Hoist::Bool(true), "true", Some("*")),
            (Hoist::Bool(false), "false", None),
            (
                Hoist::Patterns(vec!["@types/*".into(), "!@types/node".into()]),
                "true",
                Some("@types/*,!@types/node"),
            ),
        ] {
            let lowered = lower(
                with_linker(LinkerConfig::Isolated {
                    hoist: Some(hoist.clone()),
                }),
                &[],
            );
            assert_eq!(get(&lowered.layout, "hoist"), Some(enabled), "{hoist:?}");
            assert_eq!(get(&lowered.layout, "hoistPattern"), pattern, "{hoist:?}");
        }
    }

    #[test]
    fn global_eject_extends_both_embedder_default_lists() {
        let defaults = vec![
            (
                "disableGlobalVirtualStoreForPackages".into(),
                "next,react-native".into(),
            ),
            ("diskMaterializePackages".into(), "vite".into()),
        ];
        let lowered = lower(
            with_linker(LinkerConfig::Global {
                eject: Some(vec!["@corp/tool-*".into(), "next".into()]),
            }),
            &defaults,
        );

        // Additive and deduped on top of the compat-required embedder ejects —
        // a project can add to them but cannot un-eject one.
        assert_eq!(
            get(&lowered.layout, "disableGlobalVirtualStoreForPackages"),
            Some("next,react-native,@corp/tool-*")
        );
        assert_eq!(
            get(&lowered.layout, "diskMaterializePackages"),
            Some("vite,@corp/tool-*,next")
        );
        // Also carried out of band: the phantom closure is seeded from it.
        assert_eq!(
            lowered.eject,
            vec!["@corp/tool-*".to_string(), "next".to_string()]
        );
    }

    #[test]
    fn public_hoist_lowers_independently_of_the_linker_strategy() {
        // Writes BOTH aube keys. Writing only `publicHoistPattern` would leave
        // `shamefullyHoist` at a lower tier's value, which inverts the request.
        // `["*"]` is the everything-spelling — pnpm's own representation of
        // `shamefully-hoist` — so it still travels as a pattern, not the flag.
        for (public_hoist, shamefully, patterns) in [
            (vec!["*".to_string()], "false", "*"),
            (Vec::new(), "false", ""),
            (
                vec!["@types/*".to_string(), "eslint-*".to_string()],
                "false",
                "@types/*,eslint-*",
            ),
        ] {
            let lowered = lower(
                InstallConfig {
                    public_hoist: Some(public_hoist.clone()),
                    ..InstallConfig::default()
                },
                &[],
            );
            assert_eq!(
                get(&lowered.layout, "shamefullyHoist"),
                Some(shamefully),
                "{public_hoist:?}"
            );
            assert_eq!(
                get(&lowered.layout, "publicHoistPattern"),
                Some(patterns),
                "{public_hoist:?}"
            );
            // It sits outside `linker` because it means the same thing under
            // every strategy — including none written at all.
            assert_eq!(get(&lowered.layout, "nodeLinker"), None, "{public_hoist:?}");
        }
    }

    #[test]
    fn minimum_release_age_rounds_up_to_whole_minutes() {
        // Positive sub-minute durations must remain a full minute: rounding down
        // would silently weaken the configured release-age gate.
        for seconds in [1, 30, 59, 60] {
            let lowered = lower(
                InstallConfig {
                    minimum_release_age: Some(std::time::Duration::from_secs(seconds)),
                    ..InstallConfig::default()
                },
                &[],
            );
            assert_eq!(
                get(&lowered.resolution, "minimumReleaseAge"),
                Some("1"),
                "{seconds}s must conservatively round up to one minute"
            );
        }

        let lowered = lower(
            InstallConfig {
                minimum_release_age: Some(std::time::Duration::from_secs(61)),
                minimum_release_age_exclude: Some(vec!["@internal/*".into(), "left-pad".into()]),
                ..InstallConfig::default()
            },
            &[],
        );
        assert_eq!(get(&lowered.resolution, "minimumReleaseAge"), Some("2"));
        assert_eq!(
            get(&lowered.resolution, "minimumReleaseAgeStrict"),
            Some("true")
        );
        assert_eq!(
            get(&lowered.resolution, "minimumReleaseAgeExclude"),
            Some("@internal/*,left-pad")
        );
    }

    #[test]
    fn explicit_false_and_empty_install_values_survive_lowering() {
        // An explicitly-written `false` / `[]` is a VALUE, not an absence: it
        // must reach the engine so it overrides what the default would be.
        let lowered = lower(
            InstallConfig {
                linker: Some(LinkerConfig::Isolated {
                    hoist: Some(Hoist::Bool(false)),
                }),
                minimum_release_age_exclude: Some(Vec::new()),
                ..InstallConfig::default()
            },
            &[],
        );
        assert_eq!(get(&lowered.layout, "hoist"), Some("false"));
        assert_eq!(
            get(&lowered.resolution, "minimumReleaseAgeExclude"),
            Some("")
        );

        // `eject: []` still WRITES both list keys — at the embedder's own value,
        // since the merge is additive — where no `eject` key writes neither.
        let defaults = vec![("diskMaterializePackages".to_string(), "vite".to_string())];
        let empty = lower(
            with_linker(LinkerConfig::Global {
                eject: Some(Vec::new()),
            }),
            &defaults,
        );
        let absent = lower(with_linker(LinkerConfig::Global { eject: None }), &defaults);
        assert_eq!(get(&empty.layout, "diskMaterializePackages"), Some("vite"));
        assert_eq!(get(&absent.layout, "diskMaterializePackages"), None);
    }

    #[test]
    fn pnp_linker_is_reserved_and_aborts_the_install() {
        // `pnp` parses but has no write path, so the reservation is enforced
        // here, at lowering. The CODE is asserted, not just the failure: it is
        // what tells an author their `linker` was understood and refused rather
        // than mis-parsed into something else.
        let err = lower_native_install_settings(&with_linker(LinkerConfig::Pnp), &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("ERR_NUB_CONFIG_UNSUPPORTED"), "{err}");
    }

    /// Layout applies under every identity, so `nub.jsonc` is the canonical
    /// place to configure it regardless of incumbent — which means a reserved
    /// layout value is refused under an incumbent too. A field Nub honors is a
    /// field Nub validates; the old behavior lowered nothing in
    /// compat mode and so accepted `pnp` there in silence.
    #[test]
    fn a_reserved_linker_value_is_refused_under_an_incumbent_too() {
        let install = with_linker(LinkerConfig::Pnp);
        let err = lower_native_install_settings_for_mode(Some(&install), &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("ERR_NUB_CONFIG_UNSUPPORTED"), "{err}");
    }

    /// Layout survives under any identity, while release-age settings apply
    /// only under Nub's own. Both groups are asserted so a regression that
    /// drops either or stops distinguishing them fails here.
    #[test]
    fn scoping_keeps_layout_everywhere_and_resolution_only_under_nub() {
        let lowered = NativeInstallSettings {
            layout: vec![("nodeLinker".into(), "hoisted".into())],
            resolution: vec![("minimumReleaseAge".into(), "4320".into())],
            eject: Vec::new(),
        };
        let keys = |native| -> Vec<String> {
            scoped_install_settings(&lowered, native, VirtualStoreLocality::Default)
                .into_iter()
                .map(|(k, _)| k)
                .collect()
        };
        assert_eq!(
            keys(false),
            vec!["nodeLinker"],
            "an incumbent project still gets its nub.jsonc layout, and no resolution"
        );
        assert_eq!(
            keys(true),
            vec!["nodeLinker", "minimumReleaseAge"],
            "Nub identity gets both groups"
        );
    }

    #[test]
    fn install_config_mode_gate_accepts_only_nub_identity_or_truly_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let detected = |kind| DetectedLockfile {
            kind,
            dir: dir.path().to_path_buf(),
            fresh: false,
        };
        assert!(native_pm_mode(None, true, dir.path()));
        assert!(native_pm_mode(
            Some(&detected(LockfileKind::Aube)),
            false,
            dir.path()
        ));
        for kind in [
            LockfileKind::Npm,
            LockfileKind::Pnpm,
            LockfileKind::Yarn,
            LockfileKind::YarnBerry,
            LockfileKind::Bun,
        ] {
            assert!(!native_pm_mode(Some(&detected(kind)), false, dir.path()));
        }
    }

    /// The `install` block used by the scope test: layout and release-age
    /// settings lowered once and scoped two ways.
    fn both_axes() -> InstallConfig {
        InstallConfig {
            linker: Some(LinkerConfig::Hoisted),
            public_hoist: Some(vec!["@types/*".to_string()]),
            minimum_release_age: Some(std::time::Duration::from_secs(3600)),
            minimum_release_age_exclude: Some(vec!["@internal/*".to_string()]),
        }
    }

    fn mode_for(kind: LockfileKind, dir: &Path) -> bool {
        native_pm_mode(
            Some(&DetectedLockfile {
                kind,
                dir: dir.to_path_buf(),
                fresh: false,
            }),
            false,
            dir,
        )
    }

    // `nub.jsonc` is the canonical layout surface regardless of incumbent.
    // Release-age resolution still follows the incumbent, so an incumbent
    // project takes layout from `nub.jsonc` and no release-age setting.
    #[test]
    fn an_incumbent_takes_layout_from_nub_jsonc_but_never_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let lowered = lower(both_axes(), &[]);

        for kind in [LockfileKind::Npm, LockfileKind::Pnpm] {
            let mode = mode_for(kind, dir.path());
            assert!(!mode, "{kind:?} must not resolve as nub identity");
            let scoped = scoped_install_settings(&lowered, mode, VirtualStoreLocality::Default);
            assert_eq!(
                get(&scoped, "nodeLinker"),
                Some("hoisted"),
                "{kind:?} must still take its layout from nub.jsonc"
            );
            assert_eq!(get(&scoped, "publicHoistPattern"), Some("@types/*"));
            assert_eq!(
                get(&scoped, "minimumReleaseAge"),
                None,
                "{kind:?} resolves as its incumbent, so nub-native resolution config stays out"
            );
        }

        let native = scoped_install_settings(&lowered, true, VirtualStoreLocality::Default);
        assert_eq!(get(&native, "nodeLinker"), Some("hoisted"));
        assert_eq!(get(&native, "publicHoistPattern"), Some("@types/*"));
    }

    // RESOLUTION is the compatibility guarantee: which version a range selects
    // must mirror the incumbent, so `minimumReleaseAge` reaches the engine only
    // under nub identity.
    #[test]
    fn release_age_settings_stay_scoped_to_nub_identity() {
        let dir = tempfile::tempdir().unwrap();
        let lowered = lower(both_axes(), &[]);

        for kind in [LockfileKind::Npm, LockfileKind::Pnpm] {
            let scoped = scoped_install_settings(
                &lowered,
                mode_for(kind, dir.path()),
                VirtualStoreLocality::Default,
            );
            assert_eq!(get(&scoped, "minimumReleaseAge"), None, "{kind:?}");
            assert_eq!(get(&scoped, "minimumReleaseAgeStrict"), None, "{kind:?}");
            assert_eq!(get(&scoped, "minimumReleaseAgeExclude"), None, "{kind:?}");
        }

        // Same lowering, nub identity: the fields do apply, so the absence above
        // is the scoping and not a lowering that never produced them.
        let native_mode = mode_for(LockfileKind::Aube, dir.path());
        assert!(native_mode, "nub.lock must resolve as nub identity");
        let native = scoped_install_settings(&lowered, native_mode, VirtualStoreLocality::Default);
        assert_eq!(get(&native, "minimumReleaseAge"), Some("60"));
        assert_eq!(get(&native, "minimumReleaseAgeStrict"), Some("true"));
        assert_eq!(
            get(&native, "minimumReleaseAgeExclude"),
            Some("@internal/*")
        );
    }

    #[test]
    fn project_snapshot_reaches_install_lowering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("nub.jsonc"),
            r#"{
              "install": {
                "linker": { "strategy": "isolated", "hoist": false },
                "publicHoist": ["@types/*"],
                "minimumReleaseAge": "3d",
                "minimumReleaseAgeExclude": ["@internal/*"]
              }
            }"#,
        )
        .unwrap();
        // `load_effective_config` also reads the GLOBAL layer, which resolves
        // through `XDG_CONFIG_HOME` — a process-global. `with_config_home` points
        // it at an empty dir, so the developer's real `~/.config/nub/nub.jsonc`
        // cannot merge into the snapshot asserted below, and holds the
        // process-wide env lock every `unsafe set_var` in the suite serializes on
        // (an unsynchronized `getenv` against one is a data race under 2024).
        let snapshot = crate::config::with_config_home(|_| {
            crate::project_config::load_effective_config(
                dir.path(),
                crate::project_config::ConfigOverlays::default(),
            )
        })
        .unwrap();
        assert_eq!(
            snapshot
                .project
                .as_ref()
                .map(|project| project.source.root.as_path()),
            Some(dir.path())
        );

        let lowered = lower_native_install_settings(&snapshot.values.install, &[]).unwrap();
        assert_eq!(get(&lowered.layout, "nodeLinker"), Some("isolated"));
        assert_eq!(
            get(&lowered.layout, "enableGlobalVirtualStore"),
            Some("false")
        );
        assert_eq!(get(&lowered.layout, "hoist"), Some("false"));
        assert_eq!(get(&lowered.layout, "publicHoistPattern"), Some("@types/*"));
        assert_eq!(get(&lowered.resolution, "minimumReleaseAge"), Some("4320"));
        assert_eq!(
            get(&lowered.resolution, "minimumReleaseAgeExclude"),
            Some("@internal/*")
        );
    }

    #[test]
    fn pnpm_npmrc_key_policy_narrows_only_at_v11() {
        // pnpm reversed its `.npmrc` settings-reading at v11: ≤10 reads the
        // open key space, 11+ restricts to the auth/registry allowlist. An
        // unknown major defaults to Open (the dominant/most-compatible model).
        assert!(matches!(
            pnpm_npmrc_key_policy(Some(9)),
            NpmrcKeyPolicy::Open
        ));
        assert!(matches!(
            pnpm_npmrc_key_policy(Some(10)),
            NpmrcKeyPolicy::Open
        ));
        assert!(matches!(
            pnpm_npmrc_key_policy(Some(11)),
            NpmrcKeyPolicy::Pnpm11Allowlist
        ));
        assert!(matches!(
            pnpm_npmrc_key_policy(Some(12)),
            NpmrcKeyPolicy::Pnpm11Allowlist
        ));
        assert!(matches!(pnpm_npmrc_key_policy(None), NpmrcKeyPolicy::Open));
    }

    /// A one-member workspace whose root manifest carries `root_fields`, with
    /// `lockfile` (if any) beside it; returns the tempdir and the member dir.
    fn npmrc_model_workspace(
        root_fields: &str,
        lockfile: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            format!(r#"{{"name":"root","workspaces":["packages/*"],{root_fields}}}"#),
        )
        .unwrap();
        if let Some(lockfile) = lockfile {
            std::fs::write(root.path().join(lockfile), "").unwrap();
        }
        let member = root.path().join("packages").join("a");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("package.json"), r#"{"name":"a"}"#).unwrap();
        (root, member)
    }

    #[test]
    fn member_npmrc_model_mirrors_each_incumbent() {
        use nub_core::workspace::npmrc::MemberNpmrc::{Ignored, Layered};
        let cases = [
            (r#""packageManager":"pnpm@10.34.9""#, None, Layered),
            (r#""packageManager":"pnpm@11.28.10""#, None, Ignored),
            // A range in `devEngines` still names pnpm 11.
            (
                r#""devEngines":{"packageManager":{"name":"pnpm","version":"^11.0.0"}}"#,
                None,
                Ignored,
            ),
            (
                r#""devEngines":{"packageManager":{"name":"pnpm","version":"~11.28.0"}}"#,
                None,
                Ignored,
            ),
            // Several tools in a `devEngines` array are no single pin, in either
            // order: the lockfile decides, as it does for the engine.
            (
                r#""devEngines":{"packageManager":[{"name":"pnpm"},{"name":"npm"}]}"#,
                Some("pnpm-lock.yaml"),
                Layered,
            ),
            (
                r#""devEngines":{"packageManager":[{"name":"npm"},{"name":"pnpm"}]}"#,
                Some("pnpm-lock.yaml"),
                Layered,
            ),
            // Versioned entries: the lockfile picks the tool, and that tool's
            // entry gives its major, in either order.
            (
                r#""devEngines":{"packageManager":[{"name":"pnpm","version":"^11.0.0"},{"name":"npm","version":"^11.0.0"}]}"#,
                Some("pnpm-lock.yaml"),
                Ignored,
            ),
            (
                r#""devEngines":{"packageManager":[{"name":"npm","version":"^11.0.0"},{"name":"pnpm","version":"^11.0.0"}]}"#,
                Some("pnpm-lock.yaml"),
                Ignored,
            ),
            (
                r#""devEngines":{"packageManager":[{"name":"npm","version":"^11.0.0"},{"name":"pnpm","version":"^10.0.0"}]}"#,
                Some("pnpm-lock.yaml"),
                Layered,
            ),
            (
                r#""devEngines":{"packageManager":[{"name":"npm","version":"^11.0.0"},{"name":"pnpm","version":"^11.0.0"}]}"#,
                Some("package-lock.json"),
                Ignored,
            ),
            (r#""packageManager":"npm@11.20.0""#, None, Ignored),
            (r#""packageManager":"bun@1.4.3""#, None, Ignored),
            (r#""packageManager":"yarn@1.22.22""#, None, Layered),
            (r#""private":true"#, Some("package-lock.json"), Ignored),
            (r#""private":true"#, Some("bun.lock"), Ignored),
            (r#""private":true"#, Some("yarn.lock"), Layered),
            (r#""private":true"#, None, Layered),
        ];
        // Asked the way nub-core's own `.npmrc` readers ask, through the probe
        // `main` registers, so they and the engine posture cannot disagree.
        register_incumbent_probe();
        for (fields, lockfile, expected) in cases {
            let (root, member) = npmrc_model_workspace(fields, lockfile);
            let model = nub_core::workspace::npmrc::member_npmrc(&member);
            assert_eq!(model, expected, "{fields} + {lockfile:?}");
            // nub-core's readers and the engine's agree on the declared tool
            // (role vs config surface) and on each tool's declared version.
            assert_eq!(
                nub_core::pm::resolve::declared_pm_raw(root.path()).map(|(name, _)| name),
                aube_lockfile::declared_package_manager(root.path()).map(|d| d.name),
                "{fields}: declared tool"
            );
            for tool in ["pnpm", "npm", "yarn", "bun"] {
                assert_eq!(
                    nub_core::pm::resolve::declared_pm_version(root.path(), tool),
                    aube_lockfile::declared_version_for(root.path(), tool),
                    "{fields}: declared {tool} version"
                );
            }
        }
    }

    #[test]
    fn a_declared_pnpm_pin_marks_the_workspace_root_before_its_lockfile() {
        // nub-core's pnpm-named-file gate reads the declaration through the probe
        // `main` registers; registering here is that production configuration.
        register_incumbent_probe();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{"name":"root","packageManager":"pnpm@11.28.10"}"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        )
        .unwrap();
        let member = root.path().join("packages").join("a");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("package.json"), r#"{"name":"a"}"#).unwrap();

        let found =
            nub_core::workspace::detect::detect_project(&member).and_then(|p| p.workspace_root);
        assert_eq!(
            found.map(|p| p.canonicalize().unwrap()),
            Some(root.path().canonicalize().unwrap()),
            "workspace root seen from the member"
        );
        assert_eq!(declared_pnpm_major_in(&member), Some(11));
    }

    /// pnpm 11 and later save build approvals in a `pnpm-workspace.yaml`, which a project
    /// that its workspace doesn't list then has beside its lockfile.
    #[test]
    fn a_yaml_for_approvals_leaves_a_project_its_workspaces_pnpm() {
        register_incumbent_probe();
        let approvals = "allowBuilds: { leaf: true }\n";
        for (manifest, yaml, major) in [
            ("{}", approvals, Some(12)),
            ("{}", "packages: [sub]\n", None),
            (r#"{"packageManager":"pnpm@11.29.1"}"#, approvals, Some(11)),
        ] {
            let root = tempfile::tempdir().unwrap();
            let x = root.path().join("x");
            std::fs::create_dir(&x).unwrap();
            for (file, text) in [
                ("package.json", r#"{"packageManager":"pnpm@12.30.1"}"#),
                ("pnpm-workspace.yaml", "packages: [packages/*]\n"),
                ("x/package.json", manifest),
                ("x/pnpm-workspace.yaml", yaml),
                ("x/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
            ] {
                std::fs::write(root.path().join(file), text).unwrap();
            }
            assert_eq!(declared_pnpm_major_in(&x), major, "{manifest} {yaml}");
        }
    }

    #[test]
    fn setting_defaults_pick_the_layout_from_the_lockfile_kind() {
        let dir = tempfile::tempdir().unwrap();
        let detected = |kind| DetectedLockfile {
            kind,
            dir: dir.path().to_path_buf(),
            fresh: false,
        };

        // Every non-injected incumbent kind AND a fresh project default to
        // isolated with NO `hoist` push: hoist resolves to the built-in default
        // (true), which under nub's `gvs_over_default_hoist` profile lets GVS
        // engage while the linker builds the hidden tree only where GVS is off.
        // The tempdir has no injected manifest.
        for kind in [
            LockfileKind::Npm,
            LockfileKind::NpmShrinkwrap,
            LockfileKind::Yarn,
            LockfileKind::YarnBerry,
            LockfileKind::Bun,
            LockfileKind::Pnpm,
            LockfileKind::Aube,
        ] {
            let defaults = nub_setting_defaults(
                Some(&detected(kind)),
                false,
                dir.path(),
                VirtualStoreLocality::Default,
            );
            assert_eq!(
                get(&defaults, "nodeLinker"),
                Some("isolated"),
                "{kind:?} must default to the isolated layout"
            );
            assert_eq!(
                get(&defaults, "hoist"),
                None,
                "{kind:?} must NOT push hoist — a default hoist keeps GVS engaged"
            );
        }

        // A fresh project (no lockfile) gets the same GVS default.
        let fresh = nub_setting_defaults(None, true, dir.path(), VirtualStoreLocality::Default);
        assert_eq!(
            get(&fresh, "nodeLinker"),
            Some("isolated"),
            "fresh ⇒ isolated"
        );
        assert_eq!(
            get(&fresh, "hoist"),
            None,
            "fresh ⇒ no hoist push (GVS engages by default)"
        );
    }

    #[test]
    fn phantom_disk_materialize_list_is_retired_in_favor_of_the_detector() {
        // The 14-entry hand-curated adapter list is gone: the dynamic per-version
        // scanner + #319 ancestor-closure (on by default) detect and eject those
        // phantoms, so nub no longer seeds them as an embedder default. A fresh,
        // non-vite project's `diskMaterializePackages` default is therefore
        // empty (the vite #315 seed is the only remaining embedder-default entry,
        // and this fixture declares no vite).
        let dir = tempfile::tempdir().unwrap();
        let fresh = nub_setting_defaults(None, true, dir.path(), VirtualStoreLocality::Default);
        let list = get(&fresh, "diskMaterializePackages").unwrap_or_default();
        let names: Vec<&str> = list.split(',').filter(|s| !s.is_empty()).collect();
        for retired in [
            "@hookform/resolvers",
            "@prisma/client",
            "next-themes",
            "@react-pdf/renderer",
            "preact",
            "drizzle-orm",
        ] {
            assert!(
                !names.contains(&retired),
                "{retired} must no longer be a hardcoded default (detector subsumes it): {list:?}"
            );
        }
    }

    #[test]
    fn disable_gvs_default_drops_nuxt_and_parcel_and_keeps_the_store_locality_breakers() {
        // The whole-install GVS-off list is now reserved for store-LOCALITY
        // breaks. `nuxt` is closure-ejectable at rung 1 ([[nuxt-gvs-unlock]]) so
        // it was dropped; `parcel` was dropped once its real break — a GVS
        // store-dir over-split from the prewarm/link graph mismatch — was fixed at
        // the source (see `filter_graph_for_install`). `next` (Turbopack
        // chroot) and `react-native` (bare-RN Metro realpath crawl) remain
        // irreducible store-locality breaks.
        let dir = tempfile::tempdir().unwrap();
        let fresh = nub_setting_defaults(None, true, dir.path(), VirtualStoreLocality::Default);
        assert_eq!(
            get(&fresh, "disableGlobalVirtualStoreForPackages"),
            Some("next,react-native"),
        );
    }

    #[test]
    fn expo_below_sdk_56_is_gvs_ejected_but_56_plus_keeps_gvs() {
        // Expo's Metro fork became store-aware in SDK 56 (On-demand Filesystem),
        // so `expo` ejects version-conditionally: below the floor joins the
        // store-locality breakers, at/above it keeps GVS. A range whose major
        // can't be floored pre-resolution ejects (safe direction).
        let disable_list = |manifest: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package.json"), manifest).unwrap();
            let defaults =
                nub_setting_defaults(None, false, dir.path(), VirtualStoreLocality::Default);
            get(&defaults, "disableGlobalVirtualStoreForPackages")
                .unwrap()
                .to_string()
        };

        // Below the floor → ejected (dependencies and devDependencies both count).
        assert_eq!(
            disable_list(r#"{"name":"x","dependencies":{"expo":"~52.0.0"}}"#),
            "next,react-native,expo",
        );
        assert_eq!(
            disable_list(r#"{"name":"x","devDependencies":{"expo":"^51.0.0"}}"#),
            "next,react-native,expo",
        );
        assert_eq!(
            disable_list(r#"{"name":"x","optionalDependencies":{"expo":"50.0.0"}}"#),
            "next,react-native,expo",
        );
        // Unfloorable range → eject-on-ambiguity.
        assert_eq!(
            disable_list(r#"{"name":"x","dependencies":{"expo":"*"}}"#),
            "next,react-native,expo",
        );
        // At/above the floor → GVS stays on (expo absent from the list).
        assert_eq!(
            disable_list(r#"{"name":"x","dependencies":{"expo":"~56.0.0"}}"#),
            "next,react-native",
        );
        assert_eq!(
            disable_list(r#"{"name":"x","dependencies":{"expo":"^57.0.4"}}"#),
            "next,react-native",
        );
        // Not an Expo project → unchanged.
        assert_eq!(
            disable_list(r#"{"name":"x","dependencies":{"react":"19.2.0"}}"#),
            "next,react-native",
        );
    }

    #[test]
    fn injected_deps_keep_the_hidden_hoist_tree_and_opt_out_of_gvs() {
        // The ONE carve-out: a project declaring `dependenciesMeta.*.injected`
        // needs the hidden hoist tree unconditionally, so nub pushes an EXPLICIT
        // `hoist=true` — which vetoes GVS under the `gvs_over_default_hoist`
        // profile (per-project + hidden tree, always). Covered for both a
        // detected incumbent and a fresh project rooted at cwd.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"x","dependenciesMeta":{"foo":{"injected":true}}}"#,
        )
        .unwrap();
        let detected = DetectedLockfile {
            kind: LockfileKind::Npm,
            dir: dir.path().to_path_buf(),
            fresh: false,
        };
        for defaults in [
            nub_setting_defaults(
                Some(&detected),
                false,
                dir.path(),
                VirtualStoreLocality::Default,
            ),
            nub_setting_defaults(None, true, dir.path(), VirtualStoreLocality::Default), // fresh, injected at cwd
        ] {
            assert_eq!(
                get(&defaults, "nodeLinker"),
                Some("isolated"),
                "injected ⇒ isolated (like every project)"
            );
            assert_eq!(
                get(&defaults, "hoist"),
                Some("true"),
                "injected ⇒ explicit hoist=true (vetoes GVS, forces the hidden tree)"
            );
        }
    }

    #[test]
    fn ci_forces_project_local_store_but_keeps_isolation() {
        // `nub ci` (VirtualStoreLocality::ProjectLocal) pushes
        // `enableGlobalVirtualStore=false` so the frozen node_modules is
        // COPY-relocatable (#241), while keeping the isolated layout (phantom-dep
        // protection). It pushes NO `hoist`: with GVS off the default hoist=true
        // makes the linker build the pnpm-parity hidden tree. A plain install
        // (Default) leaves GVS on.
        let dir = tempfile::tempdir().unwrap();
        let detected = DetectedLockfile {
            kind: LockfileKind::Npm,
            dir: dir.path().to_path_buf(),
            fresh: false,
        };

        let ci = nub_setting_defaults(
            Some(&detected),
            false,
            dir.path(),
            VirtualStoreLocality::ProjectLocal,
        );
        assert_eq!(
            get(&ci, "enableGlobalVirtualStore"),
            Some("false"),
            "ci must force the store project-local (GVS off)"
        );
        assert_eq!(
            get(&ci, "nodeLinker"),
            Some("isolated"),
            "ci keeps the isolated layout"
        );
        assert_eq!(
            get(&ci, "hoist"),
            None,
            "ci pushes no hoist — the default builds the hidden tree with GVS off"
        );

        let plain = nub_setting_defaults(
            Some(&detected),
            false,
            dir.path(),
            VirtualStoreLocality::Default,
        );
        assert_eq!(
            get(&plain, "enableGlobalVirtualStore"),
            None,
            "a plain install never forces GVS off (stays on outside CI)"
        );
    }

    #[test]
    fn ci_keeps_global_linker_project_local() {
        let lowered = lower(with_linker(LinkerConfig::Global { eject: None }), &[]);
        let ci = scoped_install_settings(&lowered, true, VirtualStoreLocality::ProjectLocal);
        assert_eq!(get(&ci, "nodeLinker"), Some("isolated"));
        assert_eq!(
            get(&ci, "enableGlobalVirtualStore"),
            None,
            "nub ci's embedder default must keep the tree COPY-relocatable"
        );
    }

    #[test]
    fn a_first_lockfile_is_the_projects_package_managers_own() {
        // Spelled `nub`, not the engine's `aube`, because `nub config` lists it.
        for (detected, truly_fresh, expected) in [
            (None, true, "nub"),
            (None, false, "pnpm"),
            (Some(LockfileKind::Pnpm), false, "pnpm"),
            (Some(LockfileKind::Aube), false, "nub"),
            (Some(LockfileKind::Npm), false, "npm"),
            (Some(LockfileKind::Bun), false, "bun"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let project = detected.map(|kind| DetectedLockfile {
                kind,
                dir: dir.path().to_path_buf(),
                fresh: true,
            });
            let defaults = nub_setting_defaults(
                project.as_ref(),
                truly_fresh,
                dir.path(),
                VirtualStoreLocality::Default,
            );
            assert_eq!(
                get(&defaults, "defaultLockfileFormat"),
                Some(expected),
                "{detected:?}"
            );
        }
    }

    #[test]
    fn setting_defaults_always_carry_the_nub_identity_settings() {
        // Every engine command gets the `.store` store/state location and the
        // nub-namespaced global dirs regardless of detection. (These ride the
        // engine's embedder-defaults tier, so any user source overrides them —
        // precedence is covered by the engine's own tests and the
        // install_engine integration tests.)
        for detected in [None, Some(LockfileKind::Npm), Some(LockfileKind::Pnpm)] {
            let dir = tempfile::tempdir().unwrap();
            let detected = detected.map(|kind| DetectedLockfile {
                kind,
                dir: dir.path().to_path_buf(),
                fresh: false,
            });
            let defaults = nub_setting_defaults(
                detected.as_ref(),
                false,
                dir.path(),
                VirtualStoreLocality::Default,
            );
            assert_eq!(
                get(&defaults, "minimumReleaseAge"),
                Some("1440"),
                "Nub's release-age floor must default to 24 hours"
            );
            assert_eq!(
                get(&defaults, "minimumReleaseAgeStrict"),
                Some("true"),
                "Nub's 24-hour release-age floor must fail closed by default"
            );
            assert_eq!(
                get(&defaults, "virtualStoreDir"),
                Some("node_modules/.store")
            );
            assert_eq!(get(&defaults, "stateDir"), Some("node_modules/.store"));
            // The global store lands in nub's XDG data namespace (dev boxes
            // always resolve a home dir, so the entry is present here).
            let store = get(&defaults, "storeDir").expect("storeDir default");
            // Normalize separators: on Windows the default resolves with
            // `\` components (and a mixed `/` from the XDG-style fallback).
            let store = store.replace('\\', "/");
            assert!(
                store.ends_with("nub/store") && !store.contains("aube"),
                "storeDir must live under nub's data namespace: {store}"
            );
            // `cacheDir` must NOT be pushed: the engine's cache paths bypass
            // the settings tier at the pinned API, so the entry would be a
            // silent no-op — see the KNOWN GAP note on nub_setting_defaults.
            assert_eq!(get(&defaults, "cacheDir"), None);
        }
    }

    #[test]
    fn setting_defaults_never_inherit_incumbent_allow_all_build_policy() {
        // Security invariant: nub must NEVER inherit an allow-all build-script
        // default from any incumbent.  Every incumbent — npm, pnpm, yarn,
        // yarn-berry, bun, aube, npm-shrinkwrap, and fresh/no-lockfile — must
        // produce `defaultTrust = "true"` (the safe explicit allowlist posture)
        // and must NOT carry `dangerouslyAllowAllBuilds` in the defaults map.
        // This test guards against a future incumbent-specialisation refactor
        // silently leaking an unsafe default.
        let dir = tempfile::tempdir().unwrap();
        let detected = |kind| DetectedLockfile {
            kind,
            dir: dir.path().to_path_buf(),
            fresh: false,
        };

        let all_kinds = [
            Some(LockfileKind::Npm),
            Some(LockfileKind::NpmShrinkwrap),
            Some(LockfileKind::Pnpm),
            Some(LockfileKind::Yarn),
            Some(LockfileKind::YarnBerry),
            Some(LockfileKind::Bun),
            Some(LockfileKind::Aube),
            None, // fresh / nub-identity project
        ];

        for kind in all_kinds {
            let d = kind.map(detected);
            let defaults =
                nub_setting_defaults(d.as_ref(), false, dir.path(), VirtualStoreLocality::Default);
            let label = format!("{kind:?}");

            // Must always carry the safe explicit-allowlist posture.
            assert_eq!(
                get(&defaults, "defaultTrust"),
                Some("true"),
                "{label}: defaultTrust must be \"true\""
            );
            // Must never inject an allow-all build-script key.
            assert_eq!(
                get(&defaults, "dangerouslyAllowAllBuilds"),
                None,
                "{label}: dangerouslyAllowAllBuilds must not appear in defaults"
            );
        }
    }

    #[test]
    fn yarnrc_node_linker_reads_unquoted_and_quoted_and_ignores_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".yarnrc.yml");

        // Unquoted value.
        std::fs::write(&path, "nodeLinker: pnp\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()).as_deref(), Some("pnp"));

        // Single-quoted value.
        std::fs::write(&path, "nodeLinker: 'pnp'\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()).as_deref(), Some("pnp"));

        // Double-quoted value.
        std::fs::write(&path, "nodeLinker: \"pnp\"\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()).as_deref(), Some("pnp"));

        // Hoisted — must read the value but it won't trigger the warning.
        std::fs::write(&path, "nodeLinker: hoisted\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()).as_deref(), Some("hoisted"));

        // Inline comment stripped on unquoted values.
        std::fs::write(&path, "nodeLinker: pnp # managed by yarn\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()).as_deref(), Some("pnp"));

        // A tab separates a comment as a space does.
        std::fs::write(&path, "nodeLinker: pnp\t# managed by yarn\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()).as_deref(), Some("pnp"));

        // Indented (nested) — must not match.
        std::fs::write(&path, "  nodeLinker: pnp\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()), None);

        // Absent file.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()), None);

        // Case-normalised to lowercase.
        std::fs::write(&path, "nodeLinker: PnP\n").unwrap();
        assert_eq!(yarnrc_node_linker(dir.path()).as_deref(), Some("pnp"));
    }

    #[test]
    fn pnp_fatal_fires_only_for_yarn_with_pnp_linker() {
        let dir = tempfile::tempdir().unwrap();
        let yarnrc = dir.path().join(".yarnrc.yml");

        // We check when the fatal fires, not its rendering.
        let would_abort = |kind: Option<LockfileKind>, content: Option<&str>| {
            let _ = std::fs::remove_file(&yarnrc);
            if let Some(c) = content {
                std::fs::write(&yarnrc, c).unwrap();
            }
            let detected = kind.map(|k| DetectedLockfile {
                kind: k,
                dir: dir.path().to_path_buf(),
                fresh: false,
            });
            pnp_fatal_if_requested(detected.as_ref(), dir.path()).is_err()
        };

        // Yarn + pnp → abort.
        assert!(would_abort(
            Some(LockfileKind::Yarn),
            Some("nodeLinker: pnp\n")
        ));
        assert!(would_abort(
            Some(LockfileKind::YarnBerry),
            Some("nodeLinker: pnp\n")
        ));

        // Yarn + hoisted → no abort.
        assert!(!would_abort(
            Some(LockfileKind::Yarn),
            Some("nodeLinker: hoisted\n")
        ));

        // Yarn Classic + no .yarnrc.yml → no abort; Yarn Berry defaults to PnP.
        assert!(!would_abort(Some(LockfileKind::Yarn), None));
        assert!(would_abort(Some(LockfileKind::YarnBerry), None));

        // A nearer rc file overrides an ancestor rc file.
        std::fs::write(&yarnrc, "nodeLinker: pnp\n").unwrap();
        let child = dir.path().join("packages/app");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(child.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        assert_ne!(
            effective_yarn_node_linker(dir.path(), &child, true).as_deref(),
            Some("pnp")
        );

        // A parent rc above the detected project root is still visible to the
        // Yarn translator, so the warning scan must not stop at the root.
        let outside = tempfile::tempdir().unwrap();
        let repo = outside.path().join("repo");
        let workspace = repo.join("packages/app");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(outside.path().join(".yarnrc.yml"), "nodeLinker: pnp\n").unwrap();
        assert_eq!(
            effective_yarn_node_linker(&repo, &workspace, false).as_deref(),
            Some("pnp")
        );

        // Yarn env config outranks the Berry default and rc files.
        let _env = crate::config::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("YARN_NODE_LINKER", "node-modules") };
        assert_ne!(
            effective_yarn_node_linker(dir.path(), dir.path(), true).as_deref(),
            Some("pnp")
        );
        unsafe { std::env::remove_var("YARN_NODE_LINKER") };

        // Non-yarn kinds + pnp → no warn (npm/bun projects can't have .yarnrc.yml pnp).
        assert!(!would_abort(
            Some(LockfileKind::Npm),
            Some("nodeLinker: pnp\n")
        ));
        assert!(!would_abort(
            Some(LockfileKind::Bun),
            Some("nodeLinker: pnp\n")
        ));
        assert!(!would_abort(
            Some(LockfileKind::Pnpm),
            Some("nodeLinker: pnp\n")
        ));

        // No lockfile → no warn.
        assert!(!would_abort(None, Some("nodeLinker: pnp\n")));
    }

    // The brand-surface toggles (workspace-yaml list, manifest config
    // namespace, engines.aube check, packageManager acceptance set) are
    // process-global OnceLocks that freeze on first read, so in-process
    // assertions here would race other tests in this binary. They are
    // covered behaviorally through the spawned binary instead:
    // `tests/info_engine.rs::aube_workspace_yaml_is_not_consulted` and the
    // engines.aube case in `tests/install_engine.rs`.

    #[test]
    fn config_surface_resolves_identity_then_compat_role_in_one_walk() {
        let root = |files: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            for (name, body) in files {
                std::fs::write(dir.path().join(name), body).unwrap();
            }
            dir
        };
        let is_nub = |s: ConfigSurface| matches!(s, ConfigSurface::NubIdentity(_));

        // ── declaration decides by name ──────────────────────────────────
        let d = root(&[("package.json", r#"{"packageManager":"nub@0.1.0"}"#)]);
        assert!(is_nub(resolve_config_surface(d.path())));
        // A pnpm declaration beats a lock.yaml for the config surface.
        let d = root(&[
            ("package.json", r#"{"packageManager":"pnpm@10.0.0"}"#),
            ("lock.yaml", "lockfileVersion: '9.0'\n"),
        ]);
        assert_eq!(resolve_config_surface(d.path()), ConfigSurface::PnpmOrFresh);
        // npm/yarn/bun declarations → non-pnpm compat, named after the tool.
        for (pm, name) in [
            ("npm@10.0.0", "npm"),
            ("yarn@4.0.0", "yarn"),
            ("bun@1.1.0", "bun"),
        ] {
            let d = root(&[("package.json", &format!(r#"{{"packageManager":"{pm}"}}"#))]);
            assert_eq!(
                resolve_config_surface(d.path()),
                ConfigSurface::NonPnpmCompat {
                    role: name,
                    dir: d.path().to_path_buf()
                },
                "{pm} is a non-pnpm compat role"
            );
        }
        // pnpm keeps the full surface; an unknown tool stays conservative
        // (full pnpm-shaped surface), never gated off by mistake.
        for pm in ["pnpm@9.0.0", "vlt@1.0.0"] {
            let d = root(&[("package.json", &format!(r#"{{"packageManager":"{pm}"}}"#))]);
            assert_eq!(
                resolve_config_surface(d.path()),
                ConfigSurface::PnpmOrFresh,
                "{pm} keeps the pnpm surface"
            );
        }

        // ── undeclared: lockfile presence decides ────────────────────────
        // A lone nub.lock (nub's canonical name) → nub identity.
        let d = root(&[
            ("package.json", "{}"),
            ("nub.lock", "lockfileVersion: '9.0'\n"),
        ]);
        assert_eq!(
            resolve_config_surface(d.path()),
            ConfigSurface::NubIdentity(d.path().to_path_buf())
        );
        // A lone legacy lock.yaml (read-both through the transition) → nub
        // identity too, carrying the deciding dir.
        let d = root(&[
            ("package.json", "{}"),
            ("lock.yaml", "lockfileVersion: '9.0'\n"),
        ]);
        assert_eq!(
            resolve_config_surface(d.path()),
            ConfigSurface::NubIdentity(d.path().to_path_buf())
        );
        // lock.yaml beside a pnpm-lock.yaml is the ambiguity state → pnpm
        // surface (resolution errors loudly right after).
        let d = root(&[
            ("package.json", "{}"),
            ("lock.yaml", "lockfileVersion: '9.0'\n"),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ]);
        assert_eq!(resolve_config_surface(d.path()), ConfigSurface::PnpmOrFresh);
        // lock.yaml beside a FOREIGN npm/yarn/bun lockfile (also ambiguity) →
        // non-pnpm compat, named after the foreign lockfile. This pins the
        // merged-walk contract: the old `nub_identity_dir` returned None here
        // and `non_pnpm_role` returned true → the surface is NonPnpmCompat.
        let d = root(&[
            ("package.json", "{}"),
            ("lock.yaml", "lockfileVersion: '9.0'\n"),
            ("yarn.lock", "# yarn\n"),
        ]);
        assert_eq!(
            resolve_config_surface(d.path()),
            ConfigSurface::NonPnpmCompat {
                role: "yarn",
                dir: d.path().to_path_buf()
            }
        );
        // A lone foreign lockfile → non-pnpm compat.
        let d = root(&[("package.json", "{}"), ("yarn.lock", "# yarn\n")]);
        assert_eq!(
            resolve_config_surface(d.path()),
            ConfigSurface::NonPnpmCompat {
                role: "yarn",
                dir: d.path().to_path_buf()
            }
        );
        // A pnpm-lock.yaml beside a foreign one → pnpm surface (pnpm-lock
        // outranks the foreign lockfile in the merged walk).
        let d = root(&[
            ("package.json", "{}"),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
            ("yarn.lock", "# yarn\n"),
        ]);
        assert_eq!(resolve_config_surface(d.path()), ConfigSurface::PnpmOrFresh);
        // bun.lockb (binary) is a foreign bun lockfile for surface purposes.
        let d = root(&[("package.json", "{}"), ("bun.lockb", "\0")]);
        assert_eq!(
            resolve_config_surface(d.path()),
            ConfigSurface::NonPnpmCompat {
                role: "bun",
                dir: d.path().to_path_buf()
            }
        );

        // ── fresh + walk-up ──────────────────────────────────────────────
        // Truly fresh (no PM signal of any kind) → nub claims identity.
        let d = root(&[("package.json", "{}")]);
        assert_eq!(
            resolve_config_surface(d.path()),
            ConfigSurface::NubIdentity(d.path().to_path_buf())
        );
        // A pnpm-workspace.yaml with no lockfile is a genuine pnpm signal →
        // stays pnpm-shaped (not nub's to claim).
        let d = root(&[
            ("package.json", "{}"),
            ("pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n"),
        ]);
        assert_eq!(resolve_config_surface(d.path()), ConfigSurface::PnpmOrFresh);
        // Other pnpm-NAMED files (no lockfile) are pnpm signals too.
        for named in [".pnpmfile.cjs", ".pnpmfile.mjs", ".pnpmrc"] {
            let d = root(&[("package.json", "{}"), (named, "\n")]);
            assert_eq!(
                resolve_config_surface(d.path()),
                ConfigSurface::PnpmOrFresh,
                "{named} keeps the pnpm-shaped surface"
            );
        }
        // Walks up from a member dir to the deciding root (nub identity).
        let d = root(&[
            ("package.json", r#"{"packageManager":"nub@0.1.0"}"#),
            ("lock.yaml", "lockfileVersion: '9.0'\n"),
        ]);
        let member = d.path().join("packages/a");
        std::fs::create_dir_all(&member).unwrap();
        assert_eq!(
            resolve_config_surface(&member),
            ConfigSurface::NubIdentity(d.path().to_path_buf())
        );
        // Walks up to a non-pnpm compat root too.
        let d = root(&[
            ("package.json", r#"{"packageManager":"yarn@4.0.0"}"#),
            ("yarn.lock", "# yarn\n"),
        ]);
        let member = d.path().join("packages/a");
        std::fs::create_dir_all(&member).unwrap();
        assert_eq!(
            resolve_config_surface(&member),
            ConfigSurface::NonPnpmCompat {
                role: "yarn",
                dir: d.path().to_path_buf()
            }
        );
    }

    /// Only the command's own directory or a project directory (a
    /// `package.json` or `pnpm-workspace.yaml`) speaks for the package manager,
    /// and every identity walk agrees on it. A
    /// `.yarnrc.yml` beside a manifest makes a Yarn project before its first
    /// `yarn install`; the same file, or a lockfile, in a bare ancestor (Yarn's
    /// user-global `~/.yarnrc.yml`, a stray `~/nub.lock`) leaves the project
    /// below it Nub's to claim.
    #[test]
    fn identity_signals_count_only_in_project_directories() {
        let tree = |files: &[&str]| {
            let dir = tempfile::tempdir().unwrap();
            for rel in files {
                let path = dir.path().join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let body = if rel.ends_with("package.json") {
                    "{}"
                } else {
                    "\n"
                };
                std::fs::write(path, body).unwrap();
            }
            dir
        };
        let identity = |cwd: &Path| {
            resolve_identity_walk_up(cwd, IdentityStrictness::Strict)
                .unwrap()
                .map(|d| (d.kind, d.dir, d.fresh))
        };
        let truly_fresh = |cwd: &Path| {
            let detected = resolve_identity_walk_up(cwd, IdentityStrictness::Strict).unwrap();
            is_truly_fresh_project(cwd, detected.as_ref())
        };

        // `.yarnrc.yml` beside the manifest: a fresh Yarn Berry project, from
        // the root and from a member alike, and its config surface is Yarn's.
        let d = tree(&["package.json", ".yarnrc.yml", "packages/a/package.json"]);
        let root = d.path().to_path_buf();
        for cwd in [root.clone(), root.join("packages/a")] {
            assert_eq!(
                identity(&cwd),
                Some((LockfileKind::YarnBerry, root.clone(), true)),
                "a .yarnrc.yml project root decides for {}",
                cwd.display()
            );
            assert!(!truly_fresh(&cwd));
            assert_eq!(
                resolve_config_surface(&cwd),
                ConfigSurface::NonPnpmCompat {
                    role: "yarn",
                    dir: root.clone()
                }
            );
        }

        // A lockfile anywhere above still outranks a member's `.yarnrc.yml`.
        let d = tree(&[
            "package.json",
            "package-lock.json",
            "packages/a/package.json",
            "packages/a/.yarnrc.yml",
        ]);
        assert_eq!(
            identity(&d.path().join("packages/a")),
            Some((LockfileKind::Npm, d.path().to_path_buf(), false))
        );

        // The command's own directory counts with no manifest: `nub fetch` in a
        // Docker layer holding only the lockfile and its Yarn config.
        let d = tree(&["yarn.lock", ".yarnrc.yml"]);
        assert_eq!(
            identity(d.path()).map(|(_, dir, fresh)| (dir, fresh)),
            Some((d.path().to_path_buf(), false))
        );
        assert_eq!(
            resolve_config_surface(d.path()),
            ConfigSurface::NonPnpmCompat {
                role: "yarn",
                dir: d.path().to_path_buf()
            }
        );

        // A pnpm workspace root needs no `package.json` to keep its lockfile.
        let d = tree(&[
            "pnpm-workspace.yaml",
            "pnpm-lock.yaml",
            "packages/a/package.json",
        ]);
        assert_eq!(
            identity(&d.path().join("packages/a")),
            Some((LockfileKind::Pnpm, d.path().to_path_buf(), false))
        );

        // The same files in an ancestor with no manifest speak for nothing.
        for stray in [".yarnrc.yml", "package-lock.json", "bun.lockb", ".pnpmrc"] {
            let d = tree(&[stray, "app/package.json"]);
            let app = d.path().join("app");
            assert_eq!(
                identity(&app),
                None,
                "a bare-ancestor {stray} decides nothing"
            );
            assert!(
                truly_fresh(&app),
                "a bare-ancestor {stray} leaves the project fresh"
            );
            assert_eq!(
                resolve_config_surface(&app),
                ConfigSurface::NubIdentity(app)
            );
        }

        // `bun.lockb` is not an engine lockfile candidate, but beside the
        // manifest it is still bun's project.
        let d = tree(&["package.json", "bun.lockb"]);
        assert_eq!(identity(d.path()), None);
        assert!(!truly_fresh(d.path()));
    }

    /// The gate on pnpm-11-only branded config: the global
    /// `config.yaml`/`auth.ini` pair and the `pnpm_config_*` env vars. Living in
    /// the user config home does not make the
    /// global files PM-agnostic or version-agnostic, and only a declared major
    /// proves v11.
    #[test]
    fn pnpm_v11_surfaces_need_a_declared_v11_incumbent() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let manifest = |json: &str| std::fs::write(root.path().join("package.json"), json).unwrap();

        manifest(r#"{"packageManager":"pnpm@10.0.0"}"#);
        assert!(!pnpm_v11_surface(&ConfigSurface::PnpmOrFresh, root.path()));

        // Same length as the v10 manifest and, on Windows, often inside the same
        // mtime tick, so only the manifest caches' racy-mtime guard
        // (`config_cache`) makes this rewrite visible. The equal length is
        // deliberate: it is the case that guard exists for.
        manifest(r#"{"packageManager":"pnpm@11.0.0"}"#);
        assert!(pnpm_v11_surface(&ConfigSurface::PnpmOrFresh, root.path()));
        assert!(
            !pnpm_v11_surface(&ConfigSurface::NubIdentity(dir.clone()), root.path()),
            "Nub identity must not read pnpm's global files or workspace settings"
        );
        for role in ["npm", "yarn", "bun"] {
            assert!(
                !pnpm_v11_surface(
                    &ConfigSurface::NonPnpmCompat {
                        role,
                        dir: dir.clone(),
                    },
                    root.path(),
                ),
                "{role} identity must not read pnpm's global files or workspace settings"
            );
        }

        manifest(r#"{"packageManager":"vlt@1.0.0"}"#);
        assert!(
            !pnpm_v11_surface(&ConfigSurface::PnpmOrFresh, root.path()),
            "the conservative CLI surface for an unknown tool is not pnpm incumbency"
        );

        manifest("{}");
        std::fs::write(
            root.path().join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();
        assert!(
            !pnpm_v11_surface(&ConfigSurface::PnpmOrFresh, root.path()),
            "a pnpm lockfile proves the incumbent name, not the major; unknown defaults to v10"
        );
    }

    #[test]
    fn yarn_config_read_gate_is_yarn_incumbent_only() {
        let root = tempfile::tempdir().unwrap();
        assert!(read_yarn_config_for_surface(
            &ConfigSurface::NonPnpmCompat {
                role: "yarn",
                dir: root.path().to_path_buf(),
            }
        ));
        assert!(!read_yarn_config_for_surface(&ConfigSurface::NubIdentity(
            root.path().to_path_buf()
        )));
        assert!(!read_yarn_config_for_surface(
            &ConfigSurface::NonPnpmCompat {
                role: "npm",
                dir: root.path().to_path_buf(),
            }
        ));
        assert!(!read_yarn_config_for_surface(
            &ConfigSurface::NonPnpmCompat {
                role: "bun",
                dir: root.path().to_path_buf(),
            }
        ));
        assert!(!read_yarn_config_for_surface(&ConfigSurface::PnpmOrFresh));
    }

    #[test]
    fn bun_config_read_gate_is_bun_incumbent_only() {
        // The gate controlling `EngineContext::read_bun_config`: Bun's
        // `BUN_CONFIG_REGISTRY`/`BUN_CONFIG_TOKEN` env vars are honored only when
        // Bun is the incumbent, and ignored under nub identity or any other
        // (non-bun) compat role, where they are another tool's state.
        let root = tempfile::tempdir().unwrap();
        assert!(read_bun_config_for_surface(&ConfigSurface::NonPnpmCompat {
            role: "bun",
            dir: root.path().to_path_buf(),
        }));
        assert!(!read_bun_config_for_surface(&ConfigSurface::NubIdentity(
            root.path().to_path_buf()
        )));
        assert!(!read_bun_config_for_surface(
            &ConfigSurface::NonPnpmCompat {
                role: "npm",
                dir: root.path().to_path_buf(),
            }
        ));
        assert!(!read_bun_config_for_surface(
            &ConfigSurface::NonPnpmCompat {
                role: "yarn",
                dir: root.path().to_path_buf(),
            }
        ));
        assert!(!read_bun_config_for_surface(&ConfigSurface::PnpmOrFresh));
    }

    #[test]
    fn lifecycle_ua_is_role_first_in_compat_and_nub_first_otherwise() {
        let nub = env!("CARGO_PKG_VERSION");
        let pin = |name: &str, v: Option<&str>| Some((name.to_string(), v.map(str::to_string)));
        let ua = |declared: Option<(String, Option<String>)>, kind| {
            let name = declared.as_ref().map(|(name, _)| name.as_str());
            let role = config_scope::role_of(name, kind).unwrap_or(config_scope::Role::Nub);
            compose_lifecycle_ua(declared, role, "22.15.0")
        };

        // Compat, pinned: the incumbent's token first with the PINNED version,
        // nub always second, runner dialect (node/v token present).
        assert_eq!(
            ua(pin("pnpm", Some("9.1.0")), Some(LockfileKind::Pnpm)),
            format!("pnpm/9.1.0 nub/{nub} node/v22.15.0")
        );
        // Compat, unpinned pnpm (lockfile-inferred): the engine's parity version.
        assert_eq!(
            ua(None, Some(LockfileKind::Pnpm)),
            format!("pnpm/{PNPM_PARITY_VERSION} nub/{nub} node/v22.15.0")
        );
        // npm/bun roles: pnpm's own `?` convention when no version is declared.
        assert_eq!(
            ua(None, Some(LockfileKind::Npm)),
            format!("npm/? nub/{nub} node/v22.15.0")
        );
        assert_eq!(
            ua(pin("bun", Some("1.2.0")), Some(LockfileKind::Bun)),
            format!("bun/1.2.0 nub/{nub} node/v22.15.0")
        );
        // Declaration outranks a stray foreign lockfile for the role, exactly
        // like identity resolution.
        assert_eq!(
            ua(pin("npm", Some("11.0.0")), Some(LockfileKind::Npm)),
            format!("npm/11.0.0 nub/{nub} node/v22.15.0")
        );
        // Unknown declared tool falls through to the lockfile kind.
        assert_eq!(
            ua(pin("vlt", None), Some(LockfileKind::Yarn)),
            format!("yarn/? nub/{nub} node/v22.15.0")
        );

        // Nub identity (declared, or the lock.yaml kind) and fresh projects:
        // nub first, byte-identical to the runner's dialect.
        let nub_first = format!("nub/{nub} npm/? node/v22.15.0");
        assert_eq!(
            ua(pin("nub", Some("0.1.0")), Some(LockfileKind::Aube)),
            nub_first
        );
        assert_eq!(ua(None, Some(LockfileKind::Aube)), nub_first);
        assert_eq!(ua(None, None), nub_first);
    }

    #[test]
    fn lifecycle_overlay_carries_full_augmentation() {
        use nub_core::node::spawn::AugmentationEnv;
        use std::ffi::OsString;

        // A populated augmentation (what `nub run`/`exec` compute) must convert
        // into the generic overlay aube applies to every lifecycle spawn:
        // NODE → the node shim (so a build script's `$NODE child.js` re-enters
        // nub augmented), NODE_OPTIONS (preload + source maps; feature flags ride argv), NODE_PATH
        // (vendored helper resolution), npm_node_execpath PINNED to the
        // provisioned Node (the ABI fix — node-gyp must compile against the
        // project's Node, not ambient), and the shim dir leading PATH.
        let aug = AugmentationEnv {
            node_options: Some("--require=/rt/preload.cjs".to_string()),
            shim_dir: Some("/shim".to_string()),
            node_path: Some(OsString::from("/rt/node_path")),
            neutralize_localstorage: true,
            threadpool_size: Some("8".to_string()),
        };
        let runtime_json = r#"{"nodeCompat":false}"#;
        let (overlay, prepends) =
            augmentation_to_lifecycle_overlay(&aug, "/pinned/bin/node", Some(runtime_json));

        let find = |k: &str| {
            overlay
                .iter()
                .find(|(key, _)| key == OsString::from(k).as_os_str())
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        let expected_shim_node = std::path::Path::new("/shim")
            .join(if cfg!(windows) { "node.exe" } else { "node" })
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            find("NODE").as_deref(),
            Some(expected_shim_node.as_str()),
            "NODE must point at the shim, not the raw binary"
        );
        assert_eq!(
            find("NODE_OPTIONS").as_deref(),
            Some("--require=/rt/preload.cjs")
        );
        assert_eq!(find("NODE_PATH").as_deref(), Some("/rt/node_path"));
        assert_eq!(
            find(crate::project_config::RUNTIME_CONFIG_ENV).as_deref(),
            Some(runtime_json),
            "the Node-shim continuation must inherit the source-anchored runtime snapshot"
        );
        assert_eq!(
            find("__NUB_AUGMENTED_NODE").as_deref(),
            Some(expected_shim_node.as_str()),
            "a fresh boundary may restore NODE only while it still holds the lifecycle shim"
        );
        assert_eq!(
            find("npm_node_execpath").as_deref(),
            Some("/pinned/bin/node"),
            "npm_node_execpath must pin the provisioned Node (ABI fix)"
        );
        assert_eq!(
            prepends,
            vec![std::path::PathBuf::from("/shim")],
            "shim dir leads PATH so a bare `node` in a build script is augmented"
        );
        assert_eq!(
            find("__NUB_NEUTRALIZE_LOCALSTORAGE").as_deref(),
            Some("1"),
            "neutralize signal must flow to build-script node children when set"
        );
        assert_eq!(
            find("UV_THREADPOOL_SIZE").as_deref(),
            Some("8"),
            "the threadpool size must reach lifecycle node children"
        );
        assert_eq!(
            find("__NUB_AUGMENTED_UV_THREADPOOL_SIZE").as_deref(),
            Some("8"),
            "a compat boundary may remove the pool size only while it still holds nub's value"
        );
    }

    /// No shim set up (re-entrant / broken install) → no NODE override and no
    /// PATH prepend, but the pinned npm_node_execpath still flows so the ABI
    /// pin survives even when augmentation can't fully engage.
    #[test]
    fn lifecycle_overlay_without_shim_still_pins_execpath() {
        use nub_core::node::spawn::AugmentationEnv;
        use std::ffi::OsString;
        let aug = AugmentationEnv {
            node_options: None,
            shim_dir: None,
            node_path: None,
            neutralize_localstorage: false,
            threadpool_size: None,
        };
        let (overlay, prepends) = augmentation_to_lifecycle_overlay(&aug, "/pinned/bin/node", None);
        assert!(prepends.is_empty());
        assert!(
            !overlay
                .iter()
                .any(|(k, _)| k == OsString::from("NODE").as_os_str()),
            "no shim ⇒ no NODE override (the inherited NODE_OPTIONS preload still augments)"
        );
        assert_eq!(
            overlay
                .iter()
                .find(|(k, _)| k == OsString::from("npm_node_execpath").as_os_str())
                .map(|(_, v)| v.to_string_lossy().into_owned())
                .as_deref(),
            Some("/pinned/bin/node")
        );
    }

    #[test]
    fn verb_registry_spellings_are_unique_and_resolvable() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for spec in ENGINE_VERBS {
            for spelling in std::iter::once(&spec.canonical).chain(spec.aliases) {
                assert!(
                    seen.insert(*spelling),
                    "duplicate engine verb spelling: {spelling}"
                );
                assert_eq!(
                    lookup_verb(spelling).map(|s| s.canonical),
                    Some(spec.canonical),
                    "{spelling} must resolve to {}",
                    spec.canonical
                );
            }
        }
        assert!(lookup_verb("definitely-not-a-verb").is_none());
    }

    #[test]
    fn x_is_an_alias_of_dlx() {
        // `nub x <tool>` is the short fetch-and-run spelling — it resolves to the
        // same `dlx` engine verb as `nub dlx`, so both share one dispatch path
        // (`run_dlx` → `aube::commands::dlx`). It is NOT exec: `x` fetches a
        // missing tool, exec does not.
        let spec = lookup_verb("x").expect("x must be a registered verb");
        assert_eq!(spec.canonical, "dlx");
        assert_eq!(lookup_verb("dlx").map(|s| s.canonical), Some("dlx"));
    }

    #[test]
    fn verb_registry_excludes_reserved_and_tool_identity_verbs() {
        // nub-reserved spellings (collision policy) and aube tool-identity
        // verbs must never enter the registry — `upgrade` in particular is
        // nub's self-update, not aube's update alias. (`x` is deliberately
        // ABSENT: it is a registered alias of `dlx` — asserted by
        // `x_is_an_alias_of_dlx` — not a reserved exclusion.)
        for verb in [
            "run",
            "run-script",
            "exec",
            "test",
            "t",
            "start",
            "stop",
            "restart",
            "install-test",
            "it",
            "node",
            "pm",
            "watch",
            "upgrade",
            "install",
            "i",
            "ci",
            "init", // reserved for nub's own project init (cli.rs answers it)
            "sponsors",
            "diag",
            "doctor",
            "completion",
            "usage",
            "__node-gyp-bootstrap",
        ] {
            assert!(
                lookup_verb(verb).is_none(),
                "{verb} must not be a registered engine verb"
            );
        }
    }

    #[test]
    fn stub_error_names_the_verb_and_the_pm_fallback() {
        let err = stub_error("rm", &["lodash".to_string()], "pnpm");
        let msg = err.to_string();
        assert!(msg.contains("nub rm"), "{msg}");
        assert!(
            msg.contains("not wired to the embedded engine yet"),
            "{msg}"
        );
        assert!(msg.contains("pnpm rm lodash"), "{msg}");
    }

    /// Build a workspace fixture on disk and return its root tempdir. Each
    /// `(relpath, body)` writes a file (creating parent dirs), so members live
    /// at e.g. `("pkgs/a/package.json", …)`.
    fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, body) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        dir
    }

    /// What the preflight finds in `root` for npm, which reads `overrides`.
    fn catalog_specifier_in(root: &Path) -> Option<String> {
        let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
        let tagged = config_scope::gather_tagged_overrides(&manifest);
        let (overrides, _) =
            config_scope::scope_overrides(config_scope::Role::Npm, Some(11), None, &tagged);
        first_catalog_specifier(&manifest, &overrides, root)
    }

    #[test]
    fn catalog_preflight_covers_root_member_and_override_but_not_peers() {
        // (1) Root dep map — the original, already-covered path: a `catalog:`
        // in the root's dependencies is found.
        let d = workspace(&[("package.json", r#"{"dependencies":{"debug":"catalog:"}}"#)]);
        assert_eq!(
            catalog_specifier_in(d.path()),
            Some("debug: catalog:".to_string())
        );

        // (2) Workspace-MEMBER dep map — the bug: a `catalog:` only in a member
        // manifest used to bypass the preflight and get silently dropped.
        let d = workspace(&[
            ("package.json", r#"{"name":"root","workspaces":["pkgs/*"]}"#),
            (
                "pkgs/a/package.json",
                r#"{"name":"pkg-a","dependencies":{"debug":"catalog:"}}"#,
            ),
        ]);
        let hit = catalog_specifier_in(d.path()).expect("member catalog: must be found");
        assert!(
            hit.contains("pkg-a") && hit.contains("debug: catalog:"),
            "member hit should name the member and the spec: {hit}"
        );

        // (3) Override VALUE — the other bug: `"overrides": {"pkg":"catalog:"}`.
        let d = workspace(&[(
            "package.json",
            r#"{"name":"root","overrides":{"left-pad":"catalog:"}}"#,
        )]);
        let hit = catalog_specifier_in(d.path()).expect("override catalog: value must be found");
        assert!(
            hit.contains("override") && hit.contains("left-pad") && hit.contains("catalog:"),
            "override hit should name the key and the spec: {hit}"
        );

        // npm reads no `pnpm.overrides`.
        let d = workspace(&[(
            "package.json",
            r#"{"name":"root","pnpm":{"overrides":{"left-pad":"catalog:"}}}"#,
        )]);
        assert_eq!(catalog_specifier_in(d.path()), None);

        // Exclusion: peerDependencies are NOT seeded with catalog refs by the
        // resolver, so a `catalog:` peer must NOT trip the preflight (matches
        // aube-resolver/src/resolve/seed.rs, which never reads peer ranges).
        let d = workspace(&[(
            "package.json",
            r#"{"peerDependencies":{"react":"catalog:"}}"#,
        )]);
        assert_eq!(
            catalog_specifier_in(d.path()),
            None,
            "a catalog: in peerDependencies must not trip the preflight"
        );
    }

    #[test]
    fn member_and_override_catalog_produce_the_role_named_hard_error() {
        // Whatever the source (member dep or override value), the surfaced
        // error must be the clean role-named refusal — NOT a silent drop and
        // NOT a generic ERR_NUB_UNKNOWN_CATALOG. We assert the wiring:
        // first_catalog_specifier → catalog_unsupported_error(npm, spec).
        use config_scope::Role;

        let d = workspace(&[
            (
                "package.json",
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["pkgs/*"]}"#,
            ),
            (
                "pkgs/a/package.json",
                r#"{"name":"pkg-a","dependencies":{"debug":"catalog:"}}"#,
            ),
        ]);
        let spec = catalog_specifier_in(d.path()).unwrap();
        let err = catalog_unsupported_error(Role::Npm, &spec).to_string();
        assert!(err.contains("npm"), "error must name the npm role: {err}");
        assert!(
            err.contains("catalog:") && err.contains("pnpm"),
            "error must explain the catalog/pnpm remedy: {err}"
        );

        let d = workspace(&[(
            "package.json",
            r#"{"name":"root","packageManager":"npm@10.0.0","overrides":{"left-pad":"catalog:"}}"#,
        )]);
        let spec = catalog_specifier_in(d.path()).unwrap();
        let err = catalog_unsupported_error(Role::Npm, &spec).to_string();
        assert!(err.contains("npm") && err.contains("left-pad"), "{err}");
    }

    #[test]
    fn bun_catalog_is_honored_from_1_2_and_refused_below() {
        // Bun added catalogs in 1.2.0, and aube resolves bun's
        // `workspaces.catalog` format — so a bun-incumbent project with a
        // `catalog:` ref must NOT hard-error on modern bun, mirroring real bun.
        // bun@<1.2 (the pre-catalog era) still refuses.
        use config_scope::Role;

        assert!(
            role_honors_catalog(Role::Bun, Some(1), Some(2)),
            "bun@1.2 implements catalogs"
        );
        assert!(
            role_honors_catalog(Role::Bun, Some(1), Some(5)),
            "bun@1.5 implements catalogs"
        );
        assert!(
            role_honors_catalog(Role::Bun, Some(2), None),
            "bun@2 implements catalogs"
        );
        assert!(
            role_honors_catalog(Role::Bun, None, None),
            "an undeclared/unparseable bun version assumes modern bun and honors"
        );
        assert!(
            !role_honors_catalog(Role::Bun, Some(1), Some(1)),
            "bun@1.1 predates catalogs and must refuse"
        );
        assert!(
            !role_honors_catalog(Role::Bun, Some(1), Some(0)),
            "bun@1.0 predates catalogs and must refuse"
        );

        // A bun-incumbent fixture with a real `catalog:` ref: the preflight
        // must not surface the hard-error when the version honors catalogs.
        let d = workspace(&[(
            // The object form of `workspaces` requires `packages` (aube-manifest
            // refuses a `packages`-less object so a `pacakges` typo fails loudly);
            // bun's real object form always carries it alongside `catalog`.
            "package.json",
            r#"{"name":"root","packageManager":"bun@1.2.3","workspaces":{"packages":["pkgs/*"],"catalog":{"is-odd":"3.0.1"}},"dependencies":{"is-odd":"catalog:"}}"#,
        )]);
        // The specifier is present...
        assert!(catalog_specifier_in(d.path()).is_some());
        // ...but a catalog-honoring bun does not refuse it.
        assert!(role_honors_catalog(Role::Bun, Some(1), Some(2)));

        // npm never honors catalogs; classic yarn v1 doesn't either.
        assert!(!role_honors_catalog(Role::Npm, Some(10), Some(0)));
        assert!(!role_honors_catalog(Role::Yarn, Some(1), Some(22)));
    }

    #[test]
    fn yarn_berry_honors_catalogs_classic_v1_does_not() {
        // yarn shipped catalogs in 4.10.0, declared in `.yarnrc.yml` with the
        // same `catalog:`/`catalogs:` shape as pnpm; aube discovers them. We
        // honor catalogs on ALL yarn-berry (v2+) rather than gating on a parsed
        // 4.10 — nub's yarn-minor detection isn't reliable enough to split 4.10
        // from earlier berry, and a `catalog:` only appears if the project uses
        // the feature, so there's nothing to mis-resolve. Classic yarn v1 has no
        // catalogs and must still refuse.
        use config_scope::Role;

        assert!(
            role_honors_catalog(Role::Yarn, Some(4), Some(10)),
            "yarn 4.10 (berry) implements catalogs"
        );
        assert!(
            role_honors_catalog(Role::Yarn, Some(4), Some(0)),
            "yarn 4.x (berry) honors — minor not gated"
        );
        assert!(
            role_honors_catalog(Role::Yarn, Some(2), None),
            "yarn 2 (berry) honors — all berry honors"
        );
        assert!(
            role_honors_catalog(Role::Yarn, None, None),
            "an undeclared/unparseable yarn version assumes modern berry and honors"
        );
        assert!(
            !role_honors_catalog(Role::Yarn, Some(1), Some(22)),
            "classic yarn v1 never had catalogs and must refuse"
        );

        // A yarn-berry fixture with a real `catalog:` ref: the specifier is
        // detected, but a berry identity does not refuse it. (The catalog VALUES
        // live in `.yarnrc.yml`, resolved by aube's `discover_catalogs`; here we
        // only assert the per-role gate, not the resolution.)
        let d = workspace(&[(
            "package.json",
            r#"{"name":"root","packageManager":"yarn@4.10.0","dependencies":{"is-odd":"catalog:"}}"#,
        )]);
        assert!(catalog_specifier_in(d.path()).is_some());
        assert!(role_honors_catalog(Role::Yarn, Some(4), Some(10)));
    }

    #[test]
    fn a_member_install_resolves_the_workspace_roots_node_pin() {
        // aube anchors install state and the virtual store at the workspace root,
        // and a member install materializes that ONE shared tree. So the engine
        // published for it has to name the root's Node: keyed off the member's own
        // pin, the ABI caches describe a Node the root-anchored state file never
        // saw, and alternating root/member installs each rebuild the other's tree.
        let d = workspace(&[
            (
                "package.json",
                r#"{"name":"ws","workspaces":["packages/*"]}"#,
            ),
            (".nvmrc", "22.15.0\n"),
            ("packages/member/package.json", r#"{"name":"member"}"#),
            ("packages/member/.nvmrc", "20.19.0\n"),
        ]);
        let member = d.path().join("packages/member");
        let pin_at = |dir: &Path| {
            nub_core::node::discovery::resolve_pin_chain(dir)
                .expect("pin chain resolves")
                .pin
                .expect("a pin file is in scope")
                .0
        };

        // Control: from the raw cwd the member's own pin wins — the key the engine
        // carried before discovery was anchored.
        assert_eq!(pin_at(&member), "20.19.0");
        assert_eq!(
            pin_at(&lifecycle_node_anchor(&member)),
            "22.15.0",
            "a member install builds the workspace's one shared tree, so anchoring \
             Node discovery anywhere but the root keys the ABI caches to a Node the \
             install state never saw"
        );
    }

    #[test]
    fn a_pin_that_is_not_downloaded_yet_names_what_its_builds_are_for() {
        for (pin, version, engine) in [
            ("24.11.0", Some("24.11.0"), "24.11.0"),
            ("v24", None, "24"),
            ("24.11", None, "24"),
            (">=22 <25", None, "--22--25"),
            ("lts/krypton", None, "lts-krypton"),
        ] {
            let node = pending_node(pin);
            assert_eq!(node.version.as_deref(), version, "{pin}");
            assert_eq!(node.engine, engine, "{pin}");
        }
    }

    #[test]
    fn busybox_lifecycle_shell_leads_with_the_sh_applet_name() {
        let spec = busybox_script_shell(r"C:\nub\bin\busybox.exe");
        assert_eq!(spec.program, PathBuf::from(r"C:\nub\bin\busybox.exe"));
        assert_eq!(
            spec.args,
            ["sh", "-X", "-c"],
            "busybox dispatches on argv[0] or a leading applet name, so spawned as \
             `busybox.exe` it needs `sh` before `-c` — `busybox.exe -c <body>` runs \
             no shell — and `-X`, without which it rewrites `\\` to `/` in the \
             environment every build tool inherits. Both mistakes are invisible off Windows."
        );
        assert!(
            spec.busybox,
            "busybox-w32 up-cases environment names, so `$npm_package_name` in a lifecycle \
             body expands to nothing unless the spawn re-binds the lowercase names"
        );
    }
}
