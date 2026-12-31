//! Where a project's lockfile is on disk, if not in the project's own folder.
//!
//! npm and pnpm record what they installed inside `node_modules` as well, in
//! `.package-lock.json` and `.pnpm/lock.yaml`. A project that turned its lockfile off
//! (`lockfile=false`) goes by that record, so its next install keeps the versions it has.
//! Here that record is the lockfile itself, in the project's own format, kept in a folder of
//! `node_modules`.
//!
//! With `lockfileDir`, pnpm keeps the lockfile in the folder it names, and every path in the
//! file starts from there: the project is `..`, and its `./vendor` is `file:../vendor`.
//!
//! Every path that is passed around is still the one the lockfile has in the project, and
//! every path in a graph starts from the project. So a command reads and writes the lockfile
//! without a word about either setting. [`on_disk`] says where the file is, and a [`Frame`]
//! turns the paths of a moved one around as pnpm's format is read and written.

use aube_util::LockfilePlace;
use aube_util::path::{normalize_dep_path, normalize_lexical};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn place_of(project_dir: &Path) -> Option<LockfilePlace> {
    // An install asks for every name a lockfile can have, several times over, and the
    // answer takes the project's settings.
    static PLACES: OnceLock<Mutex<HashMap<PathBuf, Option<LockfilePlace>>>> = OnceLock::new();
    let place_of = aube_util::engine_context().lockfile_place?;
    let places = PLACES.get_or_init(Mutex::default);
    if let Ok(places) = places.lock()
        && let Some(place) = places.get(project_dir)
    {
        return place.clone();
    }
    let place = place_of(project_dir);
    if let Ok(mut places) = places.lock() {
        places.insert(project_dir.to_path_buf(), place.clone());
    }
    place
}

/// The folder that keeps the lockfile of the project at `project_dir`, when the project
/// turned its own off.
pub fn kept_lockfile_dir(project_dir: &Path) -> Option<PathBuf> {
    match place_of(project_dir)? {
        LockfilePlace::Kept(dir) => Some(dir),
        LockfilePlace::Moved { .. } => None,
    }
}

/// Where the lockfile that a project has at `path` is on disk.
pub fn on_disk(path: &Path) -> Cow<'_, Path> {
    let (Some(project_dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Cow::Borrowed(path);
    };
    match place_of(project_dir) {
        Some(LockfilePlace::Kept(dir)) => Cow::Owned(dir.join(name)),
        Some(LockfilePlace::Moved { dir, .. }) if is_moved(name) => Cow::Owned(dir.join(name)),
        _ => Cow::Borrowed(path),
    }
}

/// `lockfileDir` moves the lockfiles in pnpm's format. Another package manager looks for
/// its own in the project.
fn is_moved(name: &std::ffi::OsStr) -> bool {
    let of_others = [
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "bun.lock",
        "bun.lockb",
    ];
    !of_others.iter().any(|it| *it == name)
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

/// The way between the paths in a lockfile that `lockfileDir` moved and those in its graph.
pub(crate) struct Frame {
    from: PathBuf,
    to: PathBuf,
    alone: bool,
}

impl Frame {
    /// From the file to the graph, for the lockfile that a project has at `path`. `None` if
    /// both have the same paths.
    pub fn reading(path: &Path) -> Option<Self> {
        let project_dir = path.parent()?;
        let LockfilePlace::Moved { dir, alone } = place_of(project_dir)? else {
            return None;
        };
        Some(Self {
            from: dir,
            to: std::path::absolute(project_dir).ok()?,
            alone,
        })
    }

    /// From the graph to the file.
    pub fn writing(path: &Path) -> Option<Self> {
        let Self { from, to, alone } = Self::reading(path)?;
        Some(Self {
            from: to,
            to: from,
            alone,
        })
    }

    pub fn path(&self, path: &str) -> String {
        let path = normalize_lexical(&self.from.join(path));
        let path = pathdiff::diff_paths(&path, &self.to).unwrap_or(path);
        normalize_dep_path(&path.to_string_lossy())
    }

    /// A package's key or its spelling on an edge, without peers. `None` if it names no path.
    pub fn source(&self, spelling: &str) -> Option<String> {
        let at = ["file:", "link:"].iter().find_map(|it| spelling.find(it))?;
        let is_source = at == 0 || spelling[..at].ends_with('@');
        let (kind, path) = spelling.split_at(at + "file:".len());
        is_source.then(|| format!("{kind}{}", self.path(path)))
    }

    /// Whether the project at `importer` in the graph is none of this one's, so that a write
    /// would drop it.
    pub fn is_foreign(&self, importer: &str) -> bool {
        let is_outside = importer.split('/').next() == Some("..");
        // On another drive of Windows.
        let is_outside = is_outside || Path::new(importer).is_absolute();
        is_outside || self.alone && importer != "."
    }
}

#[cfg(test)]
mod tests {
    /// No relative path leads to another drive.
    #[cfg(windows)]
    #[test]
    fn a_lockfile_on_another_drive_has_absolute_paths() {
        let frame = |from: &str, to: &str| super::Frame {
            from: from.into(),
            to: to.into(),
            alone: false,
        };
        let writing = frame(r"C:\app", r"D:\locks");
        assert_eq!(writing.path("."), "C:/app");
        assert_eq!(writing.source("x@file:x").unwrap(), "x@file:C:/app/x");
        let reading = frame(r"D:\locks", r"C:\app");
        assert_eq!(reading.path("C:/app"), ".");
        assert_eq!(reading.source("x@file:C:/app/x").unwrap(), "x@file:x");
        assert!(reading.is_foreign(&reading.path("C:/other")));
        assert!(reading.is_foreign(&reading.path("D:/other")));
    }
}
