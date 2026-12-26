//! Printing that waits for a slow reader.
//!
//! Any process can switch an output it shares to non-blocking, and Node does that to the pipe
//! it is given. It then holds for each process that has the same end open, nub included,
//! whoever did it. When the reader falls behind, a write fails with `WouldBlock` instead of
//! waiting: std's `println!` panics, and where the error is ignored the text is lost. What
//! goes through this crate waits for room and goes on, as it would on a blocking pipe.
//!
//! `#[macro_use] extern crate nub_output;` in a crate's root replaces std's four macros in
//! all of it. Each crate that prints in a nub process needs that line.

use std::fmt::Arguments;
use std::io::{ErrorKind, IsTerminal, Result, Stderr, StderrLock, Stdout, StdoutLock, Write};
#[cfg(unix)]
use std::os::fd::AsFd as Handle;
#[cfg(windows)]
use std::os::windows::io::AsHandle as Handle;

/// A stream that waits where a write finds no room.
pub struct Waiting<S>(pub S);

pub fn stdout() -> Waiting<Stdout> {
    Waiting(std::io::stdout())
}

pub fn stderr() -> Waiting<Stderr> {
    Waiting(std::io::stderr())
}

impl Waiting<Stdout> {
    pub fn lock(&self) -> Waiting<StdoutLock<'static>> {
        Waiting(self.0.lock())
    }
}

impl Waiting<Stderr> {
    pub fn lock(&self) -> Waiting<StderrLock<'static>> {
        Waiting(self.0.lock())
    }
}

impl<S: IsTerminal> Waiting<S> {
    pub fn is_terminal(&self) -> bool {
        self.0.is_terminal()
    }
}

impl<S: Write + Handle> Waiting<S> {
    fn retry<T>(&mut self, mut attempt: impl FnMut(&mut S) -> Result<T>) -> Result<T> {
        loop {
            match attempt(&mut self.0) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => wait(&self.0),
                done => return done,
            }
        }
    }
}

impl<S: Write + Handle> Write for Waiting<S> {
    fn write(&mut self, text: &[u8]) -> Result<usize> {
        self.retry(|stream| stream.write(text))
    }

    fn flush(&mut self) -> Result<()> {
        self.retry(S::flush)
    }
}

/// Until `stream` takes more, or its reader is gone.
#[cfg(unix)]
fn wait(stream: &impl Handle) {
    use std::os::fd::AsRawFd;
    let mut ready = libc::pollfd {
        fd: stream.as_fd().as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one entry, which outlives the call, for a descriptor that `stream` keeps open.
    let found = unsafe { libc::poll(&mut ready, 1, -1) };
    // Some systems can't poll each kind of file. Asking again at once would keep a core busy.
    if found < 1 || ready.revents & libc::POLLOUT == 0 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Nothing switches a Windows handle under the process that shares it.
#[cfg(windows)]
fn wait(_: &impl Handle) {
    std::thread::sleep(std::time::Duration::from_millis(1));
}

#[doc(hidden)]
pub fn print_to(mut stream: impl Write, name: &str, text: Arguments<'_>) {
    if let Err(error) = stream.write_fmt(text) {
        panic!("failed printing to {name}: {error}");
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        $crate::print_to($crate::stdout().lock(), "stdout", format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::print!("{}\n", format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {{
        $crate::print_to($crate::stderr().lock(), "stderr", format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! eprintln {
    () => { $crate::eprint!("\n") };
    ($($arg:tt)*) => { $crate::eprint!("{}\n", format_args!($($arg)*)) };
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    #[test]
    fn writes_everything_to_a_non_blocking_stream_whose_reader_starts_late() {
        let (writer, mut reader) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        let text = "a line\n".repeat(200_000);
        let read = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mut read = String::new();
            reader.read_to_string(&mut read).unwrap();
            read
        });
        let full = (&writer).write_all(text.as_bytes()).unwrap_err();
        assert_eq!(full.kind(), ErrorKind::WouldBlock);
        let mut writer = Waiting(writer);
        writer.write_all(text.as_bytes()).unwrap();
        drop(writer);
        assert!(read.join().unwrap().ends_with(&text));
    }
}
