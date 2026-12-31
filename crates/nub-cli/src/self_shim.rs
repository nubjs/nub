//! nub self-shim — honor `packageManager: "nub@x.y.z"` by provisioning that exact
//! nub and delegating (`exec`) to it, corepack's model applied to nub itself.
//!
//! When a project's workspace-root manifest pins a *different* exact nub than the
//! running one, a PM mutating verb (`install`/`add`/…) provisions the pinned nub
//! from nub's own release channel and replaces the process with it, so every
//! contributor and CI runs byte-identical package-manager behavior. This module
//! owns the pure *decision*; `cli::provision_self` / `cli::delegate_to_self` own
//! the fetch-verify-exec.
//!
//! HOT PATH: the flagship `nub <file>` runner, `run`/`watch`, `nubx`, `upgrade`,
//! and `node` never reach a manifest read — [`delegate_target`] gates on the verb
//! allowlist FIRST (a pure string compare). Only a delegating PM verb reads the
//! workspace-root pin, a read those verbs already make downstream.
//!
//! LOOP-SAFETY: delegation fires only on an EXACT `nub@X.Y.Z` that differs from
//! the running version, with the re-entry guard unset and the opt-out off. The
//! child runs with `__NUB_SELF_DISPATCHED=<version>`, whose mere presence
//! suppresses ALL further delegation ([`decide`] returns `Continue`
//! unconditionally when it is set) — no exec loop is reachable. Exact-version-only
//! pins mean a spec can never resolve to a different concrete string across the
//! boundary (corepack enforces the same for the field).
//!
//! INTEGRITY: the delegated artifact is nub's own per-platform release binary,
//! SHA-256-verified against the published `.sha256` sidecar before it runs (see
//! `cli::provision_self`). nub's `packageManager` self-pin carries NO `+sha512`
//! (unlike a pnpm/yarn pin, whose hash covers a platform-independent npm tarball),
//! and one hash could not cover 8 per-platform binaries — so the release-channel
//! checksum is the integrity anchor, not the pin.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use nub_core::node::argv::Arg;
use usage_rs::argv::{Event, Parser};

/// Set on a delegated child so it never re-delegates — the exec-loop guard,
/// keyed to the resolved concrete version. Internal `__NUB_` plumbing (brand-
/// exempt), never a user knob.
pub(crate) const SELF_DISPATCHED_ENV: &str = "__NUB_SELF_DISPATCHED";

/// The user-facing opt-out: a falsey value disables auto-delegation tree-wide and
/// is inherited by every descendant. Positive-default spelling (modelled on
/// `NODE_COMPAT`) — only an explicit falsey value turns the feature off. `NUB_*`
/// is a sanctioned PM knob (`NUB_CACHE_DIR`/`NUB_CONCURRENCY`).
pub(crate) const SELF_SHIM_ENV: &str = "NUB_SELF_SHIM";

/// The PM mutating verbs that delegate to a pinned nub — the set whose deliverable
/// is a *committed* artifact (lockfile + store/linker layout), where "everyone
/// runs the same nub" is a checkable property that lockfile-compat alone doesn't
/// pin. Everything else is exempt: the file runner and `run`/`watch` (non-
/// committed output, latency-critical), `nubx`/`dlx` (ephemeral), `upgrade`
/// (nub's self-update — a category error to delegate), `node` (orthogonal to the
/// nub version), and read-only queries.
fn is_delegating_verb(verb: &str) -> bool {
    // `install`/`i`/`ci` are top-level SUBCOMMANDS (not ENGINE_VERBS); the rest
    // resolve through the alias-aware engine registry so `a`→add, `rm`→remove,
    // `up`→update all count. `upgrade` is deliberately NOT an `update` alias in
    // nub (it is the self-update), so `lookup_verb` never maps it here.
    if matches!(verb, "install" | "i" | "ci") {
        return true;
    }
    matches!(
        crate::pm_engine::lookup_verb(verb).map(|v| v.canonical),
        Some("add" | "remove" | "update" | "import" | "dedupe" | "prune")
    )
}

