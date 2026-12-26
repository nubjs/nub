//! A program nub starts gets the files nub was started with, and none of nub's own.
//!
//! macOS cannot open a pipe closed-on-exec in one step. A program that another thread
//! starts in between holds on to it, and what reads the pipe waits until that program
//! ends: a launch, a script's output, a probe of Node. When the program is a daemon that a
//! script leaves running, that is forever. Other systems have no such gap, so [`only`] does
//! nothing on them.
//!
//! On every Unix the new process has all of nub's files until it runs the program. Linux
//! runs no file that some process has open for writing ("Text file busy"). So a file that
//! nub wrote and closed could still not be run while another launch was under way, and
//! [`start`] lets one begin only when the one before is through. Linux says so a moment
//! before it closes nub's files in the new process, so [`start`] also tries again.
//!
//! On Windows a program gets nothing of nub's but its stdio, whatever nub was given, since
//! `Command` can't hand over more. [`start_with_given`] can.
//!
//! Every launch that can overlap another one goes through [`start`] or [`output`], and
//! through [`only`] if nub does not know the program to be brief.

use std::io::{self, ErrorKind};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// Note which files nub was started with. Call it before nub opens any of its own.
pub fn remember() {
    #[cfg(target_os = "macos")]
    macos::given();
    #[cfg(windows)]
    windows::remember();
}

/// Give the program of `cmd` only the files nub was started with, besides its stdio.
pub fn only(cmd: &mut Command) {
    #[cfg(target_os = "macos")]
    macos::only(cmd);
    #[cfg(not(target_os = "macos"))]
    let _ = cmd;
}

/// Start a program through `spawn`, which returns once that runs.
pub fn start<T>(mut spawn: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    static STARTING: Mutex<()> = Mutex::new(());
    let _starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut pause = Duration::from_millis(1);
    loop {
        match spawn() {
            Err(e) if e.kind() == ErrorKind::ExecutableFileBusy && pause <= LONGEST_PAUSE => {
                std::thread::sleep(pause);
                pause *= 2;
            }
            started => return started,
        }
    }
}

/// Whether a program can have files from nub besides its stdio.
#[cfg(windows)]
pub fn any_given() -> bool {
    windows::given().is_some()
}

/// [`windows::start`], for a launch that can overlap another one.
#[cfg(windows)]
pub fn start_with_given(cmd: &Command) -> Option<Child> {
    start(|| Ok(windows::start(cmd))).ok().flatten()
}

/// Who still writes the file after half a second isn't a program that is starting.
const LONGEST_PAUSE: Duration = Duration::from_millis(256);

/// [`Command::output`] for a program that is brief.
pub fn output(cmd: &mut Command) -> io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    start(|| cmd.spawn())?.wait_with_output()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs::{File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_program_starts_once_nobody_writes_it_any_more() {
        let name = format!("nub-still-written-{}", std::process::id());
        let program = std::env::temp_dir().join(name);
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
        let writer = File::options().append(true).open(&program).unwrap();
        let writes = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(writer);
        });
        let out = output(&mut Command::new(&program));
        writes.join().unwrap();
        std::fs::remove_file(&program).unwrap();
        assert!(out.unwrap().status.success());
    }
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Child, console_flags, let_go};

#[cfg(target_os = "macos")]
pub use macos::each_open_file;

#[cfg(target_os = "macos")]
mod macos {
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::OnceLock;

    use libc::c_int;

    /// A file that came through an exec is never marked closed-on-exec, and one that nub
    /// opened is. So this holds in a process that has opened some already, such as a test.
    pub(super) fn given() -> &'static [c_int] {
        static GIVEN: OnceLock<Vec<c_int>> = OnceLock::new();
        GIVEN.get_or_init(|| {
            let mut given = Vec::new();
            each_open_file(|file| {
                // SAFETY: reads the flags of a file number, which may not be open.
                if unsafe { libc::fcntl(file, libc::F_GETFD) } & libc::FD_CLOEXEC == 0 {
                    given.push(file);
                }
            });
            given
        })
    }

    pub(super) fn only(cmd: &mut Command) {
        let given = given();
        // SAFETY: async-signal-safe calls, in a process that is about to become the program.
        unsafe {
            cmd.pre_exec(move || {
                each_open_file(|file| {
                    if file > 2 && !given.contains(&file) {
                        libc::fcntl(file, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                });
                Ok(())
            });
        }
    }

    /// Async-signal-safe. `run` gets every number a file can have, open or not, when there
    /// are more files than the list has room for.
    pub fn each_open_file(mut run: impl FnMut(c_int)) {
        // SAFETY: the buffer is plain data, and as large as the call is told.
        unsafe {
            let mut files: [libc::proc_fdinfo; 4096] = std::mem::zeroed();
            let size = std::mem::size_of_val(&files) as c_int;
            let into = files.as_mut_ptr().cast();
            let filled = libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, into, size);
            let count = filled.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>();
            if count < files.len() {
                files.iter().take(count).for_each(|file| run(file.proc_fd));
            } else {
                (0..libc::getdtablesize()).for_each(run);
            }
        }
    }
}
