use aube_util::tree_lock::{Attempt, LockToken, TreeLock, shared_lock_path};
use miette::miette;
use std::path::{Path, PathBuf};

/// Whether the project-level advisory lock is disabled. Resolves the
/// `aubeNoLock` setting through the full file-source chain so
/// `.npmrc`, `~/.config/aube/config.toml`, project
/// `.config/aube/config.toml`, and `aube-workspace.yaml` entries
/// participate alongside the canonical `AUBE_NO_LOCK` env var.
fn aube_no_lock_enabled(cwd: &std::path::Path) -> bool {
    super::with_settings_ctx(cwd, aube_settings::resolved::aube_no_lock)
}

/// Guard for a project-level advisory lock. Commands bind this to a local
/// variable for the duration of the operation. Commands that chain into
/// install pass a reference to the guard explicitly, so unrelated concurrent
/// operations never mistake another project's lock for their own.
pub(crate) struct ProjectLock {
    project_dir: std::path::PathBuf,
    lock: Option<TreeLock>,
    nested: bool,
}

impl ProjectLock {
    pub(crate) fn project_dir(&self) -> &std::path::Path {
        &self.project_dir
    }

    /// Whether this run is inside a script of a run that holds the project.
    pub(crate) fn is_nested(&self) -> bool {
        self.nested
    }

    pub(crate) fn token(&self) -> Option<LockToken> {
        self.lock.as_ref().map(|lock| lock.token().clone())
    }
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        if let Some(lock) = &self.lock {
            aube_scripts::release_lock(lock.token());
        }
    }
}

/// Take an advisory lock on the current project's `node_modules/`.
///
/// The lock is keyed off the canonical path of `node_modules` (hashed into a
/// file in `$TMPDIR` that every user shares), so multiple `aube` invocations
/// against the same project — even via different relative paths or symlinks,
/// and by different users — serialize correctly.
///
/// Returns a no-op guard when `AUBE_NO_LOCK` is active. A command that chains
/// into another one in this process must pass the returned guard along rather
/// than attempting to acquire the same filesystem lock again. A nested process
/// needs nothing: see [`aube_util::tree_lock`].
pub(crate) fn take_project_lock(cwd: &std::path::Path) -> miette::Result<ProjectLock> {
    let project_dir = canonical_dir(cwd);
    if aube_no_lock_enabled(cwd) {
        return Ok(ProjectLock {
            project_dir,
            lock: None,
            nested: false,
        });
    }

    take_project_lock_enabled(cwd, project_dir)
}

/// Lock the directory that a chained install will operate on. Outer commands
/// may mutate a workspace member manifest, but the install itself owns the
/// workspace-root lockfile and virtual store.
pub(crate) fn take_install_project_lock(
    project_dir: &std::path::Path,
) -> miette::Result<ProjectLock> {
    let install_dir =
        crate::dirs::find_workspace_root(project_dir).unwrap_or_else(|| project_dir.to_path_buf());
    take_project_lock(&install_dir)
}

/// Whether this process runs inside a script of a run that holds the lock that
/// [`take_install_project_lock`] takes for `project_dir`. That run runs the
/// project's own scripts, so this one leaves them alone: running them again
/// would start a `preinstall` that runs the package manager over and over.
pub(crate) fn inside_project_script(project_dir: &std::path::Path) -> bool {
    let install_dir =
        crate::dirs::find_workspace_root(project_dir).unwrap_or_else(|| project_dir.to_path_buf());
    aube_util::tree_lock::inside_a_script() && TreeLock::held_by_ancestor(&lock_path(&install_dir))
}

/// The notes that the runs inside the scripts of the run holding the lock of
/// [`inside_project_script`] share.
pub(crate) fn project_holder_notes(
    project_dir: &std::path::Path,
) -> Option<aube_util::tree_lock::HolderNotes> {
    let install_dir =
        crate::dirs::find_workspace_root(project_dir).unwrap_or_else(|| project_dir.to_path_buf());
    aube_util::tree_lock::HolderNotes::of_ancestor(&lock_path(&install_dir))
}

/// The lock of the project in `cwd`, however the caller spells it. A run takes
/// the lock from its working directory, and the install it chains into asks
/// with [`ProjectLock::project_dir`], so both must name one file. On Windows
/// they differ (`C:\Users\RUNNER~1\...` and `\\?\C:\Users\runneradmin\...`):
/// keyed by the spelling, a run inside the holder's script found no holder
/// there and lost the notes it shares with the holder's other runs.
fn lock_path(cwd: &std::path::Path) -> PathBuf {
    let nm_path = super::project_modules_dir(&canonical_dir(cwd));
    shared_lock_path(&std::env::temp_dir(), &xx::hash::hash_to_str(&nm_path))
}

