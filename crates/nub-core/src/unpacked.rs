//! The directories Nub unpacks into its cache under a version or a content hash, and
//! when they go: the runtime of each Nub version, and what the programs built by
//! `nub compile` unpack.
//!
//! No list says which of them a machine still needs, so one goes once nothing has
//! started from it for [`UNUSED_AGE`] and no process holds it. Neither half is enough.
//! By its date alone a directory goes from under a server that has been up for longer,
//! and by the hold alone it goes from a program that isn't running at the moment.
//!
//! The hold is a shared lock on the directory itself, which the system releases when
//! the process ends, however it ends. A file inside would make the directory differ
//! from its payload. Windows has no lock on a directory, but an open handle to one
//! keeps everyone else from opening it exclusively.

use std::fs::{self, File};
use std::io;
#[cfg(windows)]
use std::mem::offset_of;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::ERROR_SHARING_VIOLATION,
    Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_RENAME_INFO,
        FILE_WRITE_ATTRIBUTES, FileRenameInfo, SetFileInformationByHandle,
    },
};

use crate::node::version::NodeVersion;
use crate::rand_suffix;

/// How long a directory stays after the last start from it. Removing one too early
/// costs the next start a second unpacking, never a failure.
pub const UNUSED_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How long the leftovers of an interrupted run stay. Nothing but age tells them from
/// the work of a process that is still at it.
pub const LEFTOVER_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long the same stays where a run holds it while it works, so that nobody holding it
/// says that the run has ended. One that just began may not hold it yet, and the launchers
/// of earlier versions never do.
const UNHELD_AGE: Duration = Duration::from_secs(10 * 60);

/// How old a directory's date may get before a start renews it.
const RENEW_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Record a start from `dir`, as the directory's own date. At most one write a day.
pub fn renew(dir: &Path) {
    if older_than(dir, RENEW_AGE)
        && let Ok(handle) = open_directory(dir)
    {
        let _ = handle.set_modified(SystemTime::now());
    }
}

/// [`renew`] `dir` and keep it from [`clean`] for as long as the returned handle is
/// open. `None` when it isn't there, or when the file system has no locks, where
/// `clean` leaves it alone.
///
/// Look at the directory's contents after this and not before: a `clean` that already
/// had it has moved it away by the time this returns.
pub fn hold(dir: &Path) -> Option<File> {
    // A `clean` has the directory only while it renames it, so this wait is short. The
    // limit is for whatever else may answer the same way: no program waits for longer.
    const WAIT_LIMIT: Duration = Duration::from_secs(1);
    let started = Instant::now();
    let held = loop {
        match open_shared(dir) {
            Ok(handle) => break Some(handle),
            Err(error) if is_taken(&error) && started.elapsed() < WAIT_LIMIT => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => break None,
        }
    };
    renew(dir);
    held
}

/// Let the handle from [`hold`] stay open in the program this process turns into.
#[cfg(unix)]
pub fn keep_across_exec(handle: &File) {
    use std::os::fd::AsRawFd;
    // SAFETY: F_SETFD on a descriptor `handle` owns.
    unsafe { libc::fcntl(handle.as_raw_fd(), libc::F_SETFD, 0) };
}

/// What the name of a cache entry says it is.
pub enum Entry {
    /// A complete directory, which a process may be running from.
    Unpacked,
    /// What an interrupted run left behind.
    Leftover,
    /// The same, from a run that [`hold`]s it while it works.
    HeldLeftover,
}

/// Remove the entries of `parent` that are no longer needed. `entry` recognizes a name,
/// and nothing it doesn't recognize is touched. `current` is what this process runs
/// from. Best effort: whatever can't be removed waits for a later run.
pub fn clean(parent: &Path, current: &[PathBuf], entry: impl Fn(&str) -> Option<Entry>) {
    if !is_own_directory(parent) {
        return;
    }
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for found in entries.flatten() {
        let Some(kind) = found.file_name().to_str().and_then(&entry) else {
            continue;
        };
        let path = found.path();
        if current.contains(&path) || !is_own_directory(&path) {
            continue;
        }
        match kind {
            Entry::Leftover | Entry::HeldLeftover if older_than(&path, LEFTOVER_AGE) => {
                let _ = fs::remove_dir_all(&path);
            }
            Entry::HeldLeftover
                if older_than(&path, UNHELD_AGE) && open_exclusively(&path).is_some() =>
            {
                let _ = fs::remove_dir_all(&path);
            }
            Entry::Unpacked if older_than(&path, UNUSED_AGE) => remove_unless_held(&path),
            _ => {}
        }
    }
}

