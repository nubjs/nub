//! Windows' stand-in for the process groups, signal relay and parent-death
//! backstop `spawn.rs` builds on Unix: nub cannot `exec` Node there, so two
//! processes have to behave as one.
//!
//! Two halves, and neither is safe without the other:
//!
//! - **The job** ([`guard`]). A job object whose only handle nub holds, set to
//!   end its processes when that handle closes. The kernel closes it however nub
//!   dies, `TerminateProcess` included. libuv does the same for every child Node
//!   starts, so ending Node ends what Node started in turn.
//! - **The console handler** ([`track`]). Every process on a console receives
//!   Ctrl+C, and nub's default was to die on it at once. Under the job that would
//!   kill the child halfway through its own cleanup, so while a child runs nub
//!   leaves the event to it and waits.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command, ExitStatus};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{HANDLE, STATUS_CONTROL_C_EXIT, WAIT_TIMEOUT};
use windows_sys::Win32::System::Console::{GetConsoleProcessList, SetConsoleCtrlHandler};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, TerminateProcess, WaitForSingleObject,
};

use super::spawn::Reach;

/// Children nub is waiting on. Zero restores the default console handling.
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// A console event arrived while a child was running.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub(super) fn track() {
    static INSTALL: Once = Once::new();
    LIVE.fetch_add(1, Ordering::SeqCst);
    // A handler ROUTINE, not `SetConsoleCtrlHandler(NULL, TRUE)`: that sets an
    // ignore-Ctrl+C attribute children inherit, which would take the event away
    // from the child too.
    INSTALL.call_once(|| {
        // SAFETY: registers a plain function pointer that lives forever.
        unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };
    });
}

pub(super) fn untrack() {
    LIVE.fetch_sub(1, Ordering::SeqCst);
}

/// Runs on a thread the system creates for each event.
unsafe extern "system" fn on_console_event(event: u32) -> i32 {
    const CTRL_BREAK_EVENT: u32 = 1;
    if LIVE.load(Ordering::SeqCst) == 0 {
        return 0;
    }
    INTERRUPTED.store(true, Ordering::SeqCst);
    if event > CTRL_BREAK_EVENT {
        // Close, logoff, shutdown: Windows ends this process as soon as the
        // handler returns, and allows a few seconds if it does not. Those seconds
        // are the child's, and nub exits on its own once the child has.
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    1
}

/// Start nothing new once Ctrl+C has reached a running child. Surviving the event
/// must not turn it into "skip to the next package" for `nub -r run`: wait for
/// the children still shutting down, then exit as interrupted.
pub(super) fn stop_if_interrupted() {
    if !INTERRUPTED.load(Ordering::SeqCst) {
        return;
    }
    while LIVE.load(Ordering::SeqCst) > 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
    super::spawn::cleanup_shim();
    std::process::exit(STATUS_CONTROL_C_EXIT);
}

/// Run a program with the files nub was given besides its stdio, as it has them on Unix.
/// `None` when it isn't started that way ([`nub_given_files::start_with_given`]).
pub(super) fn run_with_given_files(
    cmd: &Command,
    reach: Reach,
    in_place: bool,
) -> Option<std::io::Result<ExitStatus>> {
    stop_if_interrupted();
    let child = nub_given_files::start_with_given(cmd)?;
    track();
    let _job = guard(&child, reach);
    if in_place {
        nub_given_files::let_go();
    }
    let status = child.wait();
    untrack();
    Some(status)
}

/// Ends the guarded processes if nub dies first. Hold it across the wait.
pub struct JobGuard {
    job: OwnedHandle,
    reach: Reach,
}

/// `None` when Windows refuses, which leaves the child unguarded rather than
/// failing the run. A process the child starts before the assignment lands is
/// likewise outside the job.
pub(super) fn guard(child: &impl AsRawHandle, reach: Reach) -> Option<JobGuard> {
    // SAFETY: null arguments ask for a private, unnamed, non-inheritable job.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: a fresh handle nothing else owns.
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut limits = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    if reach == Reach::Child {
        limits |= JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
    }
    if !set_limits(&job, limits) {
        return None;
    }
    // SAFETY: both handles are live for the call.
    let assigned = unsafe {
        AssignProcessToJobObject(
            job.as_raw_handle() as HANDLE,
            child.as_raw_handle() as HANDLE,
        )
    };
    (assigned != 0).then_some(JobGuard { job, reach })
}

/// `BREAKAWAY_OK` belongs in every value passed here: without it, a program in
/// the job that asks for `CREATE_BREAKAWAY_FROM_JOB` cannot start its child at all.
fn set_limits(job: &OwnedHandle, limits: JOB_OBJECT_LIMIT) -> bool {
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = limits;
    // SAFETY: `info` is live and its exact size is passed with it.
    unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        ) != 0
    }
}

impl JobGuard {
    /// Return once `child` has exited. A batch file is ended early when Ctrl+C has
    /// arrived and the program it ran is gone: `cmd` then only waits for an answer
    /// to its own prompt.
    pub(super) fn end_interrupted_batch(&self, child: &Child) {
        if self.reach != Reach::Batch {
            return;
        }
        let cmd = child.as_raw_handle() as HANDLE;
        // The timeout only paces the check. An exit returns at once.
        // SAFETY: the handle is live.
        while unsafe { WaitForSingleObject(cmd, 200) } == WAIT_TIMEOUT {
            if INTERRUPTED.load(Ordering::SeqCst) && self.only_cmd_on_console() {
                // Not the job: a helper the program detached is meant to stay.
                // SAFETY: the handle is live.
                unsafe { TerminateProcess(cmd, STATUS_CONTROL_C_EXIT as u32) };
            }
        }
    }

    /// Whether `cmd` is the job's last process on nub's console. A detached helper
    /// is still in the job but has left the console, so it does not hold up `cmd`.
    fn only_cmd_on_console(&self) -> bool {
        let mut pids = [0u32; 256];
        // SAFETY: the buffer is live and its exact length is passed with it.
        let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) } as usize;
        // A longer list than the buffer is reported by length alone.
        pids.get(..count)
            .is_some_and(|pids| pids.iter().filter(|&&pid| self.contains(pid)).count() == 1)
    }

    fn contains(&self, pid: u32) -> bool {
        // SAFETY: plain call; the handle is checked before it is owned.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: a fresh handle nothing else owns.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut inside = 0;
        // SAFETY: both handles and the out-pointer are live.
        let ok = unsafe {
            IsProcessInJob(
                process.as_raw_handle() as HANDLE,
                self.job.as_raw_handle() as HANDLE,
                &mut inside,
            )
        };
        ok != 0 && inside != 0
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        // The child has exited and nub is still here, so anything left in the job
        // was put in the background on purpose. Release it, as plain node and sh
        // would; only nub's death ends it.
        if self.reach != Reach::Child {
            set_limits(&self.job, JOB_OBJECT_LIMIT_BREAKAWAY_OK);
        }
    }
}
