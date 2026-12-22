//! Nub and the programs it runs, as one job of the user's terminal.
//!
//! Each program gets a process group of its own (`group_on_spawn`), so a signal
//! sent to nub can be passed to everything that program started, once, without
//! touching what else shares nub's group: the rest of a pipeline, a parallel
//! `make`. The price is that the shell and the kernel only know nub's group. This
//! module pays it, from one thread that hears every signal nub gets:
//!
//! - **Signals** are relayed to each child's group.
//! - **The terminal** goes to a child as it starts if nub is the whole job, and
//!   otherwise when the child reaches for it. It comes back when that child exits
//!   or stops.
//! - **A stop** (Ctrl+Z, or reading the terminal from the background) stops nub
//!   too, or the shell would wait forever for a job that no longer runs. `fg` and
//!   `bg` then resume nub, which resumes its children.
//!
//! sudo does the last two the same way (its `src/suspend_parent.c`).
//!
//! SIGKILL is the one signal nothing can relay. A [`Watcher`] ends the children then.

use std::fs::File;
use std::io::{PipeWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::{Mutex, MutexGuard, Once};

use libc::{
    SIGCHLD, SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SIGUSR1,
    SIGUSR2, SIGWINCH, c_int, pid_t,
};

use super::spawn::Reach;

/// What nub does not act on itself while a program runs.
const HEARD: [c_int; 10] = [
    SIGINT, SIGTERM, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2, SIGTSTP, SIGCONT, SIGCHLD, SIGWINCH,
];

static JOB: Mutex<Job> = Mutex::new(Job {
    children: Vec::new(),
    holder: None,
    stopping: false,
    ending: None,
    interrupted: false,
});

struct Job {
    /// Several at once under `-r`. With a single slot, one Ctrl+C reached whichever
    /// child was tracked last and nub hung waiting for the rest (#685).
    children: Vec<Child>,
    /// The child that has the terminal, or gets it back once nub is the foreground
    /// job again.
    holder: Option<pid_t>,
    /// Nub got Ctrl+Z itself and stops once its children have.
    stopping: bool,
    /// Nub was told to end, by this signal.
    ending: Option<c_int>,
    /// The last child to end died of SIGINT.
    interrupted: bool,
}

struct Child {
    /// The child's process group, which is also its pid.
    group: pid_t,
    /// The signal it is stopped by.
    stopped: Option<c_int>,
}

/// A panic elsewhere cannot leave this state broken, and giving up on it would leave
/// a live child unsignalled.
fn job() -> MutexGuard<'static, Job> {
    JOB.lock().unwrap_or_else(|e| e.into_inner())
}

/// Relay signals to `pid`'s process group until [`untrack`].
pub(super) fn track(pid: u32) {
    let mut job = job();
    job.children.push(Child {
        group: pid as pid_t,
        stopped: None,
    });
    // One of several cannot keep the terminal: Ctrl+C would reach it alone.
    if job.children.len() > 1 {
        job.take_terminal_back();
        job.holder = None;
    }
    listen();
}

/// Call once the child has been reaped. A later signal must not reach whatever
/// group reuses the pid.
pub(super) fn untrack(pid: u32, status: Option<&ExitStatus>) {
    let mut job = job();
    job.interrupted = status.and_then(ExitStatusExt::signal) == Some(SIGINT);
    let group = pid as pid_t;
    if let Some(at) = job.children.iter().rposition(|c| c.group == group) {
        job.children.remove(at);
    }
    if job.holder == Some(group) {
        job.take_terminal_back();
        job.holder = None;
    }
    // A child that ignored Ctrl+Z and ran on must not stop nub by finishing.
    job.stopping = false;
    job.settle();
}

