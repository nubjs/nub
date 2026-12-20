//! A file lock that a process can pass when its own ancestor holds it.
//!
//! A lifecycle script may run the package manager again, in the same project or
//! on a package that is being built. The outer run holds the lock and waits for
//! the script, so if the inner run waited for the lock, neither would finish.
//!
//! Each holder has a random token. Before its first script it creates a file
//! named for the token beside the lock, keeps that file locked, and puts the
//! token in the environment of the scripts it waits for. A run that finds the
//! lock taken, and a token of its own environment locked beside it, knows that
//! the holder is its ancestor. The kernel drops both locks when the holder dies,
//! so a process that outlives the script gets no lasting pass.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The token of a held lock, for the environment of scripts.
#[derive(Clone, Debug)]
pub struct LockToken(Arc<TokenInner>);

#[derive(Debug)]
struct TokenInner {
    token: String,
    /// `None` for a run that holds no lock yet.
    lock: Option<PathBuf>,
    held: OnceLock<Option<File>>,
}

impl LockToken {
    fn new(token: String, lock: Option<&Path>) -> Self {
        Self(Arc::new(TokenInner {
            token,
            lock: lock.map(Path::to_path_buf),
            held: OnceLock::new(),
        }))
    }

    /// A token for a run that starts without a lock, for [`Self::try_lock`].
    pub fn without_lock() -> Self {
        Self::new(crate::fs_atomic::unique_token(), None)
    }

    /// Try one more lock for the run this token stands for. Its scripts pass that
    /// one too, those that run already among them.
    pub fn try_lock(&self, path: &Path) -> io::Result<Attempt> {
        let mut attempt = TreeLock::try_acquire(path)?;
        if let Attempt::Acquired(lock) = &mut attempt {
            lock.token = Self::new(self.0.token.clone(), Some(path));
            lock.token.publish();
        }
        Ok(attempt)
    }

    /// Hold the token's file and return the token. Done for the first script and
    /// not on acquire, because most installs spawn none.
    fn publish(&self) -> &str {
        self.0.held.get_or_init(|| {
            let lock = self.0.lock.as_ref()?;
            sweep_dead_tokens(lock);
            let path = token_file(lock, &self.0.token);
            let held = open(&path).and_then(|file| Ok(file.try_lock().map(|()| file)?));
            held.inspect_err(|e| tracing::debug!("cannot hold {}: {e}", path.display()))
                .ok()
        });
        &self.0.token
    }
}

impl PartialEq for LockToken {
    fn eq(&self, other: &Self) -> bool {
        self.0.token == other.0.token
    }
}

/// An exclusive lock, released on drop.
#[derive(Debug)]
pub struct TreeLock {
    // The kernel lock lives as long as this handle.
    _file: File,
    token: LockToken,
}

pub enum Attempt {
    Acquired(TreeLock),
    /// This process runs inside a script that the holder waits for.
    HeldByAncestor,
    Busy,
}

impl TreeLock {
    pub fn try_acquire(path: &Path) -> io::Result<Attempt> {
        Self::try_acquire_as(path, inherited())
    }

    fn try_acquire_as(
        path: &Path,
        mut inherited: impl Iterator<Item = String>,
    ) -> io::Result<Attempt> {
        let file = open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Attempt::Acquired(Self::new(file, path))),
            Err(TryLockError::Error(e)) => Err(e),
            Err(TryLockError::WouldBlock) => Ok(if inherited.any(|token| is_held(path, &token)) {
                Attempt::HeldByAncestor
            } else {
                Attempt::Busy
            }),
        }
    }

    /// Wait for the lock. Only for a lock [`Self::try_acquire`] called busy.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let file = open(path)?;
        file.lock()?;
        Ok(Self::new(file, path))
    }

    /// Whether a run that waits for this process holds the lock.
    pub fn held_by_ancestor(path: &Path) -> bool {
        inherited().any(|token| is_held(path, &token))
    }

    fn new(file: File, path: &Path) -> Self {
        Self {
            _file: file,
            token: LockToken::new(crate::fs_atomic::unique_token(), Some(path)),
        }
    }

    pub fn token(&self) -> &LockToken {
        &self.token
    }
}

impl Drop for TreeLock {
    /// The token stops passing before the lock is free for the next holder.
    fn drop(&mut self) {
        let token = &self.token.0;
        if let (Some(Some(held)), Some(lock)) = (token.held.get(), &token.lock) {
            let _ = std::fs::remove_file(notes_file(lock, &token.token));
            let _ = std::fs::remove_file(token_file(lock, &token.token));
            let _ = held.unlock();
        }
    }
}

