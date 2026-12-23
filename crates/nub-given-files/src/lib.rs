//! A program nub starts gets the files nub was started with, and none of nub's own.
//!
//! macOS cannot open a pipe closed-on-exec in one step. A program that another thread
//! starts in between holds on to it, and what reads the pipe waits until that program
//! ends: a launch, a script's output, a probe of Node. When the program is a daemon that a
//! script leaves running, that is forever. Other systems have no such gap, so nothing here
//! does anything on them.
//!
//! Every launch that can overlap another one, of a program nub does not know to be brief,
//! goes through [`only`].

use std::process::Command;

/// Note which files nub was started with. Call it before nub opens any of its own.
pub fn remember() {
    #[cfg(target_os = "macos")]
    macos::given();
}

/// Give the program of `cmd` only the files nub was started with, besides its stdio.
pub fn only(cmd: &mut Command) {
    #[cfg(target_os = "macos")]
    macos::only(cmd);
    #[cfg(not(target_os = "macos"))]
    let _ = cmd;
}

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
