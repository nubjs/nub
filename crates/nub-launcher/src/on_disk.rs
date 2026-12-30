//! Whether what the launcher unpacked has reached the disk.
//!
//! Waiting for that took most of a first start, so no start waits. The system writes the
//! files out by itself within a minute. Until then a power cut can leave them empty or full
//! of zeros, with nothing to show for it. So a note next to the directory says in which boot
//! it was unpacked. For the rest of that boot its files are whole, in memory or on the disk.
//! The first start in another one reads them all, and only then does the note go.
//!
//! The note is next to the directory and not in it, because earlier launchers refuse a Node
//! that has another file beside it.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use nub_core::kept;
use nub_core::resource_limits::memory_limit;
use nub_core::unpacked::note_path;

/// Whether what a first start writes can fill the memory that this program may use. A file
/// takes up memory until it is on the disk, and Linux ends a program in a small container
/// before it has written enough of them out.
pub fn memory_is_short() -> bool {
    memory_limit().is_some_and(|limit| limit < 256 << 20)
}

/// Note that the directory about to be called `dir` was unpacked in `boot`. Without the note
/// it may not get that name before it is written out.
///
/// The file system keeps the order of the two, so whoever finds the directory after a power
/// cut finds the note too, if perhaps an empty one.
pub fn note(dir: &Path, boot: &str) -> std::io::Result<()> {
    let path = note_path(dir);
    let _ = fs::remove_file(&path);
    let written = crate::create_private_file(&path)
        .and_then(|mut file| write!(file, "{boot}\n{}\n", identity(&file.metadata()?)));
    written.inspect_err(|_| {
        let _ = fs::remove_file(&path);
    })
}

/// Whether a power cut may have damaged the files in `dir`.
pub fn is_doubtful(dir: &Path) -> bool {
    let path = note_path(dir);
    let Ok(found) = fs::symlink_metadata(&path) else {
        return false;
    };
    let note = fs::read_to_string(&path).unwrap_or_default();
    let mut lines = note.lines();
    let (Some(boot), Some(noted)) = (lines.next(), lines.next()) else {
        return true;
    };
    // The note has another identity in a copy, as in the layer of a container image. Copying
    // read the files, and a boot of the computer it was done on means nothing on this one.
    noted == identity(&found) && !current_boot().is_some_and(|current| is_same_boot(boot, &current))
}

/// When `dir` was unpacked, if it has not been written out since.
pub fn unpacked_at(dir: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(note_path(dir)).ok()?.modified().ok()
}

/// When a file was last written to, or got its name. Its own date can be older than that,
/// since `cp -p` and `tar` set it.
pub fn changed_at(path: &Path) -> Option<SystemTime> {
    let found = fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let since_epoch = std::time::Duration::new(
            u64::try_from(found.ctime()).ok()?,
            u32::try_from(found.ctime_nsec()).ok()?,
        );
        Some(SystemTime::UNIX_EPOCH + since_epoch)
    }
    #[cfg(not(unix))]
    found.modified().ok()
}

/// Write out `dir`, whose files were found to be whole, and drop the note. In a cache that
/// can't be written the note stays, and the next start reads the files again.
pub fn settle(dir: &Path) {
    if kept::sync_tree(dir).is_ok() {
        let _ = fs::remove_file(note_path(dir));
    }
}

#[cfg(unix)]
fn identity(metadata: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    metadata.ino().to_string()
}

#[cfg(not(unix))]
fn identity(_metadata: &fs::Metadata) -> String {
    "-".to_string()
}

/// A name for the time since the computer started, or `None` where there is none to be had,
/// as in a container without `/proc`.
#[cfg(target_os = "linux")]
pub fn current_boot() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

#[cfg(target_os = "macos")]
pub fn current_boot() -> Option<String> {
    let mut id = [0u8; 64];
    let mut len = id.len();
    // SAFETY: `len` is the size of `id`, and nothing is set.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            id.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let id = std::ffi::CStr::from_bytes_until_nul(&id)
        .ok()?
        .to_str()
        .ok()?;
    (status == 0 && !id.is_empty()).then(|| id.to_string())
}

/// Windows has no such name that a program can ask for. The time at which the computer
/// started, in seconds, serves as one.
#[cfg(windows)]
pub fn current_boot() -> Option<String> {
    unsafe extern "system" {
        fn GetTickCount64() -> u64;
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?;
    // SAFETY: it has no preconditions and cannot fail.
    let running = std::time::Duration::from_millis(unsafe { GetTickCount64() });
    Some(now.checked_sub(running)?.as_secs().to_string())
}

#[cfg(unix)]
fn is_same_boot(noted: &str, current: &str) -> bool {
    noted == current
}

/// Both are computed from the clock, which is corrected now and then. A larger correction only
/// has the files read once more.
#[cfg(not(unix))]
fn is_same_boot(noted: &str, current: &str) -> bool {
    match (noted.parse::<u64>(), current.parse::<u64>()) {
        (Ok(noted), Ok(current)) => noted.abs_diff(current) <= 2,
        _ => false,
    }
}

/// Make the note at `dir` one from before the computer was started again.
#[cfg(test)]
pub fn restart(dir: &Path) {
    let path = note_path(dir);
    let note = fs::read_to_string(&path).unwrap();
    let (_, rest) = note.split_once('\n').unwrap();
    // In place, since a new file would count as a copy.
    let date = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, format!("0\n{rest}")).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_modified(date).unwrap();
}