/// Give a child that has nub's own stdio the terminal as it starts, when nothing else
/// is in nub's process group. Waiting until it reads would work too
/// ([`Job::settle`]), but some programs ask first: git, rsync and wget hide their
/// progress when they are not in the foreground.
///
/// Anything else in the group needs the terminal to stay: `less` in `nub x | less`
/// reads its keys from it, and Ctrl+C has to reach the shell script or `make` that
/// started nub, or that would carry on with its next command.
pub(super) fn offer_terminal(pid: u32) {
    // A job's leader that writes to the terminal is the whole job.
    // SAFETY: plain calls on fds that are always valid to ask about.
    let alone =
        unsafe { libc::getpid() == own_group() && libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    if !alone {
        return;
    }
    let mut job = job();
    if job.children.len() == 1
        && let Some(tty) = Tty::open()
        && tty.foreground() == own_group()
    {
        job.give(&tty, pid as pid_t);
    }
}

/// Start nothing new once nub has been told to end. A child that shuts down cleanly
/// on SIGTERM looks like a success, and a recursive run would go on to the next
/// package.
pub(super) fn exit_if_ending() {
    let Some(signal) = job().ending else { return };
    while !job().children.is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    super::spawn::cleanup_shim();
    job().interrupted = signal == SIGINT;
    exit(128 + signal);
}

/// Exit with `code`, or die of SIGINT if the program did. A shell ends its loop or its
/// script on Ctrl+C only when the command died of it, and takes an exit code of 130
/// for the command's own choice.
pub(super) fn exit(code: i32) -> ! {
    if job().interrupted {
        let _ = std::io::stdout().flush();
        // SAFETY: plain signal calls on nub itself.
        unsafe {
            libc::signal(SIGINT, libc::SIG_DFL);
            libc::raise(SIGINT);
        }
        // Still here as a container's first process, which this cannot kill.
    }
    std::process::exit(code)
}

fn listen() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Listing a signal is also what keeps it from acting on nub itself: SIGUSR1,
        // SIGUSR2 and SIGQUIT mean something to Node and would end nub.
        // On failure nothing is relayed, which beats failing the run.
        let Ok(mut signals) = signal_hook::iterator::Signals::new(HEARD) else {
            return;
        };
        // `Builder::spawn` reports a thread that cannot start. `thread::spawn` panics.
        let _ = std::thread::Builder::new()
            .name("nub-signals".into())
            .spawn(move || {
                for signal in signals.forever() {
                    job().on_signal(signal);
                }
            });
    });
}

impl Job {
    fn on_signal(&mut self, signal: c_int) {
        match signal {
            SIGCHLD => {
                for child in &mut self.children {
                    if let Some(stopped) = stop_or_continue(child.group) {
                        child.stopped = stopped;
                    }
                }
                self.settle();
            }
            SIGCONT => self.resume(),
            // Every other signal reaches nub alone: from the terminal while nub's
            // group is in the foreground, or from whoever sent it.
            _ => {
                for child in &self.children {
                    send(child.group, signal);
                }
                match signal {
                    SIGTSTP => {
                        self.stopping = true;
                        self.settle();
                    }
                    SIGINT | SIGTERM => self.ending = Some(signal),
                    _ => {}
                }
            }
        }
    }

    /// Act on what is stopped: give a child the terminal it reached for, or stop
    /// with the children.
    fn settle(&mut self) {
        if !self.stopping && self.children.iter().all(|c| c.stopped.is_none()) {
            return;
        }
        let tty = Tty::open();
        let foreground = tty.as_ref().map(Tty::foreground);
        // Nub's job has the terminal, through its own group or a child's.
        let ours = foreground == Some(own_group())
            || self.children.iter().any(|c| Some(c.group) == foreground);

        let reaching = |c: &&Child| matches!(c.stopped, Some(SIGTTIN | SIGTTOU));
        if let Some(child) = self.children.iter().find(reaching) {
            let (group, signal) = (child.group, child.stopped.unwrap_or(SIGTTIN));
            if foreground == Some(own_group()) || foreground == Some(group) {
                if let Some(tty) = &tty {
                    self.give(tty, group);
                }
                send(group, SIGCONT);
                return;
            }
            if !ours {
                // A background job, so nub asks the shell for the terminal by
                // stopping as the child did.
                self.holder = Some(group);
                return self.stop_with_children(signal);
            }
            // A sibling has it, and passes it on by exiting or stopping.
        }

        // Without a terminal, a child someone stopped by its pid is theirs to resume.
        if self.children.iter().all(|c| c.stopped.is_some()) && (ours || self.stopping) {
            self.stop_with_children(SIGTSTP);
        }
    }

