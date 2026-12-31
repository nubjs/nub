//! Where a home folder is. Windows has three answers, and they differ: `HOME`, which
//! Git Bash and MSYS2 set; `USERPROFILE`, which a caller can redirect; and the folder of
//! the signed-in account. Each program picks its own order, so there is no one home to
//! ask for: a caller names the question, and a lookup anywhere else fails
//! `scripts/home-folder.test.mts`.
//!
//! On macOS and Linux every question comes down to `HOME`, and then to the account
//! where the question has one.

use std::path::PathBuf;

#[cfg(windows)]
use dirs_next::home_dir as folder_of_account;
#[cfg(not(windows))]
use std::env::home_dir as folder_of_account;

/// The variable the system itself keeps the home folder in.
const SYSTEM_VAR: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

fn var(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name).filter(|value| !value.is_empty());
    value.map(PathBuf::from)
}

/// The user's home, as Node's `os.homedir()` finds it, and pnpm and Yarn with it. For a
/// `~/` the user wrote, and for the files other tools keep there.
pub fn user_home() -> Option<PathBuf> {
    var(SYSTEM_VAR).or_else(account_home)
}

/// The home npm reads the user's configuration from: `HOME` first, on Windows too.
pub fn npm_home() -> Option<PathBuf> {
    var("HOME").or_else(user_home)
}

/// The home Bun reads the user's configuration from. Without the variable there is none.
pub fn bun_home() -> Option<PathBuf> {
    var(SYSTEM_VAR)
}

/// The home of the shell that Nub was started from: `HOME`, or `USERPROFILE` where
/// `cmd` or PowerShell left that unset. `None` for a process with neither, which stands in
/// nobody's shell and must not end up in the account's folder.
///
/// For the shell's profile files, and for what the engine stores (global commands, the
/// store and its cache): it has always gone by this order, and nothing stored may move.
pub fn shell_home() -> Option<PathBuf> {
    var("HOME").or_else(bun_home)
}

/// The home of the signed-in account. On Windows no variable changes it, so it is the one
/// to trust: whoever starts a program chooses its variables. Also for what Nub keeps
/// outside the engine (its cache, the downloaded Nodes, the shims, the user's `nub.jsonc`),
/// which has always been there.
pub fn account_home() -> Option<PathBuf> {
    folder_of_account()
}

/// Whose rule finds the folder with the user's `.npmrc`, which a login is read from and
/// saved to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NpmrcHome {
    #[default]
    Npm,
    /// As Node finds it: pnpm and Yarn.
    Node,
    Bun,
}

impl NpmrcHome {
    pub fn dir(self) -> Option<PathBuf> {
        match self {
            Self::Npm => npm_home(),
            Self::Node => user_home(),
            Self::Bun => bun_home(),
        }
    }

    /// The folder by the rule that `of_project` finds, which is asked only where the
    /// rules can differ. Finding a project's package manager reads files in every folder
    /// above it, and almost everywhere the answer is the same.
    pub fn dir_by(of_project: impl FnOnce() -> Self) -> Option<PathBuf> {
        let home = npm_home();
        if home == bun_home() {
            return home;
        }
        of_project().dir()
    }
}
