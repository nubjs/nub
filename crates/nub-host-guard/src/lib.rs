//! Keeps test and development builds of nub from changing the developer's real
//! environment, and from bringing third-party code onto a developer machine.
//!
//! A test, a reproduction or a one-off smoke test runs the same binary a user
//! does, with nothing in its arguments to say it is not real. What differs is
//! the build: every test binary and every development build (`cargo test`, the
//! `dev` and `fast` profiles, `nub-dev`, `cargo run`) has debug assertions, and
//! a shipped release does not. So the guard is on in every such build, and in
//! any build run with `__NUB_HOST_GUARD=1` (how a harness driving a release
//! binary opts in). Nothing turns it off.
//!
//! Three rules:
//!
//! - **Persistent user locations** (a shell profile, a directory nub puts on
//!   PATH, the global package and bin directories, user-scope config and
//!   credentials) change only inside the temp directory. A test that exercises
//!   one points HOME and the XDG directories there; one that forgets fails
//!   instead of editing the real `~/.zshrc`. Enforced on every host, CI
//!   builders included.
//! - **Third-party code** (package tarballs, git dependencies, Node and other
//!   runtime binaries, nub releases) is downloaded only on disposable
//!   infrastructure: a GitHub Actions runner, or a builder that exports
//!   `__NUB_DISPOSABLE_HOST=1`. The marker is ignored on macOS, where the only
//!   disposable hosts are CI runners, so it cannot switch the rule off on a
//!   developer's Mac. Metadata (packuments, version indexes) carries no code and
//!   is not refused.
//! - **Dependency code** (a package's lifecycle scripts, the implicit
//!   `node-gyp rebuild`) runs only on disposable infrastructure too, refused
//!   before any interpreter starts. The download rule alone does not cover it:
//!   a package already on disk, in a store or a `file:` directory, needed no
//!   download to get there.
//!
//! The rules guard the developer and the builder, not users: a release build
//! without the variable never consults them.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

/// Turns the guard on in a build without debug assertions. Only ever enables.
pub const GUARD_VAR: &str = "__NUB_HOST_GUARD";

/// Names a non-macOS host as disposable infrastructure (the cloud builder).
pub const DISPOSABLE_VAR: &str = "__NUB_DISPOSABLE_HOST";

/// Whether this process enforces the guard.
pub fn active() -> bool {
    active_with(cfg!(debug_assertions), env_var)
}

fn env_var(key: &str) -> Option<OsString> {
    std::env::var_os(key)
}

fn active_with(debug_build: bool, var: impl Fn(&str) -> Option<OsString>) -> bool {
    debug_build || var(GUARD_VAR).is_some_and(|v| v == "1")
}

/// Whether this host is disposable infrastructure, where third-party code may
/// be downloaded.
pub fn disposable_host() -> bool {
    disposable_with(cfg!(target_os = "macos"), env_var)
}

fn disposable_with(macos: bool, var: impl Fn(&str) -> Option<OsString>) -> bool {
    on_github_actions(&var) || (!macos && var(DISPOSABLE_VAR).is_some_and(|v| v == "1"))
}

fn on_github_actions(var: &impl Fn(&str) -> Option<OsString>) -> bool {
    var("GITHUB_ACTIONS").is_some_and(|v| v == "true")
}

/// A guarded operation the guard refused. Converts into `anyhow` and `miette`
/// errors through `std::error::Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

/// Refuse to change `path`, a persistent user location described by `what`
/// ("shell profile", "global bin directory"), unless it lies inside the temp
/// directory. Call it on the write path itself, before anything is created.
pub fn check_persistent_write(path: &Path, what: &str) -> Result<(), Refusal> {
    if !active() || is_inside_temp(path) {
        return Ok(());
    }
    Err(Refusal(format!(
        "refusing to change the {what} at {}: this is a test or development build of nub, \
         which changes a persistent user location only inside the temp directory. Point HOME \
         and every XDG_* directory at a scratch directory under {}.",
        path.display(),
        std::env::temp_dir().display(),
    )))
}

