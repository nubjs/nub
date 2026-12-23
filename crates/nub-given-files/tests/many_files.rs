//! A process of its own, because it raises the limit on open files and uses it up.
#![cfg(target_os = "macos")]

use std::fs::File;
use std::process::Command;

/// The system's list of open files is read into room for 4,096 of them.
#[test]
fn a_program_does_not_get_a_pipe_that_is_open_behind_thousands_of_files() {
    nub_given_files::remember();
    // SAFETY: plain calls, given room for what they write.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        limit.rlim_cur = 8192;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
    }
    let _open: Vec<File> = (0..4096)
        .map(|_| File::open("/dev/null").unwrap())
        .collect();
    let mut ends = [0; 2];
    // SAFETY: a plain call, given room for two.
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);

    let mut cmd = Command::new("sh");
    cmd.args(["-c", &format!("[ ! -e /dev/fd/{} ]", ends[1])]);
    nub_given_files::only(&mut cmd);
    assert!(cmd.status().unwrap().success(), "the program got the pipe");
}
