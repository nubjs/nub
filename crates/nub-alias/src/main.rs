//! nub-alias — the file behind `nubx` and `nubr` where a symlink cannot go.
//!
//! nub is one binary that reads its verb from argv[0] (`Argv0::detect` in
//! crates/nub-cli/src/cli.rs). The Unix release archives carry `bin/nubx` and
//! `bin/nubr` as symlinks to `bin/nub`; the Windows zips carry this stub under
//! both names instead. In npm's folder on Windows, the npm launcher puts it
//! beside `nub.cmd`, `nubx.cmd` and `nubr.cmd` as an `.exe`, which cmd prefers.
//!
//! Invoked, it takes the verb from its own file stem, finds the `nub` binary
//! ([`nub_candidates`]), and runs it with the verb in `__NUB_ARGV0` — the channel
//! the npm launcher already uses, which nub reads once and erases so no
//! grandchild inherits it. Arguments, stdio, other files the stub was given and the
//! exit status pass straight through.
//!
//! On Unix the stub execs nub in place with argv[0] set to the verb, so it also
//! serves as a local check of the dispatch without a Windows machine.

use std::env;
use std::ffi::OsString;
#[cfg(windows)]
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Files that Windows and `Command` don't pass on, such as the channel of Node's `fork`.
#[cfg(windows)]
#[path = "../../nub-given-files/src/windows.rs"]
mod given_files;

const NUB_EXE: &str = if cfg!(windows) { "nub.exe" } else { "nub" };

/// The npm package that carries the binary, and this stub with it.
const PACKAGE: &str = if cfg!(target_arch = "aarch64") {
    "@nubjs/nub-win32-arm64"
} else {
    "@nubjs/nub-win32-x64"
};

fn main() -> ExitCode {
    #[cfg(windows)]
    given_files::remember();
    let me = match env::current_exe() {
        Ok(p) => p,
        Err(e) => return fatal(format!("could not locate this executable: {e}")),
    };
    let verb = me
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(nub) = nub_candidates(&me).into_iter().find(|nub| nub.is_file()) else {
        return fatal(format!(
            "{verb}: nub isn't installed here any more; install it again, or delete {}",
            me.display()
        ));
    };
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    run(&nub, &verb, &args)
}

/// Where the binary of the alias `me` can be, the first one there wins: in the npm
/// package, for an alias in npm's global folder or in a project's
/// `node_modules/.bin`, or beside the alias, as the release zip has it. The
/// package goes first, since npm's folder has an alias under the name `nub.exe`
/// too. `aliasFinds` in npm/nub/bin/launch.js must agree about the package.
fn nub_candidates(me: &Path) -> Vec<PathBuf> {
    let Some(dir) = me.parent() else {
        return Vec::new();
    };
    let modules = match dir.parent() {
        Some(modules) if dir.ends_with(".bin") => modules.to_path_buf(),
        _ => dir.join("node_modules"),
    };
    let mut candidates: Vec<PathBuf> = ["@nubjs/nub/node_modules", ""]
        .iter()
        .map(|at| modules.join(at).join(PACKAGE).join("bin").join(NUB_EXE))
        .collect();
    // By name and in any case: cmd starts `nub.EXE`, which must not start itself.
    let is_nub = me
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("nub"));
    if !is_nub {
        candidates.push(dir.join(NUB_EXE));
    }
    candidates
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
    let mut cmd = Command::new(nub);
    cmd.args(args).env("__NUB_ARGV0", verb);
    let status = if let Some(child) = given_files::start(&cmd) {
        end_with_this_process(&child);
        given_files::let_go();
        child.wait()
    } else {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(given_files::console_flags());
        cmd.spawn().and_then(|mut child| {
            end_with_this_process(&child);
            child.wait()
        })
    };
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
fn end_with_this_process(child: &impl std::os::windows::io::AsRawHandle) {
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
