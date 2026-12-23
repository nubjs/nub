//! Nub and the programs it runs, as one job of the user's terminal.
//!
//! Each program gets a process group of its own ([`arrange`]), so a signal
//! sent to nub can be passed to everything that program started, once, without
//! touching what else shares nub's group: the rest of a pipeline, a parallel
//! `make`. The price is that the shell and the kernel only know nub's group. This
//! module pays it, from one thread that hears every signal nub gets:
//!
//! - **Signals** are relayed to each child's group.
//! - **The terminal** goes to a child as it starts if nub is the whole job, and
//!   otherwise when the child reaches for it. It comes back when that child ends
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
//!
//! # One program, step by step
//!
//! A key goes to nub's group until step 7, and may be typed at any step. So may a
//! `kill -9`. None of the three ever blocks a signal, so what it does with one is what
//! the table has it doing at that moment, with no backlog from an earlier step.
//!
//! |   | Nub | Watcher | Program |
//! |---|-----|---------|---------|
//! | 1 | listens, notes signals | | |
//! | 2 | forks the watcher | in nub's group, ignores | |
//! | 3 | forks the program | waits for a group | in nub's group, drops |
//! | 4 | | joins the group, listens, is ready | has its own group, waits |
//! | 5 | | listens | runs |
//! | 6 | sends it what it noted, relays | listens | runs |
//! | 7 | gives it the terminal | listens | runs |
//! | 8 | | listens | has ended, may leave others running |
//! | 9 | gets the last reports, takes the terminal back | reports, listens | |
//! | 10 | reads the last output, reaps the program | listens | |
//! | 11 | dismisses the watcher | exits | |
//!
//! **A key** in 1 to 5 reaches the program in 6, once, because nothing else in nub's
//! group acts on it. In 6 nub relays it. From 7 on the watcher hears it with the program,
//! and nub passes it on to the others. From 8 on there is no program to hear it, and nub
//! acts on it: in 11, or after a second, because what the program left running can keep 10
//! from ending. Before 1 and after 11 it acts on nub at once. Two keys are lost, as they are
//! in a shell: one the kernel sends to a program that is already exiting, and one typed in
//! 8, for a group that is still in front.
//!
//! **A `kill -9`** of nub closes its end of the watcher's channel. In 2 the watcher
//! exits. In 3 and 4 the program holds a copy of that end until it runs, so the watcher
//! gets as far as 5 and ends the program there. If the kill was for nub's whole group and
//! took the watcher too, the program finds out in 4 and does not run. Until 11 it ends what
//! the program left running too, and from then on that is what the program meant to leave.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    launching: 0,
    noted: Vec::new(),
    unheard: None,
    holder: None,
    stopping: false,
    interrupted: false,
});

/// A SIGCONT has arrived that nub has not acted on.
static CONTINUED: AtomicBool = AtomicBool::new(false);

/// The signals nub was started to ignore, as `nohup` does, one bit each.
static IGNORED: AtomicU32 = AtomicU32::new(0);

struct Job {
    /// Several at once under `-r`. With a single slot, one Ctrl+C reached whichever
    /// child was tracked last and nub hung waiting for the rest (#685).
    children: Vec<Child>,
    /// How many programs are between steps 1 and 6.
    launching: usize,
    /// What the job was sent since the first of them began.
    noted: Vec<c_int>,
    /// What the job was sent when the last program had just ended.
    unheard: Option<c_int>,
    /// The child that has the terminal, or gets it back once nub is the foreground
    /// job again.
    holder: Option<pid_t>,
    /// The job got Ctrl+Z, and nub stops once its children have.
    stopping: bool,
    /// A child died of SIGINT.
    interrupted: bool,
}

struct Child {
    /// The child's process group, which is also its pid.
    group: pid_t,
    state: State,
    /// `None` if it could not start: a run without it beats no run.
    watcher: Option<Watcher>,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Running,
    /// By this signal.
    Stopped(c_int),
    /// Between steps 8 and 11. What it left running is still sent every signal, holds up
    /// nothing else, and has no more claim to the terminal, as after a script in a shell.
    Ended,
}

/// A panic elsewhere cannot leave this state broken, and giving up on it would leave
/// a live child unsignalled.
fn job() -> MutexGuard<'static, Job> {
    JOB.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start the program of `cmd` as part of the job until [`untrack`].
pub(super) fn spawn(cmd: &mut Command) -> io::Result<std::process::Child> {
    listen();
    let from = job().launch();
    let watcher = Watcher::start();
    arrange(cmd, watcher.as_ref());
    let started = super::spawn::spawn_with_eagain_retry(cmd);
    job().launched(from, started.as_ref().ok().map(|child| child.id()), watcher);
    started
}

