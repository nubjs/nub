//! Lifecycle script runner for aube.
//!
//! **Security model**:
//! - Scripts from the **root package** (the project's own `package.json`)
//!   run by default. They're written by the user, so they're trusted the
//!   same way a user trusts `aube run <script>`.
//! - Scripts from **installed dependencies** (e.g. `node-gyp` postinstall
//!   from a native module) are SKIPPED by default. A package runs its
//!   lifecycle scripts only if the active [`BuildPolicy`] allows it —
//!   configured via `pnpm.allowBuilds` in `package.json`, `allowBuilds`
//!   in `aube-workspace.yaml` (or `pnpm-workspace.yaml`), or the
//!   escape-hatch `--dangerously-allow-all-builds` flag.
//! - `--ignore-scripts` forces everything off, matching pnpm/npm.

pub mod content_sniff;
pub mod default_trust;
pub mod direct;
mod jail_env;
pub mod policy;

#[cfg(target_os = "linux")]
mod linux_jail;

#[cfg(windows)]
mod windows_job;

pub use content_sniff::{Suspicion, SuspicionKind, sniff_lifecycle};
pub use default_trust::is_default_trusted;
pub use policy::{
    AllowDecision, BuildPolicy, BuildPolicyError, normalize_source_key, pattern_matches,
    split_name_and_versions,
};

use aube_manifest::PackageJson;
use aube_util::tree_lock::LockToken;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

const MAX_SCRIPT_OUTPUT_RECORD_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptOutputStream {
    Stdout,
    Stderr,
}

pub trait ScriptOutputReporter: Send + Sync + 'static {
    fn report(&self, stream: ScriptOutputStream, line: String);
}

/// Settings that affect every package-script shell aube spawns.
#[derive(Debug, Clone, Default)]
pub struct ScriptSettings {
    pub node_options: Option<String>,
    pub script_shell: Option<PathBuf>,
    /// Embedder-supplied replacement for the PLATFORM DEFAULT shell, consulted
    /// only when [`Self::script_shell`] is unset (an explicit user
    /// `script-shell` always wins). Copied verbatim from
    /// [`aube_util::EngineContext::default_script_shell`]; `None` keeps aube's
    /// own default (`sh -c`, or `cmd.exe /d /s /c` on Windows).
    pub default_shell: Option<aube_util::ScriptShell>,
    pub unsafe_perm: Option<bool>,
    pub shell_emulator: bool,
    /// Directory of the project's resolved Node runtime. `None` when no
    /// runtime switching is active.
    pub node_bin_dir: Option<PathBuf>,
    /// The node exported as `NODE` (npm parity) — the program a
    /// script's `$NODE` / bare `node` re-spawns. A wrapper's shim; the
    /// real binary otherwise.
    pub node_program: Option<PathBuf>,
    /// The node exported as `npm_node_execpath` — the *real* binary
    /// node-gyp reads to find Node's install prefix. Equals
    /// [`Self::node_program`] unless a wrapper split them apart.
    pub node_execpath: Option<PathBuf>,
    /// Extra environment an embedder contributes to every script,
    /// applied last (after `env_clear`) so it survives the jail. Merge
    /// semantics against aube's own values are resolved upstream; these
    /// are plain overrides. (`NODE_OPTIONS` folding happens through
    /// [`Self::node_options`].)
    pub extra_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// Embedder-supplied environment overlay applied verbatim to every
    /// lifecycle spawn (`(key, value)` pairs, set after [`Self::extra_env`]
    /// so they win over it and over the other `ScriptSettings`-derived keys).
    /// Generic by design — aube assigns no meaning to the keys; an embedder
    /// fills it to route scripts through a provisioned/augmented runtime (e.g.
    /// nub points `NODE` at its node shim, pins `npm_node_execpath`, and
    /// injects its preload via `NODE_OPTIONS`) without aube growing a
    /// runtime-specific field. Default-empty = behavior-preserving: a stock
    /// aube spawns exactly as before.
    pub env_overlay: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// Like [`Self::env_overlay`], but only for the scripts of dependencies.
    pub dep_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// Embedder-supplied PATH entries prepended (in order, ahead of the
    /// existing PATH) to every lifecycle spawn. Counterpart to `env_overlay`
    /// for the one variable whose composition aube already owns: an embedder
    /// uses it to place a runtime shim dir first so a bare `node` in a build
    /// script resolves to the augmented runtime. Default-empty = no-op.
    pub path_prepends: Vec<PathBuf>,
    /// The top-level package-manager command, exported as `npm_command`
    /// (npm/pnpm parity): `"run-script"` for `aube run`, `"install"`
    /// for install lifecycle hooks, `"rebuild"`, `"pack"`, etc. `None`
    /// leaves `npm_command` unset.
    pub command: Option<String>,
    /// Path to a runnable `node-gyp` stand-in, exported as
    /// `npm_config_node_gyp` (npm/pnpm parity). npm/pnpm point this at
    /// their bundled `node-gyp/bin/node-gyp.js`; aube bootstraps node-gyp
    /// lazily, so this is a tiny shim that resolves (and bootstraps on
    /// first use) the real node-gyp and forwards argv. `None` leaves
    /// `npm_config_node_gyp` unset.
    pub node_gyp_js: Option<PathBuf>,
    /// Project root the lazy node-gyp shim bootstraps against, exported as
    /// `AUBE_NODE_GYP_PROJECT_DIR`. The bootstrap goes by this project's
    /// settings, so a private registry / auth token configured at project
    /// scope reaches it. Travels with
    /// [`Self::node_gyp_js`] — a dep lifecycle script runs with its own
    /// package dir as cwd, so without this the shim's cwd fallback would
    /// resolve the bootstrap against a dep dir that has no settings.
    pub node_gyp_project_dir: Option<PathBuf>,
    /// The resolved default registry URL, exported as
    /// `npm_config_registry` (npm/pnpm parity) so dependency lifecycle
    /// scripts (and `aube run` scripts) see the same registry aube
    /// resolved from `.npmrc` / env. Mirrors the `aube run` script-spawn
    /// path so install postinstalls and `run` scripts agree. `None`
    /// leaves `npm_config_registry` unset.
    pub registry: Option<String>,
    /// The settings of the project that go along to a git dependency's checkout,
    /// as environment for the process that installs it ([`run_part_of_install`]).
    pub checkout_env: Vec<(String, String)>,
    /// The proxy aube resolved for its own registry traffic, re-exported
    /// to lifecycle scripts as the standard `HTTPS_PROXY` / `HTTP_PROXY`
    /// / `NO_PROXY` env vars (plus `NODE_USE_ENV_PROXY=1`) so a script's
    /// own `fetch()` / `http` calls honor the same proxy. aube reaches
    /// scripts as `npm_config_proxy`, which Node ignores — only these
    /// vars work. `None` on each leaves the corresponding var unset; the
    /// proxy block is skipped entirely when both `http_proxy` and
    /// `https_proxy` are `None`.
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

/// Native build jail applied to dependency lifecycle scripts.
#[derive(Debug, Clone)]
pub struct ScriptJail {
    pub package_dir: PathBuf,
    pub env: Vec<String>,
    pub read_paths: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub network: bool,
    /// Variables from the embedder (`EngineContext::jail_env`).
    pub embedder_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl ScriptJail {
    pub fn new(package_dir: impl Into<PathBuf>) -> Self {
        Self {
            package_dir: package_dir.into(),
            env: Vec::new(),
            read_paths: Vec::new(),
            write_paths: Vec::new(),
            network: false,
            embedder_env: Vec::new(),
        }
    }

    pub fn with_env(mut self, env: impl IntoIterator<Item = String>) -> Self {
        self.env = env.into_iter().collect();
        self
    }

    pub fn with_read_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.read_paths = paths.into_iter().collect();
        self
    }

    pub fn with_write_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.write_paths = paths.into_iter().collect();
        self
    }

    pub fn with_network(mut self, network: bool) -> Self {
        self.network = network;
        self
    }

    fn reaches_network(&self) -> bool {
        self.network || !JAIL_LIMITS_ACCESS
    }
}

/// Whether [`jailed_shell_command`] closes files and the network here. Elsewhere a
/// jailed script only gets other variables.
pub const JAIL_LIMITS_ACCESS: bool = cfg!(any(target_os = "linux", target_os = "macos"));

pub struct ScriptJailHomeCleanup {
    path: PathBuf,
}

impl ScriptJailHomeCleanup {
    pub fn new(jail: &ScriptJail) -> Self {
        Self {
            path: jail_home(&jail.package_dir),
        }
    }
}

impl Drop for ScriptJailHomeCleanup {
    fn drop(&mut self) {
        if self.path.exists()
            && let Err(err) = std::fs::remove_dir_all(&self.path)
        {
            tracing::debug!("failed to clean jail HOME {}: {err}", self.path.display());
        }
    }
}

#[derive(Clone, Default)]
struct ScriptSettingsState {
    settings: ScriptSettings,
    is_set: bool,
    node_bin_dir_precedes_project_bins: bool,
    output_reporter: Option<std::sync::Arc<dyn ScriptOutputReporter>>,
    /// Locks held by whoever waits for the scripts spawned here.
    held_locks: Vec<LockToken>,
    /// Set once this install begins npm's link pass: the directories whose
    /// hooks it and every run above it build. See [`begin_link_pass`].
    link_pass: Option<std::collections::BTreeSet<String>>,
}

static SCRIPT_SETTINGS: std::sync::OnceLock<std::sync::RwLock<ScriptSettingsState>> =
    std::sync::OnceLock::new();

type ScriptSettingsSlot = std::sync::Arc<std::sync::RwLock<ScriptSettingsState>>;

tokio::task_local! {
    static INSTALL_SCRIPT_SETTINGS: ScriptSettingsSlot;
}

/// Run an install with an isolated script-settings snapshot. Its scripts may
/// pass `lock`, and every lock the enclosing scope's scripts may pass.
pub async fn scope<F: std::future::Future>(lock: Option<LockToken>, future: F) -> F::Output {
    let mut held_locks = INSTALL_SCRIPT_SETTINGS
        .try_with(|_| script_settings_state().held_locks)
        .unwrap_or_default();
    held_locks.extend(lock);
    let state = ScriptSettingsState {
        held_locks,
        ..Default::default()
    };
    INSTALL_SCRIPT_SETTINGS
        .scope(std::sync::Arc::new(std::sync::RwLock::new(state)), future)
        .await
}

/// Propagate the current install's script settings into a spawned task.
pub fn scope_current<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    CurrentScope::capture().run(future)
}

/// The current install's scope, to carry onto a thread with its own runtime.
pub struct CurrentScope(Option<ScriptSettingsSlot>);

impl CurrentScope {
    pub fn capture() -> Self {
        Self(INSTALL_SCRIPT_SETTINGS.try_with(std::sync::Arc::clone).ok())
    }

    pub async fn run<F: std::future::Future>(self, future: F) -> F::Output {
        match self.0 {
            Some(slot) => INSTALL_SCRIPT_SETTINGS.scope(slot, future).await,
            None => future.await,
        }
    }
}

/// Let the scripts spawned from here pass `lock` until [`release_lock`].
/// Outside an install scope this covers the whole process: a command such as
/// `remove` runs its own hooks before and after the install it chains into.
pub fn hold_lock(lock: &LockToken) {
    with_state_mut(|state| state.held_locks.push(lock.clone()));
}

pub fn release_lock(lock: &LockToken) {
    with_state_mut(|state| state.held_locks.retain(|held| held != lock));
}

/// A token that every script spawned from here carries.
pub fn lock_token() -> LockToken {
    with_state_mut(|state| {
        if state.held_locks.is_empty() {
            state.held_locks.push(LockToken::without_lock());
        }
    });
    let held = script_settings_state().held_locks.pop();
    held.expect("a lock is held from here on")
}

fn with_state_mut(change: impl Fn(&mut ScriptSettingsState)) {
    let apply = |slot: &std::sync::RwLock<ScriptSettingsState>| {
        change(
            &mut slot
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
    };
    if INSTALL_SCRIPT_SETTINGS
        .try_with(|slot| apply(slot))
        .is_err()
    {
        apply(script_settings_lock());
    }
}

/// Begin npm's link pass over `dirs`, each an absolute, canonical path. The runs
/// that scripts spawned from here start learn that these directories' hooks
/// are this run's, as are the ones every run above it took.
pub fn begin_link_pass(dirs: impl IntoIterator<Item = String>) {
    let mut taken = links_built_above().unwrap_or_default();
    taken.extend(dirs);
    with_state_mut(|state| state.link_pass = Some(taken.clone()));
}

/// The linked directories whose hooks a run above this process built or is
/// building. `None` when no run above has begun its link pass, which is then
/// still ahead of it.
pub fn links_built_above() -> Option<std::collections::BTreeSet<String>> {
    let dirs = std::env::var_os(link_pass_key())?;
    Some(
        dirs.to_string_lossy()
            .split('\n')
            .filter(|dir| !dir.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn link_pass_key() -> String {
    format!(
        "__{}_LINK_PASS",
        aube_util::embedder().name.to_ascii_uppercase()
    )
}

fn script_settings_lock() -> &'static std::sync::RwLock<ScriptSettingsState> {
    SCRIPT_SETTINGS.get_or_init(|| std::sync::RwLock::new(ScriptSettingsState::default()))
}

/// Replace the current install's script settings snapshot, or the process-wide
/// fallback when called outside an install scope.
pub fn set_script_settings(settings: ScriptSettings) {
    set_script_settings_with_path_order(settings, false);
}

/// Replace the script settings and control whether the runtime bin directory
/// precedes project-local bins. Wrapping runtimes use `true` so a local `node`
/// cannot bypass their shim; selectors use `false`.
#[doc(hidden)]
pub fn set_script_settings_with_path_order(
    settings: ScriptSettings,
    node_bin_dir_precedes_project_bins: bool,
) {
    with_state_mut(|state| {
        state.settings = settings.clone();
        state.node_bin_dir_precedes_project_bins = node_bin_dir_precedes_project_bins;
        state.is_set = true;
    });
}

/// Whether a project's settings are in place for the scripts spawned from here. Without
/// them a script runs on the defaults, and so without the project's Node.
pub fn script_settings_are_set() -> bool {
    script_settings_state().is_set
}

/// Route lifecycle child output through an embedding host. When unset,
/// scripts inherit the parent process's stdout and stderr as usual.
pub fn set_output_reporter(reporter: Option<std::sync::Arc<dyn ScriptOutputReporter>>) {
    if INSTALL_SCRIPT_SETTINGS
        .try_with(|slot| match slot.write() {
            Ok(mut guard) => guard.output_reporter = reporter.clone(),
            Err(poisoned) => poisoned.into_inner().output_reporter = reporter.clone(),
        })
        .is_ok()
    {
        return;
    }
    match script_settings_lock().write() {
        Ok(mut guard) => guard.output_reporter = reporter,
        Err(poisoned) => poisoned.into_inner().output_reporter = reporter,
    }
}

fn script_settings_state() -> ScriptSettingsState {
    if let Ok(state) = INSTALL_SCRIPT_SETTINGS.try_with(|slot| match slot.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }) {
        return state;
    }
    match script_settings_lock().read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Public snapshot of the process-wide [`ScriptSettings`]. Lets a caller
/// read the current settings — in particular the embedder-owned
/// `env_overlay` / `path_prepends` — so a later `set_script_settings`
/// (e.g. aube's `.npmrc`/workspace settings pass) can carry the embedder
/// fields forward instead of clobbering them.
pub fn script_settings_snapshot() -> ScriptSettings {
    script_settings()
}

fn script_settings() -> ScriptSettings {
    script_settings_state().settings
}

#[cfg(test)]
mod scoped_settings_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_script_settings_are_isolated_and_propagated() {
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let first_barrier = std::sync::Arc::clone(&barrier);
        let second_barrier = std::sync::Arc::clone(&barrier);

        let first = scope(None, async move {
            set_script_settings_with_path_order(
                ScriptSettings {
                    command: Some("first".to_string()),
                    ..ScriptSettings::default()
                },
                true,
            );
            first_barrier.wait().await;
            tokio::spawn(scope_current(async {
                let state = script_settings_state();
                (
                    state.settings.command,
                    state.node_bin_dir_precedes_project_bins,
                )
            }))
            .await
            .unwrap()
        });
        let second = scope(None, async move {
            set_script_settings(ScriptSettings {
                command: Some("second".to_string()),
                ..ScriptSettings::default()
            });
            second_barrier.wait().await;
            tokio::spawn(scope_current(async {
                let state = script_settings_state();
                (
                    state.settings.command,
                    state.node_bin_dir_precedes_project_bins,
                )
            }))
            .await
            .unwrap()
        });

        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.0.as_deref(), Some("first"));
        assert!(first.1);
        assert_eq!(second.0.as_deref(), Some("second"));
        assert!(!second.1);
    }
}

/// Prepend `bin_dir` to the current `PATH` using the platform's path
/// separator (`:` on Unix, `;` on Windows).
pub fn prepend_path(bin_dir: &Path) -> std::ffi::OsString {
    prepend_paths(std::slice::from_ref(&bin_dir.to_path_buf()))
}

/// [`prepend_path`] for multiple directories, prepended in order.
pub fn prepend_paths(bin_dirs: &[PathBuf]) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut entries: Vec<PathBuf> = bin_dirs.to_vec();
    entries.extend(std::env::split_paths(&path));
    std::env::join_paths(entries).unwrap_or(path)
}

