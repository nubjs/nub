//! Core logic shared across Nub's CLI crates.

// `collapsible_if` fires on nested `if let { if let }` now that the workspace
// MSRV supports let chains; collapsing every site is cosmetic churn,
// so allow it.
#![allow(clippy::collapsible_if)]

// `println!` and its siblings wait for a slow reader. Unit tests keep std's, whose text the
// harness captures.
#[cfg_attr(not(test), macro_use)]
extern crate nub_output;

pub mod compile;
pub mod config_cache;
pub mod incumbent;
pub mod install_lock;
pub mod kept;
pub mod node;
pub mod pm;
pub mod pnp;
pub mod private_path;
pub mod quarantine;
pub mod resource_limits;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
pub mod tool_range;
pub mod unpacked;
pub mod version_management;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows_security;
pub mod workspace;

/// Where a home folder is, one name per question; shared with the vendored engine.
pub use nub_home as home;
/// The host guard, re-exported for crates that reach it only through nub-core
/// (the launcher).
pub use nub_host_guard as host_guard;
/// The one reader of every `package.json`; shared with the vendored engine.
pub use nub_package_json as package_json;

/// A random suffix for a staging path. `RandomState` is std's only door to the
/// OS random source, and every instance has its own keys.
///
/// Never use the pid alone. Containers that share a cache volume each have a
/// pid 1, and a restarted container gets its old pids back, so two runs would
/// stage into one directory.
pub fn rand_suffix() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(())
}

/// Whether this runs in CI: `CI` is set to anything but nothing, `0`, or `false`.
pub fn is_ci() -> bool {
    std::env::var("CI").is_ok_and(|value| {
        let value = value.trim();
        !(value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false"))
    })
}

/// How long a killed run's staging directory stays before a later run removes
/// it. Nothing tells a dead run's directory from a live one's except age.
const STALE_WORK_DIR_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Remove the `.tmp-*` directories that killed downloads left in `store`. A
/// stranded Node extraction is about 90 MB.
pub(crate) fn sweep_stale_work_dirs(store: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(store) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry.file_name().to_string_lossy().starts_with(".tmp-")
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE_WORK_DIR_AGE));
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The platform's PATH-list separator: `;` on Windows, `:` elsewhere (A9). The
/// standard library exposes no constant for this — only `env::join_paths` /
/// `env::split_paths` use it internally — so it's named once here for the
/// handful of sites that build a PATH by concatenation.
pub const PATH_LIST_SEPARATOR: &str = if cfg!(windows) { ";" } else { ":" };

/// The filenames a bare command name can take inside one PATH directory. On
/// Windows a tool is spelled with an extension on disk — `llvm-strip.exe` — so a
/// probe for `dir.join(name)` there matches nothing and its caller silently
/// concludes the tool is absent. Every such probe goes through here so the
/// PATHEXT rule is written once: the launcher's Node discovery and the
/// compiler's strip lookup previously carried separate copies of it.
///
/// Offered candidates are the PATHEXT entries `Command` can actually start, which
/// is narrower than PATHEXT itself but wider than the executable image formats.
/// A `.BAT`/`.CMD` counts: std detects that suffix on an explicit path and
/// substitutes `cmd.exe` to interpret it (`sys::process::windows`), so a batch
/// wrapper on PATH — a common shape for `curl` — is a tool the caller can run.
/// A `.PS1` or `.VBS` is not, and offering one would hand back a path that fails
/// at spawn, which the callers' shared rule forbids: a candidate that cannot run
/// must lose to the next one rather than be selected.
///
/// This narrowing is only sound because callers receive the matched PATH and
/// spawn THAT. Resolving the bare name again at spawn would find only `.exe`,
/// which is what makes the distinction load-bearing rather than academic.
///
/// A name that already carries an extension is taken as spelled, and whether that
/// spelling runs is the caller's business.
#[cfg(windows)]
fn command_candidates(dir: &std::path::Path, name: &str) -> Vec<std::path::PathBuf> {
    if std::path::Path::new(name).extension().is_some() {
        return vec![dir.join(name)];
    }
    let configured = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    configured
        .split(';')
        .filter(|extension| {
            matches!(
                extension.to_ascii_uppercase().as_str(),
                ".EXE" | ".COM" | ".BAT" | ".CMD"
            )
        })
        .map(|extension| dir.join(format!("{name}{extension}")))
        .collect()
}

