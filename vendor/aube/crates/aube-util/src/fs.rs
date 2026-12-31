//! Cross-platform filesystem helpers shared by store, linker, install.

use std::path::Path;
use std::time::{Duration, SystemTime};

/// Count a cache entry as used now, as the directory's own date, which is what a sweep
/// keeps it by. At most one write a day, so a warm install pays a `stat`.
///
/// Fails only when `dir` can't be read, which says that there is no such entry.
pub fn record_use(dir: &Path) -> std::io::Result<()> {
    const A_DAY: Duration = Duration::from_secs(86_400);
    let used = std::fs::metadata(dir)?.modified()?;
    let now = SystemTime::now();
    if now.duration_since(used).is_ok_and(|age| age > A_DAY) {
        let _ = set_date(dir, now);
    }
    Ok(())
}

/// Give the file or folder at `path` this date.
pub fn set_date(path: &Path, date: SystemTime) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(not(windows))]
    options.read(true);
    // Windows opens a directory only with `FILE_FLAG_BACKUP_SEMANTICS`, and setting a
    // date needs `FILE_WRITE_ATTRIBUTES`.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.access_mode(0x100).custom_flags(0x0200_0000);
    }
    options.open(path)?.set_modified(date)
}

/// True when `path` is a plain directory — NOT a Unix symlink, and NOT
/// a Windows junction.
///
/// The install path distinguishes "per-project materialized package" (a
/// real directory of files) from "shared-store entry" (a link) in
/// several places, and the obvious spelling of the negative test is
/// silently Unix-only. Call sites used to write it as `read_link`
/// failing with `InvalidInput`, which is the errno a Unix `readlink(2)`
/// returns for a non-link. Windows has no equivalent: `read_link` over a
/// plain directory fails with `ERROR_NOT_A_REPARSE_POINT` (4390), and
/// std's error table has no entry for it, so it arrives as
/// `Uncategorized`. Every such site therefore answered "not a real
/// directory" for every real directory on Windows (nub#566).
///
/// So key off whether the entry is a link AT ALL rather than off the
/// error kind of a failed `read_link`. That is the same property
/// `create_dir_link`'s callers already rely on — `read_link` succeeds on
/// both a Unix symlink and a junction reparse point — and it leaves
/// reparse points that are NOT links (cloud-file placeholders on a
/// OneDrive-synced tree, dedup stubs) correctly classified as the real
/// directories they are.
pub fn is_real_dir(path: &Path) -> bool {
    if std::fs::read_link(path).is_ok() {
        return false;
    }
    std::fs::symlink_metadata(path).is_ok_and(|md| md.is_dir())
}

/// Remove the link at `path`, never its target. The caller has checked that it
/// is a link, with `file_type().is_symlink()`, which is true of a Windows
/// junction too.
///
/// `std::fs::remove_file` is not enough on Windows, where a link to a directory
/// (every link `create_dir_link` makes) fails with `Access is denied`.
/// `remove_dir` deletes such a link alone.
pub fn remove_link(path: &Path) -> std::io::Result<()> {
    let removed = std::fs::remove_file(path);
    #[cfg(windows)]
    let removed = removed.or_else(|error| std::fs::remove_dir(path).map_err(|_| error));
    removed
}

/// True when `a` and `b` live on different volumes (Windows) or
/// mounts (Linux/Mac). Used by the linker probe and warning paths to
/// detect when hardlink/reflink can't cross the device boundary so
/// installs fall back to per-file copy. Best-effort: errors and
/// platforms without device-id semantics return false (no warning,
/// no false-positive on platforms where the check isn't meaningful).
pub fn cross_volume(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let drive = |p: &Path| -> Option<char> {
            let s = p.to_string_lossy();
            let bytes = s.as_bytes();
            if bytes.len() >= 2 && bytes[1] == b':' {
                Some(bytes[0].to_ascii_uppercase() as char)
            } else {
                None
            }
        };
        match (drive(a), drive(b)) {
            (Some(da), Some(db)) => da != db,
            _ => false,
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        match (dev(a), dev(b)) {
            (Some(da), Some(db)) => da != db,
            _ => false,
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (a, b);
        false
    }
}

/// Hint Windows Search and Defender to skip indexing/scanning this
/// directory. No-op on non-Windows. Best-effort: failure (non-NTFS,
/// permission denied) is harmless and silent.
pub fn set_not_content_indexed(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x2000;
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        let current = meta.file_attributes();
        if current & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED != 0 {
            return;
        }
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        // SAFETY: wide is null-terminated UTF-16. SetFileAttributesW reads sync.
        let _ = unsafe {
            set_file_attributes_w(wide.as_ptr(), current | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED)
        };
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

#[cfg(windows)]
unsafe extern "system" {
    #[link_name = "SetFileAttributesW"]
    fn set_file_attributes_w(lpFileName: *const u16, dwFileAttributes: u32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_used_entry_gets_todays_date() {
        let entry = tempfile::tempdir().unwrap();
        let age = || {
            let date = std::fs::metadata(entry.path()).unwrap().modified().unwrap();
            date.elapsed().unwrap_or_default().as_secs() / 3600
        };
        for (hours, left) in [(40 * 24, 0), (2, 2)] {
            let date = SystemTime::now() - Duration::from_secs(hours * 3600 + 60);
            set_date(entry.path(), date).unwrap();
            record_use(entry.path()).unwrap();
            assert_eq!(age(), left, "last used {hours} hours ago");
        }
        assert!(record_use(&entry.path().join("missing")).is_err());
    }

    #[test]
    fn cross_volume_same_path_is_false() {
        let p = PathBuf::from(".");
        assert!(!cross_volume(&p, &p));
    }

    #[cfg(windows)]
    #[test]
    fn cross_volume_different_drives_is_true() {
        let a = PathBuf::from("C:/foo");
        let b = PathBuf::from("D:/bar");
        assert!(cross_volume(&a, &b));
    }

    #[cfg(windows)]
    #[test]
    fn cross_volume_same_drive_is_false() {
        let a = PathBuf::from("C:/foo");
        let b = PathBuf::from("C:/bar");
        assert!(!cross_volume(&a, &b));
    }
}