/// Place a runtime bin directory around project-local bin directories.
/// Wrappers lead so a local `node` cannot bypass their shim; selectors follow
/// so package-provided commands retain normal precedence.
pub fn order_path_entries(
    mut project_bins: Vec<PathBuf>,
    runtime_bin: Option<&Path>,
    runtime_precedes_project_bins: bool,
) -> Vec<PathBuf> {
    let Some(runtime_bin) = runtime_bin else {
        return project_bins;
    };
    if runtime_precedes_project_bins {
        project_bins.insert(0, runtime_bin.to_path_buf());
    } else {
        project_bins.push(runtime_bin.to_path_buf());
    }
    project_bins
}

#[cfg(test)]
mod path_entry_tests {
    use super::*;

    #[test]
    fn wrapper_runtime_leads_project_bins() {
        let runtime = Path::new("/shim");
        let project = PathBuf::from("/project/node_modules/.bin");
        assert_eq!(
            order_path_entries(vec![project.clone()], Some(runtime), true),
            vec![runtime.to_path_buf(), project]
        );
    }

    #[test]
    fn selector_runtime_follows_project_bins() {
        let runtime = Path::new("/opt/node/bin");
        let project = PathBuf::from("/project/node_modules/.bin");
        assert_eq!(
            order_path_entries(vec![project.clone()], Some(runtime), false),
            vec![project, runtime.to_path_buf()]
        );
    }
}

/// Precedence: the user's explicit `script-shell` → an embedder's replacement
/// default ([`ScriptSettings::default_shell`]) → aube's platform default.
///
/// The spawn and [`shell_quote_arg`] both read this: quoting the body for one
/// dialect and parsing it with another is a silent wrong command.
fn resolve_shell(settings: &ScriptSettings) -> aube_util::ScriptShell {
    let program = match (&settings.script_shell, &settings.default_shell) {
        (Some(shell), _) => shell.clone(),
        (None, Some(shell)) => return shell.clone(),
        (None, None) => PathBuf::from(if cfg!(windows) { "cmd.exe" } else { "sh" }),
    };
    aube_util::ScriptShell {
        args: shell_args(&program).iter().map(|&arg| arg.into()).collect(),
        program,
        busybox: false,
    }
}

/// What stands between a shell and the script body it runs.
pub fn shell_args(program: &Path) -> &'static [&'static str] {
    if is_cmd_program(program) {
        // `/d` skips AutoRun. `/s` takes off the body's outer quotes and no others.
        &["/d", "/s", "/c"]
    } else {
        &["-c"]
    }
}

/// Add the script body to a `cmd` started with [`shell_args`]. `cmd` reads its
/// command line as it is written and doesn't know `\"`, so
/// `node -e "require('is-odd')(3)"` goes in unchanged, between the quotes that
/// `/s` takes off. npm does the same.
pub fn append_cmd_body(command: &mut std::process::Command, script_cmd: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.raw_arg(format!("\"{script_cmd}\""));
    }
    #[cfg(not(windows))]
    command.arg(script_cmd);
}

/// A stable identity for the shell lifecycle scripts will actually run under,
/// for callers that must key persisted build output on it — a cached artifact
/// built by a different shell can hold *wrong bytes*, not merely stale ones
/// (`cmd.exe` exits 0 while writing an unexpanded `${VAR:-default}` literally),
/// so restoring it under a changed shell is a silent correctness bug.
///
/// Deliberately the applet/program NAME (`sh`, `bash`), never the
/// resolved program PATH: an embedder's bundled shell lives at a per-machine,
/// per-release path, and keying on that would invalidate every entry on an
/// upgrade that only moved the binary.
pub fn resolved_shell_id() -> String {
    shell_id(&resolve_shell(&script_settings()))
}

/// The shell that persisted state is from when its key names none. A caller adds
/// any other [`resolved_shell_id`] to its key.
///
/// On Windows no shell has this id any more, so all such state is out of date there.
/// Nub 0.11.8 and older started `script-shell=cmd` with `-c`. `cmd` ran nothing then
/// and exited 0, so builds that never ran are recorded as done.
pub const UNKEYED_SHELL_ID: &str = if cfg!(windows) { "cmd" } else { "sh" };

/// [`resolved_shell_id`] for a caller holding the two shell settings but no
/// configured [`ScriptSettings`] — the install-freshness hash, which runs
/// before the settings pass and before any script spawns.
pub fn shell_id_for(
    script_shell: Option<&Path>,
    default_shell: Option<&aube_util::ScriptShell>,
) -> String {
    shell_id(&resolve_shell(&ScriptSettings {
        script_shell: script_shell.map(Path::to_path_buf),
        default_shell: default_shell.cloned(),
        ..Default::default()
    }))
}

fn shell_id(shell: &aube_util::ScriptShell) -> String {
    if is_cmd_program(&shell.program) {
        // Not `cmd`, for the reason `UNKEYED_SHELL_ID` gives.
        return "cmd-s".to_string();
    }
    let raw = match shell.args.first() {
        // A multi-call binary dispatches on its leading argument (busybox
        // `sh -c`), so that applet — not the binary's own filename — names the
        // dialect that parses the script body.
        Some(applet) if !applet.starts_with(['-', '/']) => applet.clone(),
        _ => shell
            .program
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    sanitize_shell_id(&raw)
}

/// The id is joined into cache paths, so a `script-shell` pointing at an oddly
/// named binary must not escape or otherwise reshape the path.
fn sanitize_shell_id(raw: &str) -> String {
    let cleaned: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "shell".to_string()
    } else {
        cleaned
    }
}

/// Spawn a shell command line. On Unix we go through `sh -c`, on
/// Windows through `cmd.exe /d /s /c` — matching what npm passes in
/// `@npmcli/run-script` — unless an embedder supplied a replacement default
/// ([`ScriptSettings::default_shell`]) or the user set `script-shell`.
pub fn spawn_shell(script_cmd: &str) -> tokio::process::Command {
    let settings = script_settings();
    spawn_shell_with_settings(script_cmd, &settings)
}

/// [`spawn_shell`] for a caller that sets more environment before it spawns.
/// Build the command with this, set the environment, then add the body with
/// [`append_shell_body`], so the bundled busybox re-binds those names too.
pub fn shell_without_body() -> tokio::process::Command {
    shell_command(&script_settings())
}

/// Add `script_cmd` to a command from [`shell_without_body`], after every `env`
/// call.
pub fn append_shell_body(cmd: &mut tokio::process::Command, script_cmd: &str) {
    append_script_body(cmd, &script_settings(), script_cmd);
}

/// Spawn a resolved program directly, skipping the shell.
///
/// The counterpart to [`spawn_shell`] for a script body that
/// [`direct::direct_argv`] found to be a single plain command. `program`
/// is the absolute path `direct_argv` resolved; `arg0` is the program as
/// written in the script body, passed through as `argv[0]` so the child
/// sees what a shell would have given it.
///
/// Env parity with the shell path is structural, not a parallel list:
/// this calls the same [`apply_script_settings_env`] and shares
/// `kill_on_drop`. Which now kills the tool itself rather than a shell
/// holding it as a child — strictly more direct, and the reason the
/// Windows Job Object story in [`spawn_shell`] does not apply here (the
/// fast path is Unix-only).
pub fn spawn_program<I, S>(program: &Path, arg0: &str, args: I) -> tokio::process::Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let settings = script_settings();
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().arg0(arg0);
    }
    #[cfg(not(unix))]
    let _ = arg0;
    cmd.args(args);
    apply_script_settings_env(&mut cmd, &settings);
    cmd.kill_on_drop(true);
    cmd
}

fn spawn_shell_with_settings(
    script_cmd: &str,
    settings: &ScriptSettings,
) -> tokio::process::Command {
    let mut cmd = shell_command(settings);
    append_script_body(&mut cmd, settings, script_cmd);
    cmd
}

/// The resolved shell and its leading args, with the script environment
/// applied but no body. [`run_script`] sets more environment after this
/// returns, and [`append_script_body`] needs the final environment, so the
/// body is a separate step.
fn shell_command(settings: &ScriptSettings) -> tokio::process::Command {
    let shell = resolve_shell(settings);
    let mut cmd = tokio::process::Command::new(shell.program);
    cmd.args(shell.args);
    apply_script_settings_env(&mut cmd, settings);
    // Aborting the `JoinSet` that drives the parallel lifecycle pass
    // drops the spawned `Child`, which without `kill_on_drop` would
    // leave the shell running detached (Discussion #654). On Windows
    // that's only half the fix — `TerminateProcess` on `cmd.exe`
    // doesn't reach grandchildren like `node-gyp` → `MSBuild` → `node`;
    // [`run_command_killing_descendants`] also assigns the shell to a
    // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` job object to reap the
    // whole tree.
    cmd.kill_on_drop(true);
    cmd
}

/// Put the script body on `cmd` as its last argument. Call it after every `env`
/// call: the bundled busybox gets a prologue built from the environment set on
/// `cmd` at this point.
fn append_script_body(
    cmd: &mut tokio::process::Command,
    settings: &ScriptSettings,
    script_cmd: &str,
) {
    let shell = resolve_shell(settings);
    if shell.busybox {
        let prologue = busybox_prologue(cmd.as_std(), script_cmd);
        cmd.arg(format!("{prologue}{script_cmd}"));
    } else if is_cmd_program(&shell.program) {
        append_cmd_body(cmd.as_std_mut(), script_cmd);
    } else {
        cmd.arg(script_cmd);
    }
}

