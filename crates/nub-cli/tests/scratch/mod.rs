//! The user environment of the programs a test starts.
//!
//! A test must not read or write the home, the caches or the temp folder of whoever
//! runs it, nor share them with another test. [`nub`] and [`command`] point a program at
//! folders of the running test's own. A variable the test sets afterwards wins, so a
//! store shared on purpose or a second user is set the usual way.
//!
//! `scripts/host-guard-harnesses.test.mts` keeps the tests from starting a program any
//! other way. `tests/lib/host-guard.{sh,mjs}` do the same for the harnesses outside Rust.
#![allow(dead_code)] // Every test program compiles all of it and uses a part.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

thread_local! {
    // One per test, because libtest runs each test on a thread of its own (with
    // `--test-threads=1` too), and removed with that thread. A thread that a test starts
    // gets another one.
    static DIR: tempfile::TempDir = {
        let temp = std::env::temp_dir();
        // macOS's is a link, `/var` to `/private/var`, and Nub and Node report real
        // paths. On Windows a real path starts with `\\?\`.
        #[cfg(unix)]
        let temp = temp.canonicalize().expect("the temp folder");
        tempfile::Builder::new()
            .prefix("nub-test-")
            .tempdir_in(temp)
            .expect("a scratch folder")
    };
}

/// The running test's own temp folder, which is also the one its programs see. What a
/// test writes belongs here: it goes away with the test, and a test build of Nub refuses
/// to change a user's files outside the temp folder.
pub fn dir() -> PathBuf {
    DIR.with(|dir| dir.path().to_path_buf())
}

/// The running test's own home.
pub fn home() -> PathBuf {
    let home = dir().join("home");
    std::fs::create_dir_all(&home).expect("a scratch home");
    home
}

/// The Nub under test, for a test that links or copies it. To start it, use [`nub`].
pub fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

/// Start the Nub under test, in [`dir`] unless the test sets another folder: this checkout
/// has a `package.json` that asks for a Node, which Nub would go by.
pub fn nub() -> Command {
    command(nub_binary())
}

/// Start any other program, which can be Nub by another name or start Nub itself.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    // What the caller set for Node, a package manager, or Nub outranks the files in `home`
    // or changes what the program does.
    for (name, _) in std::env::vars_os() {
        let lower = name.to_string_lossy().to_ascii_lowercase();
        let prefixes = [
            "node_",
            "npm_",
            "pnpm_",
            "yarn_",
            "bun_",
            "corepack_",
            "nub_",
        ];
        if prefixes.iter().any(|prefix| lower.starts_with(prefix)) {
            command.env_remove(name);
        }
    }
    // An installed Nub that answers to `node` would download a Node into the empty home.
    if let Some(path) = std::env::var_os("PATH") {
        let dirs = ["nub/shims", "nub/node-shim", ".nub/shims", ".nub/node-shim"];
        let shims = |entry: &PathBuf| dirs.iter().any(|dir| entry.ends_with(dir));
        if std::env::split_paths(&path).any(|entry| shims(&entry)) {
            let kept = std::env::split_paths(&path).filter(|entry| !shims(entry));
            command.env(
                "PATH",
                std::env::join_paths(kept).expect("entries of a PATH"),
            );
        }
    }
    command.current_dir(dir()).envs(user_env());
    command.env("__NUB_HOST_GUARD", "1");
    command
}

/// The variables behind [`command`], for a test that starts from an empty environment.
pub fn user_env() -> Vec<(&'static str, PathBuf)> {
    let mut env = home_env(&home());
    // Without `TMPDIR`, which Windows doesn't have.
    let temp: &[&str] = if cfg!(windows) {
        &["TMP", "TEMP"]
    } else {
        &["TMPDIR"]
    };
    env.extend(temp.iter().map(|name| (*name, dir())));
    env
}

/// The variables that make `home` a user's home, with every folder at its default place
/// below it.
pub fn home_env(home: &Path) -> Vec<(&'static str, PathBuf)> {
    let below = |parts: &[&str]| {
        parts
            .iter()
            .fold(home.to_path_buf(), |dir, part| dir.join(part))
    };
    let mut env = vec![
        ("HOME", below(&[])),
        ("USERPROFILE", below(&[])),
        ("ZDOTDIR", below(&[])),
        ("XDG_CONFIG_HOME", below(&[".config"])),
        ("XDG_DATA_HOME", below(&[".local", "share"])),
        ("XDG_CACHE_HOME", below(&[".cache"])),
        ("XDG_STATE_HOME", below(&[".local", "state"])),
        ("XDG_BIN_HOME", below(&[".local", "bin"])),
    ];
    if cfg!(windows) {
        env.push(("APPDATA", below(&["AppData", "Roaming"])));
        env.push(("LOCALAPPDATA", below(&["AppData", "Local"])));
    }
    env
}