    /// Stop nub, and return once something resumes it.
    fn stop_with_children(&mut self, signal: c_int) {
        let had_terminal = self.take_terminal_back();
        // The kernel sent this to the child's group and would have sent it to nub's
        // had they been one, so the rest of a pipeline has to hear it from nub.
        stop_self(signal, had_terminal || signal != SIGTSTP);
        self.stopping = false;
        if signal == SIGTSTP {
            // The kernel drops a stop no shell could undo (nub as a container's or a
            // terminal's first process), and then nobody else resumes the child.
            // SAFETY: nub has a handler for it.
            unsafe { libc::raise(SIGCONT) };
        }
    }

    fn resume(&mut self) {
        if let Some(group) = self.holder
            && let Some(tty) = Tty::open()
            && tty.foreground() == own_group()
        {
            tty.set_foreground(group);
        }
        for child in &mut self.children {
            child.stopped = None;
            send(child.group, SIGCONT);
        }
    }

    fn give(&mut self, tty: &Tty, group: pid_t) {
        self.holder = Some(group);
        tty.set_foreground(group);
    }

    /// Whether the terminal was a child's, and now is nub's. After `bg` it is the
    /// shell's and stays there.
    fn take_terminal_back(&self) -> bool {
        let (Some(group), Some(tty)) = (self.holder, Tty::open()) else {
            return false;
        };
        let foreground = tty.foreground();
        let held = foreground != own_group() && (foreground == group || is_gone(foreground));
        if held {
            tty.set_foreground(own_group());
        }
        held
    }
}

/// `Some(None)` for a child that continued, `None` for no news. An exit is left for
/// the thread waiting on the child.
fn stop_or_continue(pid: pid_t) -> Option<Option<c_int>> {
    // SAFETY: a zeroed siginfo_t is valid, and stays zeroed when there is no news.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let options = libc::WSTOPPED | libc::WCONTINUED | libc::WNOHANG;
        if libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) != 0
            || info.si_pid() != pid
        {
            return None;
        }
        Some((info.si_code == libc::CLD_STOPPED).then(|| info.si_status()))
    }
}

/// Stop this process the way `signal` stops one with no handler, first sending it to
/// the rest of nub's process group if `group`.
fn stop_self(signal: c_int, group: bool) {
    // SAFETY: plain signal calls. The disposition nub had is put back.
    unsafe {
        let mut before: libc::sigaction = std::mem::zeroed();
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_IGN;
        libc::sigaction(signal, &action, &mut before);
        if group {
            libc::kill(0, signal);
        }
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(signal, &action, std::ptr::null_mut());
        // Sent to this thread, so it cannot run on before the stop lands.
        libc::raise(signal);
        libc::sigaction(signal, &before, std::ptr::null_mut());
    }
}

fn send(group: pid_t, signal: c_int) {
    // SAFETY: a tracked child's group, or ESRCH if it is already gone.
    unsafe { libc::kill(-group, signal) };
}