/// What goes in front of every script body the bundled busybox-w32 runs. Shared by
/// nub's `nub run` and the lifecycle spawn here.
///
/// First, `ping` stays Windows' own. busybox runs its applets before the programs on
/// `PATH`, and the `ping` it gained in FRP-6354 takes none of Windows' flags and never
/// stops by itself, so `ping -n 3 127.0.0.1`, how a Windows script waits, would fail.
/// A name behind the `;` is an applet only where no such program exists. A value the
/// user set stays.
///
/// Then the temp dir gets the two names a POSIX script knows. `$TMPDIR` is the folder
/// Windows takes: `%TMP%`, or `%TEMP%` without one. `/tmp` is a folder at the root of
/// the project's drive, created only for a body that names it. A drive root nobody may
/// write to is left alone.
///
/// Last, it re-binds the lowercase environment names set on `command`.
///
/// busybox-w32's shell UP-CASES every name when it loads the Windows environment,
/// so a script body sees `NPM_PACKAGE_NAME` and `$npm_package_name` expands to
/// nothing — while npm, pnpm, yarn and bun all deliver the lowercase name on the
/// same fixture. Upstream considers the up-casing correct and declined the
/// preserve-casing patch (rmyorston/busybox-w32#125), so the restoration is the
/// spawner's to do.
///
/// One `export` prologue fixes all three symptoms at once, because busybox's own
/// variable lookup is case-SENSITIVE: `$npm_package_name` expands, the lowercase
/// name is back in the environment every child inherits, and `Object.keys` sees
/// it — for a consumer in any language, not only Node.
///
/// busybox up-cases only an environment that looks like Windows' own: one where
/// `PATH`, `COMSPEC` or `PROGRAMDATA` is spelled other than in capitals
/// (`windows_env` in busybox-w32's `win32/mingw.c`). An environment that already
/// passed through busybox spells all three in capitals, so a script run by a
/// nested install or `nub run` keeps every name as it arrives. Which spelling that
/// is cannot be known here: on Windows a spawn keeps the spelling of an inherited
/// name it sets (Rust's `Command` merges names case-insensitively), and an
/// outer busybox hands its children both spellings of every re-bound name. So
/// each line keeps the lowercase name when the shell has it and takes the
/// capitalized one otherwise.
///
/// It re-binds NAMES, never values, so nothing needs quoting and a value carrying
/// quotes or newlines cannot break the body. Derived from the command's own env
/// rather than from a hand-kept list, so a variable added later is covered
/// without anyone remembering this function.
///
/// Scope is deliberately what the spawner set, not the whole inherited
/// environment. busybox up-cases an inherited lowercase name too, but restoring
/// those means re-exporting arbitrary host variables into every script body to
/// undo a shell's documented behavior. It also keeps the prologue small: measured
/// at 15 exportable names and 741 bytes for `nub run` against a 32767-byte command
/// line, because `get_envs` sees only what was set rather than what was inherited.
pub fn busybox_prologue(command: &std::process::Command, body: &str) -> String {
    let mut names: Vec<&str> = command
        .get_envs()
        // A `None` value is a REMOVAL, and re-exporting one would put the name back.
        .filter(|(_, value)| value.is_some())
        .filter_map(|(name, _)| name.to_str())
        .filter(|name| {
            // An uppercase-only name is unaffected by the up-casing, and a name
            // that is not a shell identifier cannot be exported at all.
            name.contains(|c: char| c.is_ascii_lowercase())
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    let mut prologue = String::from(BUSYBOX_ENV);
    if body.contains("/tmp") {
        prologue.push_str("[ -d /tmp ] || mkdir /tmp 2>/dev/null; ");
    }
    for name in names {
        let upper = name.to_ascii_uppercase();
        prologue.push_str(&format!("export {name}=\"${{{name}-${upper}}}\"; "));
    }
    prologue
}

const BUSYBOX_ENV: &str = "export BB_OVERRIDE_APPLETS=\"${BB_OVERRIDE_APPLETS-;ping}\" \
     TMPDIR=\"${TMPDIR-${TMP:-$TEMP}}\"; ";

#[cfg(target_os = "macos")]
fn sbpl_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn push_write_rule(rules: &mut Vec<String>, path: &Path) {
    let path = sbpl_escape(&path.to_string_lossy());
    let rule = format!("(allow file-write* (subpath \"{path}\"))");
    if !rules.iter().any(|existing| existing == &rule) {
        rules.push(rule);
    }
}

#[cfg(target_os = "macos")]
fn jail_profile(jail: &ScriptJail, home: &Path) -> String {
    let mut rules = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        "(allow network* (local unix))".to_string(),
        "(deny file-write*)".to_string(),
    ];
    if !jail.network {
        rules.insert(2, "(deny network*)".to_string());
    }

    for path in [
        Path::new("/tmp"),
        Path::new("/private/tmp"),
        Path::new("/dev"),
    ] {
        push_write_rule(&mut rules, path);
    }
    for path in [&jail.package_dir, home] {
        push_write_rule(&mut rules, path);
    }
    for path in &jail.write_paths {
        push_write_rule(&mut rules, path);
    }
    for path in [&jail.package_dir, home] {
        if let Ok(canonical) = path.canonicalize() {
            push_write_rule(&mut rules, &canonical);
        }
    }
    for path in &jail.write_paths {
        if let Ok(canonical) = path.canonicalize() {
            push_write_rule(&mut rules, &canonical);
        }
    }
    rules.join("\n")
}

#[cfg(target_os = "macos")]
fn jailed_shell_command(
    settings: &ScriptSettings,
    jail: &ScriptJail,
    home: &Path,
) -> tokio::process::Command {
    // Same shell resolution as the unjailed path, just re-hosted under
    // `sandbox-exec`. The body is appended by the caller, as for `shell_command`.
    let aube_util::ScriptShell { program, args, .. } = resolve_shell(settings);
    let profile = jail_profile(jail, home);
    let mut cmd = tokio::process::Command::new("sandbox-exec");
    cmd.arg("-p").arg(profile).arg("--").arg(program).args(args);
    apply_script_settings_env(&mut cmd, settings);
    // Matches the unjailed path — see `shell_command`.
    cmd.kill_on_drop(true);
    cmd
}

#[cfg(target_os = "linux")]
fn jailed_shell_command(
    settings: &ScriptSettings,
    jail: &ScriptJail,
    home: &Path,
) -> tokio::process::Command {
    let mut cmd = shell_command(settings);
    let jail = jail.clone();
    let home = home.to_path_buf();
    unsafe {
        cmd.pre_exec(move || {
            linux_jail::apply_landlock(&jail, &home).map_err(std::io::Error::other)?;
            if !jail.network {
                linux_jail::apply_seccomp_net_filter().map_err(std::io::Error::other)?;
            }
            Ok(())
        });
    }
    cmd
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn jailed_shell_command(
    settings: &ScriptSettings,
    _jail: &ScriptJail,
    _home: &Path,
) -> tokio::process::Command {
    shell_command(settings)
}

/// Shell-quote one arg for safe splicing into a shell command line.
///
/// Used by `aube run <script> -- args`. Args get joined into the
/// script string, then sh -c or cmd /c reparses the whole thing. If
/// user arg contains $, backticks, ;, |, &, (, ), etc, the shell
/// interprets those as metacharacters. That is shell injection.
/// `aube run echo 'hello; rm -rf ~'` would run two commands. Same
/// issue npm had pre-2016. Quote each arg so shell treats it as one
/// literal token.
///
/// Unix: wrap in single quotes. sh treats interior of '...' as pure
/// literal with one exception, embedded single quote. Handle that
/// with the standard '\'' escape trick: close the single-quoted
/// string, emit an escaped quote, reopen. Works in every POSIX sh.
///
/// Windows cmd.exe: wrap in double quotes. cmd interprets many
/// metachars even inside double quotes, but CreateProcessW hands the
/// string to our spawn_shell that uses `/d /s /c "..."`, the outer
/// quotes get stripped per /s rule and the content runs. Escape
/// interior " and backslash per CommandLineToArgvW. Full cmd.exe
/// metachar caret-escaping is a rabbit hole, so this is best-effort,
/// works for the common cases, matches what node's shell-quote does.
///
/// The dialect follows the RESOLVED shell, not the target platform: on Windows
/// an embedder can replace the default with a POSIX shell, and cmd-quoting an
/// arg a POSIX shell then reparses corrupts it — `%` doubles to `%%`, while a
/// `$var` or a backtick command substitution stays live inside the double
/// quotes cmd-quoting emits instead of arriving as the literal the user typed.
/// Both dialects are compiled on every platform so each stays testable.
pub fn shell_quote_arg(arg: &str) -> String {
    shell_quote_arg_with_settings(arg, &script_settings())
}

fn shell_quote_arg_with_settings(arg: &str, settings: &ScriptSettings) -> String {
    if is_cmd_program(&resolve_shell(settings).program) {
        quote_cmd(arg)
    } else {
        quote_posix(arg)
    }
}

/// Does this program name invoke `cmd.exe`? Mirrors npm's
/// `/(?:^|\\)cmd(?:\.exe)?$/i`, so a user `script-shell` of `bash` selects
/// POSIX quoting while an explicit `cmd` still selects cmd quoting. Splits on
/// both separators by hand rather than using `Path::file_name`, which does not
/// treat `\` as one off Windows — a Windows path reaching this on any host
/// (a settings snapshot in a test, a cross-platform fixture) must still resolve
/// to its last component.
pub fn is_cmd_program(program: &Path) -> bool {
    let Some(path) = program.to_str() else {
        return false;
    };
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("cmd.exe")
}

fn quote_posix(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn quote_cmd(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes: usize = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            // cmd.exe expands %VAR% even inside double quotes.
            // Outer `/s /c "..."` only strips the outermost
            // quote pair, the shell still runs env expansion
            // on the body. Argument like `%COMSPEC%` would
            // otherwise get replaced with the shell path
            // before the child saw it. Double the percent so
            // cmd passes a literal `%` through. Full
            // caret-escaping of `^ & | < > ( )` is a deeper
            // rabbit hole, this handles the common injection
            // vector.
            '%' => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("%%");
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Translate child ExitStatus to a parent exit code.
///
/// On Unix a signal-killed child has None from .code(). Old code
/// collapsed that to 1. That loses signal identity: SIGKILL (OOM
/// killer, exit 137), SIGSEGV (139), Ctrl-C (130) all look like
/// plain exit 1. CI pipelines watching for 137 to detect OOM cannot
/// distinguish it from a normal script error anymore. Bash convention
/// is 128 + signum, match that.
///
/// Windows has no signal concept so .code() is always Some, the
/// fallback 1 is dead code there but keeps the function total.
pub fn exit_code_from_status(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// User agent string exported to lifecycle scripts as
/// `npm_config_user_agent`. Mirrors pnpm's format
/// (`<name>/<version> <os> <arch>`) so dep build scripts that sniff
/// the env var to detect the running PM (e.g. `husky`,
/// `unrs-resolver`) recognize aube without falling back to npm-mode.
/// OS/arch use Node's `process.platform` / `process.arch` vocabulary
/// (`darwin`/`linux`/`win32`, `x64`/`arm64`), not Rust's native
/// `std::env::consts::{OS,ARCH}` values, so tools that parse the full
/// UA string identify the platform the same way npm/yarn/pnpm do.
///
/// The product token defaults to the compile-time
/// [`Embedder::user_agent`](aube_util::identity::Embedder::user_agent)
/// (`aube/<version>` for standalone aube). A lifecycle-specific token set on
/// the engine context's `lifecycle_user_agent_product` outranks it — that
/// token is genuinely runtime (an embedder advertises the served PM's role
/// plus the project's *resolved* node version, which can't be a compile-time
/// literal), and it exists exactly for this export so postinstall sniffers see
/// it while the const identity governs everything else.
pub fn aube_user_agent() -> String {
    let product = aube_util::engine_context()
        .lifecycle_user_agent_product
        .clone()
        .unwrap_or_else(|| aube_util::embedder().user_agent.to_owned());
    format!("{product} {} {}", node_platform(), node_arch())
}

fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn node_arch() -> &'static str {
    // Mappings from Rust's `std::env::consts::ARCH` to Node's
    // `process.arch`. Common arches first; the rare ones at the bottom
    // exist so the test below stays a real guarantee on every host
    // Rust ships, not just x64/arm64. Pass-through covers `arm`,
    // `mips`, `riscv64`, `s390x` — those tokens match between the two
    // vocabularies.
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "powerpc" => "ppc",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        other => other,
    }
}

fn apply_script_settings_env(cmd: &mut tokio::process::Command, settings: &ScriptSettings) {
    // Strip credentials that aube itself owns before we spawn any
    // lifecycle script. AUBE_AUTH_TOKEN is aube's own registry login
    // token. No transitive postinstall has any business reading it.
    // NPM_TOKEN and NODE_AUTH_TOKEN stay untouched because release
    // flows ("npm publish" in a postpublish script) genuinely need
    // them. Matches what pnpm does today.
    cmd.env_remove("AUBE_AUTH_TOKEN");
    // pnpm parity: every lifecycle script gets `npm_config_user_agent`
    // so dep postinstalls can detect the running PM. Set here (not at
    // spawn time) so it flows through both the jailed and the
    // non-jailed paths.
    cmd.env("npm_config_user_agent", aube_user_agent());
    // pnpm parity: lifecycle scripts get `npm_config_registry` set to the
    // resolved default registry, matching the `aube run` script-spawn
    // path so install postinstalls and `run` scripts see the same value.
    if let Some(registry) = settings.registry.as_deref() {
        cmd.env("npm_config_registry", registry);
    }
    // `npm_execpath`: the package-manager binary that drove the script.
    // Tools (and pnpm's own `$npm_execpath run …` postinstalls) read it
    // to re-invoke the *same* PM. `current_exe()` is the aube binary;
    // ignore the rare resolution failure rather than abort the script.
    // Reused below for `AUBE_NODE_GYP_EXE` (same binary), so resolve once.
    let aube_exe = std::env::current_exe().ok();
    if let Some(exe) = aube_exe.as_deref() {
        cmd.env("npm_execpath", exe);
    }
    // `npm_node_execpath` / `NODE`: the node binaries scripts should use
    // — the switched runtime's node, or the ambient `node` on PATH. `NODE`
    // is the program a script re-spawns (a wrapper's shim); the execpath
    // is the *real* binary node-gyp reads for Node's install prefix. They
    // coincide unless a wrapping embedder split them. Set here (not at
    // spawn) so they survive the jail's `env_clear`.
    let node_execpath = settings
        .node_execpath
        .as_deref()
        .or(settings.node_program.as_deref());
    if let Some(execpath) = node_execpath {
        cmd.env("npm_node_execpath", execpath);
    }
    if let Some(node) = settings.node_program.as_deref().or(node_execpath) {
        cmd.env("NODE", node);
    }
    // `npm_command`: the top-level PM command (run-script / install / …).
    if let Some(command) = settings.command.as_deref() {
        cmd.env("npm_command", command);
    }
    // `npm_config_node_gyp`: path to a runnable node-gyp. npm/pnpm bundle
    // node-gyp and point this at its `bin/node-gyp.js`; aube hands out a
    // lazy shim that resolves the bootstrapped node-gyp on first use. The
    // shim trampolines back into aube via `AUBE_NODE_GYP_EXE`, so always
    // stamp the running aube — it must be a real aube that implements
    // `__node-gyp-bootstrap`, never an inherited/user-set value (which
    // could be stale or wrong). `aube run` stamps the same value at its
    // own spawn site; keeping both unconditional holds the two paths in
    // lockstep. `AUBE_NODE_GYP_PROJECT_DIR` pins the project whose settings
    // the bootstrap goes by; the shim falls back to its own cwd when it
    // is absent, which for a dep hook would be the dep's package dir.
    if let Some(node_gyp_js) = settings.node_gyp_js.as_deref() {
        cmd.env("npm_config_node_gyp", node_gyp_js);
        if let Some(exe) = aube_exe.as_deref() {
            cmd.env("AUBE_NODE_GYP_EXE", exe);
        }
        if let Some(project_dir) = settings.node_gyp_project_dir.as_deref() {
            cmd.env("AUBE_NODE_GYP_PROJECT_DIR", project_dir);
        }
    }
    if let Some(node_options) = settings.node_options.as_deref() {
        cmd.env("NODE_OPTIONS", node_options);
    }
    if let Some(unsafe_perm) = settings.unsafe_perm {
        cmd.env(
            "npm_config_unsafe_perm",
            if unsafe_perm { "true" } else { "false" },
        );
    }
    if settings.shell_emulator {
        cmd.env("npm_config_shell_emulator", "true");
    }
    // Proxy passthrough. aube already resolved a proxy for its own
    // registry traffic and forwards it to scripts as `npm_config_proxy`,
    // but Node's built-in `fetch`/`http`/`https` only read the standard
    // `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY` vars, and only when
    // `NODE_USE_ENV_PROXY=1` is set (Node 24+). Stamp all four so a
    // dependency's install script hits the same proxy aube does. The
    // address can hold a login, so a jailed script without the network
    // loses them again (`jail_env::fit_to_jail`). Skip
    // the whole block when no proxy is configured — no reason to flip
    // Node's experimental env-proxy flag (which warns on Node 24) for a
    // direct connection. Use the plain env var, never
    // `NODE_OPTIONS=--use-env-proxy`: Node < 24 rejects that unknown
    // flag and refuses to start, breaking installs; the plain var is
    // silently ignored there instead. Set after `env_clear` (like `NODE`
    // above) so it survives the jail.
    if settings.http_proxy.is_some() || settings.https_proxy.is_some() {
        if let Some(https) = settings.https_proxy.as_deref() {
            cmd.env("HTTPS_PROXY", https);
        }
        if let Some(http) = settings.http_proxy.as_deref() {
            cmd.env("HTTP_PROXY", http);
        }
        if let Some(no_proxy) = settings.no_proxy.as_deref() {
            cmd.env("NO_PROXY", no_proxy);
        }
        cmd.env("NODE_USE_ENV_PROXY", "1");
    }
    // Embedder-contributed env, applied last (after `env_clear`, so it
    // survives the jail) and after every aube-set var, so a wrapping
    // host has the final say. `NODE_OPTIONS` is not among these — it is
    // folded into `settings.node_options` upstream to preserve the
    // user's value.
    for (key, value) in &settings.extra_env {
        cmd.env(key, value);
    }
    // `env_overlay` is the embedder seam the host populates through
    // `EngineContext`; it lands after `extra_env` so a host driving both
    // seams gets one deterministic winner.
    for (key, value) in &settings.env_overlay {
        cmd.env(key, value);
    }
}

/// Prepend `prepends` (in order) ahead of `existing`, joined with the
/// platform PATH separator. Pure so it's unit-testable without a spawn;
/// used to compose the embedder's `path_prepends` onto a lifecycle
/// script's PATH (the shim dir lands first so a bare `node` in a build
/// script resolves to the embedder's augmented runtime).
fn compose_overlay_path(prepends: &[PathBuf], existing: &std::ffi::OsStr) -> std::ffi::OsString {
    if prepends.is_empty() {
        return existing.to_owned();
    }
    let mut entries: Vec<PathBuf> = prepends.to_vec();
    entries.extend(std::env::split_paths(existing));
    std::env::join_paths(entries).unwrap_or_else(|_| existing.to_owned())
}

/// Apply the manifest-derived `npm_package_*` env (name, version,
/// absolute `npm_package_json` path, and the deep-flattened
/// `engines`/`config`/`bin`) plus `npm_lifecycle_script` (the raw
/// script body) to a lifecycle or `aube run` command. Call last so the
/// values land *after* any jail `env_clear`. `script_dir` is the
/// directory the script runs in, whose `package.json` is the manifest
/// being executed; `lifecycle_script` is the raw script body exported
/// as `npm_lifecycle_script`.
///
/// pnpm rebuilds the `npm_package_*` namespace per package: it drops
/// every inherited `npm_package_*` key and stamps only the running
/// manifest's allowlist. We mirror that — scrub first, then re-stamp —
/// so a script never sees a parent/sibling package's fields (verified
/// against pnpm 11.5). Without the scrub, non-allowlisted inherited
/// keys (e.g. an outer `npm run`'s `npm_package_description`) would
/// leak through on the unjailed path and break allowlist parity. On
/// the jailed path the prior `env_clear` already dropped them, so the
/// scrub is a harmless no-op there.
pub fn apply_npm_manifest_env(
    cmd: &mut tokio::process::Command,
    manifest: &PackageJson,
    script_dir: &Path,
    lifecycle_script: &str,
) {
    let stamps = manifest.npm_package_env();
    let mut stamped: Vec<&str> = stamps.iter().map(|(key, _)| key.as_str()).collect();
    stamped.push("npm_package_json");
    for key in inherited_package_env(std::env::vars_os().map(|(key, _)| key), &stamped) {
        cmd.env_remove(key);
    }
    cmd.env("npm_lifecycle_script", lifecycle_script);
    cmd.env("npm_package_json", script_dir.join("package.json"));
    for (key, value) in stamps {
        cmd.env(key, value);
    }
}

/// The inherited `npm_package_*` names to scrub. Windows names are
/// case-insensitive, and a script that busybox ran hands its children the
/// capitalized spelling of each one, so there the prefix matches in any case.
/// A name in `stamped` is left alone: on Windows a removal and a later set of
/// one name share a single entry in the command's environment, spelled as the
/// first of them, and the busybox prologue re-binds that spelling, so the stamp
/// has to be the first.
fn inherited_package_env<'a>(
    inherited: impl IntoIterator<Item = std::ffi::OsString> + 'a,
    stamped: &'a [&'a str],
) -> impl Iterator<Item = String> + 'a {
    inherited.into_iter().filter_map(move |key| {
        let key = key.to_str()?.to_string();
        let prefixed = key
            .get(..12)
            .is_some_and(|head| same_name(head, "npm_package_"));
        (prefixed && !stamped.iter().any(|stamp| same_name(stamp, &key))).then_some(key)
    })
}

/// Whether two spellings name one variable: on Windows in any case.
fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn jail_home(package_dir: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    package_dir.hash(&mut hasher);
    let hash = hasher.finish();
    let name = package_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("package")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    std::env::temp_dir()
        // Brand-scoped: the jail root is a real directory under the system temp
        // dir, so an embedder must not have the engine's brand in it.
        .join(format!("{}-jail", aube_util::prog()))
        .join(std::process::id().to_string())
        .join(format!("{name}-{hash:016x}"))
}

fn apply_jail_env(
    cmd: &mut tokio::process::Command,
    path_env: &std::ffi::OsStr,
    home: &Path,
    project_root: &Path,
    manifest: &PackageJson,
    script_name: &str,
    extra_env: &[String],
) {
    cmd.env_clear();
    cmd.env("PATH", path_env)
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("TMP", home)
        .env("TEMP", home)
        // `run_script` stamps this before entering the jail, but `env_clear`
        // removes it. Restore the outer project so the lazy node-gyp shim
        // inherits the right registry/auth and bootstrap-lock context.
        // `apply_script_settings_env` runs after this and intentionally lets
        // an embedder's `extra_env` override the default.
        .env("AUBE_NODE_GYP_PROJECT_DIR", project_root)
        .env("npm_lifecycle_event", script_name);
    if std::env::var_os("INIT_CWD").is_none() {
        cmd.env("INIT_CWD", project_root);
    }
    if let Some(ref name) = manifest.name {
        cmd.env("npm_package_name", name);
    }
    if let Some(ref version) = manifest.version {
        cmd.env("npm_package_version", version);
    }
    for (key, val) in std::env::vars_os() {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        if let Some(name) = jail_env::inherited_name(key_str, &val, extra_env) {
            cmd.env(name, val);
        }
    }
}

