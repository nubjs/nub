//! One download per missing version, however many processes want it.
//!
//! Nub provisions a Node or a package manager the first time a command needs it,
//! so a task runner's first fan-out on a cold cache starts many processes that all
//! miss the same version at once. Without this lock each one downloads its own copy
//! and all but one are thrown away.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

/// How long to wait for another process's install. A stalled download gives up
/// after three 60s stalls (`version_management::download`), so only a process that
/// is suspended, or on a very slow link, is still going after this.
const WAIT_LIMIT: Duration = Duration::from_secs(5 * 60);
const POLL: Duration = Duration::from_millis(50);

/// Wait for this process's turn to install `version` into `store`, and return the
/// lock to hold until the version is in place. The caller has to look for the
/// version again afterwards, because the process it waited for has usually
/// installed it.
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
pub(crate) fn install_turn(
    store: &Path,
    version: &str,
    what: &str,
    installed: impl Fn() -> bool,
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

    eprintln!("Waiting for another Nub process to install {what}...");
    let started = Instant::now();
    while !installed()
        && started.elapsed() < WAIT_LIMIT
        && matches!(lock.try_lock(), Err(TryLockError::WouldBlock))
    {
        std::thread::sleep(POLL);
    }
    None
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
        let turn = install_turn(&store, "1.2.3", "Node.js 1.2.3", || false);
        assert!(turn.is_some(), "the first process gets the lock");

        // `installed` is only consulted by a process that is waiting.
        let (waiting, is_waiting) = mpsc::channel();
        let queue: Vec<_> = (0..3)
            .map(|_| {
                let (store, waiting) = (store.clone(), waiting.clone());
                std::thread::spawn(move || {
                    let announced = std::cell::Cell::new(false);
                    install_turn(&store, "1.2.3", "Node.js 1.2.3", || {
                        if !announced.replace(true) {
                            waiting.send(()).unwrap();
                        }
                        false
                    })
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
