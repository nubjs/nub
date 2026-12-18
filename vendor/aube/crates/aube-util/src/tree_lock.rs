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
            let _ = std::fs::remove_file(token_file(lock, &token.token));
            let _ = held.unlock();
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

fn open(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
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
