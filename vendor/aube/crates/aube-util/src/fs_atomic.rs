use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

/// 64 bits from the OS, drawn once per process. `RandomState` is std's only
/// door to the OS random source.
fn process_nonce() -> &'static str {
    use std::hash::{BuildHasher, RandomState};
    static NONCE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("{:016x}", RandomState::new().hash_one(())));
    &NONCE
}

/// `<nonce>-<counter>`: a name part no other process picks, for staging paths.
///
/// Never build one from the pid. Containers that share a cache volume each have
/// a pid 1, and a restarted container gets its old pids back, so a staging
/// directory left by a killed run would be picked up as if it were new.
pub fn unique_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{n}", process_nonce())
}

/// Whether [`unique_token`] produced `token` in this process.
pub fn is_own_token(token: &str) -> bool {
    token
        .strip_prefix(process_nonce())
        .is_some_and(|rest| rest.starts_with('-'))
}

/// A free name beside `final_path`, without the final name in it: one near the
/// file system's limit has no room for a suffix.
pub fn sibling_tempdir(final_path: &Path) -> PathBuf {
    final_path.with_file_name(format!("{SIBLING_PREFIX}{}", unique_token()))
}

const SIBLING_PREFIX: &str = ".tmp.";

/// Whether [`sibling_tempdir`] gave this process the file `name`. An install writes a
/// project's lockfile while it copies that project's folder for another one, so whatever
/// lists the files of a folder has to pass over these: they are gone a moment later.
pub fn is_own_sibling(name: &str) -> bool {
    name.strip_prefix(SIBLING_PREFIX).is_some_and(is_own_token)
}

/// `std::fs::rename`, retrying the errors Windows reports while another process
/// (an antivirus scan, the indexer, an editor) holds either path.
///
/// A failed rename is an error even when `dst` exists. Only the caller knows
/// whether an existing destination means another writer published the same
/// content (a content-addressed store) or that its own write did not land.
pub fn rename_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    let mut retry = RenameRetry::new();
    loop {
        let err = match std::fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        match retry.delay(&err) {
            Some(delay) => thread::sleep(delay),
            None => return Err(err),
        }
    }
}

/// Whether `err` is Windows reporting that another process has the file open:
/// a sharing violation, a lock violation, or access denied. Test the raw code:
/// std decodes a sharing violation to no `ErrorKind` at all.
pub fn is_windows_file_lock(err: &io::Error) -> bool {
    cfg!(windows) && matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

/// pnpm's budget for the same rename (`renameFileWithRetry` in its
/// `fs/graceful-fs`): a sharing or lock violation is retried for a minute,
/// access denied for a second, because a read-only file or a directory in the
/// way raises it too and never clears. A first access denied keeps the short
/// budget. The wait grows by 10 ms per attempt to 100 ms.
#[cfg(windows)]
struct RenameRetry {
    started: std::time::Instant,
    budget: Duration,
    backoff: Duration,
}

#[cfg(windows)]
impl RenameRetry {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            budget: Duration::from_secs(60),
            backoff: Duration::ZERO,
        }
    }

    fn delay(&mut self, err: &io::Error) -> Option<Duration> {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const ERROR_LOCK_VIOLATION: i32 = 33;
        let budget = match err.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => Duration::from_secs(60),
            _ if is_transient(err) => Duration::from_secs(1),
            _ => return None,
        };
        self.budget = self.budget.min(budget);
        let remaining = self.budget.checked_sub(self.started.elapsed())?;
        let delay = self.backoff.min(remaining);
        self.backoff = (self.backoff + Duration::from_millis(10)).min(Duration::from_millis(100));
        Some(delay)
    }
}

/// Off Windows an open file never blocks a rename, so the ladder stays short:
/// five attempts over about 300 ms.
#[cfg(not(windows))]
struct RenameRetry {
    attempt: u32,
}

#[cfg(not(windows))]
impl RenameRetry {
    fn new() -> Self {
        Self { attempt: 0 }
    }

