//! The Nodes and package managers that Nub keeps for every project, a folder for each version.
//!
//! A power cut leaves files empty that were written shortly before it. So a folder counts only
//! if its program has content, and one that doesn't count makes way for the next download.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};

/// Whether `path` is a file that has content.
pub fn has_content(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() > 0)
}

/// Gives the folder `new` the name `dest`, unless `is_whole` says that another install was first.
/// Whatever else has the name goes into `work`, which the caller removes.
pub(crate) fn place(
    new: &Path,
    dest: &Path,
    work: &Path,
    is_whole: impl Fn() -> bool,
) -> std::io::Result<()> {
    if is_whole() {
        return Ok(());
    }
    let mut placed = std::fs::rename(new, dest);
    if placed.is_err() && !is_whole() {
        // It is gone already if another install does the same.
        let _ = std::fs::rename(dest, work.join("replaced"));
        placed = std::fs::rename(new, dest);
    }
    placed.or_else(|error| if is_whole() { Ok(()) } else { Err(error) })
}

/// Writes every file and folder in `root` out to the disk.
pub fn sync_tree(root: &Path) -> Result<()> {
    let (files, folders) = contents(root)?;
    sync_files(&files)?;
    // A folder after what is in it.
    folders
        .iter()
        .rev()
        .try_for_each(|folder| sync_folder(folder))
}

/// Writes `files` out to the disk.
///
/// `sync_all` waits for the disk, and on macOS for the disk's own cache too (`F_FULLFSYNC`).
/// Files that wait at the same time share that: 2,683 of them took 2,661 ms there one by one,
/// and 161 ms on eight threads. To start while others are still being written is slower, since
/// the writer waits then as well: for 4,800 files 3.0 s in place of 0.3 s on macOS.
fn sync_files(files: &[PathBuf]) -> Result<()> {
    let next = AtomicUsize::new(0);
    let flush = || {
        while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            sync_file(file)?;
        }
        Ok(())
    };
    let count = std::thread::available_parallelism().map_or(1, |count| count.get().min(8));
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..count).map(|_| scope.spawn(flush)).collect();
        threads
            .into_iter()
            .try_for_each(|thread| thread.join().expect("a thread that writes files out"))
    })
}

/// The files in `root`, and the folders, each before those that are in it.
fn contents(root: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut files, mut folders) = (Vec::new(), vec![root.to_path_buf()]);
    let mut next = 0;
    while let Some(folder) = folders.get(next).cloned() {
        next += 1;
        let reading = || format!("reading {}", folder.display());
        for entry in std::fs::read_dir(&folder).with_context(reading)? {
            let entry = entry.with_context(reading)?;
            let kind = entry.file_type().with_context(reading)?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                files.push(entry.path());
            }
        }
    }
    Ok((files, folders))
}

pub fn sync_file(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("flushing {} to disk", path.display()))
}

/// Windows needs a handle for this that `std` can't open. The files are written out there too.
pub fn sync_folder(path: &Path) -> Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    std::fs::File::open(path)
        .and_then(|folder| folder.sync_all())
        .with_context(|| format!("flushing {} to disk", path.display()))
}

/// The Node in the folder of a version: `bin/node`, or `node.exe` on Windows.
pub(crate) fn node_in(version_dir: &Path) -> Option<PathBuf> {
    [
        version_dir.join("bin").join("node"),
        version_dir.join("node.exe"),
    ]
    .into_iter()
    .find(|node| has_content(node))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nub-kept-{name}-{}", crate::rand_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_folder_without_a_program_makes_way() {
        let work = folder("place");
        let (new, dest) = (work.join("new"), work.join("dest"));
        for left_over in [None, Some(""), Some("whole")] {
            for (dir, content) in [(&new, Some("new")), (&dest, left_over)] {
                std::fs::create_dir_all(dir).unwrap();
                std::fs::write(dir.join("license"), "").unwrap();
                if let Some(content) = content {
                    std::fs::write(dir.join("node"), content).unwrap();
                }
            }

            place(&new, &dest, &work, || has_content(&dest.join("node"))).unwrap();

            let expected = left_over.filter(|content| !content.is_empty());
            let node = std::fs::read_to_string(dest.join("node")).unwrap();
            assert_eq!(node, expected.unwrap_or("new"), "{left_over:?}");
            for dir in [&new, &dest, &work.join("replaced")] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        std::fs::remove_dir_all(&work).unwrap();
    }

    #[test]
    fn the_install_that_was_first_stays() {
        let work = folder("winner");
        let (new, dest) = (work.join("new"), work.join("dest"));
        for (dir, content) in [(&new, "second"), (&dest, "first")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("node"), content).unwrap();
        }
        // Nothing was there when this install looked.
        let looked = std::cell::Cell::new(false);
        place(&new, &dest, &work, || looked.replace(true)).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("node")).unwrap(), "first");
        std::fs::remove_dir_all(&work).unwrap();
    }

    /// A file that is left out would be found empty after a power cut, and nothing else tells.
    #[test]
    fn a_tree_is_written_out_with_every_file_and_folder() {
        let root = folder("sync");
        let mut files = Vec::new();
        for dir in ["", "a", "a/b", "a/b/c", "d"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            for name in 0..7 {
                files.push(root.join(dir).join(name.to_string()));
                std::fs::write(files.last().unwrap(), dir).unwrap();
            }
        }
        let (mut found, folders) = contents(&root).unwrap();
        found.sort();
        files.sort();
        assert_eq!(found, files);
        assert_eq!(folders.len(), 5, "{folders:?}");
        for (at, folder) in folders.iter().enumerate().skip(1) {
            assert!(
                folders[..at]
                    .iter()
                    .any(|before| Some(before.as_path()) == folder.parent())
            );
        }

        sync_tree(&root).unwrap();
        let gone = root.join("gone");
        for at in 0..files.len() {
            let mut files = files.clone();
            files[at] = gone.clone();
            let error = sync_files(&files).unwrap_err().to_string();
            assert!(error.contains(gone.to_str().unwrap()), "{at}: {error}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