/// See the Windows counterpart. Elsewhere a command is spelled on disk exactly as
/// it is invoked, so there is one candidate.
#[cfg(not(windows))]
fn command_candidates(dir: &std::path::Path, name: &str) -> Vec<std::path::PathBuf> {
    vec![dir.join(name)]
}

/// Whether a candidate is a file this process could actually execute. On Unix a
/// present-but-non-executable file is not a usable tool, and letting it win would
/// turn a clean "not found" into a spawn failure further along.
fn is_executable_file(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// The folders to look a program up in, in the order of `path`. An empty entry, as a
/// doubled separator makes one, is the current folder by POSIX. Windows skips it.
pub fn path_dirs(path: &std::ffi::OsStr) -> impl Iterator<Item = std::path::PathBuf> {
    std::env::split_paths(path).filter(|dir| cfg!(not(windows)) || !dir.as_os_str().is_empty())
}

/// The first of `names` that resolves to an executable file on `path`, as the
/// matched PATH ITSELF. Returning the path rather than the name is what keeps
/// discovery and execution aligned: resolving the name a second time at spawn can
/// land on a different PATH entry or a different extension than the one just
/// proved to exist.
///
/// Search is name-major — every directory is tried for the first name before the
/// second is considered — so an earlier name is a genuine preference rather than
/// a tie broken by PATH order.
pub fn find_on_path_in(
    path: Option<&std::ffi::OsStr>,
    names: &[&str],
) -> Option<std::path::PathBuf> {
    let path = path?;
    names
        .iter()
        .find_map(|name| all_on_path_in(path, name).next())
}

/// Every executable file `name` resolves to on `path`, one for each folder that has it.
pub fn all_on_path_in<'a>(
    path: &'a std::ffi::OsStr,
    name: &'a str,
) -> impl Iterator<Item = std::path::PathBuf> + 'a {
    path_dirs(path).filter_map(move |dir| {
        command_candidates(&dir, name)
            .into_iter()
            .find(|candidate| is_executable_file(candidate))
    })
}

/// [`find_on_path_in`] against this process's own `PATH`.
pub fn find_on_path(names: &[&str]) -> Option<std::path::PathBuf> {
    find_on_path_in(std::env::var_os("PATH").as_deref(), names)
}

#[cfg(test)]
mod tests {
    use super::{PATH_LIST_SEPARATOR, find_on_path_in, path_dirs};
    use std::path::PathBuf;