/// Refuse to download `what` (third-party code) from `source` on a host that is
/// not disposable. Call it before the request is sent.
pub fn check_code_fetch(what: &str, source: &str) -> Result<(), Refusal> {
    refuse_off_disposable_host(|| format!("download {what} from {}", redact_source(source)))
}

/// Refuse to run `what` (a dependency's lifecycle script or native build) on a
/// host that is not disposable. Call it before the interpreter is spawned.
pub fn check_dependency_code(what: &str) -> Result<(), Refusal> {
    refuse_off_disposable_host(|| format!("run {what}"))
}

fn refuse_off_disposable_host(action: impl FnOnce() -> String) -> Result<(), Refusal> {
    if !active() || disposable_host() {
        return Ok(());
    }
    Err(Refusal(format!(
        "refusing to {}: this is a test or development build of nub, and this host is not \
         disposable infrastructure. Run it in CI, or on a disposable builder \
         (`nub scripts/remote-build.ts --job adhoc --script <file>`).",
        action(),
    )))
}

/// Whether `path`, which need not exist yet, resolves inside the temp
/// directory: `std::env::temp_dir()`, `/tmp` on Unix, and `$RUNNER_TEMP` on a
/// GitHub Actions runner. Also decides which PATH entries are ephemeral.
pub fn is_inside_temp(path: &Path) -> bool {
    let Some(path) = resolve(path) else {
        return false;
    };
    temp_roots().iter().any(|root| path.starts_with(root))
}

fn temp_roots() -> Vec<PathBuf> {
    let mut roots = vec![std::env::temp_dir()];
    if cfg!(unix) {
        roots.push(PathBuf::from("/tmp"));
    }
    if on_github_actions(&env_var)
        && let Some(runner_temp) = env_var("RUNNER_TEMP").filter(|v| !v.is_empty())
    {
        roots.push(PathBuf::from(runner_temp));
    }
    // A temp root that is a filesystem root (`TMPDIR=/`) would make every path
    // "temporary" and switch the persistent-write rule off.
    roots
        .iter()
        .filter_map(|root| resolve(root.as_path()))
        .filter(|root| root.parent().is_some())
        .collect()
}

/// `path` made absolute with every symlink resolved, for a path that may not
/// exist yet: the deepest existing ancestor is canonicalized and the missing
/// tail re-attached. A missing component cannot be a symlink, and `file_name`
/// never yields `..`, so the tail cannot climb back out of where it was
/// resolved. `None` when nothing resolves (including a missing `..`), which
/// callers treat as "not temp".
fn resolve(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut tail = Vec::new();
    let mut cursor = absolute.as_path();
    loop {
        if let Ok(real) = cursor.canonicalize() {
            return Some(tail.iter().rev().fold(real, |acc, part| acc.join(part)));
        }
        tail.push(cursor.file_name()?.to_owned());
        cursor = cursor.parent()?;
    }
}

