//! Fixture helpers shared by the test suites of every crate that links nub-core.
//! Compiled only for nub-core's own tests and, through the `test-support`
//! feature, for dependents that enable it from `[dev-dependencies]`.

use std::path::Path;

/// Write a fixture a test will execute, through a short-lived `sh` that is the
/// only process ever holding it open for writing.
///
/// Writing it in-process races the other test threads on Linux: a sibling's
/// fork inherits the write fd until its own exec closes it (`O_CLOEXEC` acts
/// only at exec), and an exec of the file inside that window — by this process
/// or any child — fails with ETXTBSY. Unique paths do not help, because the fd
/// lives in this process's table. See rust-lang/rust#114554 and
/// golang/go#22315; the child-writer is the workaround there that needs no lock
/// around every spawn.
#[cfg(unix)]
pub fn write_executable(path: &Path, contents: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut writer = Command::new("/bin/sh")
        // `command -p`: the system's default PATH, since a test may have
        // narrowed this process's own.
        .args([
            "-c",
            "command -p cat > \"$1\" && command -p chmod 700 \"$1\"",
            "sh",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
    assert!(
        writer.wait().unwrap().success(),
        "writing {}",
        path.display()
    );
}

/// Windows has no ETXTBSY, so a plain write is the whole job there.
#[cfg(not(unix))]
pub fn write_executable(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
}

/// Copy a program a test will execute, through a `cp`, for the reason above. A change to the
/// copy afterwards has to go without a handle that can write, too.
#[cfg(unix)]
pub fn copy_executable(from: &Path, to: &Path) {
    let copied = std::process::Command::new("/bin/sh")
        .args(["-c", "command -p cp \"$1\" \"$2\"", "sh"])
        .args([from, to])
        .status()
        .unwrap();
    assert!(
        copied.success(),
        "copying {} to {}",
        from.display(),
        to.display()
    );
}

#[cfg(not(unix))]
pub fn copy_executable(from: &Path, to: &Path) {
    std::fs::copy(from, to).unwrap();
}
