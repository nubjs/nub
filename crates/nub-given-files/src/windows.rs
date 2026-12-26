//! The files a program has besides its stdio, on Windows.
//!
//! Windows hands a program its three stdio files and nothing more. For the rest, such as
//! the channel of Node's `fork`, the C runtime that starts a program and the one inside it
//! have a deal: a table of the files goes into `lpReserved2` of the start, which Windows
//! passes on without reading it. [`Command`] always leaves that empty. A program behind
//! nub then has no such files, and nothing reports it.
//!
//! The table is the number of files in four bytes, a byte of flags per file, and a handle
//! per file (`src/win/process-stdio.c` in libuv).
//!
//! No dependencies: nub-alias compiles this file by its path.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString, c_void};
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// What nub was given besides its stdio.
pub struct Given {
    table: Vec<u8>,
    handles: Vec<RawHandle>,
}

// SAFETY: a handle is a number that means the same on every thread.
unsafe impl Send for Given {}

/// `None` when that was nothing, as in nearly every start.
pub fn given() -> MutexGuard<'static, Option<Given>> {
    static GIVEN: Mutex<Option<Given>> = Mutex::new(None);
    GIVEN.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn remember() {
    // SAFETY: the structure is plain data and as large as the call expects. Windows keeps
    // what it points to for as long as the process lives.
    let table = unsafe {
        let mut start: StartupInfo = std::mem::zeroed();
        GetStartupInfoW(&mut start);
        if start.table.is_null() {
            return;
        }
        std::slice::from_raw_parts(start.table, start.table_size.into())
    };
    *given() = besides_stdio(table, is_passed_on);
}

/// Takes the files 0 to 2 out: a C runtime prefers the table to the stdio of the start, and
/// that one is the caller's to choose. Takes out what nub doesn't have, too: a parent can
/// list a file without passing it on.
fn besides_stdio(table: &[u8], has: impl Fn(RawHandle) -> bool) -> Option<Given> {
    const OPEN: u8 = 1;
    const HANDLE: usize = size_of::<RawHandle>();
    let count = u32::from_ne_bytes(*table.first_chunk()?) as usize;
    // Cygwin's programs put something of their own there, which starts with a zero.
    if count == 0 || table.len() < 4 + count.checked_mul(1 + HANDLE)? {
        return None;
    }
    let mut table = table.to_vec();
    let mut handles = Vec::new();
    let (flags, files) = table[4..].split_at_mut(count);
    for (file, (flags, handle)) in flags
        .iter_mut()
        .zip(files.as_chunks_mut::<HANDLE>().0)
        .enumerate()
    {
        let number = isize::from_ne_bytes(*handle);
        if file > 2 && *flags & OPEN != 0 && has(number as RawHandle) {
            handles.push(number as RawHandle);
        } else {
            *flags = 0;
            *handle = (-1isize).to_ne_bytes();
        }
    }
    (!handles.is_empty()).then_some(Given { table, handles })
}

fn is_passed_on(handle: RawHandle) -> bool {
    let mut flags = 0;
    // SAFETY: asks about a handle, which may not be one.
    unsafe { GetHandleInformation(handle, &mut flags) != 0 && flags & INHERIT != 0 }
}

/// Start the program of `cmd` with nub's stdio and the files nub was given besides.
/// `None` when there are none, when this program can't have them, or when it doesn't
/// start: then start `cmd` itself, which also reports what is wrong.
///
/// The environment and the arguments must not come from `env_clear` or `raw_arg`, which a
/// `Command` doesn't tell.
pub fn start(cmd: &Command) -> Option<Child> {
    let given = given();
    let given = given.as_ref()?;
    let program = Path::new(cmd.get_program());
    let is =
        |part: Option<&OsStr>, name: &str| part.is_some_and(|part| part.eq_ignore_ascii_case(name));
    // `cmd` keeps nothing for the program that it starts, and needs quotes of its own.
    if !program.is_absolute() || !is(program.extension(), "exe") || is(program.file_stem(), "cmd") {
        return None;
    }
    start_with(cmd, &given.table).ok()
}