    fn delay(&mut self, err: &io::Error) -> Option<Duration> {
        if !is_transient(err) || self.attempt == 4 {
            return None;
        }
        let delay = Duration::from_millis(20 << self.attempt);
        self.attempt += 1;
        Some(delay)
    }
}

fn is_transient(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
    )
}

pub fn atomic_write(final_path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with_permissions(final_path, bytes, None)
}

/// [`atomic_write`], except that a destination the rename cannot replace is an
/// error rather than written in place, as pnpm and Bun treat their lockfiles.
/// Either the file holds all of `bytes` or it is untouched.
pub fn atomic_write_or_fail(final_path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(final_path, bytes, &Access::Default, false)
}

/// [`atomic_write`] for a file that holds a login: only its owner can open it, from before
/// its first byte on. Where other users could read it all the same, as on a file system
/// without permissions, nothing is written, and the error is [`io::ErrorKind::Unsupported`].
///
/// Windows has no mode to set. A user's own folders are closed there by what they inherit.
pub fn atomic_write_private(final_path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(final_path, bytes, &Access::Owner, true)
}

/// [`atomic_write`], applying `permissions` to the temp file BEFORE the rename. Until they
/// are on it, only its owner can open it.
///
/// The rename installs a NEW inode, so whatever the replaced file carried in
/// its metadata is gone. A caller preserving a mode would have to re-apply it
/// after the write, which leaves the committed file readable more widely than
/// the one it replaced for as long as that takes — and leaves it that way
/// permanently if the process dies in between. Setting the mode on the temp
/// file folds it into the same atomic step as the content: either the rename
/// happens and the file is wholly correct, or it never happens. No
/// intermediate state to tear down, nothing to leak on a kill.
///
/// `None` keeps the platform default, which is what every other caller gets.
pub fn atomic_write_with_permissions(
    final_path: &Path,
    bytes: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> io::Result<()> {
    let access = permissions.map_or(Access::Default, Access::Set);
    replace(final_path, bytes, &access, true)
}

/// Who may open a written file.
enum Access {
    /// Whoever the platform lets.
    Default,
    /// Whoever these permissions let, if the file system keeps them.
    Set(std::fs::Permissions),
    /// Only its owner, or it isn't written.
    Owner,
}

fn replace(
    final_path: &Path,
    bytes: &[u8],
    access: &Access,
    in_place_when_refused: bool,
) -> io::Result<()> {
    if let Some(parent) = final_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = sibling_tempdir(final_path);
    if let Err(e) = create(&tmp, access).and_then(|file| fill(&file, bytes, access)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    match rename_with_retry(&tmp, final_path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            // A file the rename cannot replace still takes the bytes in place, as
            // npm and Yarn write every file: one bind-mounted into a container
            // (EBUSY), or held open on Windows without delete sharing. Not
            // atomic, but the alternative is to lose the write.
            if in_place_when_refused && final_path.is_file() {
                match write_in_place(final_path, bytes, access) {
                    Ok(()) => return Ok(()),
                    Err(open) if open.kind() == io::ErrorKind::Unsupported => return Err(open),
                    Err(_) => {}
                }
            }
            Err(e)
        }
    }
}

/// A new file at `path` to write to. If not everybody may open it, only its owner can.
fn create(path: &Path, access: &Access) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if !matches!(access, Access::Default) {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = access;
    options.open(path)
}

/// Write `bytes` into `file`, after whoever may not read them is shut out.
///
/// No fsync: every aube caller writes content that is either
/// regenerable from network/manifest (packument cache, install
/// state, version-check cache) or paired with explicit user
/// intent that can be retried (patches, `aube config set`).
/// The atomic rename of [`replace`] still gives us "all or nothing"
/// visibility — without fsync we just trade a narrow crash-
/// window where the renamed file can read back as zero bytes
/// for a measurable cold-install win (~1.6% of CPU was in
/// sync_all on the packument cache writers).
fn fill(mut file: &std::fs::File, bytes: &[u8], access: &Access) -> io::Result<()> {
    use std::io::Write;
    if matches!(access, Access::Owner) {
        close_to_others(file)?;
    }
    file.write_all(bytes)?;
    if let Access::Set(permissions) = access {
        // Best effort, and deliberately not `?`: a filesystem that will not
        // carry the mode must still get the content, which is what a caller
        // re-applying it afterwards also ended up with. Failing the write
        // here would turn a cosmetic loss into a broken `config set`.
        //
        // Through the handle rather than the path — the temp name is ours
        // alone, but a by-path call is a second lookup on principle.
        let _ = file.set_permissions(permissions.clone());
    }
    Ok(())
}

/// Leave `file` to its owner, or fail with [`io::ErrorKind::Unsupported`]. A file system
/// without permissions can refuse a mode, and it can also take one and not keep it.
#[cfg(unix)]
fn close_to_others(file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let is_closed = || Ok::<_, io::Error>(file.metadata()?.permissions().mode() & 0o077 == 0);
    let open = |why: String| {
        let error = format!("other users can read it there ({why})");
        io::Error::new(io::ErrorKind::Unsupported, error)
    };
    if is_closed()? {
        return Ok(());
    }
    file.set_permissions(PermissionsExt::from_mode(0o600))
        .map_err(|e| open(e.to_string()))?;
    if is_closed()? {
        return Ok(());
    }
    Err(open("the file system keeps no permissions".into()))
}

#[cfg(not(unix))]
fn close_to_others(_file: &std::fs::File) -> io::Result<()> {
    Ok(())
}

/// Overwrite `path` and only then cut it to length, so a write that stops
/// partway leaves the old bytes after the new ones rather than an empty or
/// truncated file. Whoever holds the file open sees the rewrite.
fn write_in_place(path: &Path, bytes: &[u8], access: &Access) -> io::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    fill(&file, bytes, access)?;
    file.set_len(bytes.len() as u64)
}

