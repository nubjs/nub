//! The lockfile of a project that turned it off (`lockfile=false`).
//!
//! npm and pnpm record what they installed inside `node_modules` as well, in
//! `.package-lock.json` and `.pnpm/lock.yaml`. A project without a lockfile goes by that
//! record, so its next install keeps the versions it has. Here that record is the lockfile
//! itself, in the project's own format, kept in a folder of `node_modules`.
//!
//! Only where the file is on disk differs. Every path that is passed around is still the
//! one the lockfile has in the project, which its entries are relative to. So a command
//! reads and writes the lockfile without a word about the setting, and the project's own
//! files are never touched.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The folder that keeps the lockfile of the project at `project_dir`, when the project
/// has none of its own.
pub fn kept_lockfile_dir(project_dir: &Path) -> Option<PathBuf> {
    // An install asks for every name a lockfile can have, several times over, and the
    // answer takes the project's settings.
    static DIRS: OnceLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> = OnceLock::new();
    let dir_of = aube_util::engine_context().kept_lockfile_dir?;
    let dirs = DIRS.get_or_init(Mutex::default);
    if let Ok(dirs) = dirs.lock()
        && let Some(dir) = dirs.get(project_dir)
    {
        return dir.clone();
    }
    let dir = dir_of(project_dir);
    if let Ok(mut dirs) = dirs.lock() {
        dirs.insert(project_dir.to_path_buf(), dir.clone());
    }
    dir
}

/// Where the lockfile that a project has at `path` is on disk.
pub fn on_disk(path: &Path) -> Cow<'_, Path> {
    let kept = path.parent().and_then(kept_lockfile_dir);
    match (kept, path.file_name()) {
        (Some(dir), Some(name)) => Cow::Owned(dir.join(name)),
        _ => Cow::Borrowed(path),
    }
}

/// Leave the lockfile at `path` as the only one kept. The project's format can change, and
/// a file in the old one would say what an earlier install picked.
pub(crate) fn keep_only(path: &Path) {
    let Some(entries) = path
        .parent()
        .and_then(kept_lockfile_dir)
        .and_then(|dir| std::fs::read_dir(dir).ok())
    else {
        return;
    };
    for entry in entries.flatten() {
        if Some(entry.file_name().as_os_str()) != path.file_name() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