/// Whether a foreground group has no process left, which some kernels report as 0.
fn is_gone(group: pid_t) -> bool {
    // SAFETY: signal 0 only asks whether the group exists.
    group == 0
        || group > 0
            && unsafe { libc::kill(-group, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn own_group() -> pid_t {
    // SAFETY: cannot fail.
    unsafe { libc::getpgrp() }
}

/// The controlling terminal, which a child can reach whatever nub's stdio is.
struct Tty(File);

impl Tty {
    fn open() -> Option<Self> {
        File::open("/dev/tty").ok().map(Self)
    }

    fn foreground(&self) -> pid_t {
        // SAFETY: the fd is open.
        unsafe { libc::tcgetpgrp(self.0.as_raw_fd()) }
    }

    fn set_foreground(&self, group: pid_t) {
        // From the background this raises SIGTTOU, which would stop nub. The kernel
        // allows the call when the calling thread blocks the signal.
        // SAFETY: the fd is open and this thread's mask is put back.
        unsafe {
            let mut block: libc::sigset_t = std::mem::zeroed();
            let mut before: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut before);
            libc::tcsetpgrp(self.0.as_raw_fd(), group);
            libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        }
    }
}

/// Ends a child's process group when nub dies without a chance to (SIGKILL). Dropped
/// once the child is done, it leaves alone what the program meant to keep running.
///
/// It is a process inside the child's group, waiting on a pipe that only nub can write
/// to and that closes however nub dies (#480). In there a SIGKILL for nub's own group
/// misses it, and the group's id cannot be reused while it lives.
///
/// It is a bare fork, because running nub again for this cost 3 ms, half of a short
/// `nub run`.
pub struct Watcher {
    pipe: PipeWriter,
    pid: pid_t,
}

/// `None` where a pdeathsig covers the child already, and when the watcher cannot
/// start: a run without it beats no run.
pub(super) fn guard(child: &std::process::Child, reach: Reach) -> Option<Watcher> {
    if cfg!(target_os = "linux") && reach == Reach::Child {
        return None;
    }
    let (theirs, ours) = std::io::pipe().ok()?;
    // SAFETY: `watch` is all that runs in the new process.
    match unsafe { libc::fork() } {
        -1 => None,
        0 => unsafe { watch(child.id() as pid_t, theirs.as_raw_fd()) },
        pid => Some(Watcher { pipe: ours, pid }),
    }
}

/// # Safety
///
/// For a process just forked from one with other threads, any of which may have held
/// the allocator's lock or another: system calls only.
unsafe fn watch(group: pid_t, pipe: c_int) -> ! {
    // SAFETY: async-signal-safe calls on values this process owns.
    unsafe {
        // Fails when the group is gone already, with nothing left to guard.
        if libc::setpgid(0, group) != 0 {
            libc::_exit(0);
        }
        // Signals to the group are the program's. One that stopped this process would
        // also leave nub waiting for it for good.
        for signal in HEARD.into_iter().chain([SIGTTIN, SIGTTOU]) {
            libc::signal(signal, libc::SIG_IGN);
        }
        // A copy of the pipe another child writes its output to would keep nub reading
        // from it after that child is done.
        libc::dup2(pipe, 0);
        close_all_but_stdin();

        let mut byte = 0u8;
        let told = loop {
            let read = libc::read(0, (&raw mut byte).cast(), 1);
            if read >= 0 || !interrupted() {
                break read == 1;
            }
        };
        if !told {
            libc::kill(-group, SIGTERM);
        }
        libc::_exit(0)
    }
}

/// # Safety
///
/// Closes files the rest of the process may use, so only [`watch`] can call it.
#[cfg(target_os = "macos")]
unsafe fn close_all_but_stdin() {
    // SAFETY: the buffer is plain data, and as large as the call is told.
    unsafe {
        let mut files: [libc::proc_fdinfo; 512] = std::mem::zeroed();
        let mut full = true;
        while full {
            let size = std::mem::size_of_val(&files) as c_int;
            let into = files.as_mut_ptr().cast();
            let filled = libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, into, size);
            let count = filled.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>();
            for file in files.iter().take(count).filter(|file| file.proc_fd > 0) {
                libc::close(file.proc_fd);
            }
            full = count == files.len();
        }
    }
}

/// # Safety
///
/// Closes files the rest of the process may use, so only [`watch`] can call it.
#[cfg(not(target_os = "macos"))]
unsafe fn close_all_but_stdin() {
    // SAFETY: closing a number that is not open does nothing.
    unsafe {
        #[cfg(target_os = "linux")]
        if libc::syscall(libc::SYS_close_range, 1, libc::c_uint::MAX, 0) == 0 {
            return;
        }
        // Linux before 5.9. The cap is for a limit of a billion, which some
        // containers have.
        let limit = libc::sysconf(libc::_SC_OPEN_MAX).clamp(0, 65_536) as c_int;
        for file in 1..limit {
            libc::close(file);
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.pipe.write_all(&[1]);
        // SAFETY: a child of nub's that nothing else waits for, so it cannot linger as a
        // zombie under a run with many packages.
        unsafe { while libc::waitpid(self.pid, std::ptr::null_mut(), 0) < 0 && interrupted() {} }
    }
}

fn interrupted() -> bool {
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
}

/// Tests drive the process-wide job, so each starts from an empty one.
#[cfg(test)]
pub(super) fn reset() {
    let mut job = job();
    job.children.clear();
    job.holder = None;
    job.stopping = false;
    job.ending = None;
    job.interrupted = false;
}

#[cfg(test)]
pub(super) fn tracked() -> Vec<pid_t> {
    job().children.iter().map(|c| c.group).collect()
}
