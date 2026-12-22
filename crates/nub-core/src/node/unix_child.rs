//! Nub and the programs it runs, as one job of the user's terminal.
//!
//! Each program gets a process group of its own ([`prepare`]), so a signal
//! sent to nub can be passed to everything that program started, once, without
//! touching what else shares nub's group: the rest of a pipeline, a parallel
//! `make`. The price is that the shell and the kernel only know nub's group. This
//! module pays it, from one thread that hears every signal nub gets:
//!
//! - **Signals** are relayed to each child's group.
//! - **The terminal** goes to a child as it starts if nub is the whole job, and
//!   otherwise when the child reaches for it. It comes back when that child exits
//!   or stops.
//! - **Keys** (Ctrl+C, Ctrl+\, Ctrl+Z) reach only the group that has the terminal.
//!   When that is a child's, nub passes them to its other children and to its own
//!   group. Ctrl+Z shows as that child stopping, and its [`Watcher`] reports the rest.
//! - **A stop** (Ctrl+Z, or reading the terminal from the background) stops nub
//!   too, or the shell would wait forever for a job that no longer runs. `fg` and
//!   `bg` then resume nub, which resumes its children.
//!
//! sudo handles the terminal and stops the same way (its `src/suspend_parent.c`).
//!
//! SIGKILL is the one signal nothing can relay. The watcher ends the children then.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, Once};

use libc::{
    SIGCHLD, SIGCONT, SIGHUP, SIGINT, SIGPIPE, SIGQUIT, SIGSTOP, SIGTERM, SIGTSTP, SIGTTIN,
    SIGTTOU, SIGUSR1, SIGUSR2, SIGWINCH, c_int, pid_t,
};

/// What nub does not act on itself while a program runs.
const HEARD: [c_int; 10] = [
    SIGINT, SIGTERM, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2, SIGTSTP, SIGCONT, SIGCHLD, SIGWINCH,
];

static JOB: Mutex<Job> = Mutex::new(Job {
    children: Vec::new(),
    holder: None,
    stopping: false,
    interrupted: false,
});

/// A SIGCONT has arrived since nub last stopped.
static CONTINUED: AtomicBool = AtomicBool::new(false);

struct Job {
    /// Several at once under `-r`. With a single slot, one Ctrl+C reached whichever
    /// child was tracked last and nub hung waiting for the rest (#685).
    children: Vec<Child>,
    /// The child that has the terminal, or gets it back once nub is the foreground
    /// job again.
    holder: Option<pid_t>,
    /// The job got Ctrl+Z, and nub stops once its children have.
    stopping: bool,
    /// The last child to end died of SIGINT.
    interrupted: bool,
}

struct Child {
    /// The child's process group, which is also its pid.
    group: pid_t,
    /// The signal it is stopped by.
    stopped: Option<c_int>,
    /// `None` if it could not start: a run without it beats no run.
    watcher: Option<Watcher>,
}

/// A panic elsewhere cannot leave this state broken, and giving up on it would leave
/// a live child unsignalled.
fn job() -> MutexGuard<'static, Job> {
    JOB.lock().unwrap_or_else(|e| e.into_inner())
}

/// Give the program `cmd` starts a process group of its own, and a watcher. The watcher
/// comes first and hears from the program itself, so nub can be killed at any moment.
pub(super) fn prepare(cmd: &mut Command) -> Option<Watcher> {
    let watcher = Watcher::start();
    let channel = watcher.as_ref().map(|w| w.channel.as_raw_fd());
    // SAFETY: async-signal-safe calls. The channel is open until `cmd` has started, and
    // the program does not inherit it.
    unsafe {
        cmd.pre_exec(move || {
            libc::setpgid(0, 0);
            if let Some(channel) = channel {
                let group = libc::getpid();
                libc::write(channel, (&raw const group).cast(), size_of::<pid_t>());
            }
            Ok(())
        });
    }
    watcher
}

/// Make `pid`'s process group part of the job until [`untrack`].
pub(super) fn track(pid: u32, watcher: Option<Watcher>) {
    listen();
    let group = pid as pid_t;
    if let Some(watcher) = &watcher {
        // It does this too. Here it is certain to be done before the group can get the
        // terminal.
        // SAFETY: a plain call on a child nub has not reaped.
        unsafe { libc::setpgid(watcher.pid, group) };
    }
    let mut job = job();
    job.children.push(Child {
        group,
        stopped: None,
        watcher,
    });
    // It may have stopped to read the terminal before nub was listening.
    job.look();
}

