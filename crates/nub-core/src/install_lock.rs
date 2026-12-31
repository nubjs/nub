//! One download per missing version, however many processes want it.
//!
//! Nub provisions a Node or a package manager the first time a command needs it,
//! so a task runner's first fan-out on a cold cache starts many processes that all
//! miss the same version at once. Without this lock each one downloads its own copy
//! and all but one are thrown away. Everything that downloads into a version store
//! takes its turn here, the launcher in a compiled `--smol` app included.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

/// How long to wait for another process's install. A stalled download gives up
/// after three 60s stalls (`version_management::download`), so only a process that
/// is suspended, or on a very slow link, is still going after this.
const WAIT_LIMIT: Duration = Duration::from_secs(5 * 60);
const POLL: Duration = Duration::from_millis(50);

/// The same for what a program unpacks from its own file, which takes a second at most. The
/// start that waits longer than this does the work itself.
const UNPACK_WAIT_LIMIT: Duration = Duration::from_secs(10);
const UNPACK_POLL: Duration = Duration::from_millis(5);

/// Wait for this process's turn to install `version` into `store`, and return the
/// lock to hold until the version is in place. The caller has to look for the
/// version again afterwards, because the process it waited for has usually
/// installed it. `on_wait` runs once, before a wait that may take as long as a
/// download.
///
/// The lock only saves work. The staging directory and the final rename are what
/// make concurrent installs safe, so `None` means go ahead without it: the
/// filesystem has no locks, the store is not writable, or the wait passed
/// [`WAIT_LIMIT`]. It also means the process waited for released the lock with
/// nothing installed. Its download failed, and taking the lock then would make
/// everyone still waiting fail one after another, each after its own retries.
///
/// The lock file stays in the store. Deleting it would let one process lock the
/// deleted file while the next locks a new one.
pub fn install_turn(
    store: &Path,
    version: &str,
    installed: impl Fn() -> bool,
    on_wait: impl FnOnce(),
) -> Option<File> {
    turn(store, version, installed, on_wait, WAIT_LIMIT, POLL)
}

/// [`install_turn`] for what a compiled program unpacks into `store` under `key`.
pub fn unpack_turn(store: &Path, key: &str, unpacked: impl Fn() -> bool) -> Option<File> {
    turn(store, key, unpacked, || {}, UNPACK_WAIT_LIMIT, UNPACK_POLL)
}

fn turn(
    store: &Path,
    version: &str,
    installed: impl Fn() -> bool,
    on_wait: impl FnOnce(),
    limit: Duration,
    poll: Duration,
) -> Option<File> {
    std::fs::create_dir_all(store).ok()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(store.join(format!(".lock-{version}")))
        .ok()?;
    match lock.try_lock() {
        Ok(()) => return Some(lock),
        Err(TryLockError::Error(_)) => return None,
        Err(TryLockError::WouldBlock) => {}
    }

    on_wait();
    let started = Instant::now();
    while !installed()
        && started.elapsed() < limit
        && matches!(lock.try_lock(), Err(TryLockError::WouldBlock))
    {
        std::thread::sleep(poll);
    }
    None
}

pub(crate) fn say_waiting(what: &str) {
    eprintln!("Waiting for another Nub process to install {what}...");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Processes queued behind a failed download must all go ahead at once.
    /// Handing the lock to the next in line would leave the last of 200 offline
    /// processes waiting for 199 failures.
    #[test]
    fn a_failed_install_releases_everyone_waiting_for_it() {
        let store = std::env::temp_dir().join(format!("nub-install-turn-{}", crate::rand_suffix()));
        let turn = install_turn(&store, "1.2.3", || false, || {});
        assert!(turn.is_some(), "the first process gets the lock");

        let (waiting, is_waiting) = mpsc::channel();
        let queue: Vec<_> = (0..3)
            .map(|_| {
                let (store, waiting) = (store.clone(), waiting.clone());
                std::thread::spawn(move || {
                    install_turn(&store, "1.2.3", || false, || waiting.send(()).unwrap())
                })
            })
            .collect();
        for _ in &queue {
            is_waiting.recv().unwrap();
        }
        drop(turn);

        for waiter in queue {
            assert!(
                waiter.join().unwrap().is_none(),
                "a waiter took the lock over from a failed install"
            );
        }
        let _ = std::fs::remove_dir_all(&store);
    }
}