/// Whether auto-delegation is opted out via `NUB_SELF_SHIM` — a falsey value
/// (`0`/`false`/`no`/`off`, case-insensitive). Unset or any other value = enabled.
fn opted_out() -> bool {
    match std::env::var(SELF_SHIM_ENV) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => false,
    }
}

/// The delegation decision — computed purely from its inputs (no I/O) so it is
/// exhaustively unit-testable and the loop-safety argument is inspectable.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Run in-process: the hot path, no pin, a matching pin, or a re-entry.
    Continue,
    /// Provision + exec this exact nub version.
    Delegate(semver::Version),
    /// Print this one-line stderr notice, then run in-process.
    Notice(String),
}

/// The loop-safe core decision. `declared` is the workspace-root `packageManager`
/// field's `(name, version)` (with `+sha512` build-metadata already stripped);
/// `running` is the running nub's version; `guard_set` is whether
/// `__NUB_SELF_DISPATCHED` is present; `opted_out` is the `NUB_SELF_SHIM` opt-out;
/// `platform_supported` is whether nub publishes a release build for this OS/arch.
/// The caller has already confirmed the verb is a delegating one.
fn decide(
    declared: Option<(String, Option<String>)>,
    running: &semver::Version,
    guard_set: bool,
    opted_out: bool,
    platform_supported: bool,
) -> Plan {
    // No pin, or a name-only pin with no version → nothing to honor.
    let Some((name, Some(pinned_raw))) = declared else {
        return Plan::Continue;
    };
    // Only a nub self-pin is our concern; a foreign PM pin is the engine's.
    if name != "nub" {
        return Plan::Continue;
    }
    // Re-entry guard: presence-first and UNCONDITIONAL. A delegated child — and
    // any nested delegating verb beneath it — never re-delegates. Checked before
    // parsing so no input shape can bypass the primary loop-safety stop.
    if guard_set {
        return Plan::Continue;
    }
    // Exact-version-only (corepack mandates it for the field; also loop-safety —
    // a range/tag could resolve to a different concrete string across the exec).
    let Ok(pinned) = semver::Version::parse(&pinned_raw) else {
        return Plan::Notice(format!(
            "nub: packageManager pins nub@{pinned_raw}, which isn't an exact version — \
             running with your installed nub@{running}. Pin an exact version \
             (e.g. nub@{running}) to auto-provision the pinned nub."
        ));
    };
    // Matching pin → the pinning user's hot path: a field read + a compare, then
    // continue IN-PROCESS. Never respawn when we already are the pinned version
    // (this is the trap the `+sha512` strip in the field reader exists to avoid).
    if pinned == *running {
        return Plan::Continue;
    }
    // A genuine mismatch, but auto-delegation is opted out → coherent notice.
    if opted_out {
        return Plan::Notice(format!(
            "nub: this project pins nub@{pinned}; you're running nub@{running}. \
             Auto-provisioning is disabled (NUB_SELF_SHIM=0) — running with your \
             installed nub."
        ));
    }
    // No published build for this OS/arch → graceful in-process fallback, NOT a
    // hard error. A default-on provision that can't succeed on a whole platform
    // (e.g. one with no release artifact yet) must not brick every install there.
    if !platform_supported {
        return Plan::Notice(format!(
            "nub: this project pins nub@{pinned}, but nub publishes no build for this \
             platform ({}/{}) — running with your installed nub@{running}. Set \
             NUB_SELF_SHIM=0 to silence.",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }
    Plan::Delegate(pinned)
}

/// Resolve the workspace-root pin and decide whether a delegating PM verb should
/// hand off to a pinned nub. Returns the exact version to provision + exec, or
/// `None` to continue in-process (printing any coherent notice as a side effect).
/// `rest` is the resolved subcommand argv (`rest[0]` is the verb); `cwd_override`
/// is the `--cwd` value (a relative path resolved against the current dir).
///
/// The verb-allowlist gate runs FIRST — a non-delegating verb returns with zero
/// I/O, so the flagship `nub <file>` / `run` / `nubx` paths never read the
/// manifest.
pub(crate) fn delegate_target(rest: &[String], cwd_override: Option<&Path>) -> Option<String> {
    let verb = rest.first()?;
    if !is_delegating_verb(verb) {
        return None; // hot path: a pure string compare, no syscalls
    }
    let running = semver::Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
    let guard_set = std::env::var_os(SELF_DISPATCHED_ENV).is_some();
    let effective = effective_cwd(cwd_override);
    // The one manifest read — reached only for a delegating verb, which reads the
    // root manifest downstream anyway (the field reader hits ROOT_MANIFEST_CACHE).
    // The `packageManager` field ONLY (never the devEngines range-of-intent) drives
    // the shim — matching the exact-pin channel corepack enforces.
    let declared = nub_core::pm::resolve::declared_package_manager_field(&effective);
    let platform_supported = crate::cli::platform_target().is_some();
    match decide(
        declared,
        &running,
        guard_set,
        opted_out(),
        platform_supported,
    ) {
        Plan::Continue => None,
        Plan::Notice(msg) => {
            eprintln!("{msg}");
            None
        }
        Plan::Delegate(version) => Some(version.to_string()),
    }
}

/// The first release that reads `ignore-scripts` from configuration. An earlier
/// one takes it only as a flag, so its scripts run unless the hand-off adds it.
const READS_IGNORE_SCRIPTS: semver::Version = semver::Version::new(0, 11, 6);

/// What a delegated line asks of the pinned nub, read by this nub's own tables.
struct Request {
    /// The canonical verb, and `add` for the `install <package>` that is one.
    verb: String,
    global: bool,
    dir: Option<PathBuf>,
    ignore_scripts: Option<bool>,
    /// The parser stops at a word it doesn't know, and what follows is unread.
    unread: bool,
}

impl Request {
    /// `rest` is the command and its words.
    fn read(rest: &[String]) -> Self {
        let add = crate::cli::install_to_add_args(rest);
        let (typed, words) = add.as_deref().unwrap_or(rest).split_at(1);
        let verb = match typed[0].as_str() {
            "i" => "install",
            typed => crate::pm_engine::lookup_verb(typed).map_or(typed, |verb| verb.canonical),
        };
        let mut request = Self {
            verb: verb.to_string(),
            global: false,
            dir: None,
            ignore_scripts: None,
            unread: false,
        };
        let Some(table) = crate::leading::command_table(verb) else {
            request.unread = true;
            return request;
        };
        let words: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
        let mut parser = Parser::new(table, &words);
        while let Some(event) = parser.next_event() {
            let (flag, value) = match event {
                Ok(Event::Flag { flag, value, .. }) => (flag, value.map(String::from_utf8_lossy)),
                Ok(_) => continue,
                Err(_) => {
                    request.unread = true;
                    if rest.iter().any(|word| word == "--ignore-scripts") {
                        request.ignore_scripts = Some(true);
                    }
                    break;
                }
            };
            let on = value.as_deref() != Some("false");
            match flag.longs {
                longs if longs.contains(&"global") => request.global = on,
                longs if longs.contains(&"ignore-scripts") => request.ignore_scripts = Some(on),
                longs if longs.contains(&"dir") => {
                    request.dir = value.map(|dir| PathBuf::from(dir.into_owned()));
                }
                _ => {}
            }
        }
        request
    }

    /// The first release that runs no scripts for this under `--ignore-scripts`.
    /// Before 0.9.0 `add` and `update` took the flag and built dependencies
    /// anyway. A global `add` did until the setting, and `dedupe` had no flag.
    fn obeys_the_flag_since(&self) -> semver::Version {
        match self.verb.as_str() {
            _ if self.unread => READS_IGNORE_SCRIPTS,
            // `install -g` is a global `add`.
            "add" | "install" if self.global => READS_IGNORE_SCRIPTS,
            "install" | "ci" | "remove" | "import" => semver::Version::new(0, 0, 0),
            "add" | "update" => semver::Version::new(0, 9, 0),
            _ => READS_IGNORE_SCRIPTS,
        }
    }
}

/// The argv for the pinned nub: the original, plus `--ignore-scripts` when
/// scripts are off by configuration and `version` would not read that itself.
/// The error is that `version` could run them all the same.
pub(crate) fn handoff_args(
    version: &str,
    rest: &[String],
    args: Vec<OsString>,
    cwd_override: Option<&Path>,
) -> Result<Vec<OsString>, String> {
    let pinned = semver::Version::parse(version).map_err(|err| err.to_string())?;
    if pinned >= READS_IGNORE_SCRIPTS {
        return Ok(args);
    }
    let request = Request::read(rest);
    // An earlier release's `prune` runs no scripts.
    if request.verb == "prune" || !scripts_off(&request, cwd_override) {
        return Ok(args);
    }
    with_scripts_off(&pinned, &request, args)
}

/// Whether this nub would run the request without scripts.
fn scripts_off(request: &Request, cwd_override: Option<&Path>) -> bool {
    // The engine's config policy is that of the process's directory, and
    // neither directory option is applied yet. It is put back for the child,
    // which applies them, and reports one that is missing.
    let original = std::env::current_dir();
    for dir in [cwd_override, request.dir.as_deref()].into_iter().flatten() {
        let _ = std::env::set_current_dir(dir);
    }
    if request.global {
        crate::pm_engine::apply_global_config_policy();
    } else {
        crate::pm_engine::ensure_engine_config_policy();
    }
    let cwd = effective_cwd(None);
    let off = aube::commands::lifecycle_scripts_off(&cwd, request.global, request.ignore_scripts);
    if let Ok(original) = original {
        let _ = std::env::set_current_dir(original);
    }
    off
}

fn with_scripts_off<A: Arg>(
    pinned: &semver::Version,
    request: &Request,
    mut args: Vec<A>,
) -> Result<Vec<A>, String> {
    if *pinned < request.obeys_the_flag_since() {
        return Err(format!(
            "install scripts are turned off, but this project pins nub@{pinned}, which can't \
             keep them off for this command. Pin nub@{READS_IGNORE_SCRIPTS} or later, or set \
             NUB_SELF_SHIM=0 to run with your installed nub."
        ));
    }
    if request.ignore_scripts.is_none() {
        let end = args.iter().position(|arg| arg.as_ref() == "--");
        let flag = "--ignore-scripts".to_string();
        args.insert(end.unwrap_or(args.len()), flag.into());
    }
    Ok(args)
}

/// The dir to read the workspace-root pin from: the `--cwd` override resolved
/// against the process cwd (an absolute override wins; a relative one joins), or
/// the process cwd. Computed WITHOUT mutating the process cwd, so a delegated
/// child re-applies `--cwd` from the original directory exactly once.
fn effective_cwd(cwd_override: Option<&Path>) -> PathBuf {
    let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match cwd_override {
        Some(dir) => base.join(dir),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    #[test]
    fn delegating_allowlist_covers_the_mutating_verbs_and_their_aliases() {
        // The eight families the shim delegates, plus the aliases users type.
        for verb in [
            "install",
            "i",
            "ci",
            "add",
            "a",
            "remove",
            "rm",
            "uninstall",
            "un",
            "update",
            "up",
            "import",
            "dedupe",
            "prune",
        ] {
            assert!(is_delegating_verb(verb), "{verb} should delegate");
        }
    }

    #[test]
    fn exempt_verbs_never_delegate() {
        // The hot path + every non-committed / self-update / orthogonal surface.
        // `upgrade` is the sharpest: it must NOT be treated as an `update` alias.
        for verb in [
            "run",
            "watch",
            "exec",
            "nubx",
            "dlx",
            "x",
            "upgrade",
            "node",
            "pm",
            "agent",
            "list",
            "ls",
            "why",
            "outdated",
            "help",
            "app.ts",
            "./build.js",
            "rebuild",
        ] {
            assert!(!is_delegating_verb(verb), "{verb} must not delegate");
        }
    }

    #[test]
    fn scripts_stay_off_in_a_release_that_reads_only_the_flag() {
        let handed = |pin: &str, line: &str| {
            let args: Vec<String> = line.split(' ').map(String::from).collect();
            with_scripts_off(&v(pin), &Request::read(&args), args).map(|args| args.join(" "))
        };
        for (pin, typed, expected) in [
            ("0.8.3", "i -Cpkg/g", "i -Cpkg/g --ignore-scripts"),
            ("0.8.3", "ci", "ci --ignore-scripts"),
            ("0.8.3", "rm ms", "rm ms --ignore-scripts"),
            ("0.8.3", "rm -g ms", "rm -g ms --ignore-scripts"),
            (
                "0.8.3",
                "install --ignore-scripts",
                "install --ignore-scripts",
            ),
            ("0.9.0", "add ms -- -g", "add ms --ignore-scripts -- -g"),
            ("0.9.0", "i ms", "i ms --ignore-scripts"),
            ("0.9.0", "up -g", "up -g --ignore-scripts"),
        ] {
            let handed = handed(pin, typed);
            assert_eq!(handed.as_deref(), Ok(expected), "{pin}: nub {typed}");
        }
        // These run scripts with the flag or without it, or can't be told not to.
        for (pin, typed) in [
            ("0.8.3", "add ms"),
            ("0.8.3", "install ms --ignore-scripts"),
            ("0.8.3", "up"),
            ("0.11.5", "add -g ms"),
            ("0.11.5", "i -gCpkg ms"),
            ("0.11.5", "dedupe"),
            ("0.11.5", "install --no-such-option -g"),
        ] {
            let refused = handed(pin, typed).expect_err(typed);
            assert!(refused.contains("Pin nub@0.11.6"), "{refused}");
        }
    }

    #[test]
    fn a_request_is_read_as_the_command_reads_it() {
        let read = |line: &str| {
            let args: Vec<String> = line.split(' ').map(String::from).collect();
            let request = Request::read(&args);
            (request.ignore_scripts, request.dir)
        };
        assert_eq!(read("add ms"), (None, None));
        assert_eq!(read("add ms --ignore-scripts"), (Some(true), None));
        assert_eq!(read("ci --ignore-scripts=false"), (Some(false), None));
        assert_eq!(read("add ms -- --ignore-scripts"), (None, None));
        assert_eq!(read("install --dir app"), (None, Some("app".into())));
        assert_eq!(read("add -Capp ms"), (None, Some("app".into())));
        // Unread, so the flag is taken at its word.
        assert_eq!(read("dedupe --ignore-scripts"), (Some(true), None));
    }

    // decide()'s trailing args: (guard_set, opted_out, platform_supported). The
    // common case is (false, false, true) — not a guard, not opted out, a real
    // platform build exists.
    #[test]
    fn no_pin_or_foreign_pin_continues() {
        assert_eq!(
            decide(None, &v("0.2.9"), false, false, true),
            Plan::Continue
        );
        assert_eq!(
            decide(Some(("nub".into(), None)), &v("0.2.9"), false, false, true),
            Plan::Continue,
            "a name-only nub pin has no version to honor"
        );
        assert_eq!(
            decide(
                Some(("pnpm".into(), Some("9.1.0".into()))),
                &v("0.2.9"),
                false,
                false,
                true
            ),
            Plan::Continue,
            "a foreign PM pin is the engine's concern, not the self-shim's"
        );
    }

    #[test]
    fn matching_pin_is_a_silent_no_op() {
        // The `+sha512` strip happens in the field reader upstream — decide sees the
        // bare version. A stripped self-pin equal to the running version must NOT
        // respawn (the regression the whole feature would otherwise ship).
        assert_eq!(
            decide(
                Some(("nub".into(), Some("0.2.9".into()))),
                &v("0.2.9"),
                false,
                false,
                true
            ),
            Plan::Continue
        );
    }

    #[test]
    fn exact_mismatch_delegates() {
        assert_eq!(
            decide(
                Some(("nub".into(), Some("0.1.0".into()))),
                &v("0.2.9"),
                false,
                false,
                true
            ),
            Plan::Delegate(v("0.1.0"))
        );
    }

    #[test]
    fn reentry_guard_suppresses_delegation_unconditionally() {
        // We ARE a delegated child: even a differing exact pin must continue, or
        // the child would re-delegate forever.
        assert_eq!(
            decide(
                Some(("nub".into(), Some("0.1.0".into()))),
                &v("0.2.9"),
                true,
                false,
                true
            ),
            Plan::Continue
        );
    }

    #[test]
    fn opt_out_notices_a_mismatch_without_delegating() {
        let plan = decide(
            Some(("nub".into(), Some("0.1.0".into()))),
            &v("0.2.9"),
            false,
            true,
            true,
        );
        match plan {
            Plan::Notice(msg) => {
                assert!(msg.contains("0.1.0") && msg.contains("0.2.9"));
                assert!(msg.contains("NUB_SELF_SHIM=0"));
            }
            other => panic!("expected a Notice, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_platform_falls_through_in_process() {
        // A default-on provision that can't succeed on a whole platform must NOT
        // brick every install there — it runs in-process with a notice.
        match decide(
            Some(("nub".into(), Some("0.1.0".into()))),
            &v("0.2.9"),
            false,
            false,
            false,
        ) {
            Plan::Notice(msg) => assert!(
                msg.contains("no build for this platform") && msg.contains("NUB_SELF_SHIM=0"),
                "notice: {msg}"
            ),
            other => panic!("expected a Notice, got {other:?}"),
        }
    }

    #[test]
    fn non_exact_pin_notices_and_does_not_delegate() {
        for spec in ["0.2", "latest", "^0.2.0"] {
            match decide(
                Some(("nub".into(), Some(spec.into()))),
                &v("0.2.9"),
                false,
                false,
                true,
            ) {
                Plan::Notice(msg) => assert!(
                    msg.contains(spec) && msg.contains("exact"),
                    "notice for {spec}: {msg}"
                ),
                other => panic!("expected a Notice for {spec}, got {other:?}"),
            }
        }
    }

    /// The `+sha512` regression, end-to-end through the real field reader: nub's
    /// own #255 stamp is `nub@<v>` (bare today) but a hand-written or future
    /// `+sha512`-suffixed self-pin must strip to the bare version so a matching pin
    /// is a silent no-op — never a spurious delegation on nub's own stamp.
    #[test]
    fn sha512_suffixed_self_pin_reads_stripped_and_matches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"x","version":"1.0.0","packageManager":"nub@0.2.9+sha512.deadbeefcafe"}"#,
        )
        .unwrap();
        let declared = nub_core::pm::resolve::declared_package_manager_field(dir.path());
        assert_eq!(
            declared,
            Some(("nub".to_string(), Some("0.2.9".to_string()))),
            "the field reader must strip the +sha512 build metadata"
        );
        assert_eq!(
            decide(declared, &v("0.2.9"), false, false, true),
            Plan::Continue,
            "a suffixed self-pin equal to the running version must NOT delegate"
        );
    }

    /// The self-shim reads the exact `packageManager` field ONLY — a nub named in
    /// the `devEngines` range-of-intent must NOT drive a provision or a not-exact
    /// notice (that would nag on every command for a legitimate range).
    #[test]
    fn devengines_nub_is_not_read_as_a_pin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"x","version":"1.0.0","devEngines":{"packageManager":{"name":"nub","version":">=0.1.0"}}}"#,
        )
        .unwrap();
        assert_eq!(
            nub_core::pm::resolve::declared_package_manager_field(dir.path()),
            None,
            "a devEngines-only nub entry is not the exact packageManager pin"
        );
    }
}
