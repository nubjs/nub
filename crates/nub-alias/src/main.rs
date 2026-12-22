//! nub-alias — the file behind `nubx` and `nubr` where a symlink cannot go.
//!
//! nub is one binary that reads its verb from argv[0] (`Argv0::detect` in
//! crates/nub-cli/src/cli.rs). The Unix release archives carry `bin/nubx` and
//! `bin/nubr` as symlinks to `bin/nub`; the Windows zips carry this stub under
//! both names instead. Invoked, it takes the verb from its own file stem, finds
//! the `nub` binary beside itself, and runs it with the verb in `__NUB_ARGV0` —
//! the channel the npm launcher already uses, which nub reads once and erases so
//! no grandchild inherits it. Arguments, stdio and the exit status pass straight
//! through.
//!
//! On Unix the stub execs nub in place with argv[0] set to the verb, so it also
//! serves as a local check of the dispatch without a Windows machine.

use std::env;
use std::ffi::OsString;
#[cfg(windows)]
use std::ffi::c_void;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const NUB_EXE: &str = if cfg!(windows) { "nub.exe" } else { "nub" };

fn main() -> ExitCode {
    let me = match env::current_exe() {
        Ok(p) => p,
        Err(e) => return fatal(format!("could not locate this executable: {e}")),
    };
    let verb = me
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nub: PathBuf = me.with_file_name(NUB_EXE);
    if !nub.is_file() {
        return fatal(format!(
            "{verb}: the nub binary is not beside this alias at {}; reinstall nub",
            nub.display()
        ));
    }
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    run(&nub, &verb, &args)
}

#[cfg(unix)]
fn run(nub: &PathBuf, verb: &str, args: &[OsString]) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let err = Command::new(nub).arg0(verb).args(args).exec();
    fatal(format!("{verb}: failed to exec {}: {err}", nub.display()))
}

#[cfg(windows)]
fn run(nub: &PathBuf, verb: &str, args: &[OsString]) -> ExitCode {
    // Ctrl+C reaches every process on the console. nub waits for its own child to
    // handle it and exits with that status; the stub only has to stay alive long
    // enough to report the status, so it swallows the event itself. A handler
    // ROUTINE, not the null handler: `SetConsoleCtrlHandler(NULL, TRUE)` sets an
    // ignore-Ctrl+C attribute that child processes inherit, which would take the
    // signal away from nub.exe.
    // SAFETY: registering a plain function pointer; no memory is shared with it.
    unsafe {
        SetConsoleCtrlHandler(Some(swallow_ctrl_event), 1);
    }
    let status = Command::new(nub)
        .args(args)
        .env("__NUB_ARGV0", verb)
        .spawn()
        .and_then(|mut child| {
            end_with_this_process(&child);
            child.wait()
        });
    match status {
        Ok(status) => match status.code() {
            Some(code) => std::process::exit(code),
            None => ExitCode::FAILURE,
        },
        Err(e) => fatal(format!("{verb}: failed to run {}: {e}", nub.display())),
    }
}

/// Consume Ctrl+C (0) and Ctrl+Break (1) so the stub outlives nub's handling of
/// them. On close, logoff and shutdown Windows ends this process once the handler
/// returns, and ending it ends nub ([`end_with_this_process`]), so hold on for the
/// few seconds the system allows.
#[cfg(windows)]
unsafe extern "system" fn swallow_ctrl_event(ctrl_type: u32) -> i32 {
    if ctrl_type > 1 {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
    1
}

/// End `child` when this process dies, `TerminateProcess` included, by putting it
/// in a job whose only handle closes with us. nub does the same for what it
/// starts (crates/nub-core/src/node/windows_child.rs), so killing `nubx` takes
/// the whole chain down. Only `child` joins the job (`SILENT_BREAKAWAY_OK`), and
/// it has always exited by the time the stub does. Best effort: a refusal leaves
/// the child unguarded.
#[cfg(windows)]
fn end_with_this_process(child: &std::process::Child) {
    use std::os::windows::io::AsRawHandle;
    const EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const BREAKAWAY_OK: u32 = 0x800;
    const SILENT_BREAKAWAY_OK: u32 = 0x1000;
    const KILL_ON_JOB_CLOSE: u32 = 0x2000;
    let limits = ExtendedLimits {
        limit_flags: KILL_ON_JOB_CLOSE | BREAKAWAY_OK | SILENT_BREAKAWAY_OK,
        ..Default::default()
    };
    // SAFETY: `limits` is live and passed with its exact size, and both handles
    // are live. The job handle is left open on purpose: its closing is the signal.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if !job.is_null()
            && SetInformationJobObject(
                job,
                EXTENDED_LIMIT_INFORMATION,
                std::ptr::from_ref(&limits).cast(),
                size_of::<ExtendedLimits>() as u32,
            ) != 0
        {
            AssignProcessToJobObject(job, child.as_raw_handle());
        }
    }
}

/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`, flattened. Only the flags are set.
#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    time_limits: [i64; 2],
    limit_flags: u32,
    working_set: [usize; 2],
    active_process_limit: u32,
    affinity: usize,
    priority_and_scheduling_class: [u32; 2],
    io_counters: [u64; 6],
    memory: [usize; 4],
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, size: u32)
    -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(ctrl_type: u32) -> i32>,
        add: i32,
    ) -> i32;
}

fn fatal(msg: String) -> ExitCode {
    eprintln!("nub-alias: {msg}");
    ExitCode::FAILURE
}