/// Call once the child has been reaped. A later signal must not reach whatever
/// group reuses the pid.
pub(super) fn untrack(pid: u32, status: Option<&ExitStatus>) {
    let mut job = job();
    job.interrupted = status.and_then(ExitStatusExt::signal) == Some(SIGINT);
    let group = pid as pid_t;
    if let Some(at) = job.children.iter().rposition(|c| c.group == group) {
        // Before the terminal comes back, because on macOS the watcher has to see its
        // group in front to report the Ctrl+C that ended the child.
        let watcher = job.children.remove(at).watcher;
        for signal in watcher.map(Watcher::dismiss).unwrap_or_default() {
            job.pass_on(signal, group);
        }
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
        let continued = || CONTINUED.store(true, Ordering::SeqCst);
        // SAFETY: an atomic store is async-signal-safe.
        let _ = unsafe { signal_hook::low_level::register(SIGCONT, continued) };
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
            SIGCHLD => self.look(),
            SIGCONT => self.resume(),
            // Every other signal reaches nub alone: from the terminal while nub's
            // group is in the foreground, or from whoever sent it.
            _ => {
                for child in &self.children {
                    send(child.group, signal);
                }
                if signal == SIGTSTP {
                    self.stopping = true;
                    self.settle();
                }
            }
        }
    }

    /// Find out what happened to the children since the last look, and act on it.
    fn look(&mut self) {
        let mut keys = Vec::new();
        for child in &mut self.children {
            if let Some(stopped) = stop_or_continue(child.group) {
                child.stopped = stopped;
                // Some full-screen programs answer Ctrl+Z with a SIGSTOP.
                if matches!(stopped, Some(SIGTSTP | SIGSTOP))
                    && !self.stopping
                    && Tty::open().is_some_and(|tty| tty.foreground() == child.group)
                {
                    keys.push((SIGTSTP, child.group));
                }
            }
            let reports = child.watcher.as_ref().map(Watcher::reports);
            keys.extend(reports.into_iter().flatten().map(|s| (s, child.group)));
        }
        for (signal, group) in keys {
            self.pass_on(signal, group);
        }
        self.settle();
    }

    /// Give the rest of the job a signal that only the child in `group` got.
    fn pass_on(&mut self, signal: c_int, group: pid_t) {
        for child in self.children.iter().filter(|c| c.group != group) {
            send(child.group, signal);
        }
        if signal == SIGTSTP {
            // Nub's own group stops when nub does.
            self.stopping = true;
        } else {
            send_to_own_group(signal);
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
        if !self.stopping
            && let Some(child) = self.children.iter().find(reaching)
        {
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
        // Ctrl+Z went to the child's group if that one had the terminal, and a program
        // that reaches for the terminal has its own group stopped. The kernel would have
        // stopped nub's too, had they been one.
        let stopped = stop_self(signal, had_terminal || signal != SIGTSTP);
        self.stopping = false;
        if !stopped && signal == SIGTSTP {
            // Nobody else resumes the children.
            self.resume();
        }
    }

    fn resume(&mut self) {
        self.stopping = false;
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

/// Stop nub the way `signal` stops a program with no handler, along with the rest of its
/// process group if `group`. Returns once something resumed it, or `false` if the kernel
/// dropped the stop, as it does when no shell could undo it (nub as a container's or a
/// terminal's first process).
///
/// The group and nub go in one call. A nub above this one resumes the group once it sees
/// the group's shell stop, and a stop after that SIGCONT would last for good.
fn stop_self(signal: c_int, group: bool) -> bool {
    CONTINUED.store(false, Ordering::SeqCst);
    // SAFETY: a plain signal call.
    with_action(signal, libc::SIG_DFL, || unsafe {
        libc::kill(if group { 0 } else { libc::getpid() }, signal);
        // The stop may land a little later, and nothing reports one the kernel dropped.
        // The wait also lets a nub further down finish stopping before it is resumed.
        for _ in 0..10 {
            if CONTINUED.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });
    CONTINUED.load(Ordering::SeqCst)
}

/// Nub itself misses it, or it would take it for a signal to relay.
fn send_to_own_group(signal: c_int) {
    // SAFETY: a plain signal call.
    with_action(signal, libc::SIG_IGN, || unsafe {
        libc::kill(0, signal);
    });
}

fn with_action(signal: c_int, action: libc::sighandler_t, run: impl FnOnce()) {
    // SAFETY: plain signal calls. The action nub had is put back.
    unsafe {
        let mut before: libc::sigaction = std::mem::zeroed();
        let mut now: libc::sigaction = std::mem::zeroed();
        now.sa_sigaction = action;
        libc::sigaction(signal, &now, &mut before);
        run();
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

/// A process inside a child's group, for the two things only it can do: hear a Ctrl+C
/// that went to that group alone, and end the group when nub dies without a chance to
/// (SIGKILL, #480). A SIGKILL for nub's own group misses it, and the group's id cannot
/// be reused while it lives.
///
/// It is a bare fork, because running nub again for this cost 3 ms, half of a short
/// `nub run`.
pub(super) struct Watcher {
    /// It reads which group to join, and later that it can go. It writes the signals it
    /// reports. However nub dies, it sees the other end close.
    channel: UnixStream,
    pid: pid_t,
}

impl Watcher {
    fn start() -> Option<Self> {
        let (ours, theirs) = UnixStream::pair().ok()?;
        ours.set_nonblocking(true).ok()?;
        // SAFETY: `watch` is all that runs in the new process, and until it has set its
        // own no signal can run a handler of nub's there. This thread's mask is put back.
        let pid = unsafe {
            let mut all: libc::sigset_t = std::mem::zeroed();
            let mut before: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut before);
            let pid = libc::fork();
            if pid == 0 {
                watch(theirs.as_raw_fd(), &before);
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
            pid
        };
        (pid > 0).then_some(Self { channel: ours, pid })
    }

    /// The signals its group got that nub did not.
    fn reports(&self) -> Vec<c_int> {
        let mut signals = [0; 16];
        let count = (&self.channel).read(&mut signals).unwrap_or(0);
        signals[..count].iter().map(|&s| s.into()).collect()
    }

    /// Stand down once the child is done, leaving alone what the program meant to keep
    /// running. It reports what its group got up to now first.
    pub(super) fn dismiss(mut self) -> Vec<c_int> {
        let _ = self.channel.write_all(&[1]);
        // SAFETY: a child of nub's that nothing else waits for, so it cannot linger as a
        // zombie under a run with many packages.
        unsafe {
            // Something may have stopped the whole group.
            libc::kill(self.pid, SIGCONT);
            while libc::waitpid(self.pid, std::ptr::null_mut(), 0) < 0 && interrupted() {}
        }
        self.reports()
    }
}

/// # Safety
///
/// For a process just forked from one with other threads, any of which may have held
/// the allocator's lock or another: system calls only.
unsafe fn watch(channel: c_int, mask: &libc::sigset_t) -> ! {
    // SAFETY: async-signal-safe calls on values this process owns.
    unsafe {
        // Signals to the group are the program's. One that stopped this process would
        // also leave nub waiting for it for good.
        for signal in HEARD.into_iter().chain([SIGTTIN, SIGTTOU, SIGPIPE]) {
            libc::signal(signal, libc::SIG_IGN);
        }
        // Before it joins the group, which nub may have it do at any moment.
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = report as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        for signal in [SIGINT, SIGQUIT] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        // A copy of the pipe another child writes its output to would keep nub reading
        // from it after that child is done.
        libc::dup2(channel, 0);
        close_all_but_stdin();
        // Only now, because `report` writes to the channel as its standard input.
        libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut());

        // Without a group there is nothing to guard: the program never started, or it is
        // gone already.
        let mut group: pid_t = 0;
        let size = size_of::<pid_t>();
        if read((&raw mut group).cast(), size) != size as isize || libc::setpgid(0, group) != 0 {
            libc::_exit(0);
        }
        let mut told = 0u8;
        if read(&raw mut told, 1) != 1 {
            libc::kill(-group, SIGTERM);
        }
        libc::_exit(0)
    }
}

/// # Safety
///
/// Writes up to `size` bytes to `into`.
unsafe fn read(into: *mut u8, size: usize) -> isize {
    loop {
        // SAFETY: the caller's.
        let count = unsafe { libc::read(0, into.cast(), size) };
        if count >= 0 || !interrupted() {
            return count;
        }
    }
}

/// The [`Watcher`]'s handler. The rest of the job has to hear what was meant for all of
/// it: a key, which goes to the group in front, or a signal a member sent to its whole
/// group, as another nub in there does to pass one on. What nub sent the group itself,
/// it sent to everyone, and what a process outside sent (a test runner stopping its
/// server) was not for the job.
extern "C" fn report(signal: c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // SAFETY: async-signal-safe calls, and the kernel passes a valid `info`.
    unsafe {
        let nub = libc::getppid();
        let group = libc::getpgrp();
        // It has yet to join its child's group, and nub gets these signals itself.
        if group == libc::getpgid(nub) {
            return;
        }
        // Linux has 0 here for a key, which stands for this process below. macOS has the
        // terminal app, so there a signal from outside counts as a key while the group
        // is in front.
        let sender = (*info).si_pid();
        let key = cfg!(target_os = "macos") && sender != nub && foreground_group() == group;
        if key || libc::getpgid(sender) == group {
            let byte = signal as u8;
            libc::write(0, (&raw const byte).cast(), 1);
            libc::kill(nub, SIGCHLD);
        }
    }
}

/// [`Tty::foreground`] for a signal handler.
fn foreground_group() -> pid_t {
    // SAFETY: async-signal-safe calls, on an fd of this function's own.
    unsafe {
        let tty = libc::open(c"/dev/tty".as_ptr(), libc::O_RDONLY);
        let group = libc::tcgetpgrp(tty);
        libc::close(tty);
        group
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
    job.interrupted = false;
}

#[cfg(test)]
pub(super) fn tracked() -> Vec<pid_t> {
    job().children.iter().map(|c| c.group).collect()
}