/// Outcome of a `write_excl` attempt. `Created` means our bytes
/// committed at the final path. `AlreadyExists` means another writer
/// (or a prior process) committed first; for content-addressed
/// stores this is a success path because the existing bytes are
/// bit-identical by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Created,
    AlreadyExists,
}

/// Direct `O_CREAT|O_EXCL|O_WRONLY` write to a final path. Skips the
/// tempfile + rename dance for content-addressed paths where racing
/// writers produce bit-identical content.
///
/// Creates parent directories on demand. On `EEXIST`, returns
/// `AlreadyExists` rather than erroring — the caller decides whether
/// that's a success (CAS) or a real error (other layouts).
///
/// Sets POSIX mode via `set_permissions` while the file is still
/// open. Windows inherits ACLs; the `mode` argument is ignored
/// there.
pub fn write_excl(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<WriteOutcome> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(WriteOutcome::AlreadyExists);
        }
        Err(e) => return Err(e),
    };
    // On any failure after the file exists, best-effort unlink so we
    // don't leave a partial / mode-incorrect entry at the final
    // path. The previous `tempfile + persist_noclobber` shape got
    // this for free (drop unlinks the temp); the direct-write shape
    // has to do it explicitly. Unlink errors are ignored — the
    // primary error wins.
    let cleanup_on_err = |path: &Path, e: io::Error| -> io::Error {
        let _ = std::fs::remove_file(path);
        e
    };
    {
        use std::io::Write as _;
        if let Err(e) = file.write_all(bytes) {
            return Err(cleanup_on_err(path, e));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(m) = mode
            && let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(m))
        {
            return Err(cleanup_on_err(path, e));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
    }
    Ok(WriteOutcome::Created)
}

pub mod sentinel {
    use super::*;