fn canonical_dir(cwd: &std::path::Path) -> PathBuf {
    cwd.canonicalize()
        .or_else(|_| std::path::absolute(cwd))
        .unwrap_or_else(|_| cwd.to_path_buf())
}

fn take_project_lock_enabled(
    cwd: &std::path::Path,
    project_dir: std::path::PathBuf,
) -> miette::Result<ProjectLock> {
    let path = lock_path(cwd);
    let (lock, nested) =
        lock_tree(&path).map_err(|e| miette!("failed to acquire project lock: {e}"))?;
    aube_scripts::hold_lock(lock.token());
    Ok(ProjectLock {
        project_dir,
        lock: Some(lock),
        nested,
    })
}

/// Take the lock at `path`, or the first one below it that no ancestor holds.
///
/// An ancestor waits for us, so it cannot touch the project. Its other scripts
/// can: they run in parallel, and each may run the package manager. They share
/// the next lock down.
///
/// An ancestor that is killed leaves the runs inside its scripts alive, and the
/// next run in the project must not join them. Whichever of the two looks second
/// gives its lock up and starts over: the nested run asks again about the locks
/// it passed, and every run looks at the locks below the one it took.
fn lock_tree(path: &Path) -> std::io::Result<(TreeLock, bool)> {
    let wait = |path: &Path| {
        eprintln!(
            "Waiting for another {} process to finish in this project...",
            aube_util::embedder().name
        );
        TreeLock::acquire(path)
    };
    let nested_in = |path: &Path| {
        let mut below = path.as_os_str().to_owned();
        below.push("-nested");
        PathBuf::from(below)
    };
    'start: loop {
        let mut passed = Vec::new();
        let mut at = path.to_path_buf();
        let lock = loop {
            match TreeLock::try_acquire(&at)? {
                Attempt::Acquired(lock) => break lock,
                Attempt::HeldByAncestor => {
                    let below = nested_in(&at);
                    passed.push(std::mem::replace(&mut at, below));
                }
                Attempt::Busy => break wait(&at)?,
            }
        };
        if !passed.iter().all(|path| TreeLock::held_by_ancestor(path)) {
            continue;
        }
        let mut below = nested_in(&at);
        while below.exists() {
            if let Attempt::Busy = TreeLock::try_acquire(&below)? {
                drop(lock);
                wait(&below)?;
                continue 'start;
            }
            below = nested_in(&below);
        }
        return Ok((lock, !passed.is_empty()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_can_cross_async_worker_threads_by_reference() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ProjectLock>();
    }

    #[test]
    fn different_projects_hold_independent_process_locks() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        let first_lock =
            take_project_lock_enabled(first.path(), first.path().to_path_buf()).unwrap();
        let second_lock =
            take_project_lock_enabled(second.path(), second.path().to_path_buf()).unwrap();

        assert!(first_lock.lock.is_some());
        assert!(second_lock.lock.is_some());
        assert_eq!(first_lock.project_dir(), first.path());
        assert_eq!(second_lock.project_dir(), second.path());
    }

    #[test]
    fn a_run_left_behind_by_a_killed_one_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project");
        let left = match TreeLock::try_acquire(&dir.path().join("project-nested")).unwrap() {
            Attempt::Acquired(lock) => lock,
            _ => panic!("the lock is free"),
        };
        let (done, finished) = std::sync::mpsc::channel();
        let next = std::thread::spawn(move || {
            let (_lock, nested) = lock_tree(&path).unwrap();
            done.send(nested).unwrap();
        });

        let early = finished.recv_timeout(std::time::Duration::from_millis(300));
        assert!(early.is_err(), "it took the project from a live run");
        drop(left);
        assert!(!finished.recv().unwrap());
        next.join().unwrap();
    }

    /// A project reached through a link, or on Windows by a spelling other than
    /// its canonical `\\?\` one, has the lock of its canonical directory.
    #[test]
    fn every_spelling_of_a_project_names_one_lock() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        #[cfg(unix)]
        let spelled = {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let spelled = real.clone();
        let canonical = real.canonicalize().unwrap();
        assert_ne!(spelled, canonical, "the test needs two spellings");
        assert_eq!(lock_path(&spelled), lock_path(&canonical));
    }

    #[test]
    fn chained_install_lock_targets_workspace_root() {
        let workspace = tempfile::tempdir().unwrap();
        let member = workspace.path().join("packages/app");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            workspace.path().join("package.json"),
            "{\"workspaces\":[\"packages/*\"]}\n",
        )
        .unwrap();
        std::fs::write(member.join("package.json"), "{}\n").unwrap();

        let lock = take_install_project_lock(&member).unwrap();

        assert_eq!(lock.project_dir(), workspace.path().canonicalize().unwrap());
    }
}