/// `scheme://user:token@host/…?q#f` → `scheme://***@host/…`, so a refusal never
/// prints a credential carried in a URL's userinfo, query or fragment.
fn redact_source(source: &str) -> String {
    let source = source.find(['?', '#']).map_or(source, |end| &source[..end]);
    let Some(scheme_end) = source.find("://") else {
        return source.to_string();
    };
    let authority_start = scheme_end + 3;
    let authority_end = source[authority_start..]
        .find('/')
        .map_or(source.len(), |i| authority_start + i);
    match source[authority_start..authority_end].rfind('@') {
        Some(at) => format!(
            "{}***{}",
            &source[..authority_start],
            &source[authority_start + at..]
        ),
        None => source.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nub-host-guard-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Root-anchored and absent, so it is outside temp on every host without
    /// touching anything real (on Windows it lands on the current drive's root).
    fn outside() -> PathBuf {
        PathBuf::from("/nub-host-guard-probe/home/.zshrc")
    }

    #[test]
    fn debug_builds_always_guard_and_the_variable_only_enables() {
        assert!(active_with(true, vars(&[])));
        assert!(active_with(true, vars(&[(GUARD_VAR, "0")])));
        assert!(active_with(false, vars(&[(GUARD_VAR, "1")])));
        assert!(!active_with(false, vars(&[(GUARD_VAR, "0")])));
        assert!(!active_with(false, vars(&[])));
    }

    #[test]
    fn only_github_actions_counts_as_disposable_on_macos() {
        let gha = vars(&[("GITHUB_ACTIONS", "true")]);
        assert!(disposable_with(true, &gha));
        assert!(disposable_with(false, &gha));
        let marker = vars(&[(DISPOSABLE_VAR, "1")]);
        assert!(
            disposable_with(false, &marker),
            "a builder's marker counts off macOS"
        );
        assert!(
            !disposable_with(true, &marker),
            "the marker never counts on macOS"
        );
        assert!(!disposable_with(
            false,
            vars(&[("GITHUB_ACTIONS", "false")])
        ));
        assert!(
            !disposable_with(false, vars(&[("CI", "true")])),
            "CI alone is not disposable"
        );
        assert!(!disposable_with(false, vars(&[])));
    }

    #[test]
    fn a_missing_path_under_temp_is_inside_it() {
        let dir = scratch("inside");
        assert!(is_inside_temp(&dir.join("home").join(".zshrc")));
        assert!(is_inside_temp(&dir));
    }

    #[test]
    fn climbing_out_of_temp_through_dotdot_is_outside() {
        let dir = scratch("dotdot");
        let mut escape = dir.clone();
        for _ in 0..dir.components().count() + 2 {
            escape.push("..");
        }
        escape.push("nub-host-guard-probe");
        escape.push(".zshrc");
        assert!(
            !is_inside_temp(&escape),
            "{} resolved inside temp",
            escape.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_temp_is_outside() {
        let dir = scratch("symlink");
        let link = dir.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/", &link).unwrap();
        assert!(!is_inside_temp(
            &link.join("nub-host-guard-probe").join(".zshrc")
        ));
    }

    #[test]
    fn a_persistent_write_outside_temp_is_refused_by_a_guarded_build() {
        let result = check_persistent_write(&outside(), "shell profile");
        assert_eq!(
            result.is_err(),
            active(),
            "refused exactly when the guard is on"
        );
        if let Err(refusal) = result {
            let message = refusal.to_string();
            assert!(message.contains("shell profile"), "{message}");
            assert!(message.contains("nub-host-guard-probe"), "{message}");
        }
        assert!(check_persistent_write(&scratch("write").join(".zshrc"), "shell profile").is_ok());
    }

    #[test]
    fn dependency_code_runs_only_where_downloads_may() {
        let result = check_dependency_code("the postinstall script of probe@1.0.0");
        assert_eq!(
            result.is_err(),
            active() && !disposable_host(),
            "refused exactly when a download would be"
        );
        if let Err(refusal) = result {
            let message = refusal.to_string();
            assert!(
                message.starts_with("refusing to run the postinstall script of probe@1.0.0:"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_refused_download_never_prints_url_credentials() {
        assert_eq!(
            redact_source("https://user:secret@registry.example.com/pkg/-/pkg-1.0.0.tgz"),
            "https://***@registry.example.com/pkg/-/pkg-1.0.0.tgz"
        );
        assert_eq!(
            redact_source("https://registry.example.com/a@1/-/a.tgz"),
            "https://registry.example.com/a@1/-/a.tgz",
            "an `@` after the authority is not userinfo"
        );
        assert_eq!(
            redact_source("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
        assert_eq!(
            redact_source("https://u:p@registry.example.com/p/-/p-1.0.0.tgz?token=secret#x"),
            "https://***@registry.example.com/p/-/p-1.0.0.tgz",
            "a query or fragment can carry a token too"
        );
    }
}