    pub fn mark(path: &Path, tag: &str) -> io::Result<bool> {
        match std::fs::read(path) {
            Ok(existing) if existing.as_slice() == tag.as_bytes() => Ok(false),
            Ok(_) => {
                write_sentinel(path, tag)?;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                write_sentinel(path, tag)?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    pub fn read_tag(path: &Path) -> Option<Vec<u8>> {
        std::fs::read(path).ok()
    }

    pub fn present(path: &Path) -> bool {
        std::fs::metadata(path).is_ok()
    }

    fn write_sentinel(path: &Path, tag: &str) -> io::Result<()> {
        super::atomic_write(path, tag.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_tempdir_differs_per_call() {
        let base = Path::new("/tmp").join("a".repeat(255));
        let a = sibling_tempdir(&base);
        let b = sibling_tempdir(&base);
        assert_ne!(a, b);
        assert_eq!(a.parent(), base.parent());
        assert_eq!(b.parent(), base.parent());
        assert!(a.file_name().unwrap().len() < 255);
        assert!(is_own_sibling(a.file_name().unwrap().to_str().unwrap()));
        for name in [".tmp.0123456789abcdef-0", ".tmp.notes", "a"] {
            assert!(!is_own_sibling(name), "{name}");
        }
    }

    /// Two containers on one cache volume share pids, so a pid in the token
    /// would let them pick the same name.
    #[test]
    fn unique_token_is_random_and_recognized_by_its_own_process() {
        let (a, b) = (unique_token(), unique_token());
        assert_ne!(a, b);
        let (nonce, _) = a.split_once('-').unwrap();
        assert_eq!(nonce.len(), 16);
        assert_ne!(
            u64::from_str_radix(nonce, 16).ok(),
            Some(std::process::id().into())
        );
        assert!(is_own_token(&a) && !is_own_token("0123456789abcdef-0"));
    }

    #[test]
    fn atomic_write_replaces_existing() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.join("target.bin");
        atomic_write(&path, b"first")?;
        assert_eq!(std::fs::read(&path)?, b"first");
        atomic_write(&path, b"second")?;
        assert_eq!(std::fs::read(&path)?, b"second");
        Ok(())
    }

    /// The rename used to report success whenever the destination existed,
    /// so a write that never landed looked like one that did.
    #[test]
    fn a_write_that_cannot_land_is_an_error() -> io::Result<()> {
        let dir = tempdir()?;
        let occupied = dir.join("package.json");
        std::fs::create_dir(&occupied)?;
        let started = std::time::Instant::now();
        let err = atomic_write(&occupied, b"{}").expect_err("nothing was written");
        assert!(occupied.is_dir(), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a refusal that never clears is not retried for long: {err}"
        );
        assert_eq!(
            std::fs::read_dir(&dir)?.count(),
            1,
            "the staged file is gone"
        );
        Ok(())
    }

    /// Windows refuses a rename over a file another process holds open without
    /// delete sharing, as editors and scanners do. Its bytes are still writable,
    /// except by a caller that takes all of them or none.
    #[cfg(windows)]
    #[test]
    fn a_file_held_open_without_delete_sharing_takes_the_write_in_place_only() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        let dir = tempdir()?;
        let path = dir.join("package.json");
        std::fs::write(&path, b"before")?;
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)?;
        atomic_write_or_fail(&path, b"replaced").expect_err("the rename is refused");
        assert_eq!(std::fs::read(&path)?, b"before");
        atomic_write(&path, b"after")?;
        assert_eq!(std::fs::read(&path)?, b"after");
        Ok(())
    }

    /// Opens `path` without delete sharing, as an editor or a scanner does,
    /// and closes it `ms` later.
    #[cfg(windows)]
    fn hold(path: &Path, ms: u64) -> io::Result<thread::JoinHandle<()>> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)?;
        Ok(thread::spawn(move || {
            thread::sleep(Duration::from_millis(ms));
            drop(held);
        }))
    }