/// A lifecycle script a package manager runs on its own, outside `run`.
/// A project's install-time hooks and the stage lists below are pnpm's
/// (`exec/lifecycle`'s `PROJECT_LIFECYCLE_STAGES` and friends).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleHook {
    PreInstall,
    Install,
    PostInstall,
    Prepublish,
    PrePrepare,
    Prepare,
    PostPrepare,
    PreUninstall,
    Uninstall,
    PostUninstall,
}

impl LifecycleHook {
    pub fn script_name(self) -> &'static str {
        match self {
            Self::PreInstall => "preinstall",
            Self::Install => "install",
            Self::PostInstall => "postinstall",
            Self::Prepublish => "prepublish",
            Self::PrePrepare => "preprepare",
            Self::Prepare => "prepare",
            Self::PostPrepare => "postprepare",
            Self::PreUninstall => "preuninstall",
            Self::Uninstall => "uninstall",
            Self::PostUninstall => "postuninstall",
        }
    }
}

/// Dependency lifecycle hooks, in the order aube runs them for each
/// allowlisted package. `prepare` is intentionally omitted — it's meant
/// for the root package and git-dep preparation, not installed tarballs.
pub const DEP_LIFECYCLE_HOOKS: [LifecycleHook; 3] = [
    LifecycleHook::PreInstall,
    LifecycleHook::Install,
    LifecycleHook::PostInstall,
];

/// What a full install runs for each project (the root and every
/// workspace member), in order, once its dependencies are linked.
pub const PROJECT_LIFECYCLE_HOOKS: [LifecycleHook; 6] = [
    LifecycleHook::PreInstall,
    LifecycleHook::Install,
    LifecycleHook::PostInstall,
    LifecycleHook::PrePrepare,
    LifecycleHook::Prepare,
    LifecycleHook::PostPrepare,
];

/// npm's root scripts after a bare `npm install` / `npm ci`
/// (`lib/commands/install.js`), whatever the dependency selection.
pub const NPM_PROJECT_HOOKS: [LifecycleHook; 7] = [
    LifecycleHook::PreInstall,
    LifecycleHook::Install,
    LifecycleHook::PostInstall,
    LifecycleHook::Prepublish,
    LifecycleHook::PrePrepare,
    LifecycleHook::Prepare,
    LifecycleHook::PostPrepare,
];

/// npm's scripts for a linked workspace member during that install, in
/// Arborist's build order (`arborist/rebuild.js`): `prepublish` and the
/// rest of the `prepare` family stay with the root.
pub const NPM_MEMBER_HOOKS: [LifecycleHook; 4] = [
    LifecycleHook::PreInstall,
    LifecycleHook::Prepare,
    LifecycleHook::Install,
    LifecycleHook::PostInstall,
];

/// The project stages of an install that leaves devDependencies out
/// (`--prod`): the `prepare` family is a development step, so it is dropped.
pub const PROJECT_INSTALL_HOOKS: [LifecycleHook; 3] = DEP_LIFECYCLE_HOOKS;

/// What pnpm's `rebuild` runs for each project up to pnpm 11.
pub const PNPM_REBUILD_HOOKS: [LifecycleHook; 5] = [
    LifecycleHook::PreInstall,
    LifecycleHook::Install,
    LifecycleHook::PostInstall,
    LifecycleHook::Prepublish,
    LifecycleHook::Prepare,
];

/// What `remove` runs in each project losing a dependency, before anything
/// is unlinked.
pub const PRE_UNINSTALL_HOOKS: [LifecycleHook; 2] =
    [LifecycleHook::PreUninstall, LifecycleHook::Uninstall];

/// What `remove` runs in each project losing a dependency, after unlinking.
pub const POST_UNINSTALL_HOOKS: [LifecycleHook; 1] = [LifecycleHook::PostUninstall];

/// Holds the real stderr fd saved before `aube` redirects fd 2 to
/// `/dev/null` under `--silent`. Child processes spawned through
/// `child_stderr()` get a fresh dup of this fd so their stderr still
/// reaches the user's terminal — `--silent` only silences aube's own
/// output, not the scripts / binaries it invokes (matches `pnpm
/// --loglevel silent`). A value of `-1` means silent mode is off and
/// children should inherit stderr normally.
#[cfg(unix)]
static SAVED_STDERR_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Called once by `aube` after it saves + redirects fd 2. Passing
/// the caller-owned saved fd here means child processes spawned via
/// `child_stderr()` will write to the real terminal stderr instead of
/// `/dev/null`.
#[cfg(unix)]
pub fn set_saved_stderr_fd(fd: std::os::fd::RawFd) {
    SAVED_STDERR_FD.store(fd, std::sync::atomic::Ordering::SeqCst);
}

/// Windows has no equivalent fd-based silencing plumbing: aube's
/// `SilentStderrGuard` is `libc::dup`/`libc::dup2` on fd 2, and those
/// calls are gated to unix in `aube`. The stub keeps the public
/// API shape identical so call sites compile unchanged.
#[cfg(not(unix))]
pub fn set_saved_stderr_fd(_fd: i32) {}

/// Returns a `Stdio` suitable for a child process's stderr. When silent
/// mode is active, this dups the saved real-stderr fd so the child
/// bypasses the `/dev/null` redirect on fd 2. Otherwise returns
/// `Stdio::inherit()`.
#[cfg(unix)]
pub fn child_stderr() -> std::process::Stdio {
    let fd = SAVED_STDERR_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd < 0 {
        return std::process::Stdio::inherit();
    }
    // SAFETY: `fd` was registered by `set_saved_stderr_fd` from a live
    // `dup` that `aube`'s `SilentStderrGuard` keeps open for the
    // duration of main. `BorrowedFd` only borrows, so this does not
    // transfer ownership.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    match borrowed.try_clone_to_owned() {
        Ok(owned) => std::process::Stdio::from(owned),
        Err(_) => std::process::Stdio::inherit(),
    }
}

#[cfg(not(unix))]
pub fn child_stderr() -> std::process::Stdio {
    std::process::Stdio::inherit()
}

/// Write `line` plus a newline to the parent's real stderr. Used by
/// the recursive-run output multiplexer, which pipes child stderr
/// through aube and re-emits each line with a `<package>: ` prefix —
/// `eprintln!` writes to fd 2, which `SilentStderrGuard` has redirected
/// to `/dev/null` under `--silent`, so child stderr would otherwise be
/// silently swallowed in `--silent --parallel` mode. Routes through the
/// saved real-stderr fd when silent mode is active, fd 2 otherwise.
///
/// `write_all` of a pre-built `<line>\n` buffer issues a single short
/// write to the kernel; on TTYs and pipes the kernel's `PIPE_BUF`
/// (= 4096+ on every supported unix) atomicity keeps lines from
/// concurrent pump tasks intact without explicit locking. The dup
/// happens per line so we don't share a long-lived `File` handle that
/// would need its own lock — a duplicate `write` syscall pair is
/// cheaper than an `Arc<Mutex<File>>` and correct under concurrency.
#[cfg(unix)]
pub fn write_line_to_real_stderr(line: &str) {
    use std::io::Write;
    let saved = SAVED_STDERR_FD.load(std::sync::atomic::Ordering::SeqCst);
    let fd = if saved >= 0 { saved } else { 2 };
    // SAFETY: `fd` is either the saved real-stderr fd (kept live by
    // `SilentStderrGuard` for the duration of main) or fd 2 (always
    // open). `BorrowedFd` only borrows; ownership stays with the
    // saved-fd / std-stream side and `try_clone_to_owned` issues a
    // `dup` so dropping the resulting `File` does not close fd 2 or
    // the saved fd.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    let Ok(owned) = borrowed.try_clone_to_owned() else {
        return;
    };
    let mut file = nub_output::Waiting(std::fs::File::from(owned));
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    let _ = file.write_all(buf.as_bytes());
}

#[cfg(not(unix))]
pub fn write_line_to_real_stderr(line: &str) {
    nub_output::eprintln!("{line}");
}

/// Spawn `cmd`, wait for it, and on Windows attach the shell to a
/// kill-on-job-close job object so an aborted lifecycle script reaps
/// its full descendant tree instead of leaving orphans behind.
///
/// `kill_on_drop(true)` on the parent `Command` (set by
/// [`spawn_shell_with_settings`]) covers `TerminateProcess` /
/// `SIGKILL` on the direct shell. That alone is enough on Unix
/// because most build tooling handles the parent dying — and the
/// shell itself is the foreground process for the subscript pipeline.
/// On Windows the shell's grandchildren (`node-gyp` → `MSBuild` →
/// `node`) are *not* part of the shell's job by default, so killing
/// the shell leaves them running detached. Discussion #654 is the
/// in-the-wild bug: `aube add --global` failed, aube exited, and
/// node/MSBuild kept writing to the console.
///
/// We mitigate by spawning, then assigning the child process handle
/// to a job created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The
/// `_job` binding's `Drop` (called when this future returns, panics,
/// or is aborted) closes the last job handle, and the kernel kills
/// every assigned process — including everything the shell has
/// spawned by that point. There is a microscopic race between spawn
/// and `AssignProcessToJobObject`, but the shell does not have time
/// to spawn anything in that window; the `tokio::process::Child`
/// returns control to us synchronously after `CreateProcessW`
/// returns.
///
/// Job-object failures are fail-open: restricted Windows environments
/// (nested-job parents, container policy, handle quota) can refuse
/// either `CreateJobObjectW` or `AssignProcessToJobObject`. In those
/// cases we surface a `WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE`
/// warning and run the script anyway — degrading to the
/// `kill_on_drop`-only path that aube used before this fix. Failing
/// closed would block lifecycle scripts entirely on those hosts,
/// which is a worse regression than the orphaning we're trying to
/// avoid.
async fn run_command_killing_descendants(
    mut cmd: tokio::process::Command,
    script_name: &str,
) -> Result<std::process::ExitStatus, Error> {
    let output_reporter = script_settings_state().output_reporter;
    if output_reporter.is_some() {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }
    // Dependencies' scripts run side by side, and any of them may leave a daemon.
    nub_given_files::only(cmd.as_std_mut());
    let mut child = nub_given_files::start(|| cmd.spawn())
        .map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    #[cfg(windows)]
    let _job = match windows_job::JobObject::new() {
        Ok(job) => {
            // raw_handle() returns None only if the child has already
            // been reaped, which can't happen between spawn() and the
            // very next line.
            if let Some(handle) = child.raw_handle()
                && let Err(err) = job.assign(handle)
            {
                // Realistic causes: parent job created without
                // JOB_OBJECT_LIMIT_BREAKAWAY_OK (pre-Win8 nested-job
                // restrictions, enterprise policy), or the shell
                // already exited. In either case the kill-tree
                // guarantee is gone — log loud enough that CI logs
                // pick it up.
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE,
                    "windows: AssignProcessToJobObject failed for `{script_name}` shell ({err}); \
                     grandchildren may be orphaned if the script is aborted"
                );
            }
            Some(job)
        }
        Err(err) => {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE,
                "windows: CreateJobObjectW failed for `{script_name}` shell ({err}); \
                 running without orphan-reaping — grandchildren may leak if aborted"
            );
            None
        }
    };
    let Some(reporter) = output_reporter else {
        return child
            .wait()
            .await
            .map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()));
    };
    let stdout = child.stdout.take().ok_or_else(|| {
        Error::Spawn(
            script_name.to_string(),
            "failed to capture lifecycle stdout".to_string(),
        )
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        Error::Spawn(
            script_name.to_string(),
            "failed to capture lifecycle stderr".to_string(),
        )
    })?;
    let (status, stdout_result, stderr_result) = tokio::join!(
        child.wait(),
        report_script_output(stdout, ScriptOutputStream::Stdout, reporter.clone()),
        report_script_output(stderr, ScriptOutputStream::Stderr, reporter),
    );
    stdout_result.map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    stderr_result.map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    status.map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))
}

async fn report_script_output<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    stream: ScriptOutputStream,
    reporter: std::sync::Arc<dyn ScriptOutputReporter>,
) -> std::io::Result<()> {
    let mut reader = tokio::io::BufReader::new(reader);
    let mut buffer = Vec::new();
    let mut continued_record = false;
    loop {
        buffer.clear();
        let mut limited = (&mut reader).take(MAX_SCRIPT_OUTPUT_RECORD_BYTES as u64);
        if limited.read_until(b'\n', &mut buffer).await? == 0 {
            return Ok(());
        }
        let record_terminated = buffer.last() == Some(&b'\n');
        if record_terminated {
            buffer.pop();
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
        }
        if !(continued_record && record_terminated && buffer.is_empty()) {
            reporter.report(stream, String::from_utf8_lossy(&buffer).into_owned());
        }
        continued_record = !record_terminated;
    }
}

#[cfg(test)]
mod script_output_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[derive(Default)]
    struct RecordingReporter(std::sync::Mutex<Vec<String>>);

    impl ScriptOutputReporter for RecordingReporter {
        fn report(&self, _stream: ScriptOutputStream, line: String) {
            self.0.lock().unwrap().push(line);
        }
    }

    #[tokio::test]
    async fn unterminated_output_is_reported_in_bounded_chunks() {
        let reporter = std::sync::Arc::new(RecordingReporter::default());
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut output = vec![b'x'; MAX_SCRIPT_OUTPUT_RECORD_BYTES * 2 + 17];
        output.extend_from_slice(b"\nnext\n");
        let write = tokio::spawn(async move {
            writer.write_all(&output).await.unwrap();
        });

        report_script_output(reader, ScriptOutputStream::Stdout, reporter.clone())
            .await
            .unwrap();
        write.await.unwrap();

        let messages = reporter.0.lock().unwrap();
        assert_eq!(
            messages.iter().map(String::len).collect::<Vec<_>>(),
            [
                MAX_SCRIPT_OUTPUT_RECORD_BYTES,
                MAX_SCRIPT_OUTPUT_RECORD_BYTES,
                17,
                4,
            ]
        );
        assert_eq!(messages.last().map(String::as_str), Some("next"));
    }
}