/// Lines that the runs inside one holder's scripts leave for each other. Such
/// a run cannot tell its holder anything, and its environment says only what
/// the holder knew when the script began, so a run that a later script starts
/// finds what an earlier one did here.
///
/// The file sits beside the holder's token, which Windows keeps others from
/// reading while it is locked. It goes when the holder lets go of the lock, and
/// a killed holder's goes with its token.
pub struct HolderNotes(PathBuf);

impl HolderNotes {
    /// The notes of the holder of `lock` that waits for this process.
    pub fn of_ancestor(lock: &Path) -> Option<Self> {
        let token = inherited().find(|token| is_held(lock, token))?;
        Some(Self(notes_file(lock, &token)))
    }

    pub fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.0)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Best effort: a run that cannot leave its lines gets the behavior of one
    /// that ran before notes existed.
    pub fn add(&self, lines: impl IntoIterator<Item = String>) {
        use std::io::Write;
        let text: String = lines.into_iter().map(|line| line + "\n").collect();
        if text.is_empty() {
            return;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
        let written = options
            .open(&self.0)
            .and_then(|mut file| file.write_all(text.as_bytes()));
        if let Err(e) = written {
            tracing::debug!("cannot add to {}: {e}", self.0.display());
        }
    }
}

/// Whether the holder of `token` is alive. Asked with a shared lock, which other
/// runs asking at the same moment don't mistake for the holder's.
fn is_held(lock: &Path, token: &str) -> bool {
    File::open(token_file(lock, token))
        .is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

/// Remove the files of holders that were killed. Only the holder of `lock` may
/// call this: no token but its own can be live.
fn sweep_dead_tokens(lock: &Path) {
    let prefix = token_file(lock, "");
    let (Some(dir), Some(prefix)) = (lock.parent(), prefix.file_name()) else {
        return;
    };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name
            .as_encoded_bytes()
            .starts_with(prefix.as_encoded_bytes())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The environment variable and value that let a script's own runs pass `held`
/// and every lock this process can pass itself.
pub fn env_for_scripts(held: &[LockToken]) -> Option<(String, String)> {
    let tokens: Vec<String> = inherited()
        .chain(held.iter().map(|token| token.publish().to_string()))
        .collect();
    (!tokens.is_empty()).then(|| (env_key(), tokens.join(",")))
}

/// Whether this process runs inside a script of another install.
pub fn inside_a_script() -> bool {
    inherited().next().is_some()
}

fn inherited() -> impl Iterator<Item = String> {
    let tokens = std::env::var(env_key()).unwrap_or_default();
    tokens
        .split(',')
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
}

fn env_key() -> String {
    format!(
        "__{}_HELD_LOCKS",
        crate::embedder().name.to_ascii_uppercase()
    )
}

fn token_file(lock: &Path, token: &str) -> PathBuf {
    let mut path = lock.as_os_str().to_owned();
    path.push(".holder-");
    path.push(token);
    path.into()
}

fn notes_file(lock: &Path, token: &str) -> PathBuf {
    let mut path = token_file(lock, token).into_os_string();
    path.push(".notes");
    path.into()
}

/// Open a lock file, which may be another user's.
fn open(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let open = |write: bool, create: bool| {
        let mut options = OpenOptions::new();
        options.read(true).write(write).create_new(create);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
        options.open(path)
    };
    loop {
        // Never "create if missing": in a sticky directory Linux refuses that for
        // another user's file, to root as well (`fs.protected_regular`).
        match open(true, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => match open(true, true) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                created => {
                    #[cfg(unix)]
                    if let Ok(file) = &created {
                        // Whatever the umask says: reading is enough to lock.
                        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o644);
                        let _ = file.set_permissions(mode);
                    }
                    return created;
                }
            },
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return open(false, false),
            opened => return opened,
        }
    }
}