/// Steps 3 and 4 of the program.
fn arrange(cmd: &mut Command, watcher: Option<&Watcher>) {
    let channel = watcher.map(|w| w.channel.as_raw_fd());
    let nub = std::process::id();
    #[cfg(target_os = "macos")]
    let given = given_files();
    // SAFETY: async-signal-safe calls. The channel is open until `cmd` has started, and
    // the program does not inherit it.
    unsafe {
        cmd.pre_exec(move || {
            libc::setpgid(0, 0);
            // A handler does not outlive this process, but an ignored signal stays
            // ignored, and nub may just have been ignoring one ([`send_to_own_group`]).
            for signal in HEARD {
                libc::signal(signal, initial_action(signal));
            }
            #[cfg(target_os = "macos")]
            each_open_file(|file| {
                if file > 2 && !given.contains(&file) {
                    libc::fcntl(file, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            });
            let Some(channel) = channel else {
                return Ok(());
            };
            let group = libc::getpid();
            libc::write(channel, (&raw const group).cast(), size_of::<pid_t>());
            let mut ready = 0u8;
            if read(channel, &raw mut ready, 1) != 1 && libc::getppid() as u32 != nub {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// The files nub was started with, which are the only ones its programs get.
///
/// macOS cannot open a pipe closed-on-exec in one step. A program that another thread
/// starts in between would hold on to it, and what reads the pipe would wait until that
/// program ends: a launch, a script's output, a probe of Node.
#[cfg(target_os = "macos")]
pub(super) fn given_files() -> &'static [c_int] {
    static GIVEN: std::sync::OnceLock<Vec<c_int>> = std::sync::OnceLock::new();
    GIVEN.get_or_init(|| {
        let mut given = Vec::new();
        each_open_file(|file| given.push(file));
        given
    })
}

/// Call once the child has been reaped. A later signal must not reach whatever
/// group reuses the pid.
pub(super) fn untrack(pid: u32, status: Option<&ExitStatus>) {
    let mut job = job();
    // Kept when a program next to it ends well afterwards.
    job.interrupted |= status.and_then(ExitStatusExt::signal) == Some(SIGINT);
    // This can be ahead of its SIGCHLD.
    job.note_ended();
    let group = pid as pid_t;
    if let Some(at) = job.children.iter().rposition(|c| c.group == group) {
        let watcher = job.children.remove(at).watcher;
        for signal in watcher.map(Watcher::dismiss).unwrap_or_default() {
            job.pass_on(signal, group);
        }
    }
    job.settle();
    job.act_on_unheard();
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
    // Once it has ended, nothing takes the terminal back from it.
    if let [child] = &job.children[..]
        && child.state != State::Ended
        && let Some(tty) = Tty::open()
        && tty.foreground() == own_group()
    {
        job.give(&tty, pid as pid_t);
    }
}

/// Exit with `code`, or die of SIGINT if that is a failure and a program died of it. A
/// shell ends its loop or its script on Ctrl+C only when the command died of it, and
/// takes an exit code of 130 for the command's own choice.
pub(super) fn exit(code: i32) -> ! {
    if code != 0 && job().interrupted {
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
        for signal in HEARD.into_iter().filter(|&s| is_ignored(s)) {
            IGNORED.fetch_or(1 << signal, Ordering::SeqCst);
        }
        let continued = || CONTINUED.store(true, Ordering::SeqCst);
        // Registered first, so it is set by the time the thread below hears of it.
        // SAFETY: an atomic store is async-signal-safe.
        let _ = unsafe { signal_hook::low_level::register(SIGCONT, continued) };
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
    /// Begin step 1. The result is for [`Job::launched`].
    fn launch(&mut self) -> usize {
        self.launching += 1;
        self.noted.len()
    }

    /// Step 6, or the end of a launch that failed.
    fn launched(&mut self, from: usize, pid: Option<u32>, watcher: Option<Watcher>) {
        self.launching -= 1;
        let noted = self.noted[from..].to_vec();
        let group = pid.map(|pid| pid as pid_t);
        if let Some(group) = group {
            if let Some(watcher) = &watcher {
                // The program was the last to wait on it.
                let _ = watcher.channel.set_nonblocking(true);
            }
            self.children.push(Child {
                group,
                state: State::Running,
                watcher,
            });
        } else if let Some(watcher) = watcher {
            watcher.dismiss();
        }
        if self.launching == 0 {
            self.noted.clear();
        }
        for signal in noted {
            self.check_heard(signal);
            if let Some(group) = group {
                send(group, signal);
            }
        }
        self.look();
        if group.is_none() {
            self.act_on_unheard();
        }
    }

    /// Keep a signal that no program is there to act on, or the run would go on as if it
    /// had never come. To ask before it is sent, because it may end the program.
    fn check_heard(&mut self, signal: c_int) {
        self.note_ended();
        let heard = self.children.iter().any(|c| c.state != State::Ended);
        // [`Job::settle`] sees to a stop of what the last program left running.
        let stop = signal == SIGTSTP && !self.children.is_empty();
        if heard || stop || matches!(signal, SIGCONT | SIGWINCH) {
            return;
        }
        self.unheard = Some(signal);
        if self.children.is_empty() {
            return;
        }
        // [`untrack`] acts on it once the last output of a program that has ended is
        // through. What that program left running can hold nub's pipes for good, though: a
        // shell has what it starts with `&` ignore Ctrl+C.
        let _ = std::thread::Builder::new().spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(1));
            job().act_on_unheard();
        });
    }

    /// Do what the signal does to a program that nub is not running anything for.
    fn act_on_unheard(&mut self) {
        let Some(signal) = self.unheard.take() else {
            return;
        };
        let action = initial_action(signal);
        // SAFETY: a plain signal call.
        with_action(signal, action, || unsafe {
            libc::raise(signal);
        });
        // A container's first process is still here, because no signal of its own ends it.
        if action == libc::SIG_DFL && signal != SIGTSTP {
            std::process::exit(128 + signal);
        }
    }

    /// Send `signal` to every child but the one in `except`.
    fn relay(&mut self, signal: c_int, except: Option<pid_t>) {
        for child in self.children.iter().filter(|c| Some(c.group) != except) {
            send(child.group, signal);
        }
        if self.launching > 0 {
            self.noted.push(signal);
        }
    }

    fn on_signal(&mut self, signal: c_int) {
        match signal {
            SIGCHLD => self.look(),
            // Unless this is what ended a stop of nub's own ([`Job::stop_with_children`]).
            SIGCONT if CONTINUED.swap(false, Ordering::SeqCst) => self.resume(),
            SIGCONT => {}
            // Every other signal reaches nub alone: from the terminal while nub's
            // group is in the foreground, or from whoever sent it.
            _ => {
                // A program on its way gets it in [`Job::launched`].
                if self.launching == 0 {
                    self.check_heard(signal);
                    if self.children.is_empty() {
                        return self.act_on_unheard();
                    }
                }
                self.relay(signal, None);
                if signal == SIGTSTP && initial_action(signal) == libc::SIG_DFL {
                    self.stopping = true;
                    self.settle();
                }
            }
        }
    }

    /// Find out what happened to the children since the last look, and act on it.
    fn look(&mut self) {
        self.note_ended();
        let mut keys = Vec::new();
        for child in &mut self.children {
            if child.state != State::Ended
                && let Some(state) = stop_or_continue(child.group)
            {
                child.state = state;
                // Some full-screen programs answer Ctrl+Z with a SIGSTOP.
                if matches!(state, State::Stopped(SIGTSTP | SIGSTOP))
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

    /// Step 9, for every program that has ended.
    fn note_ended(&mut self) {
        for at in 0..self.children.len() {
            let child = &mut self.children[at];
            if child.state == State::Ended || is_running(child.group) {
                continue;
            }
            child.state = State::Ended;
            // One that ignored Ctrl+Z and ran on must not stop nub by finishing.
            self.stopping = false;
            let group = child.group;
            if self.holder == Some(group) {
                // First, because on macOS the watcher has to see its group in front to
                // report the Ctrl+C that ended the program.
                let reports = child.watcher.as_ref().map(Watcher::last_reports);
                for signal in reports.unwrap_or_default() {
                    self.pass_on(signal, group);
                }
                self.take_terminal_back();
                self.holder = None;
            }
        }
    }

    /// Give the rest of the job a signal that only the child in `group` got.
    fn pass_on(&mut self, signal: c_int, group: pid_t) {
        self.relay(signal, Some(group));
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
        let is_stopped = |c: &Child| matches!(c.state, State::Stopped(_));
        let nothing = !self.stopping && !self.children.iter().any(is_stopped);
        // A stop waits for the program on its way, which ends its launch with another look.
        if nothing || self.launching > 0 {
            return;
        }
        let tty = Tty::open();
        let foreground = tty.as_ref().map(Tty::foreground);
        // Nub's job has the terminal, through its own group or a child's.
        let ours = foreground == Some(own_group())
            || self.children.iter().any(|c| Some(c.group) == foreground);

        let reaching = self.children.iter().find_map(|c| match c.state {
            State::Stopped(signal @ (SIGTTIN | SIGTTOU)) => Some((c.group, signal)),
            _ => None,
        });
        if !self.stopping
            && let Some((group, signal)) = reaching
        {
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
        let runs = self.children.iter().any(|c| c.state == State::Running);
        if !runs && (ours || self.stopping) {
            self.stop_with_children(SIGTSTP);
        }
    }

    /// Stop nub, and carry on with the children once something resumes it.
    fn stop_with_children(&mut self, signal: c_int) {
        let had_terminal = self.take_terminal_back();
        // Ctrl+Z went to the child's group if that one had the terminal, and a program
        // that reaches for the terminal has its own group stopped. The kernel would have
        // stopped nub's too, had they been one.
        let stopped = stop_self(signal, had_terminal || signal != SIGTSTP);
        self.stopping = false;
        // Now and not when the SIGCONT comes up in [`listen`]'s thread: the news of a stop
        // may be ahead of it, and nub would stop again for children it has yet to resume.
        // A Ctrl+Z the kernel dropped has nobody else to resume them.
        if stopped || signal == SIGTSTP {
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
            if child.state != State::Ended {
                child.state = State::Running;
            }
        }
        self.relay(SIGCONT, None);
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

/// `None` for no news. An exit is left for the thread waiting on the child.
fn stop_or_continue(pid: pid_t) -> Option<State> {
    // SAFETY: a zeroed siginfo_t is valid, and stays zeroed when there is no news.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let options = libc::WSTOPPED | libc::WCONTINUED | libc::WNOHANG;
        if libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) != 0
            || info.si_pid() != pid
        {
            return None;
        }
        Some(match info.si_code {
            libc::CLD_STOPPED => State::Stopped(info.si_status()),
            _ => State::Running,
        })
    }
}

/// Whether `pid` has yet to exit. The thread waiting on it can have reaped it already.
fn is_running(pid: pid_t) -> bool {
    // SAFETY: as in `stop_or_continue`.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // macOS answers with a stop too, which this leaves for `stop_or_continue`.
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) == 0
            && !matches!(
                info.si_code,
                libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
            )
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
    CONTINUED.swap(false, Ordering::SeqCst)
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

fn is_ignored(signal: c_int) -> bool {
    // SAFETY: a zeroed sigaction is valid, and nothing is changed.
    unsafe {
        let mut now: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut now) == 0
            && now.sa_sigaction == libc::SIG_IGN
    }
}

/// What `signal` did when nub was started.
fn initial_action(signal: c_int) -> libc::sighandler_t {
    if IGNORED.load(Ordering::SeqCst) & (1 << signal) != 0 {
        libc::SIG_IGN
    } else {
        libc::SIG_DFL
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
    /// The program writes its group to it and reads that the watcher is [`READY`]. Then nub
    /// reads the signals it reports, and writes [`REPORT`] or [`LEAVE`]. However nub dies,
    /// the watcher sees this end close.
    channel: UnixStream,
    pid: pid_t,
}

/// It listens, and has reported everything up to now.
const READY: u8 = 0;
/// Be ready once more.
const REPORT: u8 = 0;
/// The program is done, and what it meant to keep running stays.
const LEAVE: u8 = 1;

impl Watcher {
    fn start() -> Option<Self> {
        let (ours, theirs) = UnixStream::pair().ok()?;
        // SAFETY: `watch` is all that runs in the new process. Until it ignores signals,
        // one runs its copy of nub's handlers, which only wake nub up.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: as above.
            unsafe { watch(theirs.as_raw_fd()) };
        }
        (pid > 0).then_some(Self { channel: ours, pid })
    }

    /// The signals its group got that nub did not.
    fn reports(&self) -> Vec<c_int> {
        let mut signals = [0; 16];
        let count = (&self.channel).read(&mut signals).unwrap_or(0);
        signals[..count].iter().map(|&s| s.into()).collect()
    }

    /// [`Watcher::reports`], with any its group got up to now that is still on its way.
    fn last_reports(&self) -> Vec<c_int> {
        self.tell(REPORT);
        let mut channel = &self.channel;
        let _ = channel.set_nonblocking(false);
        let (mut signals, mut next) = (Vec::new(), [READY]);
        while channel.read_exact(&mut next).is_ok() && next[0] != READY {
            signals.push(next[0].into());
        }
        let _ = channel.set_nonblocking(true);
        signals
    }

    /// End the watcher. It reports what its group got up to now first.
    fn dismiss(self) -> Vec<c_int> {
        self.tell(LEAVE);
        // SAFETY: a child of nub's that nothing else waits for, so it cannot linger as a
        // zombie under a run with many packages.
        while unsafe { libc::waitpid(self.pid, std::ptr::null_mut(), 0) } < 0 && interrupted() {}
        self.reports()
    }

    fn tell(&self, what: u8) {
        let _ = (&self.channel).write_all(&[what]);
        // Something may have stopped the whole group.
        // SAFETY: a child of nub's, which only `dismiss` waits for.
        unsafe { libc::kill(self.pid, SIGCONT) };
    }
}

/// # Safety
///
/// For a process just forked from one with other threads, any of which may have held
/// the allocator's lock or another: system calls only.
unsafe fn watch(channel: c_int) -> ! {
    // SAFETY: async-signal-safe calls on values this process owns.
    unsafe {
        // Signals to the group are the program's. One that stopped this process would
        // also leave nub waiting for it for good.
        for signal in HEARD.into_iter().chain([SIGTTIN, SIGTTOU, SIGPIPE]) {
            libc::signal(signal, libc::SIG_IGN);
        }
        // A copy of the pipe another child writes its output to would keep nub reading
        // from it after that child is done.
        libc::dup2(channel, 0);
        close_all_but_stdin();

        // Without a group there is nothing to guard: the program never started, or it is
        // gone already.
        let mut group: pid_t = 0;
        let size = size_of::<pid_t>();
        if read(0, (&raw mut group).cast(), size) != size as isize || libc::setpgid(0, group) != 0 {
            libc::_exit(0);
        }
        // Not any earlier, or it would report a key that nub's group got.
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = report as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        for signal in [SIGINT, SIGQUIT] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        let (ready, mut told) = (READY, REPORT);
        while told == REPORT {
            libc::write(0, (&raw const ready).cast(), 1);
            if read(0, &raw mut told, 1) != 1 {
                libc::kill(-group, SIGTERM);
                break;
            }
        }
        libc::_exit(0)
    }
}

/// # Safety
///
/// Writes up to `size` bytes to `into`.
unsafe fn read(from: c_int, into: *mut u8, size: usize) -> isize {
    loop {
        // SAFETY: the caller's.
        let count = unsafe { libc::read(from, into.cast(), size) };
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
        // Linux has 0 here for a key, which stands for this process below.
        let sender = (*info).si_pid();
        let from = libc::getpgid(sender);
        // macOS has the terminal app for a key. And a nub in the group may have ended by
        // now, of the key it passed on, once it had given the terminal back to the group.
        // So a sender that says nothing counts while the group is in front.
        let unclear = cfg!(target_os = "macos") || from < 0;
        if from == group || unclear && sender != nub && foreground_group() == group {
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

/// Async-signal-safe. Returns whether there may be more files than it had room for.
#[cfg(target_os = "macos")]
fn each_open_file(mut run: impl FnMut(c_int)) -> bool {
    // SAFETY: the buffer is plain data, and as large as the call is told.
    unsafe {
        let mut files: [libc::proc_fdinfo; 4096] = std::mem::zeroed();
        let size = std::mem::size_of_val(&files) as c_int;
        let into = files.as_mut_ptr().cast();
        let filled = libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, into, size);
        let count = filled.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>();
        files.iter().take(count).for_each(|file| run(file.proc_fd));
        count == files.len()
    }
}

/// # Safety
///
/// Closes files the rest of the process may use, so only [`watch`] can call it.
#[cfg(target_os = "macos")]
unsafe fn close_all_but_stdin() {
    // SAFETY: a plain call.
    let close = |file| unsafe {
        if file > 0 {
            libc::close(file);
        }
    };
    while each_open_file(close) {}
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

#[cfg(test)]
pub(super) fn track(pid: u32) {
    let mut job = job();
    let from = job.launch();
    job.launched(from, Some(pid), None);
}

/// Tests drive the process-wide job, so each starts from an empty one. A test run started
/// in the background ignores Ctrl+C, and `sh` cannot trap what it was started to ignore.
#[cfg(test)]
pub(super) fn reset() {
    listen();
    IGNORED.store(0, Ordering::SeqCst);
    let mut job = job();
    job.children.clear();
    job.unheard = None;
    job.holder = None;
    job.stopping = false;
    job.interrupted = false;
}

#[cfg(test)]
pub(super) fn tracked() -> Vec<pid_t> {
    job().children.iter().map(|c| c.group).collect()
}