/// Where a compiled program's own files, its Node and Node's compile cache go, each
/// under a content hash in its own directory of the cache.
pub const COMPILED_APPS: &str = "compile-app";
pub const COMPILED_NODES: &str = "compile-node";
pub const COMPILED_CODE: &str = "compile-v8";

/// Where `nub compile` keeps each Node that it stripped for an executable.
pub const KEPT_NODES: &str = "compile-node-ready";

/// [`clean`] everything that `nub compile` keeps in the cache at `base` and that the programs
/// it built unpack there.
pub fn clean_compiled(base: &Path, current: &[PathBuf]) {
    let hash = |name: &str| name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit());
    let node = |name: &str| {
        name.rsplit_once('-')
            .is_some_and(|(version, key)| version.parse::<NodeVersion>().is_ok() && hash(key))
    };
    let entry = |unpacked: bool, name: &str| match unpacked {
        true => Some(Entry::Unpacked),
        false => leftover_of(name).map(|_| Entry::Leftover),
    };

    clean(base, current, |name| {
        matches!(leftover_of(name), Some(COMPILED_APPS | COMPILED_NODES))
            .then_some(Entry::HeldLeftover)
    });
    clean(&base.join(COMPILED_APPS), current, |n| entry(hash(n), n));
    clean(&base.join(COMPILED_NODES), current, |n| entry(node(n), n));
    clean(&base.join(KEPT_NODES), current, |n| entry(node(n), n));
    // A single-executable program unpacks nothing and has only this one, so it goes by
    // its own date. Nobody holds it, because Node starts just as well without it.
    clean(&base.join(COMPILED_CODE), current, |n| entry(hash(n), n));
    // The store Nub installs Node versions into, which stay until they are uninstalled.
    clean(&base.join("node"), current, |n| entry(false, n));
}

/// A name for a directory of `owner`'s that isn't complete yet.
pub fn staging_name(owner: &str) -> String {
    format!(".{owner}.{}.{}.tmp", std::process::id(), rand_suffix())
}

/// A name for a directory of `owner`'s that is on its way out.
pub fn set_aside_name(owner: &str) -> String {
    format!(".{owner}.stale.{}.{}", std::process::id(), rand_suffix())
}

/// Whose leftover `name` is, or `None` when it isn't a name [`staging_name`] or
/// [`set_aside_name`] gives.
pub fn leftover_of(name: &str) -> Option<&str> {
    let body = name.strip_prefix('.')?;
    let (body, staging) = match body.strip_suffix(".tmp") {
        Some(body) => (body, true),
        None => (body, false),
    };
    let (body, random) = body.rsplit_once('.')?;
    let (owner, pid) = body.rsplit_once('.')?;
    random.parse::<u64>().ok()?;
    pid.parse::<u32>().ok()?;
    let owner = match staging {
        true => owner,
        // Until 0.11.5 the runtime's own were named the other way round.
        false => owner
            .strip_suffix(".stale")
            .or_else(|| owner.strip_prefix("stale."))?,
    };
    (!owner.is_empty()).then_some(owner)
}

/// Where a compiled program notes that a power cut may still damage what it unpacked into
/// `dir`.
pub fn note_path(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".nub-unwritten");
    dir.with_file_name(name)
}

/// Remove an unused directory unless a process holds it.
///
/// It leaves its name in one step, before anything in it is deleted, so a program that
/// starts meanwhile finds all of it or none of it and unpacks its own.
fn remove_unless_held(dir: &Path) {
    // First, because nothing can be listed while it is open exclusively.
    #[cfg(windows)]
    if has_loaded_file(dir) {
        return;
    }
    let Some(claim) = open_exclusively(dir) else {
        return;
    };
    // A start may have renewed the date since it was read.
    if !older_than(dir, UNUSED_AGE) {
        return;
    }
    let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let aside = dir.with_file_name(set_aside_name(name));
    let moved = rename_claimed(&claim, dir, &aside);
    // The starts that wait for it need not wait for the deletion.
    drop(claim);
    if moved {
        let _ = fs::remove_file(note_path(dir));
        let _ = fs::remove_dir_all(&aside);
    }
}