/// Run a single npm-style script line through `sh -c` with the usual
/// environment (`$PATH` extended with `node_modules/.bin`, `INIT_CWD`,
/// `npm_lifecycle_event`, `npm_package_name`, `npm_package_version`).
///
/// `extra_bin_dirs` are prepended to `PATH` in order, *before* the
/// project-level `.bin`. Dep lifecycle scripts pass the dep's own
/// sibling `node_modules/.bin/` so transitive binaries (e.g.
/// `prebuild-install`, `node-gyp`) declared in the dep's
/// `dependencies` are reachable, optionally followed by aube-owned
/// tool dirs (e.g. the bootstrapped node-gyp). Root scripts pass
/// `&[]` — their transitive bins are already hoisted into the
/// project-level `.bin`.
///
/// `env` is set over everything but the manifest's own variables.
///
/// Inherits stdio from the parent so the user sees script output live, unless
/// an embedding host installed a [`ScriptOutputReporter`].
/// Returns Err on non-zero exit so install fails fast if a lifecycle
/// script breaks, matching pnpm.
#[allow(clippy::too_many_arguments)]
pub async fn run_script(
    script_dir: &Path,
    project_root: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    script_name: &str,
    script_cmd: &str,
    extra_bin_dirs: &[&Path],
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    jail: Option<&ScriptJail>,
) -> Result<(), Error> {
    // Per-script diag span. Tags the package name (when present) and the
    // script name so the analyzer can attribute postinstall / preinstall /
    // build cost to the exact lifecycle entry rather than the aggregate
    // `dep_lifecycle` phase total.
    let _diag = aube_util::diag::Span::new(aube_util::diag::Category::Script, "run_script")
        .with_meta_fn(|| {
            let pkg = manifest.name.as_deref().unwrap_or("(root)");
            format!(
                r#"{{"pkg":{},"script":{}}}"#,
                aube_util::diag::jstr(pkg),
                aube_util::diag::jstr(script_name)
            )
        });
    // PATH prepends (most-local-first): `extra_bin_dirs` in caller
    // order, then the project root's `<modules_dir>/.bin`. For root
    // scripts `script_dir == project_root` and `extra_bin_dirs` is
    // empty, which matches the old behavior. `modules_dir_name`
    // honors pnpm's `modulesDir` setting — defaults to
    // `"node_modules"` at the call site, but a workspace may have
    // configured something else.
    let project_bin = project_root.join(modules_dir_name).join(".bin");
    let state = script_settings_state();
    let settings = &state.settings;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut project_bins: Vec<PathBuf> = Vec::with_capacity(extra_bin_dirs.len() + 1);
    for dir in extra_bin_dirs {
        project_bins.push(dir.to_path_buf());
    }
    project_bins.push(project_bin);
    let mut entries = order_path_entries(
        project_bins,
        settings.node_bin_dir.as_deref(),
        state.node_bin_dir_precedes_project_bins,
    );
    entries.extend(std::env::split_paths(&path));
    let new_path = std::env::join_paths(entries).unwrap_or(path);

    // Embedder PATH prepends (e.g. nub's node-shim dir) lead the composed
    // PATH so a bare `node` in a build script hits the augmented runtime
    // before `extra_bin_dirs` / the project `.bin` / the system PATH. Flows
    // through both the jailed and non-jailed branches: `apply_jail_env`
    // re-applies this same `new_path` after its `env_clear()`.
    let new_path = compose_overlay_path(&settings.path_prepends, &new_path);
    let jail_home = jail.map(|j| jail_home(&j.package_dir));
    if let Some(home) = &jail_home {
        std::fs::create_dir_all(home)
            .map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    }
    let mut cmd = match (jail, jail_home.as_deref()) {
        (Some(jail), Some(home)) => jailed_shell_command(settings, jail, home),
        _ => shell_command(settings),
    };
    cmd.current_dir(script_dir)
        .stderr(child_stderr())
        .env("PATH", &new_path)
        .env("npm_lifecycle_event", script_name);

    // Pass INIT_CWD the way npm/pnpm do — the directory the user
    // invoked the package manager from, *not* the script's own cwd.
    // Native-module build tooling (node-gyp, prebuild-install, etc.)
    // reads INIT_CWD to locate the project root when caching binaries.
    // Preserve if already set by a parent aube invocation so nested
    // scripts see the outermost cwd.
    if std::env::var_os("INIT_CWD").is_none() {
        cmd.env("INIT_CWD", project_root);
    }

    if let (Some(jail), Some(home)) = (jail, jail_home.as_deref()) {
        apply_jail_env(
            &mut cmd,
            &new_path,
            home,
            project_root,
            manifest,
            script_name,
            &jail.env,
        );
        apply_script_settings_env(&mut cmd, settings);
        cmd.envs(jail.embedder_env.iter().map(|(name, value)| (name, value)));
        jail_env::fit_to_jail(cmd.as_std_mut(), jail);
    } else {
        // The lazy node-gyp shim needs the outer project for registry/auth
        // settings and bootstrap locking. The jailed branch restores this in
        // `apply_jail_env` after clearing the environment.
        cmd.env("AUBE_NODE_GYP_PROJECT_DIR", project_root);
    }
    cmd.envs(env.iter().map(|(key, value)| (key, value)));

    // npm-compat manifest env, applied last so it survives the jail's
    // `env_clear`: name/version/json plus the deep-flattened
    // engines/config/bin, and the raw script body (`npm_lifecycle_script`).
    apply_npm_manifest_env(&mut cmd, manifest, script_dir, script_cmd);
    if let Some((key, tokens)) = aube_util::tree_lock::env_for_scripts(&state.held_locks) {
        cmd.env(key, tokens);
    }
    // Never empty, so a pass over no directories still reads as begun.
    if let Some(dirs) = state.link_pass.clone().or_else(links_built_above) {
        let dirs: Vec<String> = dirs.into_iter().collect();
        cmd.env(link_pass_key(), format!("\n{}", dirs.join("\n")));
    }
    // Last, after every `env` call above: a casing-restoring shell's prologue is
    // derived from the environment on `cmd`.
    append_script_body(&mut cmd, settings, script_cmd);

    tracing::debug!("lifecycle: {script_name} → {script_cmd}");
    let status = run_command_killing_descendants(cmd, script_name).await?;

    if !status.success() {
        return Err(Error::NonZeroExit {
            script: script_name.to_string(),
            // Resolve the child's status to a concrete exit code so the
            // user sees a plain integer. On Unix a signal-killed child
            // (status.code() == None) renders as the bash-convention
            // 128 + signum rather than the misleading Rust `None`.
            code: exit_code_from_status(status),
        });
    }

    Ok(())
}

/// Run a process that does a part of the current install's own work, where a
/// script would run: it may pass the locks the install holds, its stderr
/// survives `--silent`, and it ends with the install.
pub async fn run_part_of_install(
    mut cmd: tokio::process::Command,
    name: &str,
) -> Result<std::process::ExitStatus, Error> {
    let state = script_settings_state();
    cmd.stderr(child_stderr()).kill_on_drop(true);
    cmd.envs(state.settings.checkout_env);
    if let Some((key, tokens)) = aube_util::tree_lock::env_for_scripts(&state.held_locks) {
        cmd.env(key, tokens);
    }
    run_command_killing_descendants(cmd, name).await
}

/// Run a lifecycle hook against the root package, if a script for it is
/// defined. Returns `Ok(false)` if the hook wasn't defined (no-op),
/// `Ok(true)` if it ran successfully.
///
/// The caller is responsible for gating on `--ignore-scripts`.
pub async fn run_root_hook(
    project_dir: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    hook: LifecycleHook,
) -> Result<bool, Error> {
    run_root_script_by_name(project_dir, modules_dir_name, manifest, hook.script_name()).await
}

/// Run a lifecycle hook of a WORKSPACE MEMBER. Spawns in `member_dir` with
/// the member's own manifest, and puts the `<modules_dir>/.bin` of the
/// member and of every ancestor directory on `PATH`, closest first — the
/// walk npm's run-script does for any script (`set-path.js` goes all the way
/// to the filesystem root, so a bin provided above the workspace root
/// counts too). A member's script routinely reaches for a bin that only the
/// root declares: puppeteer's `tools/eslint` runs `wireit`, a root
/// devDependency, from its `prepare`. With only the member's own `.bin` on
/// `PATH` that was a 127 on every install. `run_script` appends the root's
/// own `.bin` after the chain; that duplicate is inert.
///
/// `tool_dirs` go on `PATH` after the chain and before the root's `.bin`:
/// the embedder's lazy `node-gyp` shim above all, which npm provides to
/// every lifecycle script from its own bundled copy (`node-gyp-bin`). A
/// root `preinstall` that runs `node-gyp install` (theia) runs before any
/// dependency exists, so nothing but such a shim can satisfy it.
///
/// Returns `Ok(false)` if the script isn't defined. The caller gates on
/// `--ignore-scripts`.
pub async fn run_member_hook(
    member_dir: &Path,
    workspace_root: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    hook: LifecycleHook,
    tool_dirs: &[&Path],
) -> Result<bool, Error> {
    let name = hook.script_name();
    let Some(script_cmd) = manifest.scripts.get(name) else {
        return Ok(false);
    };
    let chain = member_bin_chain(member_dir, modules_dir_name);
    let extra: Vec<&Path> = chain
        .iter()
        .map(PathBuf::as_path)
        .chain(tool_dirs.iter().copied())
        .collect();
    run_script(
        member_dir,
        workspace_root,
        modules_dir_name,
        manifest,
        name,
        script_cmd,
        &extra,
        &[],
        None,
    )
    .await?;
    Ok(true)
}

/// The `.bin` directories a workspace member's script sees:
/// `<dir>/<modules_dir>/.bin` for the member's directory and every
/// ancestor up to the filesystem root, closest first. Exactly npm's walk
/// (`@npmcli/run-script` `set-path.js`), so a bin an enclosing project
/// provides above the workspace root resolves here as it does there.
fn member_bin_chain(member_dir: &Path, modules_dir_name: &str) -> Vec<PathBuf> {
    member_dir
        .ancestors()
        .map(|dir| dir.join(modules_dir_name).join(".bin"))
        .collect()
}

/// Run a named root-package script if it's defined. Used by commands
/// (pack, publish, version) that need to run lifecycle hooks outside
/// the install-focused [`LifecycleHook`] enum. Returns `Ok(false)` if
/// the script isn't defined.
///
/// The caller is responsible for gating on `--ignore-scripts`.
pub async fn run_root_script_by_name(
    project_dir: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    name: &str,
) -> Result<bool, Error> {
    let Some(script_cmd) = manifest.scripts.get(name) else {
        return Ok(false);
    };
    run_script(
        project_dir,
        project_dir,
        modules_dir_name,
        manifest,
        name,
        script_cmd,
        &[],
        &[],
        None,
    )
    .await?;
    Ok(true)
}

/// Single source of truth for the implicit `node-gyp rebuild`
/// fallback: returns `Some("node-gyp rebuild")` when the package ships
/// a `binding.gyp` at its root AND the manifest leaves both `install`
/// and `preinstall` empty (either one is the author's explicit
/// opt-out from the default) AND the manifest does not set
/// `"gypfile": false`.
///
/// `gypfile: false` is npm's opt-out for a package that carries a
/// `binding.gyp` for source builds but ships prebuilt binaries for
/// normal installs. The gate mirrors npm's `@npmcli/run-script`
/// (`lib/run-script-pkg.js`), whose condition is `!scripts.install &&
/// !scripts.preinstall && gypfile !== false && isNodeGypPackage(path)`.
/// Without it, `install` shelled out to `node-gyp rebuild` for packages
/// npm installs with no toolchain at all — `better-sqlite3` >= 13 is the
/// canonical case — so the install failed on any machine without Python
/// and a C++ compiler even though the package's own prebuilds load fine.
///
/// `has_binding_gyp` is passed by the caller so this helper is
/// agnostic to *how* presence was detected — the install pipeline
/// stats the materialized package dir, while `aube ignored-builds`
/// reads the store `PackageIndex` since the package may not be
/// linked into `node_modules` yet. Both paths must agree on the gate
/// condition, so they both go through this.
pub fn implicit_install_script(
    manifest: &PackageJson,
    has_binding_gyp: bool,
) -> Option<&'static str> {
    if !has_binding_gyp {
        return None;
    }
    if manifest.extra.get("gypfile").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    if manifest
        .scripts
        .contains_key(LifecycleHook::Install.script_name())
        || manifest
            .scripts
            .contains_key(LifecycleHook::PreInstall.script_name())
    {
        return None;
    }
    Some("node-gyp rebuild")
}

/// Default `install` command for a materialized dependency directory.
/// Thin wrapper around [`implicit_install_script`] that supplies
/// `has_binding_gyp` by stat'ing `<package_dir>/binding.gyp`.
pub fn default_install_script(package_dir: &Path, manifest: &PackageJson) -> Option<&'static str> {
    implicit_install_script(manifest, package_dir.join("binding.gyp").is_file())
}

/// True if [`run_dep_hook`] would actually execute something for this
/// package across any of the dependency lifecycle hooks. Callers use
/// this to skip fan-out work for packages that have nothing to run —
/// including the implicit `node-gyp rebuild` default.
pub fn has_dep_lifecycle_work(package_dir: &Path, manifest: &PackageJson) -> bool {
    if DEP_LIFECYCLE_HOOKS
        .iter()
        .any(|h| manifest.scripts.contains_key(h.script_name()))
    {
        return true;
    }
    default_install_script(package_dir, manifest).is_some()
}

/// Break any content-addressed-store hardlinks under a freshly
/// materialized package directory before a lifecycle script is allowed
/// to mutate it in place.
///
/// On a copy-on-write filesystem (APFS clonefile, btrfs/xfs FICLONE)
/// the linker reflinks store blobs into the package directory, so every
/// materialized file already has its own inode and an in-place write
/// touches only the project copy. On a hardlink filesystem (the
/// ext4/most-Linux/CI default) the linker hard-links the store blob
/// into the package directory instead: the materialized file *shares*
/// the store inode. A dependency's `install`/`postinstall` runs with
/// its `current_dir` set to this directory, and a build step that
/// rewrites a file in place (node-gyp emitting `build/Release/*.node`, a
/// postinstall patching its own sources) writes *through* the shared
/// inode and corrupts the machine-wide store blob — poisoning every
/// other project on the machine whose content hash matches.
///
/// This walks `package_dir` and, for every regular file whose hard-link
/// count is greater than one (i.e. it still shares an inode with the
/// store, or with a sibling project's materialized copy), replaces it
/// with a private copy on a fresh inode: copy the bytes to a sibling
/// temp file, restore the mode, then atomically rename it over the
/// original. After this the build script can only ever write to inodes
/// this project owns.
///
/// It is a deliberate no-op on reflink/copy filesystems: a reflinked or
/// copied file has `nlink == 1`, so the link count gate skips it and
/// behavior is byte-for-byte unchanged from before this pass existed.
/// The scope is one package directory — only the dep about to build —
/// never the whole store. Symlinks are left as-is (they are recreated
/// by the linker, not shared with the store) and directories are
/// recursed into. Errors are surfaced so a half-broken copy never
/// silently leaves a script writing through a live store link.
///
/// Cheap on the common path: the walk only `lstat`s each entry (Windows has
/// to open a file to count its links) and acts solely on the (few) files that
/// are still store-linked. The byte copy cost is bounded by the size of the one
/// package, and only paid on hardlink filesystems.
pub fn break_cas_hardlinks(package_dir: &Path) -> std::io::Result<()> {
    let mut stack = vec![aube_util::path::with_literal_names(package_dir).into_owned()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            // A missing dir is nothing to unshare; surface anything else.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            // `symlink_metadata` does not follow symlinks: a symlink's
            // own nlink is irrelevant (the linker recreates these; they
            // never share a store inode), and following it could walk
            // out of the package or deref a store path we must not edit.
            let meta = std::fs::symlink_metadata(&path)?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            // nlink == 1 means this file already owns its inode (reflink
            // or copy strategy, or already unshared): leave it untouched
            // so reflink/copy filesystems stay byte-for-byte unchanged.
            if hard_links(&path, &meta)? <= 1 {
                continue;
            }
            unshare_one_file(&path, meta.permissions())?;
        }
    }
    Ok(())
}

/// How many names the file has.
#[cfg(unix)]
fn hard_links(_path: &Path, meta: &std::fs::Metadata) -> std::io::Result<u64> {
    Ok(std::os::unix::fs::MetadataExt::nlink(meta))
}

/// How many names the file has, which on Windows only an open file says.
#[cfg(windows)]
fn hard_links(path: &Path, _meta: &std::fs::Metadata) -> std::io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let file = std::fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for as long as `file` lives, and `info` is ours to write.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks.into())
}