/// The path of the lock `name` for every user of this machine.
///
/// It sits in the temp directory itself, which on Linux is writable for all and
/// sticky, so every user, root included, finds the same file. A directory under
/// it would be one user's: released versions create `fslock/` for their own
/// user alone, and root cannot trust a directory that another user can swap for
/// a link. Users that disagree about the directory would lock different files.
pub fn shared_lock_path(temp: &Path, name: &str) -> PathBuf {
    temp.join(format!("fslock-{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acquire(path: &Path) -> TreeLock {
        match TreeLock::try_acquire_as(path, std::iter::empty()).unwrap() {
            Attempt::Acquired(lock) => lock,
            _ => panic!("the lock is free"),
        }
    }

    fn passes(path: &Path, token: &str) -> bool {
        let inherited = std::iter::once(token.to_string());
        matches!(
            TreeLock::try_acquire_as(path, inherited).unwrap(),
            Attempt::HeldByAncestor
        )
    }

    #[test]
    fn only_a_script_of_the_current_holder_passes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.lock");

        let first = acquire(&path);
        let token = first.token().publish().to_string();
        assert!(passes(&path, &token));
        assert!(!passes(&path, "another-token"));
        assert!(matches!(
            TreeLock::try_acquire_as(&path, std::iter::empty()).unwrap(),
            Attempt::Busy
        ));

        // A script that outlives its install has no claim on the next holder.
        drop(first);
        let _second = acquire(&path);
        assert!(!passes(&path, &token));
    }

    /// A script starts with the tokens of that moment, and its install goes on to
    /// build other packages.
    #[test]
    fn a_script_passes_a_lock_its_run_takes_later() {
        let dir = tempfile::tempdir().unwrap();
        let project = acquire(&dir.path().join("project.lock"));
        let token = project.token().publish().to_string();

        let path = dir.path().join("package.lock");
        let later = project.token().try_lock(&path).unwrap();
        assert!(passes(&path, &token));
        drop(later);
        assert!(!token_file(&path, &token).exists());
    }

    /// A run inside a script reads what an earlier run inside another script of
    /// the same holder left, and nothing is left once the holder lets go.
    #[test]
    fn the_runs_inside_one_holders_scripts_share_its_notes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.lock");
        let holder = acquire(&path);
        let token = holder.token().publish().to_string();
        let notes = HolderNotes(notes_file(&path, &token));
        notes.add(["first".to_string()]);
        notes.add(["second".to_string()]);
        assert_eq!(notes.lines(), ["first", "second"]);

        drop(holder);
        assert!(!notes.0.exists());
    }

    #[cfg(unix)]
    mod several_users {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
        }

        fn set_mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
        }

        /// Root, the user who made `fslock/`, and a user who cannot write to it
        /// each see it differently, and must still lock one file.
        #[test]
        fn every_user_locks_the_same_file_whatever_fslock_is() {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("fslock");
            let unwritable = || {
                std::fs::create_dir(&dir).unwrap();
                set_mode(&dir, 0o500);
            };
            let states: [(&str, &dyn Fn()); 5] = [
                ("absent", &|| {}),
                ("a directory", &|| std::fs::create_dir(&dir).unwrap()),
                ("not writable", &unwritable),
                ("a link", &|| symlink(temp.path(), &dir).unwrap()),
                ("a file", &|| std::fs::write(&dir, "").unwrap()),
            ];
            for (state, make) in states {
                make();
                let path = shared_lock_path(temp.path(), "project");
                assert_eq!(path, temp.path().join("fslock-project"), "fslock {state}");
                if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
                    set_mode(&dir, 0o700);
                    std::fs::remove_dir(&dir).unwrap();
                } else {
                    let _ = std::fs::remove_file(&dir);
                }
            }
        }

        /// Root has no such file, which is why this checks the open and not a run.
        #[test]
        fn a_file_that_can_only_be_read_still_locks() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("project.lock");
            drop(acquire(&path));
            set_mode(&path, 0o444);

            let _first = acquire(&path);
            let second = TreeLock::try_acquire_as(&path, std::iter::empty()).unwrap();
            assert!(matches!(second, Attempt::Busy));
        }

        #[test]
        fn nothing_is_created_or_changed_through_a_planted_link() {
            let temp = tempfile::tempdir().unwrap();
            let target = temp.path().join("target");
            std::fs::create_dir(&target).unwrap();
            set_mode(&target, 0o700);
            set_mode(temp.path(), 0o1777);
            symlink(&target, temp.path().join("fslock")).unwrap();

            let path = shared_lock_path(temp.path(), "project");
            assert_eq!(path, temp.path().join("fslock-project"));
            symlink(target.join("file"), &path).unwrap();
            assert!(TreeLock::try_acquire(&path).is_err());

            assert_eq!(mode(&target), 0o700);
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        }
    }

    /// A killed holder cannot remove its token's file, and a script of its own may
    /// still run. The file says nothing from the moment the holder is gone, before
    /// and after the next one takes the lock.
    #[test]
    fn a_token_left_by_a_killed_holder_is_worthless() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.lock");
        let left = token_file(&path, "killed");
        std::fs::write(&left, "").unwrap();

        let next = acquire(&path);
        assert!(!passes(&path, "killed"));

        assert!(passes(&path, next.token().publish()));
        assert!(!left.exists(), "the next holder removes it");
    }
}