fn older_than(path: &Path, age: Duration) -> bool {
    fs::symlink_metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|date| {
            SystemTime::now()
                .duration_since(date)
                .is_ok_and(|elapsed| elapsed > age)
        })
}

#[cfg(unix)]
fn is_own_directory(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == user)
}

#[cfg(windows)]
fn is_own_directory(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    })
}

#[cfg(unix)]
fn open_directory(dir: &Path) -> io::Result<File> {
    File::open(dir)
}

/// Open `dir` along with others. It fails for the moment a [`clean`] has it, and always
/// on a file system without locks.
#[cfg(unix)]
fn open_shared(dir: &Path) -> io::Result<File> {
    let handle = open_directory(dir)?;
    lock_shared(&handle, dir)?;
    Ok(handle)
}

#[cfg(unix)]
fn lock_shared(handle: &File, dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    handle.try_lock_shared()?;
    // A `clean` may have moved this one away before the lock, and another start may
    // have put a new one in its place.
    let (held, found) = (handle.metadata()?, fs::metadata(dir)?);
    if (held.dev(), held.ino()) != (found.dev(), found.ino()) {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    Ok(())
}

#[cfg(unix)]
fn is_taken(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

/// Open `dir` as nobody can while a process holds it. `None` also when that can't be
/// told, as on a file system without locks.
#[cfg(unix)]
fn open_exclusively(dir: &Path) -> Option<File> {
    let handle = open_directory(dir).ok()?;
    handle.try_lock().ok()?;
    Some(handle)
}

#[cfg(unix)]
fn rename_claimed(_claim: &File, dir: &Path, to: &Path) -> bool {
    fs::rename(dir, to).is_ok()
}

/// Windows opens a directory only with `FILE_FLAG_BACKUP_SEMANTICS`.
#[cfg(windows)]
fn directory_options(access: u32) -> fs::OpenOptions {
    use std::os::windows::fs::OpenOptionsExt;
    let mut options = fs::OpenOptions::new();
    options
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    options
}

/// Setting the date needs `FILE_WRITE_ATTRIBUTES`. Only an access to the contents, not
/// one to the attributes, keeps others from opening the directory exclusively.
#[cfg(windows)]
fn open_directory(dir: &Path) -> io::Result<File> {
    directory_options(FILE_LIST_DIRECTORY | FILE_WRITE_ATTRIBUTES).open(dir)
}

#[cfg(windows)]
use open_directory as open_shared;

#[cfg(windows)]
fn is_taken(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
}

#[cfg(windows)]
fn open_exclusively(dir: &Path) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;
    directory_options(FILE_LIST_DIRECTORY | DELETE)
        .share_mode(0)
        .open(dir)
        .ok()
}

/// Rename the directory through the handle that has it open exclusively. By its name it
/// can't be renamed until that handle is closed, and then a program may start from it.
#[cfg(windows)]
fn rename_claimed(claim: &File, _dir: &Path, to: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    let name: Vec<u16> = to.as_os_str().encode_wide().chain([0]).collect();
    let name_size = size_of_val(&name[..]);
    let size =
        (offset_of!(FILE_RENAME_INFO, FileName) + name_size).max(size_of::<FILE_RENAME_INFO>());
    // Whole u64s, for the alignment the structure needs.
    let mut buffer = vec![0u64; size.div_ceil(size_of::<u64>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: `buffer` is zeroed, aligned and large enough for the structure and the
    // name that follows it, and `claim` is an open handle with `DELETE` access.
    unsafe {
        (*info).FileNameLength = (name_size - size_of::<u16>()) as u32;
        name.as_ptr()
            .copy_to_nonoverlapping((&raw mut (*info).FileName).cast(), name.len());
        SetFileInformationByHandle(
            claim.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            size as u32,
        ) != 0
    }
}

/// Whether a process runs or has loaded a file in `dir`. Windows lets such a directory
/// be renamed and then deletes it up to the first such file, so a process that holds
/// nothing, like a Node that outlived the Nub that started it, would lose the rest.
#[cfg(windows)]
fn has_loaded_file(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => has_loaded_file(&path),
                Ok(kind) if kind.is_file() => fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .is_err_and(|error| is_taken(&error)),
                _ => false,
            }
        })
    })
}