/// Replace a single hardlinked file with a private copy on a fresh
/// inode, preserving its mode (notably the +x bit). Copy the bytes to a
/// sibling temp file on the same directory, fix its mode, then
/// atomically rename it over the original — the rename drops the old
/// name's reference to the shared store inode without ever opening that
/// inode for writing, so the store blob is never touched. A plain
/// unlink+rewrite would also work but leaves a window where the file is
/// absent; the temp+rename keeps the path continuously present.
fn unshare_one_file(path: &Path, permissions: std::fs::Permissions) -> std::io::Result<()> {
    let bytes = std::fs::read(path)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // `parent` is the caller's own node_modules, and a crashed run leaves this
    // temp behind, so the leaf is brand-scoped to the active embedder rather
    // than hardcoded.
    let tmp = parent.join(format!(
        ".{}-unshare-{}-{}.tmp",
        aube_util::prog(),
        aube_util::fs_atomic::unique_token(),
        file_name
    ));
    std::fs::write(&tmp, &bytes)?;
    // Restore the original mode, including the +x bit, so executables
    // stay executable. The fresh inode owner is always us, so it is
    // owner-writable enough for the build to overwrite it (the store
    // blobs are 0o644 / 0o755, both owner-writable).
    std::fs::set_permissions(&tmp, permissions)?;
    if let Err(e) = aube_util::fs_atomic::rename_with_retry(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// The `.bin` chain Node's own resolution implies for a package's
/// lifecycle script: the package's own `<modules_dir>/.bin`, then every
/// enclosing `<modules_dir>/.bin` out to `project_root`. Closest first, so
/// a nearer copy shadows a farther one — npm/pnpm semantics.
///
/// Walking (rather than taking a fixed pair of levels) is load-bearing
/// under the hoisted layout: a conflicting version nests under whichever
/// ancestor still had the name free, so the dependency a script reaches
/// for can sit at ANY level between the package and the root. A package at
/// `a/<md>/b/<md>/c` whose dependency was placed at `a/<md>/` is invisible
/// to its own level, its parent's, and the root's alike — the exact 127
/// this chain exists to prevent.
///
/// Under the isolated layout this yields the dep's own
/// `.aube/<dep_path>/<modules_dir>/.bin` plus the project root and nothing
/// else, since no other directory on the way up carries the name.
/// `run_script` appends the project root's `.bin` after these, so the
/// duplicate entry there is harmless.
fn dep_bin_chain(package_dir: &Path, project_root: &Path, modules_dir_name: &str) -> Vec<PathBuf> {
    let mut chain = vec![package_dir.join(modules_dir_name).join(".bin")];
    let mut cursor = Some(package_dir);
    while let Some(dir) = cursor {
        if dir == project_root {
            break;
        }
        if dir.file_name().is_some_and(|n| n == modules_dir_name) {
            chain.push(dir.join(".bin"));
        }
        cursor = dir.parent();
    }
    chain
}

/// Run a lifecycle hook against an installed dependency's package
/// directory. Mirrors [`run_root_hook`] but spawns inside `package_dir`
/// (the actual linked package directory, e.g.
/// `node_modules/.aube/<dep_path>/node_modules/<name>`). The manifest
/// is the dependency's own `package.json`, *not* the project root's.
///
/// Every `<modules_dir>/.bin` from the package's own out to the project
/// root is prepended to `PATH`, closest first, so the dep's postinstall
/// can spawn tools declared in its own `dependencies` (the transitive-bin
/// case — `prebuild-install`, `node-gyp`, `napi-postinstall`). The install
/// driver writes those shims via `link_dep_bins` (isolated) and
/// `link_hoisted_placement_bins` (hoisted).
///
/// For the `install` hook specifically, if the manifest leaves both
/// `install` and `preinstall` empty but the package has a top-level
/// `binding.gyp`, this falls back to running `node-gyp rebuild` — the
/// node-gyp default that npm and pnpm both honor so native modules
/// without a prebuilt binary still compile on install.
///
/// `tool_bin_dirs` are prepended to `PATH` *after* the dep's own
/// `.bin` so that aube-bootstrapped tools (e.g. node-gyp) fill the
/// gap for deps that shell out to them without declaring them as
/// their own `dependencies`. The dep's local bin still wins if it
/// shipped its own copy.
///
/// The caller is responsible for gating on `BuildPolicy` and
/// `--ignore-scripts`. Returns `Ok(false)` if the hook wasn't defined.
#[allow(clippy::too_many_arguments)]
pub async fn run_dep_hook(
    package_dir: &Path,
    project_root: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    hook: LifecycleHook,
    tool_bin_dirs: &[&Path],
    jail: Option<&ScriptJail>,
) -> Result<bool, Error> {
    let name = hook.script_name();
    let script_cmd: &str = match manifest.scripts.get(name) {
        Some(s) => s.as_str(),
        None => match hook {
            LifecycleHook::Install => match default_install_script(package_dir, manifest) {
                Some(s) => s,
                None => return Ok(false),
            },
            _ => return Ok(false),
        },
    };
    let package = match (manifest.name.as_deref(), manifest.version.as_deref()) {
        (Some(name), Some(version)) => format!("{name}@{version}"),
        (Some(name), None) => name.to_string(),
        _ => package_dir.display().to_string(),
    };
    aube_util::host_guard::check_dependency_code(&format!("the {name} script of {package}"))
        .map_err(|refusal| Error::Spawn(name.to_string(), refusal.to_string()))?;
    let chain = dep_bin_chain(package_dir, project_root, modules_dir_name);
    let mut bin_dirs: Vec<&Path> = Vec::with_capacity(chain.len() + tool_bin_dirs.len());
    bin_dirs.extend(chain.iter().map(PathBuf::as_path));
    bin_dirs.extend(tool_bin_dirs.iter().copied());
    run_script(
        package_dir,
        project_root,
        modules_dir_name,
        manifest,
        name,
        script_cmd,
        &bin_dirs,
        &script_settings_state().settings.dep_env,
        jail,
    )
    .await?;
    Ok(true)
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum Error {
    #[error("failed to spawn script {0}: {1}")]
    #[diagnostic(code(ERR_AUBE_SCRIPT_SPAWN))]
    Spawn(String, String),
    #[error("script `{script}` exited with code {code}")]
    #[diagnostic(code(ERR_AUBE_SCRIPT_NON_ZERO_EXIT))]
    NonZeroExit { script: String, code: i32 },
}

/// Every required dependency build that failed in one install, in build
/// order, so the user sees all of them rather than whichever task the
/// scheduler happened to drain first. The first failure is the diagnostic
/// the aggregate answers to: its `code()` is the aggregate's code and, via
/// [`exit_code_for_report`], its script's exit code is the process's.
///
/// Each entry keeps the failure's own report — a wrapped [`Error`] for a
/// script that exited non-zero, or whatever else the build step returned —
/// so nothing about the cause is flattened into a string on the way up.
#[derive(Debug)]
pub struct BuildFailures {
    failures: Vec<miette::Report>,
    not_started: usize,
}

impl BuildFailures {
    /// `failures` must be non-empty and in build order; `not_started` is the
    /// number of builds in later phases that were never attempted because of
    /// them.
    pub fn new(failures: Vec<miette::Report>, not_started: usize) -> Self {
        assert!(
            !failures.is_empty(),
            "BuildFailures needs at least one failure"
        );
        Self {
            failures,
            not_started,
        }
    }

    pub fn failures(&self) -> &[miette::Report] {
        &self.failures
    }
}

impl std::fmt::Display for BuildFailures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} dependency builds failed:", self.failures.len())?;
        for failure in &self.failures {
            // `{:#}` is the whole cause chain, so a wrapped script error reads
            // `lifecycle script postinstall failed for a@1.0.0: script
            // `postinstall` exited with code 3` rather than its outer context
            // alone.
            write!(f, "\n  {failure:#}")?;
        }
        if self.not_started > 0 {
            write!(
                f,
                "\n  {} build(s) in later phases were not started",
                self.not_started
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for BuildFailures {}

impl miette::Diagnostic for BuildFailures {
    fn code<'a>(&'a self) -> Option<Box<dyn std::fmt::Display + 'a>> {
        self.failures[0].code()
    }
}

/// The exit code a failed script asks for, when `report` is one: the child's
/// own status for a script that exited non-zero (a signal-killed child is
/// `128 + signum`, see [`exit_code_from_status`]), or the first failure's for
/// a [`BuildFailures`] aggregate. `None` for any other report, including a
/// script that could not be spawned at all — those resolve through the exit
/// table by code like every other diagnostic.
///
/// This is what puts the install and rebuild paths on the same contract as
/// `run`, npm and pnpm: a `postinstall` that exits 3 makes the command exit
/// 3. It only works while the typed [`Error`] is still reachable through
/// `downcast_ref`, which `wrap_err` preserves and `miette!("{e}")` does not —
/// every caller that reports a script failure wraps rather than formats.
pub fn exit_code_for_report(report: &miette::Report) -> Option<i32> {
    if let Some(Error::NonZeroExit { code, .. }) = report.downcast_ref::<Error>() {
        return Some(*code);
    }
    report
        .downcast_ref::<BuildFailures>()
        .and_then(|failures| exit_code_for_report(&failures.failures[0]))
}

#[cfg(test)]
mod user_agent_tests {
    use super::*;

    #[test]
    fn user_agent_uses_node_style_platform_and_arch() {
        let ua = aube_user_agent();
        // Format: "aube/<version> <platform> <arch>"
        assert!(ua.starts_with("aube/"), "unexpected prefix: {ua}");
        let parts: Vec<&str> = ua.split(' ').collect();
        assert_eq!(parts.len(), 3, "expected 3 space-separated fields: {ua}");
        // Platform must be a Node-style token, not Rust's `macos`/`windows`.
        let platform = parts[1];
        assert!(
            matches!(
                platform,
                "darwin" | "linux" | "win32" | "freebsd" | "openbsd" | "netbsd" | "dragonfly"
            ),
            "platform `{platform}` should follow Node's `process.platform` vocabulary"
        );
        // Arch must be a Node-style token, not Rust's `x86_64`/`aarch64`.
        // Allowlist is the union of mapped outputs (`node_arch`) and the
        // pass-through tokens that already match Node's vocabulary.
        let arch = parts[2];
        assert!(
            matches!(
                arch,
                "x64"
                    | "arm64"
                    | "ia32"
                    | "arm"
                    | "ppc"
                    | "ppc64"
                    | "loong64"
                    | "mips"
                    | "riscv64"
                    | "s390x"
            ),
            "arch `{arch}` should follow Node's `process.arch` vocabulary"
        );
    }
}

#[cfg(test)]
mod env_overlay_tests {
    use super::*;
    use std::ffi::OsString;

    fn env_value<'a>(cmd: &'a tokio::process::Command, name: &str) -> Option<&'a OsString> {
        cmd.as_std()
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new(name))
            .and_then(|(_, val)| val)
            .map(|v| v.to_owned())
            .map(|v| Box::leak(Box::new(v)) as &OsString)
    }

    /// The embedder-supplied `env_overlay` is applied to every lifecycle
    /// spawn so nub can route dep build scripts through its augmented Node
    /// (NODE → shim, NODE_OPTIONS preload, npm_node_execpath pin) without a
    /// nub-specific field in `ScriptSettings`. Default-empty = behavior
    /// preserved when no embedder fills it.
    #[test]
    fn env_overlay_keys_are_applied() {
        let mut cmd = tokio::process::Command::new("node");
        let settings = ScriptSettings {
            env_overlay: vec![
                (OsString::from("NODE"), OsString::from("/shim/node")),
                (
                    OsString::from("npm_node_execpath"),
                    OsString::from("/pinned/node"),
                ),
            ],
            ..Default::default()
        };
        apply_script_settings_env(&mut cmd, &settings);

        assert_eq!(
            env_value(&cmd, "NODE").map(|v| v.to_string_lossy().into_owned()),
            Some("/shim/node".to_string()),
            "env_overlay must set $NODE so userland $NODE child.js re-enters the augmented Node"
        );
        assert_eq!(
            env_value(&cmd, "npm_node_execpath").map(|v| v.to_string_lossy().into_owned()),
            Some("/pinned/node".to_string()),
            "env_overlay must pin npm_node_execpath to the provisioned Node (ABI fix)"
        );
    }

    /// A wrapping embedder splits the two: `NODE` drives the shim it wants
    /// scripts to re-enter, while `npm_node_execpath` names the real Node
    /// node-gyp reads for the install prefix. This is the lifecycle half of
    /// `RuntimeContext::node_execpath` — node-gyp runs as a dep postinstall,
    /// so the split has to reach *this* path to serve its own motivation.
    #[test]
    fn node_execpath_overrides_only_npm_node_execpath() {
        let mut cmd = tokio::process::Command::new("node");
        let settings = ScriptSettings {
            node_program: Some(PathBuf::from("/wrapper/libexec/node-shim")),
            node_execpath: Some(PathBuf::from("/real/node/bin/node")),
            ..Default::default()
        };
        apply_script_settings_env(&mut cmd, &settings);

        assert_eq!(
            env_value(&cmd, "NODE").map(|v| v.to_string_lossy().into_owned()),
            Some("/wrapper/libexec/node-shim".to_string()),
            "NODE stays the program the embedder wants scripts to invoke"
        );
        assert_eq!(
            env_value(&cmd, "npm_node_execpath").map(|v| v.to_string_lossy().into_owned()),
            Some("/real/node/bin/node".to_string()),
            "npm_node_execpath must reach the real Node so node-gyp finds its prefix"
        );
    }

    /// The default: one binary named by both vars. `node_execpath: None` is
    /// what every non-wrapping caller sends, so this is the behavior-preserving
    /// path — unchanged from before the split existed.
    #[test]
    fn unset_node_execpath_falls_back_to_node_program() {
        let mut cmd = tokio::process::Command::new("node");
        let settings = ScriptSettings {
            node_program: Some(PathBuf::from("/opt/node/bin/node")),
            ..Default::default()
        };
        apply_script_settings_env(&mut cmd, &settings);

        for key in ["NODE", "npm_node_execpath"] {
            assert_eq!(
                env_value(&cmd, key).map(|v| v.to_string_lossy().into_owned()),
                Some("/opt/node/bin/node".to_string()),
                "{key} must fall back to node_program when no split is requested"
            );
        }
    }

    /// The embedder overlay is applied last, so it outranks the split above.
    /// nub depends on this: it seeds a directory runtime but pins its own
    /// `npm_node_execpath` through the overlay (the ABI fix), and that pin must
    /// keep winning now that the settings themselves can name an execpath.
    #[test]
    fn env_overlay_outranks_the_node_execpath_split() {
        let mut cmd = tokio::process::Command::new("node");
        let settings = ScriptSettings {
            node_program: Some(PathBuf::from("/settings/node")),
            node_execpath: Some(PathBuf::from("/settings/execpath")),
            env_overlay: vec![(
                OsString::from("npm_node_execpath"),
                OsString::from("/pinned/node"),
            )],
            ..Default::default()
        };
        apply_script_settings_env(&mut cmd, &settings);

        assert_eq!(
            env_value(&cmd, "npm_node_execpath").map(|v| v.to_string_lossy().into_owned()),
            Some("/pinned/node".to_string()),
            "the embedder overlay must still win over a settings-derived execpath"
        );
    }

    /// Empty overlay + prepends is a pure no-op: nothing about the spawn env
    /// changes, so the upstream-default behavior is preserved bit-for-bit.
    #[test]
    fn empty_overlay_is_behavior_preserving() {
        let mut cmd = tokio::process::Command::new("node");
        let settings = ScriptSettings::default();
        apply_script_settings_env(&mut cmd, &settings);
        assert!(
            env_value(&cmd, "NODE").is_none(),
            "default ScriptSettings must not introduce a $NODE override"
        );
        assert!(settings.path_prepends.is_empty());
    }

    /// `path_prepends` lands ahead of the existing PATH in order, so the shim
    /// dir wins over the system node — composed by [`compose_overlay_path`].
    #[test]
    fn path_prepends_lead_the_existing_path() {
        let base = OsString::from("/usr/bin:/bin");
        let prepends = vec![PathBuf::from("/shim"), PathBuf::from("/tools")];
        let composed = compose_overlay_path(&prepends, &base);
        let composed = composed.to_string_lossy();
        #[cfg(unix)]
        assert_eq!(composed, "/shim:/tools:/usr/bin:/bin");
        #[cfg(windows)]
        assert!(composed.starts_with("/shim;/tools;"));
    }
}

#[cfg(test)]
mod spawn_program_tests {
    use super::*;

    fn env_keys(cmd: &tokio::process::Command) -> Vec<String> {
        let mut keys: Vec<String> = cmd
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        keys.sort();
        keys
    }