    /// Half a second outlasts a 300 ms retry and fits inside the shortest
    /// budget, the one for access denied.
    #[cfg(windows)]
    #[test]
    fn a_lockfile_held_for_half_a_second_is_replaced_once_released() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.join("pnpm-lock.yaml");
        std::fs::write(&path, b"before")?;
        let release = hold(&path, 500)?;
        atomic_write_or_fail(&path, b"after")?;
        release.join().unwrap();
        assert_eq!(std::fs::read(&path)?, b"after");
        Ok(())
    }

    /// A scanner opening a file that was just written holds the rename's
    /// source rather than its destination.
    #[cfg(windows)]
    #[test]
    fn a_rename_waits_out_a_held_source() -> io::Result<()> {
        let dir = tempdir()?;
        let (src, dst) = (dir.join("staged"), dir.join("target"));
        std::fs::write(&src, b"new")?;
        let release = hold(&src, 500)?;
        rename_with_retry(&src, &dst)?;
        release.join().unwrap();
        assert_eq!(std::fs::read(&dst)?, b"new");
        Ok(())
    }

    #[test]
    fn a_write_in_place_leaves_exactly_the_new_bytes() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.join("yarn.lock");
        std::fs::write(&path, b"a longer first version")?;
        write_in_place(&path, b"short", &Access::Default)?;
        assert_eq!(std::fs::read(&path)?, b"short");
        write_in_place(&path, b"longer than before", &Access::Default)?;
        assert_eq!(std::fs::read(&path)?, b"longer than before");
        Ok(())
    }

    /// Whoever opens a file before its mode is set can read what comes into it later.
    #[cfg(unix)]
    #[test]
    fn a_file_that_gets_a_mode_is_closed_from_the_start() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir()?;
        let readable = PermissionsExt::from_mode(0o644);
        for (name, access) in [("set", Access::Set(readable)), ("owner", Access::Owner)] {
            let mode = create(&dir.join(name), &access)?.metadata()?.permissions();
            assert_eq!(mode.mode() & 0o777, 0o600, "{name}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_its_owners_alone_also_where_an_open_one_was() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let path = tempdir()?.join(".npmrc");
        let mode = || Ok::<_, io::Error>(std::fs::metadata(&path)?.permissions().mode() & 0o777);
        let open = || std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644));
        atomic_write_private(&path, b"new")?;
        assert_eq!(mode()?, 0o600);
        open()?;
        atomic_write_private(&path, b"replaced")?;
        assert_eq!(mode()?, 0o600);
        open()?;
        write_in_place(&path, b"in place", &Access::Owner)?;
        assert_eq!(mode()?, 0o600);
        assert_eq!(std::fs::read(&path)?, b"in place");
        Ok(())
    }

    /// `/proc` lets everyone read a process's name, and takes no other mode for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_private_write_is_refused_where_other_users_could_read_it() -> io::Result<()> {
        let open = Path::new("/proc/self/comm");
        let before = std::fs::read(open)?;
        let err = write_in_place(open, b"private", &Access::Owner).expect_err("it stays open");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
        assert_eq!(std::fs::read(open)?, before);
        Ok(())
    }

    #[test]
    fn atomic_write_creates_parent() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.join("nested/deep/file.txt");
        atomic_write(&path, b"ok")?;
        assert_eq!(std::fs::read(&path)?, b"ok");
        Ok(())
    }

    #[test]
    fn sentinel_roundtrip() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.join(".aube-initialized");
        assert!(!sentinel::present(&path));
        assert!(sentinel::mark(&path, "v1")?);
        assert!(sentinel::present(&path));
        assert!(!sentinel::mark(&path, "v1")?);
        assert_eq!(sentinel::read_tag(&path).as_deref(), Some(b"v1".as_ref()));
        assert!(sentinel::mark(&path, "v2")?);
        assert_eq!(sentinel::read_tag(&path).as_deref(), Some(b"v2".as_ref()));
        Ok(())
    }

    fn tempdir() -> io::Result<PathBuf> {
        let base = std::env::temp_dir().join(format!(
            "aube-util-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base)?;
        Ok(base)
    }
}