    /// Writes `name` into `dir` and makes it executable, so it is a candidate the
    /// probe is allowed to return rather than a file that only looks like one.
    fn put_tool(dir: &std::path::Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    /// Asserts the probe resolved to `expected`, ignoring extension case.
    ///
    /// The candidate is built from the PATHEXT entry, and Windows spells that
    /// `.EXE` while the file on disk is `llvm-strip.exe`. Both name the same file
    /// on a case-insensitive filesystem and both spawn, so requiring byte
    /// equality would be asserting an incidental property of PATHEXT rather than
    /// the contract, which is that the probe finds the right FILE and hands back
    /// something runnable. A probe that finds nothing still fails this.
    fn assert_resolved(found: Option<PathBuf>, expected: &std::path::Path) {
        let found = found.unwrap_or_else(|| {
            panic!(
                "expected the probe to resolve {}, got None",
                expected.display()
            )
        });
        assert!(
            found.is_file(),
            "the probe returned {}, which is not a file",
            found.display()
        );
        assert_eq!(
            found.to_string_lossy().to_lowercase(),
            expected.to_string_lossy().to_lowercase(),
            "the probe resolved to the wrong file"
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nub-core-path-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The regression this guards: probing for a bare `llvm-strip` on Windows,
    /// where the tool is on disk as `llvm-strip.exe`. A probe that only tries the
    /// bare spelling finds nothing, and `nub compile`'s caller then embeds an
    /// unstripped Node — quietly, and about 4 MB heavier — on every Windows host.
    /// Driving the real entry point is the point: asserting on candidate
    /// generation alone stays green against the bare-`join` implementation.
    #[test]
    fn a_bare_name_resolves_to_the_hosts_own_spelling() {
        let dir = scratch("spelling");
        let spelled = if cfg!(windows) {
            "llvm-strip.exe"
        } else {
            "llvm-strip"
        };
        let expected = put_tool(&dir, spelled);

        let path = std::env::join_paths([&dir]).unwrap();
        assert_resolved(find_on_path_in(Some(&path), &["llvm-strip"]), &expected);
        assert_eq!(
            find_on_path_in(Some(&path), &["definitely-not-a-stripper"]),
            None,
            "a tool that is absent must not resolve"
        );
    }

    /// An earlier name wins even when a later one sits in an earlier PATH entry,
    /// because `llvm-strip` is preferred over `strip` for reasons PATH order knows
    /// nothing about (it is the only one that handles a foreign object format).
    #[test]
    fn an_earlier_name_outranks_path_order() {
        let first = scratch("pref-first");
        let second = scratch("pref-second");
        put_tool(&first, if cfg!(windows) { "strip.exe" } else { "strip" });
        let preferred = put_tool(
            &second,
            if cfg!(windows) {
                "llvm-strip.exe"
            } else {
                "llvm-strip"
            },
        );

        let path = std::env::join_paths([&first, &second]).unwrap();
        // Name-major: the preferred tool wins from a later PATH entry.
        assert_resolved(
            find_on_path_in(Some(&path), &["llvm-strip", "strip"]),
            &preferred,
        );
    }

    /// A file that is present but carries no execute bit is not a usable tool.
    /// Accepting it would turn a clean "not found" — which callers handle, by
    /// falling back or naming the missing tool — into a spawn failure further
    /// along, where the cause is much harder to read.
    #[cfg(unix)]
    #[test]
    fn a_file_without_the_execute_bit_does_not_resolve() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("nonexec");
        let path = dir.join("llvm-strip");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let joined = std::env::join_paths([&dir]).unwrap();
        assert_eq!(
            find_on_path_in(Some(&joined), &["llvm-strip"]),
            None,
            "a non-executable file must not satisfy a probe whose result gets spawned"
        );
    }

    /// A batch wrapper on PATH is a real tool: std substitutes `cmd.exe` for an
    /// explicit `.bat`/`.cmd` path, so the launcher can run one and has always
    /// been able to — that is how a PATH-provided `curl` often arrives. Dropping
    /// these would narrow discovery that already works.
    #[cfg(windows)]
    #[test]
    fn a_batch_wrapper_resolves_because_std_can_run_one() {
        let dir = scratch("batch");
        let wrapper = put_tool(&dir, "curl.bat");
        let path = std::env::join_paths([&dir]).unwrap();
        assert_resolved(find_on_path_in(Some(&path), &["curl"]), &wrapper);
    }

    /// A script PATHEXT lists but nothing can start directly must not be offered:
    /// `CreateProcessW` cannot launch it and std substitutes a shell only for
    /// `.bat`/`.cmd`, so returning one would trade a clean "not found" for a spawn
    /// failure. `.VBS` is the case to pick because Windows ships it in the default
    /// PATHEXT — dropping the filter really does start offering it, which is what
    /// keeps this test able to fail.
    #[cfg(windows)]
    #[test]
    fn a_script_std_cannot_start_is_not_offered_as_a_tool() {
        let dir = scratch("vbs");
        put_tool(&dir, "curl.vbs");
        let path = std::env::join_paths([&dir]).unwrap();
        assert_eq!(
            find_on_path_in(Some(&path), &["curl"]),
            None,
            "a .vbs cannot be started directly, so it must not satisfy the probe"
        );
    }

    #[test]
    fn an_empty_path_entry_is_a_folder_except_on_windows() {
        let path = format!("a{PATH_LIST_SEPARATOR}{PATH_LIST_SEPARATOR}b");
        let folders: &[&str] = if cfg!(windows) {
            &["a", "b"]
        } else {
            &["a", "", "b"]
        };
        assert!(
            path_dirs(path.as_ref()).eq(folders.iter().map(PathBuf::from)),
            "{path}"
        );
    }

    #[test]
    fn path_list_separator_matches_platform() {
        // Derive the real separator from std (join_paths uses the platform's)
        // and assert our const agrees — catches a `;`/`:` swap and, on the
        // windows-latest CI leg, confirms the Windows value is `;` (A9).
        let joined = std::env::join_paths(["a", "b"]).unwrap();
        assert_eq!(
            joined.to_string_lossy(),
            format!("a{PATH_LIST_SEPARATOR}b"),
            "PATH_LIST_SEPARATOR must match std's path-list separator"
        );
    }
}