    /// The direct path must be indistinguishable from the shell path as
    /// far as the child's environment goes. Diffing the two commands
    /// pins that mechanically, rather than trusting that two call sites
    /// stamp the same list — `aube run` exports a documented `npm_*`
    /// surface that build tooling reads.
    #[tokio::test]
    async fn spawn_program_stamps_the_same_env_as_spawn_shell() {
        let settings = ScriptSettings {
            node_options: Some("--max-old-space-size=100".to_string()),
            node_program: Some(PathBuf::from("/usr/bin/node")),
            node_execpath: Some(PathBuf::from("/usr/bin/node")),
            command: Some("run-script".to_string()),
            http_proxy: Some("http://proxy.invalid".to_string()),
            https_proxy: Some("http://proxy.invalid".to_string()),
            ..ScriptSettings::default()
        };
        scope(None, async move {
            set_script_settings(settings);
            let shell = spawn_shell("tool --flag");
            let direct = spawn_program(Path::new("/usr/bin/tool"), "tool", ["--flag"]);
            assert_eq!(
                env_keys(&shell),
                env_keys(&direct),
                "direct exec must export the same env keys as `sh -c`"
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_program_runs_the_program_with_its_args() {
        let mut cmd = spawn_program(Path::new("/bin/echo"), "echo", ["a b", "$HOME"]);
        cmd.stdout(std::process::Stdio::piped());
        let echo = nub_given_files::start(|| cmd.spawn()).unwrap();
        let out = echo.wait_with_output().await.unwrap();
        assert!(out.status.success());
        // `$HOME` arrives literally: there is no shell to expand it.
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a b $HOME\n");
    }
}

#[cfg(test)]
mod jail_tests {
    use super::*;

    #[test]
    fn jail_home_uses_full_package_path() {
        let a = jail_home(Path::new("/tmp/project/node_modules/@scope-a/native"));
        let b = jail_home(Path::new("/tmp/project/node_modules/@scope-b/native"));

        assert_ne!(a, b);
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("native-")
        );
        assert!(
            b.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("native-")
        );
    }

    #[test]
    fn jail_home_cleanup_removes_temp_home() {
        let package_dir = std::env::temp_dir()
            .join("aube-jail-cleanup-test")
            .join(std::process::id().to_string())
            .join("node_modules")
            .join("native");
        let jail = ScriptJail::new(&package_dir);
        let home = jail_home(&package_dir);
        std::fs::create_dir_all(home.join(".cache")).unwrap();
        std::fs::write(home.join(".cache").join("marker"), "x").unwrap();

        {
            let _cleanup = ScriptJailHomeCleanup::new(&jail);
        }

        assert!(!home.exists());
    }

    #[test]
    fn jail_env_preserves_script_settings_after_clear() {
        let mut cmd = tokio::process::Command::new("node");
        let manifest = PackageJson {
            name: Some("pkg".to_string()),
            version: Some("1.2.3".to_string()),
            ..Default::default()
        };
        let settings = ScriptSettings {
            node_options: Some("--conditions=aube".to_string()),
            unsafe_perm: Some(false),
            shell_emulator: true,
            ..Default::default()
        };

        apply_jail_env(
            &mut cmd,
            std::ffi::OsStr::new("/bin"),
            Path::new("/tmp/aube-jail/home"),
            Path::new("/tmp/project"),
            &manifest,
            "postinstall",
            &[],
        );
        apply_script_settings_env(&mut cmd, &settings);

        let envs = cmd.as_std().get_envs().collect::<Vec<_>>();
        let env = |name: &str| {
            envs.iter()
                .find(|(key, _)| *key == std::ffi::OsStr::new(name))
                .and_then(|(_, val)| *val)
                .and_then(|val| val.to_str())
        };

        assert_eq!(env("NODE_OPTIONS"), Some("--conditions=aube"));
        assert_eq!(env("npm_config_unsafe_perm"), Some("false"));
        assert_eq!(env("npm_config_shell_emulator"), Some("true"));
        assert_eq!(env("AUBE_NODE_GYP_PROJECT_DIR"), Some("/tmp/project"));
        assert_eq!(env("npm_lifecycle_event"), Some("postinstall"));
        assert_eq!(env("npm_package_name"), Some("pkg"));
        assert_eq!(env("npm_package_version"), Some("1.2.3"));
    }

    #[test]
    fn embedder_env_overrides_jailed_node_gyp_project_default() {
        let mut cmd = tokio::process::Command::new("node");
        let settings = ScriptSettings {
            extra_env: vec![(
                "AUBE_NODE_GYP_PROJECT_DIR".into(),
                "/tmp/embedder-project".into(),
            )],
            ..Default::default()
        };

        apply_jail_env(
            &mut cmd,
            std::ffi::OsStr::new("/bin"),
            Path::new("/tmp/aube-jail/home"),
            Path::new("/tmp/project"),
            &PackageJson::default(),
            "postinstall",
            &[],
        );
        apply_script_settings_env(&mut cmd, &settings);

        let project_dir = cmd
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("AUBE_NODE_GYP_PROJECT_DIR"))
            .and_then(|(_, value)| value)
            .and_then(|value| value.to_str());
        assert_eq!(project_dir, Some("/tmp/embedder-project"));
    }

    fn proxy_env(settings: ScriptSettings) -> impl Fn(&str) -> Option<String> {
        let mut cmd = tokio::process::Command::new("node");
        apply_script_settings_env(&mut cmd, &settings);
        let envs: Vec<_> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        move |name: &str| {
            envs.iter()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.clone())
        }
    }

    #[test]
    fn proxy_vars_stamped_when_proxy_configured() {
        let env = proxy_env(ScriptSettings {
            https_proxy: Some("http://proxy.example:8080".to_string()),
            http_proxy: Some("http://proxy.example:8080".to_string()),
            no_proxy: Some("localhost,127.0.0.1".to_string()),
            ..Default::default()
        });
        assert_eq!(
            env("HTTPS_PROXY").as_deref(),
            Some("http://proxy.example:8080")
        );
        assert_eq!(
            env("HTTP_PROXY").as_deref(),
            Some("http://proxy.example:8080")
        );
        assert_eq!(env("NO_PROXY").as_deref(), Some("localhost,127.0.0.1"));
        // Node ignores the proxy vars unless this flag is set (Node 24+);
        // it must be the plain env var, not `--use-env-proxy`.
        assert_eq!(env("NODE_USE_ENV_PROXY").as_deref(), Some("1"));
    }

    #[test]
    fn proxy_block_skipped_when_no_proxy_configured() {
        // With no proxy resolved, none of the passthrough vars — and
        // crucially not the experimental `NODE_USE_ENV_PROXY` flag —
        // should be stamped onto the script env.
        let env = proxy_env(ScriptSettings::default());
        assert_eq!(env("HTTPS_PROXY"), None);
        assert_eq!(env("HTTP_PROXY"), None);
        assert_eq!(env("NO_PROXY"), None);
        assert_eq!(env("NODE_USE_ENV_PROXY"), None);
    }

    #[test]
    fn no_proxy_alone_does_not_trigger_passthrough() {
        // `NO_PROXY` without an actual proxy URL is meaningless, and we
        // must not flip Node's env-proxy flag for a direct connection.
        let env = proxy_env(ScriptSettings {
            no_proxy: Some("example.com".to_string()),
            ..Default::default()
        });
        assert_eq!(env("NO_PROXY"), None);
        assert_eq!(env("NODE_USE_ENV_PROXY"), None);
    }

    #[test]
    fn wrapper_node_and_execpath_are_stamped_distinctly() {
        // A wrapping embedder: `NODE` is the shim (so `$NODE` stays
        // wrapped) while `npm_node_execpath` is the real binary node-gyp
        // reads. Embedder `extra_env` lands last.
        let env = proxy_env(ScriptSettings {
            node_program: Some(PathBuf::from("/shim/node")),
            node_execpath: Some(PathBuf::from("/real/node-24.4.1/bin/node")),
            extra_env: vec![("MYTOOL_WRAPPED".into(), "1".into())],
            ..Default::default()
        });
        assert_eq!(env("NODE").as_deref(), Some("/shim/node"));
        assert_eq!(
            env("npm_node_execpath").as_deref(),
            Some("/real/node-24.4.1/bin/node")
        );
        assert_eq!(env("MYTOOL_WRAPPED").as_deref(), Some("1"));
    }

    #[test]
    fn node_execpath_falls_back_to_node_program() {
        // A selector supplies only `node_program`; both vars point at it.
        let env = proxy_env(ScriptSettings {
            node_program: Some(PathBuf::from("/opt/node/bin/node")),
            ..Default::default()
        });
        assert_eq!(env("NODE").as_deref(), Some("/opt/node/bin/node"));
        assert_eq!(
            env("npm_node_execpath").as_deref(),
            Some("/opt/node/bin/node")
        );
    }
}

#[cfg(all(test, windows))]
mod windows_quote_tests {
    use super::shell_quote_arg;

    #[test]
    fn windows_path_backslash_not_doubled() {
        let q = shell_quote_arg(r"C:\Users\me\file.txt");
        assert_eq!(q, "\"C:\\Users\\me\\file.txt\"");
    }