/// Make `dir` look as if it was last started from `age` ago.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn set_age(dir: &Path, age: Duration) {
    let date = SystemTime::now() - age;
    open_directory(dir).unwrap().set_modified(date).unwrap();
}

/// End a [`hold`] as the end of its program does. A drop alone can leave the lock for a
/// moment: a program that another test starts has a copy of the handle until its `exec`.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn release(held: File) {
    #[cfg(unix)]
    held.unlock().unwrap();
    drop(held);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Cache(PathBuf);

    impl Cache {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nub-unpacked-{label}-{}", rand_suffix()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A directory last started from `age` ago.
        fn entry(&self, name: &str, age: Duration) -> PathBuf {
            let dir = self.0.join(name);
            fs::create_dir_all(dir.join("lib")).unwrap();
            fs::write(dir.join("lib").join("file"), "x").unwrap();
            set_age(&dir, age);
            dir
        }
    }

    impl Drop for Cache {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn versions(name: &str) -> Option<Entry> {
        name.starts_with("v").then_some(Entry::Unpacked)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_directory_goes_when_it_is_old_and_nobody_holds_it() {
        let cache = Cache::new("rule");
        let current = cache.entry("v-current", 40 * DAY);
        let running = cache.entry("v-running", 40 * DAY);
        let recent = cache.entry("v-recent", 20 * DAY);
        let unused = cache.entry("v-unused", 40 * DAY);
        cache.entry("other", 40 * DAY);
        for dir in [&recent, &unused] {
            fs::write(note_path(dir), "").unwrap();
        }

        let held = hold(&running).expect("a directory can be held");
        // As after 40 days without another start.
        cache.entry("v-running", 40 * DAY);
        clean(&cache.0, std::slice::from_ref(&current), versions);
        let left = [
            "other",
            "v-current",
            "v-recent",
            "v-recent.nub-unwritten",
            "v-running",
        ];
        assert_eq!(names(&cache.0), left);
        assert!(running.join("lib").join("file").is_file());

        release(held);
        clean(&cache.0, std::slice::from_ref(&current), versions);
        assert_eq!(names(&cache.0), left[..4]);
    }

    #[test]
    fn a_start_counts_as_use_after_the_program_has_ended() {
        let cache = Cache::new("start");
        for start in [renew as fn(&Path), |dir| drop(hold(dir))] {
            let dir = cache.entry("v-used", 40 * DAY);
            start(&dir);
            clean(&cache.0, &[], versions);
            assert!(dir.is_dir(), "it was started from just now");
        }
        assert!(hold(&cache.0.join("missing")).is_none());
    }

    #[test]
    fn several_processes_hold_one_directory() {
        let cache = Cache::new("shared");
        let dir = cache.entry("v-shared", Duration::ZERO);
        let first = hold(&dir).unwrap();
        let second = hold(&dir).expect("a second program starts from it");
        cache.entry("v-shared", 40 * DAY);
        release(first);
        clean(&cache.0, &[], versions);
        assert!(dir.is_dir(), "the second program still runs");
        release(second);
        clean(&cache.0, &[], versions);
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_replaced_before_the_lock_is_not_the_one_held() {
        let cache = Cache::new("replaced");
        let dir = cache.entry("v-replaced", Duration::ZERO);
        let opened = open_directory(&dir).unwrap();
        fs::rename(&dir, cache.0.join("aside")).unwrap();
        assert!(!is_taken(&lock_shared(&opened, &dir).unwrap_err()), "gone");
        cache.entry("v-replaced", Duration::ZERO);
        assert!(is_taken(&lock_shared(&opened, &dir).unwrap_err()));
    }

    /// A Node that outlived the Nub that started it holds nothing. Windows would move
    /// its directory away and delete a part.
    #[cfg(windows)]
    #[test]
    fn a_directory_with_a_loaded_file_stays_whole() {
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn LoadLibraryW(name: *const u16) -> isize;
        }
        let cache = Cache::new("loaded");
        let dir = cache.entry("v-loaded", 40 * DAY);
        let addon = dir.join("lib").join("nub-native.node");
        fs::copy(r"C:\Windows\System32\version.dll", &addon).unwrap();
        let wide: Vec<u16> = addon.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a NUL-terminated path to a system library's copy.
        assert_ne!(unsafe { LoadLibraryW(wide.as_ptr()) }, 0);
        clean(&cache.0, &[], versions);
        assert_eq!(names(&cache.0), ["v-loaded"]);
        assert_eq!(names(&dir.join("lib")), ["file", "nub-native.node"]);
    }

    #[test]
    fn leftovers_of_compiled_programs_go() {
        let cache = Cache::new("compiled");
        let base = &cache.0;
        let app = "0f1e2d3c4b5a6978";
        let kept = [
            // Work that another process may still be at.
            (".compile-app.7.1.tmp", Duration::from_secs(60)),
            (".compile-node.7.11.tmp", DAY / 2),
            ("node/.smol.22.15.0.7.2.tmp", DAY / 2),
        ];
        for (name, age) in kept {
            cache.entry(name, age);
        }
        let at_work = hold(&base.join(kept[1].0)).unwrap();
        cache.entry(kept[1].0, kept[1].1);
        cache.entry(".compile-app.7.10.tmp", DAY / 2);
        let unrecognized = [
            ".compile-app.not-ours.tmp",
            ".other-cache.7.3.tmp",
            "compile-app/not-a-hash",
            "compile-app/.0f1e2d3c4b5a6978.stale.not-a-pid",
            "compile-node/not-a-version-0f1e2d3c4b5a6978",
            "node/22.15.0",
        ];
        for name in unrecognized {
            cache.entry(name, 40 * DAY);
        }
        for name in [
            ".compile-app.7.4.tmp".to_owned(),
            ".compile-node.7.5.tmp".to_owned(),
            format!("compile-app/.{app}.stale.7.6"),
            "compile-node/.22.15.0-0f1e2d3c4b5a6978.stale.7.7".to_owned(),
            "node/.smol.22.15.0.7.8.tmp".to_owned(),
            "node/.22.15.0.stale.7.9".to_owned(),
        ] {
            cache.entry(&name, 2 * DAY);
        }
        for name in [
            format!("compile-app/{app}"),
            format!("compile-node/22.15.0-{app}"),
            format!("compile-node-ready/22.15.0-{app}"),
            format!("compile-v8/{app}"),
        ] {
            cache.entry(&name, 40 * DAY);
        }

        clean_compiled(base, &[]);

        let mut left = Vec::new();
        for parent in [
            "compile-app",
            "compile-node",
            "compile-node-ready",
            "compile-v8",
            "node",
        ] {
            left.extend(
                names(&base.join(parent))
                    .iter()
                    .map(|n| format!("{parent}/{n}")),
            );
        }
        left.extend(names(base).into_iter().filter(|name| name.starts_with('.')));
        left.sort();
        let kept = kept.map(|(name, _)| name);
        let mut expected: Vec<&str> = kept.into_iter().chain(unrecognized).collect();
        expected.sort();
        assert_eq!(left, expected);
        release(at_work);
    }

    #[test]
    fn a_leftover_is_recognized_by_the_name_it_was_given() {
        for owner in ["compile-app", "runtime-0.11.5-f747cd2c", "smol.22.15.0"] {
            assert_eq!(leftover_of(&staging_name(owner)), Some(owner));
            assert_eq!(leftover_of(&set_aside_name(owner)), Some(owner));
        }
        assert_eq!(
            leftover_of(".stale.runtime-0.11.5-f747cd2c.7.1"),
            Some("runtime-0.11.5-f747cd2c")
        );
        for name in [
            "runtime-0.11.5-f747cd2c",
            ".7.1.tmp",
            ".a.b.c.tmp",
            ".a.7.1",
            "a.7.1.tmp",
        ] {
            assert_eq!(leftover_of(name), None, "{name}");
        }
    }
}