/// Close nub's own copies. For a program that takes nub's place: who has the other end of
/// a pipe learns that the program closed it once nobody else has it open.
pub fn let_go() {
    for handle in given().take().iter().flat_map(|given| &given.handles) {
        // SAFETY: nub was started with it, and forgets it here.
        unsafe { CloseHandle(*handle) };
    }
}

/// A [`std::process::Child`] that `Command` didn't start.
pub struct Child(OwnedHandle);

impl Child {
    pub fn wait(&self) -> io::Result<ExitStatus> {
        let mut code = 0;
        // SAFETY: the process is a live handle.
        let ended = unsafe {
            WaitForSingleObject(self.as_raw_handle(), u32::MAX) == 0
                && GetExitCodeProcess(self.as_raw_handle(), &mut code) != 0
        };
        if ended {
            Ok(ExitStatus::from_raw(code))
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl AsRawHandle for Child {
    fn as_raw_handle(&self) -> RawHandle {
        self.0.as_raw_handle()
    }
}

/// `Command::spawn` with inherited stdio, and `table` for the C runtime of the program.
fn start_with(cmd: &Command, table: &[u8]) -> io::Result<Child> {
    const UNICODE_ENVIRONMENT: u32 = 0x400;
    const USE_STDIO: u32 = 0x100;
    let program = wide(cmd.get_program())?;
    let mut line = command_line(cmd)?;
    let environment = environment(cmd)?;
    let dir = cmd
        .get_current_dir()
        .map(|dir| wide(dir.as_os_str()))
        .transpose()?;
    let stdio = [
        passed_on(&io::stdin())?,
        passed_on(&io::stdout())?,
        passed_on(&io::stderr())?,
    ];
    // SAFETY: every pointer is to data that outlives the call, and both structures are
    // plain data that zeros are fine for.
    unsafe {
        let mut start: StartupInfo = std::mem::zeroed();
        start.size = size_of::<StartupInfo>() as u32;
        start.stdio = [0, 1, 2].map(|file: usize| stdio[file].as_raw_handle());
        if start.stdio.iter().any(|file| !file.is_null()) {
            start.flags = USE_STDIO;
        }
        start.table = table.as_ptr();
        start.table_size = table.len() as u16;
        let mut started: ProcessInformation = std::mem::zeroed();
        if CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            UNICODE_ENVIRONMENT | console_flags(),
            environment.as_ptr().cast(),
            dir.as_ref().map_or(std::ptr::null(), |dir| dir.as_ptr()),
            &start,
            &mut started,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        drop(OwnedHandle::from_raw_handle(started.thread));
        Ok(Child(OwnedHandle::from_raw_handle(started.process)))
    }
}

/// What a start needs beside it when nub has no console, as in a window-less program or
/// under `detached` of Node's `spawn`. Windows would open a window with one for the program.
pub fn console_flags() -> u32 {
    const NO_WINDOW: u32 = 0x0800_0000;
    // SAFETY: a plain question.
    if unsafe { GetConsoleCP() } == 0 {
        NO_WINDOW
    } else {
        0
    }
}

/// A copy of nub's own file for the program. The file itself may not be one that nub's
/// programs get.
fn passed_on(file: &impl AsHandle) -> io::Result<OwnedHandle> {
    let copy = file.as_handle().try_clone_to_owned()?;
    // SAFETY: the copy is a live handle, or null where nub has no such file.
    unsafe { SetHandleInformation(copy.as_raw_handle(), INHERIT, INHERIT) };
    Ok(copy)
}

/// The arguments as [`Command`] writes them, for the program to split again.
fn command_line(cmd: &Command) -> io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let mut line = vec![QUOTE];
    line.extend(without_nul(cmd.get_program())?);
    line.push(QUOTE);
    for arg in cmd.get_args() {
        let arg = without_nul(arg)?;
        let quoted = arg.is_empty() || arg.contains(&b' '.into()) || arg.contains(&b'\t'.into());
        line.push(b' '.into());
        line.extend(quoted.then_some(QUOTE));
        let mut backslashes = 0;
        for unit in arg {
            // Before a quote a backslash is written twice, and the quote itself needs one.
            if unit == QUOTE {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = if unit == BACKSLASH {
                backslashes + 1
            } else {
                0
            };
            line.push(unit);
        }
        if quoted {
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
            line.push(QUOTE);
        }
    }
    line.push(0);
    Ok(line)
}

/// Nub's variables with the changes of `cmd`. Case doesn't tell two names apart, and a
/// changed variable keeps the spelling it had.
fn environment(cmd: &Command) -> io::Result<Vec<u16>> {
    let mut all: BTreeMap<OsString, (OsString, OsString)> = env::vars_os()
        .map(|(name, value)| (name.to_ascii_uppercase(), (name, value)))
        .collect();
    for (name, value) in cmd.get_envs() {
        let key = name.to_ascii_uppercase();
        match value {
            Some(value) => {
                let had = all.entry(key).or_insert((name.into(), OsString::new()));
                had.1 = value.into();
            }
            None => {
                all.remove(&key);
            }
        }
    }
    let mut block = Vec::new();
    for (name, value) in all.values() {
        block.extend(without_nul(name)?);
        block.push(b'='.into());
        block.extend(wide(value)?);
    }
    // Two at the end, also when there is no variable at all.
    block.extend([0, 0]);
    Ok(block)
}

fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide = without_nul(text)?;
    wide.push(0);
    Ok(wide)
}

fn without_nul(text: &OsStr) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(wide)
}

const INHERIT: u32 = 1;

/// `STARTUPINFOW`
#[repr(C)]
struct StartupInfo {
    size: u32,
    reserved_desktop_title: [*const u16; 3],
    window: [u32; 7],
    flags: u32,
    show_window: u16,
    table_size: u16,
    table: *const u8,
    stdio: [RawHandle; 3],
}

/// `PROCESS_INFORMATION`
#[repr(C)]
struct ProcessInformation {
    process: RawHandle,
    thread: RawHandle,
    ids: [u32; 2],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetStartupInfoW(start: *mut StartupInfo);
    fn GetHandleInformation(handle: RawHandle, flags: *mut u32) -> i32;
    fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    fn GetConsoleCP() -> u32;
    fn CloseHandle(handle: RawHandle) -> i32;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    fn GetExitCodeProcess(process: RawHandle, code: *mut u32) -> i32;
    fn CreateProcessW(
        program: *const u16,
        command_line: *mut u16,
        process_security: *const c_void,
        thread_security: *const c_void,
        inherit_handles: i32,
        flags: u32,
        environment: *const c_void,
        dir: *const u16,
        start: *const StartupInfo,
        started: *mut ProcessInformation,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(files: &[(u8, isize)]) -> Vec<u8> {
        let mut table = (files.len() as u32).to_ne_bytes().to_vec();
        table.extend(files.iter().map(|(flags, _)| flags));
        table.extend(files.iter().flat_map(|(_, handle)| handle.to_ne_bytes()));
        table
    }

    #[test]
    fn a_program_gets_the_files_besides_its_stdio_that_nub_has() {
        let (stdio, pipe, closed, not_passed_on) = ((0x41, 8), (0x09, 24), (0, 40), (0x01, 56));
        let has = |handle: RawHandle| handle as isize != not_passed_on.1;
        let given = table(&[stdio, stdio, stdio, pipe, closed, not_passed_on, pipe]);
        let left = besides_stdio(&given, has).unwrap();
        let none = (0, -1);
        assert_eq!(
            left.table,
            table(&[none, none, none, pipe, none, none, pipe])
        );
        assert_eq!(left.handles, [pipe.1 as RawHandle; 2]);
    }

    #[test]
    fn a_table_without_such_files_is_none() {
        let pipe = (0x09, 24);
        let too_short = table(&[pipe; 4]);
        for table in [
            &[][..],
            &[0; 3],
            &table(&[]),
            &table(&[pipe; 3]),
            &too_short[..too_short.len() - 1],
            &[0xff; 64],
        ] {
            assert!(besides_stdio(table, |_| true).is_none(), "{table:?}");
        }
    }
}