    #[test]
    fn windows_trailing_backslash_doubled_before_close_quote() {
        let q = shell_quote_arg(r"C:\path\");
        assert_eq!(q, "\"C:\\path\\\\\"");
    }

    #[test]
    fn windows_quote_in_arg_escapes_with_backslash() {
        assert_eq!(shell_quote_arg(r#"a"b"#), "\"a\\\"b\"");
        assert_eq!(shell_quote_arg(r#"a\"b"#), "\"a\\\\\\\"b\"");
        assert_eq!(shell_quote_arg(r#"a\\"b"#), "\"a\\\\\\\\\\\"b\"");
    }
}

// Regression test for Discussion #654: aborting the lifecycle JoinSet
// after a failed `aube add --global` left node-gyp / MSBuild / node
// running orphaned on Windows because `TerminateProcess` on the cmd.exe
// shell does not propagate to its descendants. The Job Object the
// spawn helper now attaches the shell to must reap the entire process
// tree when the parent future is dropped.
#[cfg(all(test, windows))]
mod windows_job_object_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn is_process_alive(pid: u32) -> bool {
        // SAFETY: documented entry points; we close any handle we
        // successfully obtain. `OpenProcess` returns NULL once the
        // pid has been reaped or never existed.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }

    async fn wait_until<F: Fn() -> bool>(check: F, timeout: Duration) -> bool {
        let start = Instant::now();
        while !check() {
            if start.elapsed() > timeout {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
        true
    }

    #[tokio::test]
    async fn aborting_script_kills_grandchildren() {
        // Unique pid-file path per test run so concurrent test
        // executions don't stomp each other. `tempfile` is not a
        // dep of this crate; std::env::temp_dir + nanos is enough.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("aube-test-grandchild-{nanos}.pid"));
        // Background a hidden powershell that writes its own PID
        // and then sleeps long enough that the test will fail if it
        // isn't reaped. `start /b` detaches the powershell from the
        // cmd.exe shell — exactly the orphaned-grandchild shape that
        // node-gyp / MSBuild produce in Discussion #654. The trailing
        // `ping` keeps the shell itself alive for ~8s so the test
        // can race a liveness check against the running grandchild
        // before aborting the parent future.
        let script = format!(
            "start /b powershell -NoProfile -WindowStyle Hidden -Command \
             \"$pid | Out-File -Encoding ascii -FilePath '{}'; Start-Sleep 60\" \
             & ping -n 10 127.0.0.1 >nul",
            pid_file.display()
        );
        let cmd = spawn_shell_with_settings(&script, &ScriptSettings::default());
        let task = tokio::spawn(async move {
            let _ = run_command_killing_descendants(cmd, "test-grandchild").await;
        });

        let appeared = wait_until(
            || {
                std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                    .is_some()
            },
            Duration::from_secs(20),
        )
        .await;
        assert!(appeared, "grandchild never wrote pid file at {pid_file:?}");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("read pid file")
            .trim()
            .parse()
            .expect("pid file was parseable before reading");
        assert!(
            is_process_alive(pid),
            "grandchild pid {pid} not alive immediately after writing pid file"
        );

        // Drop the future mid-`child.wait().await`. The `_job` local
        // in `run_command_killing_descendants` drops with it, which
        // closes the last handle and fires `KILL_ON_JOB_CLOSE` —
        // killing both the shell *and* the detached powershell.
        task.abort();
        let _ = task.await;

        let reaped = wait_until(|| !is_process_alive(pid), Duration::from_secs(10)).await;
        let _ = std::fs::remove_file(&pid_file);
        assert!(
            reaped,
            "grandchild pid {pid} survived parent abort — job object did not kill the tree"
        );
    }
}

#[cfg(test)]
mod shell_resolution_tests {
    use super::*;

    fn busybox() -> aube_util::ScriptShell {
        aube_util::ScriptShell {
            program: PathBuf::from(r"C:\nub\busybox.exe"),
            args: vec!["sh".to_string(), "-c".to_string()],
            busybox: true,
        }
    }

    fn invocation(settings: &ScriptSettings) -> (String, Vec<String>) {
        let shell = resolve_shell(settings);
        (shell.program.to_string_lossy().into_owned(), shell.args)
    }

    /// The embedder default replaces the PLATFORM default and carries its own
    /// leading args, so a multi-call binary gets its applet name — `busybox.exe
    /// -c <body>` is not a valid invocation and would fail to select `sh`.
    #[test]
    fn embedder_default_supplies_program_and_applet_args() {
        let settings = ScriptSettings {
            default_shell: Some(busybox()),
            ..Default::default()
        };
        assert_eq!(
            invocation(&settings),
            (
                r"C:\nub\busybox.exe".to_string(),
                vec!["sh".to_string(), "-c".to_string()]
            )
        );
    }

    /// A user's `script-shell` outranks the embedder default — the embedder
    /// replaces what aube would have picked, never what the user asked for.
    #[test]
    fn user_script_shell_outranks_the_embedder_default() {
        let settings = ScriptSettings {
            script_shell: Some(PathBuf::from("/bin/dash")),
            default_shell: Some(busybox()),
            ..Default::default()
        };
        assert_eq!(
            invocation(&settings),
            ("/bin/dash".to_string(), vec!["-c".to_string()])
        );
    }

    /// Default-empty settings keep aube's own platform default, so standalone
    /// aube is unaffected by the seam existing.
    #[test]
    fn unset_settings_keep_the_platform_default() {
        let (program, args) = invocation(&ScriptSettings::default());
        if cfg!(windows) {
            assert_eq!(
                (program.as_str(), args.join(" ")),
                ("cmd.exe", "/d /s /c".into())
            );
        } else {
            assert_eq!((program.as_str(), args.join(" ")), ("sh", "-c".into()));
        }
    }

    /// The id keys persisted build output, so it must name the DIALECT and
    /// nothing machine- or release-specific: the bundled busybox lives at a
    /// path that moves with every embedder release, and keying on it would
    /// invalidate every cached build on an upgrade that changed nothing.
    #[test]
    fn shell_id_names_the_dialect_not_the_program_path() {
        assert_eq!(
            shell_id(&resolve_shell(&ScriptSettings {
                default_shell: Some(busybox()),
                ..Default::default()
            })),
            "sh"
        );
        assert_eq!(
            shell_id(&resolve_shell(&ScriptSettings {
                default_shell: Some(aube_util::ScriptShell {
                    program: PathBuf::from(r"D:\other\place\busybox.exe"),
                    args: vec!["sh".to_string(), "-c".to_string()],
                    busybox: true,
                }),
                ..Default::default()
            })),
            "sh",
            "a moved bundled shell is the same dialect and must stay a cache hit"
        );
        assert_eq!(
            shell_id(&resolve_shell(&ScriptSettings {
                script_shell: Some(PathBuf::from("/usr/local/bin/bash")),
                ..Default::default()
            })),
            "bash",
            "a user script-shell participates, keyed by name so its location may vary"
        );
    }

    /// The install-freshness hash keys on the shell before the settings pass has
    /// run, so it resolves the same identity from the two settings directly. If
    /// this drifted from `resolved_shell_id`, a shell change would either never
    /// invalidate a warm install or invalidate every one of them.
    #[test]
    fn the_hash_helper_and_the_spawn_agree_on_the_shell() {
        assert_eq!(
            shell_id_for(None, None),
            if cfg!(windows) { "cmd-s" } else { "sh" }
        );
        assert_eq!(
            shell_id_for(None, Some(&busybox())),
            "sh",
            "an embedder default must be visible to the freshness hash"
        );
        assert_eq!(
            shell_id_for(Some(Path::new("/usr/local/bin/bash")), Some(&busybox())),
            "bash",
            "the user's script-shell outranks the embedder default here too"
        );
    }

    /// `cmd.exe` and POSIX `sh` must never share a key: the same script body
    /// under cmd can exit 0 having written unexpanded `${VAR:-default}` bytes. Nor
    /// may `cmd` have the id of builds that it exited 0 for without running them.
    #[test]
    fn cmd_and_sh_have_distinct_ids() {
        let id = |program: &str| shell_id_for(Some(Path::new(program)), None);
        assert_eq!(id("sh"), "sh");
        for cmd in ["cmd", "cmd.exe", r"C:\Windows\System32\CMD.EXE"] {
            assert_eq!(id(cmd), "cmd-s", "{cmd}");
            assert_ne!(id(cmd), UNKEYED_SHELL_ID, "{cmd}");
        }
    }

    /// The prologue restores the lowercase names busybox-w32 up-cases, and the
    /// filters are the whole contract: re-exporting the wrong thing is worse than
    /// re-exporting nothing, because it puts a name back into the environment that
    /// the caller had removed, or writes a line the shell refuses to parse.
    #[test]
    fn the_casing_prologue_rebinds_only_the_names_a_shell_can_export() {
        let mut command = std::process::Command::new("sh");
        command.env("npm_package_name", "acme");
        command.env("npm_config_user_agent", "nub/0.9");
        // Already uppercase: busybox leaves it alone, so re-binding it is noise.
        command.env("NODE_OPTIONS", "--x");
        // Not a shell identifier, and not exportable under any casing.
        command.env("weird-name", "v");
        command.env("2fast", "v");
        // A REMOVAL. Re-exporting it would resurrect the name.
        command.env_remove("npm_lifecycle_event");

        let prologue = busybox_prologue(&command, "echo $npm_package_name");

        assert_eq!(
            prologue.strip_prefix(BUSYBOX_ENV).unwrap(),
            "export npm_config_user_agent=\"${npm_config_user_agent-$NPM_CONFIG_USER_AGENT}\"; \
             export npm_package_name=\"${npm_package_name-$NPM_PACKAGE_NAME}\"; ",
            "only lowercase, exportable, still-set names belong in the prologue"
        );

        // A body prefixed with it is still one shell word away from the original.
        let body = format!("{prologue}echo $npm_package_name");
        assert!(
            body.ends_with("; echo $npm_package_name"),
            "the prologue must end in a separator so the body is a fresh command: {body}"
        );
    }

    /// A busybox started under another one keeps names as they arrive, and a name
    /// can arrive in either spelling, so the prologue must read whichever the
    /// shell has. `sh` looks names up case-sensitively as busybox does, which
    /// makes it a stand-in for the up-casing shell (capitals only) and for the
    /// nested one (lowercase only).
    #[cfg(unix)]
    #[test]
    fn the_casing_prologue_reads_the_name_in_either_spelling() {
        let mut spawn = std::process::Command::new("sh");
        spawn.env("npm_package_name", "acme");
        let prologue = busybox_prologue(&spawn, "");
        for arrived in ["npm_package_name", "NPM_PACKAGE_NAME"] {
            let mut sh = std::process::Command::new("sh");
            sh.arg("-c")
                .arg(format!("{prologue}printf %s \"$npm_package_name\""))
                .env_remove("npm_package_name")
                .env_remove("NPM_PACKAGE_NAME")
                .env(arrived, "acme");
            let out = nub_given_files::output(&mut sh).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "acme",
                "the name arrived as {arrived}"
            );
        }
    }

    /// Windows reads `TMP` before `TEMP`, and either one can be missing.
    #[cfg(unix)]
    #[test]
    fn a_busybox_script_gets_the_temp_dir_windows_takes() {
        let prologue = busybox_prologue(&std::process::Command::new("sh"), "");
        for (set, taken) in [
            (&[("TMP", "a b"), ("TEMP", "c")][..], "a b"),
            (&[("TMP", "a b")], "a b"),
            (&[("TEMP", "c")], "c"),
            (&[("TMPDIR", "d"), ("TMP", "a b"), ("TEMP", "c")], "d"),
        ] {
            let mut sh = std::process::Command::new("sh");
            sh.arg("-c")
                .arg(format!("{prologue}printf %s \"$TMPDIR\""))
                .env_remove("TMPDIR")
                .env_remove("TMP")
                .env_remove("TEMP")
                .envs(set.iter().copied());
            let out = nub_given_files::output(&mut sh).unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), taken, "with {set:?}");
        }
    }

    /// An inherited `npm_package_*` name is scrubbed before the running package's
    /// are stamped. On Windows a capitalized one, as a busybox script hands on, is
    /// the same variable; elsewhere it is another one. A name the package stamps
    /// is left to the stamp, in any case, so the stamp's spelling is the one the
    /// command keeps.
    #[test]
    fn the_package_env_scrub_matches_names_as_the_platform_does() {
        let inherited = [
            "npm_package_description",
            "NPM_PACKAGE_CONFIG_HOST",
            "NPM_PACKAGE_CONFIG_APIHOST",
            "npm_package_name",
            "npm_config_registry",
            "PATH",
        ];
        let stamped = ["npm_package_name", "npm_package_config_apiHost"];
        let scrubbed: Vec<String> =
            inherited_package_env(inherited.map(std::ffi::OsString::from), &stamped).collect();
        if cfg!(windows) {
            assert_eq!(
                scrubbed,
                ["npm_package_description", "NPM_PACKAGE_CONFIG_HOST"]
            );
        } else {
            assert_eq!(scrubbed, ["npm_package_description"]);
        }
    }

    /// `run_script` sets `npm_lifecycle_event` and the manifest variables AFTER it
    /// builds the shell, so the prologue must be built when the body goes on. A
    /// shell that keeps name casing is the control: its body stays unchanged.
    #[test]
    fn the_body_prologue_covers_names_set_after_the_shell_was_built() {
        let body_of = |settings: &ScriptSettings| {
            let mut cmd = shell_command(settings);
            cmd.env("npm_lifecycle_event", "postinstall");
            append_script_body(&mut cmd, settings, "echo $npm_lifecycle_event");
            cmd.as_std()
                .get_args()
                .last()
                .map(|arg| arg.to_string_lossy().into_owned())
                .unwrap_or_default()
        };

        let restored = body_of(&ScriptSettings {
            default_shell: Some(busybox()),
            ..Default::default()
        });
        assert!(
            restored.contains(
                "export npm_lifecycle_event=\"${npm_lifecycle_event-$NPM_LIFECYCLE_EVENT}\"; "
            ),
            "a name set after the shell was built must be re-bound: {restored}"
        );
        assert!(
            restored.ends_with("; echo $npm_lifecycle_event"),
            "{restored}"
        );

        let plain = body_of(&ScriptSettings {
            script_shell: Some(PathBuf::from("sh")),
            ..Default::default()
        });
        assert_eq!(
            plain, "echo $npm_lifecycle_event",
            "a shell that keeps name casing must get the body unchanged"
        );
    }

    /// The leading-args form has to survive an actual spawn, not just
    /// `resolve_shell`. `/usr/bin/env` is a stand-in for busybox with the same
    /// shape — a program that takes a command name and then `-c` — so dropping
    /// or reordering `args` fails here the same way `busybox.exe -c <body>`
    /// fails on Windows, the one platform this suite cannot run.
    #[cfg(unix)]
    #[tokio::test]
    async fn embedder_default_leading_args_survive_a_real_spawn() {
        let settings = ScriptSettings {
            default_shell: Some(aube_util::ScriptShell {
                program: PathBuf::from("/usr/bin/env"),
                args: vec!["sh".to_string(), "-c".to_string()],
                busybox: false,
            }),
            ..Default::default()
        };
        let mut shell = spawn_shell_with_settings("echo \"ok=${X:-1}\"", &settings);
        shell.stdout(std::process::Stdio::piped());
        shell.stderr(std::process::Stdio::piped());
        let started = nub_given_files::start(|| shell.spawn());
        let started = started.expect("the composed shell must be spawnable");
        let out = started.wait_with_output().await.unwrap();
        assert!(
            out.status.success(),
            "spawn failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "ok=1",
            "the body must reach a POSIX shell as one argv element, through the \
             embedder's leading args"
        );
    }

    #[test]
    fn cmd_is_told_by_its_file_name() {
        for program in [
            "cmd",
            "CMD.EXE",
            r"C:\Windows\System32\cmd.exe",
            "C:/Windows/System32/cmd.exe",
        ] {
            assert!(is_cmd_program(Path::new(program)), "{program}");
        }
        for program in ["bash", "/bin/sh", "mycmd"] {
            assert!(!is_cmd_program(Path::new(program)), "{program}");
        }
    }

    /// Arg quoting must follow the RESOLVED shell, not the platform. Under a
    /// POSIX default on Windows, cmd rules would corrupt the arg: `%` doubles
    /// and `$`/backtick stay live inside the double quotes cmd-quoting emits.
    #[test]
    fn quoting_follows_the_resolved_shell_not_the_platform() {
        let posix = ScriptSettings {
            default_shell: Some(busybox()),
            ..Default::default()
        };
        assert_eq!(
            shell_quote_arg_with_settings("50%$HOME`id`", &posix),
            "'50%$HOME`id`'",
            "a POSIX shell needs single quotes; cmd rules would emit %% and leave $/` live"
        );

        let cmd = ScriptSettings {
            script_shell: Some(PathBuf::from(r"C:\Windows\System32\cmd.exe")),
            ..Default::default()
        };
        assert_eq!(
            shell_quote_arg_with_settings("50%", &cmd),
            r#""50%%""#,
            "an explicit cmd.exe still gets cmd's percent-doubling"
        );
    }
}

#[cfg(test)]
mod non_zero_exit_display_tests {
    use super::*;

    // A failed lifecycle script's error message is surfaced verbatim to the
    // user (e.g. "root postinstall script failed: <this>"). The exit code must
    // read as a plain integer, not the Rust `Option<i32>` Debug form `Some(42)`,
    // which leaks internal types into user-facing output.
    #[test]
    fn renders_plain_exit_code_not_option_debug() {
        let err = Error::NonZeroExit {
            script: "postinstall".to_string(),
            code: 42,
        };
        let msg = err.to_string();
        assert_eq!(msg, "script `postinstall` exited with code 42");
        assert!(
            !msg.contains("Some("),
            "exit code leaked Option Debug form: {msg}"
        );
    }
}

#[cfg(test)]
mod break_cas_hardlinks_tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn unique_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "aube-unshare-test-{}-{}-{:?}",
            tag,
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn names_of(path: &Path) -> u64 {
        hard_links(path, &std::fs::metadata(path).unwrap()).unwrap()
    }

    /// Builds run side by side. What one starts has the file that another is writing, until
    /// it runs its own program. So the other tests here start theirs through
    /// `nub_given_files` too.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn a_file_runs_while_other_builds_start_and_write() {
        let root = unique_dir("busy");
        let program = format!("#!/bin/sh\nexit 0\n{}", "#".repeat(1 << 20));
        let builds = (0..8).map(|build| {
            let (stored, package) = (
                root.join(format!("stored-{build}")),
                root.join(build.to_string()),
            );
            std::fs::create_dir(&package).unwrap();
            std::fs::write(&stored, &program).unwrap();
            std::fs::set_permissions(&stored, std::fs::Permissions::from_mode(0o755)).unwrap();
            (stored, package.join("run"))
        });
        let builds: Vec<_> = builds.collect();
        let builds = builds.into_iter().map(|(stored, program)| {
            tokio::spawn(async move {
                for _ in 0..50 {
                    let _ = std::fs::remove_file(&program);
                    std::fs::hard_link(&stored, &program).unwrap();
                    break_cas_hardlinks(program.parent().unwrap()).unwrap();
                    let command = tokio::process::Command::new(&program);
                    let ran = run_command_killing_descendants(command, "install").await;
                    assert!(ran.unwrap().success());
                }
            })
        });
        for build in builds.collect::<Vec<_>>() {
            build.await.unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    // The core invariant: when a materialized package file is hardlinked
    // to the content-addressed store (nlink > 1), breaking the link gives
    // the package file a private inode so a later in-place write can never
    // reach the store blob. This is what stops a dep's build script from
    // corrupting the machine-wide store on a hardlink filesystem.
    #[test]
    fn in_place_write_after_break_does_not_reach_the_store_blob() {
        let root = unique_dir("repro");
        let store_blob = root.join("store-blob");
        let pkg_dir = root.join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(&store_blob, b"PRISTINE-STORE-CONTENT").unwrap();
        let materialized = pkg_dir.join("payload.txt");
        // Simulate the linker's hardlink strategy: the package file shares
        // the store blob's inode.
        std::fs::hard_link(&store_blob, &materialized).unwrap();
        assert_eq!(
            names_of(&materialized),
            2,
            "precondition: materialized file shares the store inode"
        );

        break_cas_hardlinks(&pkg_dir).unwrap();

        // After unsharing, both files have their own inode.
        assert_eq!(
            names_of(&materialized),
            1,
            "materialized file should own a private inode after the break"
        );
        assert_eq!(
            names_of(&store_blob),
            1,
            "store blob should no longer be shared"
        );
        // Content survived the unshare.
        assert_eq!(
            std::fs::read(&materialized).unwrap(),
            b"PRISTINE-STORE-CONTENT"
        );

        // The decisive check: an in-place rewrite of the package file (what
        // a build script does) leaves the store blob untouched.
        std::fs::write(&materialized, b"BUILT-IN-PLACE").unwrap();
        assert_eq!(
            std::fs::read(&store_blob).unwrap(),
            b"PRISTINE-STORE-CONTENT",
            "store blob was corrupted through a shared inode"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // On a reflink/copy filesystem the linker produces private inodes
    // (nlink == 1), so the pass must be a no-op: it must not touch the
    // file's inode identity, contents, or mode.
    #[cfg(unix)]
    #[test]
    fn nlink_one_files_are_left_untouched() {
        let root = unique_dir("noop");
        let pkg_dir = root.join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let f = pkg_dir.join("private.txt");
        std::fs::write(&f, b"already-private").unwrap();
        let inode_before = std::fs::metadata(&f).unwrap().ino();

        break_cas_hardlinks(&pkg_dir).unwrap();

        let meta_after = std::fs::metadata(&f).unwrap();
        assert_eq!(
            meta_after.ino(),
            inode_before,
            "an nlink==1 file must keep its inode (reflink/copy path is byte-for-byte unchanged)"
        );
        assert_eq!(std::fs::read(&f).unwrap(), b"already-private");
        let _ = std::fs::remove_dir_all(&root);
    }

    // The +x bit and nested-directory structure must survive the copy:
    // CLIs shipped via npm depend on their executable mode.
    #[cfg(unix)]
    #[test]
    fn preserves_executable_mode_and_recurses_into_subdirs() {
        let root = unique_dir("mode");
        let store_bin = root.join("store-bin");
        let pkg_dir = root.join("pkg");
        let nested = pkg_dir.join("bin");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&store_bin, b"#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&store_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let exe = nested.join("cli");
        std::fs::hard_link(&store_bin, &exe).unwrap();
        assert_eq!(std::fs::metadata(&exe).unwrap().nlink(), 2);

        break_cas_hardlinks(&pkg_dir).unwrap();

        let meta = std::fs::metadata(&exe).unwrap();
        assert_eq!(meta.nlink(), 1, "nested file should be unshared");
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o755,
            "executable bit must survive the unshare"
        );
        // The store binary is untouched by an in-place edit of the package copy.
        std::fs::write(&exe, b"overwritten").unwrap();
        assert_eq!(std::fs::read(&store_bin).unwrap(), b"#!/bin/sh\necho hi\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    // Symlinks must be left exactly as-is — they are recreated by the
    // linker and never share a store inode; following them could deref a
    // store path we must not edit or walk out of the package.
    #[cfg(unix)]
    #[test]
    fn leaves_symlinks_in_place() {
        let root = unique_dir("symlink");
        let pkg_dir = root.join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let real = pkg_dir.join("real.txt");
        std::fs::write(&real, b"data").unwrap();
        let link = pkg_dir.join("link.txt");
        std::os::unix::fs::symlink("real.txt", &link).unwrap();

        break_cas_hardlinks(&pkg_dir).unwrap();

        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "symlink must still be a symlink after the pass"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            std::path::Path::new("real.txt")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod member_bin_chain_tests {
    use super::member_bin_chain;
    use std::path::{Path, PathBuf};

    /// A nested member (`test/installation`) sees its own `.bin`, then its
    /// parent member's, then the root's, then anything above — closest
    /// first, out to the filesystem root, as npm walks it.
    #[test]
    fn member_bin_chain_walks_every_ancestor_to_the_filesystem_root_closest_first() {
        assert_eq!(
            member_bin_chain(Path::new("/p/test/installation"), "node_modules"),
            vec![
                PathBuf::from("/p/test/installation/node_modules/.bin"),
                PathBuf::from("/p/test/node_modules/.bin"),
                PathBuf::from("/p/node_modules/.bin"),
                PathBuf::from("/node_modules/.bin"),
            ]
        );
    }
}

#[cfg(test)]
mod dep_bin_chain_tests {
    use super::dep_bin_chain;
    use std::path::{Path, PathBuf};

    /// The depth->=3 shape a two-level approximation misses. Package `c`
    /// sits at `a/node_modules/b/node_modules/c`; a dependency the hoister
    /// placed at `a/node_modules/` is reachable from NEITHER `c`'s own
    /// level, NOR its enclosing `b/node_modules`, NOR the project root, so
    /// omitting the intermediate ancestor is a live 127 rather than a
    /// cosmetic gap. Order is load-bearing too: closest first, so a nearer
    /// copy shadows a farther one.
    #[test]
    fn dep_bin_chain_covers_every_intermediate_ancestor_closest_first() {
        let root = Path::new("/p");
        let chain = dep_bin_chain(
            Path::new("/p/node_modules/a/node_modules/b/node_modules/c"),
            root,
            "node_modules",
        );
        assert_eq!(
            chain,
            vec![
                PathBuf::from("/p/node_modules/a/node_modules/b/node_modules/c/node_modules/.bin"),
                PathBuf::from("/p/node_modules/a/node_modules/b/node_modules/.bin"),
                PathBuf::from("/p/node_modules/a/node_modules/.bin"),
                PathBuf::from("/p/node_modules/.bin"),
            ],
            "every enclosing modules dir must appear, closest first"
        );
    }

    /// The isolated layout must be unaffected: the virtual-store hop is
    /// the only intermediate directory carrying the name, so the walk
    /// reproduces exactly the dep-local `.bin` plus the project root.
    #[test]
    fn dep_bin_chain_is_inert_under_the_isolated_layout() {
        let chain = dep_bin_chain(
            Path::new("/p/node_modules/.aube/lmdb@3.0.0/node_modules/lmdb"),
            Path::new("/p"),
            "node_modules",
        );
        assert_eq!(
            chain,
            vec![
                PathBuf::from(
                    "/p/node_modules/.aube/lmdb@3.0.0/node_modules/lmdb/node_modules/.bin"
                ),
                PathBuf::from("/p/node_modules/.aube/lmdb@3.0.0/node_modules/.bin"),
                PathBuf::from("/p/node_modules/.bin"),
            ]
        );
    }

    /// A custom `modulesDir` renames every level, including the scoped
    /// case: `@scope/name` adds a directory hop that is NOT named after
    /// the modules dir, so it must not contribute an entry.
    #[test]
    fn dep_bin_chain_honors_a_custom_modules_dir_and_skips_the_scope_hop() {
        let chain = dep_bin_chain(Path::new("/p/mods/@scope/name"), Path::new("/p"), "mods");
        assert_eq!(
            chain,
            vec![
                PathBuf::from("/p/mods/@scope/name/mods/.bin"),
                PathBuf::from("/p/mods/.bin"),
            ],
            "the `@scope` directory is not a modules dir and contributes nothing"
        );
    }
}
