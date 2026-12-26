//! On Unix nub waits for the program it runs, in a process group the user's shell
//! has never heard of, and the two have to behave as one process: Ctrl+Z, `fg`,
//! `bg` and Ctrl+C act on the program, whoever reads the terminal gets it, and
//! stopping nub stops the program. Plain `node` is the first row of each table, so
//! an expectation it does not meet itself fails there.
//!
//! The Windows half is `one_process_windows.rs`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod scratch;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `server.js <name> [reader]` grows `<name>.ticks` while it runs and notes each Ctrl+C
/// in `<name>.ints`, then takes a moment to shut down, so a second Ctrl+C would be noted
/// too. As the reader it first waits for Enter, and then keeps the terminal it was given.
const SERVER: &str = r#"const fs = require("fs");
const [name, reader] = process.argv.slice(2);
const file = `${__dirname}/${name}`;
process.on("SIGINT", () => {
  fs.appendFileSync(`${file}.ints`, "x");
  setTimeout(() => process.exit(7), 300);
});
fs.writeFileSync(`${file}.pid`, String(process.pid));
const start = () => setInterval(() => fs.appendFileSync(`${file}.ticks`, "x"), 20);
if (reader === name) process.stdin.once("data", () => (process.stdin.pause(), start()));
else start();
"#;

/// Takes one key in raw mode, as a full-screen program does. Setting the mode and
/// reading are the two things the kernel stops a background program for.
const PROMPT: &str = r#"process.stdin.setRawMode(true);
process.stdout.write("ready>");
process.stdin.once("data", (key) => {
  process.stdin.setRawMode(false);
  console.log(`key:${key}`);
  process.exit(0);
});
"#;

/// Reads its input on one side and a line from the terminal on the other, as `less`
/// does while more is still coming.
const PAGER: &str = "#!/bin/sh\ncat >/dev/null &\nread line </dev/tty\necho \"pager:$line\"\n";

/// Runs a tool that looks whether it is in the foreground, as git, rsync and wget
/// do before they show progress.
const RELEASE: &str = r#"require("child_process").spawnSync("./tool", { stdio: "inherit" });
"#;
const TOOL: &str = "#!/bin/sh\nset -- $(ps -o pgid= -o tpgid= -p $$)\n[ \"$1\" = \"$2\" ] && echo tool:front || echo tool:back\n";

/// Two servers sharing the terminal, as `make -j` and `run-p` start theirs.
const PARALLEL: &str = r#"for (const name of ["left", "right"])
  require("child_process").spawn(
    process.argv[2], ["server.js", name, ...process.argv.slice(3)], { stdio: "inherit" });
process.on("SIGINT", () => {});
"#;

fn project(name: &str) -> PathBuf {
    let dir = scratch::dir().join(format!("nub-one-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
    let write = |file: &str, text: &str| {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    // Each program as a script run by `node`, and by a nub inside the first.
    let scripts: Vec<String> = ["server", "idle", "prompt", "release"]
        .iter()
        .map(|p| format!(r#""{p}":"node {p}.js","{p}-nub":"./nub {p}.js""#))
        .collect();
    write(
        "package.json",
        &format!(
            r#"{{"name":"app","version":"1.0.0","workspaces":["packages/*"],"scripts":{{{}}}}}"#,
            scripts.join(",")
        ),
    );
    for (package, after) in [("left", ""), ("right", r#","dependencies":{"left":"*"}"#)] {
        write(
            &format!("packages/{package}/package.json"),
            &format!(
                r#"{{"name":"{package}","version":"1.0.0","scripts":{{"go":"exec node ../../server.js {package}"}}{after}}}"#
            ),
        );
    }
    write("server.js", SERVER);
    write("idle.js", &SERVER.replace("SIGINT", "SIGUSR2"));
    write("prompt.js", PROMPT);
    write("release.js", RELEASE);
    write("parallel.js", PARALLEL);
    let executable = |file: &str, text: &str| {
        nub_core::test_support::write_executable(&dir.join(file), text);
    };
    executable("pager", PAGER);
    executable("tool", TOOL);
    // The two kinds of entry an install leaves in `.bin`.
    for program in ["server", "idle", "prompt", "release"] {
        let script = dir.join(format!("{program}.js"));
        let (script, bin) = (script.display(), format!("node_modules/.bin/{program}"));
        executable(&bin, &format!("#!/bin/sh\nexec node \"{script}\" \"$@\"\n"));
        executable(
            &format!("{bin}-js"),
            &format!("#!/usr/bin/env node\nrequire(\"{script}\")\n"),
        );
    }
    std::os::unix::fs::symlink(scratch::nub_binary(), dir.join("nub")).unwrap();
    std::os::unix::fs::symlink(scratch::nub_binary(), dir.join("nubx")).unwrap();
    dir
}

const NUB_IN_NUB: &str = "nub run of nub <file>";

/// Every way nub starts a program, as typed to run `program` in a [`project`].
fn launches(program: &str) -> [(&'static str, String); 9] {
    [
        ("node", format!("node {program}.js")),
        ("nub <file>", format!("./nub {program}.js")),
        ("nub run", format!("./nub run {program}")),
        (NUB_IN_NUB, format!("./nub run {program}-nub")),
        ("nub exec", format!("./nub exec {program}")),
        ("nub exec, a Node bin", format!("./nub exec {program}-js")),
        ("nubx", format!("./nubx {program}")),
        ("nub dlx", format!("./nub dlx {program}")),
        ("nub watch", format!("./nub watch {program}.js")),
    ]
}

/// Run every row at once, each with a name of its own for its server.
fn each_launch(program: &str, test: impl Fn(&str, &str, &str) + Sync) {
    std::thread::scope(|scope| {
        for (row, (how, command)) in launches(program).into_iter().enumerate() {
            let test = &test;
            scope.spawn(move || test(how, &command, &format!("server{row}")));
        }
    });
}

fn command(program: &str, dir: &Path) -> Command {
    let mut command = scratch::command(program);
    command
        .current_dir(dir)
        .envs(scratch::home_env(&dir.join("home")));
    command
}

fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !done() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

const PATIENCE: Duration = Duration::from_secs(20);

/// A server under test, known by the files it leaves.
struct Server(PathBuf);

impl Server {
    fn new(dir: &Path, name: &str) -> Self {
        Self(dir.join(name))
    }

    fn len(&self, extension: &str) -> u64 {
        std::fs::metadata(self.0.with_extension(extension)).map_or(0, |m| m.len())
    }

    fn runs(&self) -> bool {
        let before = self.len("ticks");
        within(PATIENCE, || self.len("ticks") > before)
    }

    /// Whether it does nothing for a while, ten times its tick.
    fn is_still(&self) -> bool {
        let before = self.len("ticks");
        std::thread::sleep(Duration::from_millis(200));
        self.len("ticks") == before
    }

    /// Not [`Server::is_still`] at once: a stop lets a write that is under way finish, and
    /// that can take a busy disk a while.
    fn stops(&self) -> bool {
        within(PATIENCE, || self.is_still())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let pid = std::fs::read_to_string(self.0.with_extension("pid")).unwrap_or_default();
        if let Ok(pid) = pid.parse::<i32>() {
            // SAFETY: the test's own program, killed so a failure leaks nothing.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// An interactive bash on a terminal of its own.
struct Terminal {
    shell: Child,
    keyboard: File,
    screen: Arc<Mutex<String>>,
    asked: u32,
}

impl Terminal {
    fn open(dir: &Path) -> Self {
        let (mut ours, mut theirs) = (-1, -1);
        let null = std::ptr::null_mut();
        // SAFETY: two out-pointers, and nulls for the defaults.
        let rc = unsafe { libc::openpty(&mut ours, &mut theirs, null, null.cast(), null.cast()) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: fresh fds nothing else owns.
        let (ours, theirs) = unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
        // SAFETY: plain call on a live fd. A program must not inherit the far end.
        unsafe { libc::fcntl(ours.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };

        let stdio = || Stdio::from(theirs.try_clone().unwrap());
        let mut shell = command("bash", dir);
        shell
            .args(["--norc", "--noprofile", "-i"])
            .env("PS1", "$ ")
            .env("BASH_SILENCE_DEPRECATION_WARNING", "1")
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio());
        // SAFETY: all three calls are async-signal-safe.
        unsafe {
            shell.pre_exec(|| {
                // A test run started in the background ignores Ctrl+C, and a shell
                // keeps what it was started with.
                for signal in [libc::SIGINT, libc::SIGQUIT] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            })
        };
        let shell = shell.spawn().unwrap();

        let screen = Arc::new(Mutex::new(String::new()));
        let mut output = ours.try_clone().unwrap();
        let shown = screen.clone();
        std::thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(n @ 1..) = output.read(&mut chunk) {
                let text = String::from_utf8_lossy(&chunk[..n]);
                shown.lock().unwrap().push_str(&text);
            }
        });
        Self {
            shell,
            keyboard: ours,
            screen,
            asked: 0,
        }
    }

    fn press(&mut self, keys: &str) {
        self.keyboard.write_all(keys.as_bytes()).unwrap();
    }

    /// Type `command` with the arguments that make it run `server`, and press Enter for a
    /// server that `reads`.
    fn start(&mut self, command: &str, server: &Server, reads: bool) -> bool {
        let name = server.0.file_name().unwrap().to_str().unwrap();
        let reader = if reads { name } else { "" };
        self.press(&format!("{command} {name} {reader}\n"));
        if reads && within(PATIENCE, || server.len("pid") > 0) {
            self.press("\n");
        }
        server.runs()
    }

    fn shows(&self, text: &str) -> bool {
        within(PATIENCE, || self.screen.lock().unwrap().contains(text))
    }

    fn screen(&self) -> String {
        self.screen.lock().unwrap().clone()
    }

    /// Whether the shell has its prompt back. The answer differs from what was typed,
    /// which the terminal shows too.
    fn has_prompt(&mut self) -> bool {
        self.asked += 1;
        self.press(&format!("echo prompt-$(({} + 1000))\n", self.asked));
        self.shows(&format!("prompt-{}", self.asked + 1000))
    }

    /// Whether the shell has put a job in front of itself. Until then a key is the shell's,
    /// and a job that ran in the background all along does not show when that is.
    fn is_lent(&self) -> bool {
        let shell = self.shell.id() as libc::pid_t;
        within(PATIENCE, || self.front() != shell)
    }

    /// The process group that gets the keys.
    fn front(&self) -> libc::pid_t {
        // SAFETY: a plain call on a live fd.
        unsafe { libc::tcgetpgrp(self.keyboard.as_raw_fd()) }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.shell.kill();
        let _ = self.shell.wait();
    }
}

#[test]
fn ctrl_z_pauses_the_program_and_gives_the_shell_back() {
    let dir = project("stop");
    each_launch("server", |how, command, row| {
        for reads in [false, true] {
            let name = format!("{row}-{reads}");
            let how = format!("{how}, reads the terminal: {reads}");
            let server = Server::new(&dir, &name);
            let mut terminal = Terminal::open(&dir);
            let started = terminal.start(command, &server, reads);
            assert!(started, "{how} never started: {}", terminal.screen());

            terminal.press("\x1a");
            assert!(
                terminal.has_prompt(),
                "{how}: Ctrl+Z left the terminal frozen: {}",
                terminal.screen()
            );
            assert!(server.stops(), "{how}: Ctrl+Z did not pause the program");

            terminal.press("bg\n");
            assert!(server.runs(), "{how}: bg did not resume the program");
            assert!(terminal.has_prompt(), "{how}: bg took the terminal");

            terminal.press("fg\n");
            assert!(terminal.is_lent(), "{how}: fg left the shell in front");
            assert!(server.runs(), "{how}: fg stopped the program");
            terminal.press("\x1a");
            assert!(
                terminal.has_prompt(),
                "{how}: Ctrl+Z only worked once: {}",
                terminal.screen()
            );
            // News of a stopped program may still be waiting for nub when it wakes up.
            terminal.press("kill -CHLD %1\nfg\n");
            assert!(
                server.runs(),
                "{how}: fg did not resume the program: {}",
                terminal.screen()
            );

            terminal.press("\x03");
            assert!(terminal.has_prompt(), "{how}: Ctrl+C did not end it");
            assert!(server.stops(), "{how}: the program outlived Ctrl+C");
            // `node --watch` passes Ctrl+C on to a program that got it already.
            if !how.starts_with("nub watch") {
                assert_eq!(server.len("ints"), 1, "{how}: SIGINTs for one Ctrl+C");
            }
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_terminal_goes_to_whichever_program_reads_it() {
    let dir = project("read");
    each_launch("prompt", |how, command, _| {
        for command in [command.to_string(), format!("{command} | cat")] {
            let mut terminal = Terminal::open(&dir);
            terminal.press(&format!("{command}\n"));
            assert!(terminal.shows("ready>"), "{how}: {}", terminal.screen());
            terminal.press("k");
            assert!(
                terminal.shows("key:k"),
                "`{command}` never got the key: {}",
                terminal.screen()
            );
            // `node --watch` stays for the next change.
            assert!(how == "nub watch" || terminal.has_prompt(), "{command}");
        }
    });
    each_launch("server", |how, command, name| {
        let server = Server::new(&dir, name);
        let mut terminal = Terminal::open(&dir);
        terminal.press(&format!("{command} {name} | ./pager\n"));
        assert!(server.runs(), "{how} never started: {}", terminal.screen());
        terminal.press("q\n");
        assert!(
            terminal.shows("pager:q"),
            "{how} kept the terminal from the pager: {}",
            terminal.screen()
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_tool_the_program_runs_is_in_the_foreground() {
    let dir = project("tool");
    each_launch("release", |how, command, _| {
        // The inner nub shares its group with the script's shell where that shell stays
        // (dash), so the terminal waits for the tool to read from it.
        if how == NUB_IN_NUB {
            return;
        }
        let mut terminal = Terminal::open(&dir);
        terminal.press(&format!("{command}\n"));
        assert!(terminal.shows("tool:"), "{how}: {}", terminal.screen());
        assert!(
            terminal.shows("tool:front"),
            "{how} left the tool in the background: {}",
            terminal.screen()
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The kernel sends a key only to the process group in front, which is one program's
/// own once that program has read from the terminal.
#[test]
fn keys_reach_everything_running_together() {
    let dir = project("together");
    for (how, command) in [
        ("node twice", "node parallel.js node"),
        ("nub twice", "node parallel.js ./nub"),
        ("nub run -r", "./nub run -r --parallel go"),
    ] {
        for reader in ["", "left"] {
            let servers = ["left", "right"].map(|name| Server::new(&dir, name));
            let mut terminal = Terminal::open(&dir);
            let how = format!("{how}, reader: {reader:?}");
            terminal.press(&format!("{command} {reader}\n"));
            if within(PATIENCE, || servers.iter().all(|s| s.len("pid") > 0)) {
                terminal.press("\n");
            }
            let all_run = || servers.iter().all(Server::runs);
            assert!(all_run(), "{how} never started: {}", terminal.screen());

            terminal.press("\x1a");
            assert!(
                terminal.has_prompt(),
                "{how}: Ctrl+Z left the terminal frozen: {}",
                terminal.screen()
            );
            for server in &servers {
                let name = server.0.display();
                assert!(server.stops(), "{how}: Ctrl+Z did not pause {name}");
            }
            terminal.press("fg\n");
            let resumed = all_run();
            assert!(resumed, "{how}: fg left one: {}", terminal.screen());

            terminal.press("\x03");
            for server in &servers {
                let name = server.0.display();
                assert!(server.stops(), "{how}: {name} outlived Ctrl+C");
                assert_eq!(server.len("ints"), 1, "{how}: SIGINTs for {name}");
            }
            assert!(terminal.has_prompt(), "{how}: {}", terminal.screen());
            for file in ["pid", "ticks", "ints"] {
                for server in &servers {
                    let _ = std::fs::remove_file(server.0.with_extension(file));
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A script that starts something with `&` ends right away, and nub reads the output of
/// what it started for as long as that runs. The script counts for nothing by then, also
/// when it had the terminal last.
#[test]
fn keys_work_after_one_program_has_left_another_running() {
    let dir = project("behind");
    for reads in [false, true] {
        let first = if reads { "read line </dev/tty; " } else { "" };
        // The shell has `sleep` ignore Ctrl+C.
        let script = format!("{first}sleep 60 & echo $$ >../../ended-{reads}");
        let manifest = format!(r#"{{"name":"left","scripts":{{"go":"{script}"}}}}"#);
        std::fs::write(dir.join("packages/left/package.json"), manifest).unwrap();
        let how = format!("the script read the terminal: {reads}");
        let server = Server::new(&dir, "right");
        let mut terminal = Terminal::open(&dir);
        terminal.press("./nub run -r --parallel go\n");
        assert!(server.runs(), "{how}: {}", terminal.screen());
        if reads {
            terminal.press("\n");
        }
        // The script writes its own process group. A key typed before nub has the terminal
        // back from it is lost, as in a shell.
        let ended = within(PATIENCE, || {
            let group = std::fs::read_to_string(dir.join(format!("ended-{reads}")));
            let group = group.ok().and_then(|group| group.trim().parse().ok());
            group.is_some_and(|group: libc::pid_t| terminal.front() != group)
        });
        assert!(ended, "{how}: {}", terminal.screen());

        terminal.press("\x1a");
        assert!(
            terminal.has_prompt(),
            "{how}: Ctrl+Z left the terminal frozen: {}",
            terminal.screen()
        );
        assert!(server.stops(), "{how}: Ctrl+Z did not pause the other");
        terminal.press("fg\n");
        assert!(server.runs(), "{how}: fg did not resume the other");

        let pid = std::fs::read_to_string(server.0.with_extension("pid")).unwrap();
        let pid: i32 = pid.parse().unwrap();
        terminal.press("\x03");
        // SAFETY: signal 0 only asks whether nub has reaped it.
        let reaped = within(PATIENCE, || unsafe { libc::kill(pid, 0) } != 0);
        assert!(reaped, "{how}: the other outlived Ctrl+C");
        assert_eq!(server.len("ints"), 1, "{how}: SIGINTs for the other");
        terminal.press("\x03");
        assert!(
            terminal.has_prompt(),
            "{how}: Ctrl+C did not end the wait: {}",
            terminal.screen()
        );
        for file in ["pid", "ticks", "ints"] {
            let _ = std::fs::remove_file(server.0.with_extension(file));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A script can be handed more than its stdio, as with `make`'s jobserver or `<(...)`.
#[test]
fn a_file_nub_was_given_reaches_the_script() {
    let dir = project("given");
    let manifest = r#"{"name":"app","scripts":{"show":"cat <&9"}}"#;
    std::fs::write(dir.join("package.json"), manifest).unwrap();
    std::fs::write(dir.join("given"), "from file 9").unwrap();
    let output = command("bash", &dir)
        .args(["-c", "./nub run show 9<given"])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("from file 9"), "{output:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The other half of the rule above. macOS does not tell a key from another process's
/// signal.
#[cfg(target_os = "linux")]
#[test]
fn a_signal_sent_to_one_program_stays_there() {
    let dir = project("target");
    let [left, right] = ["left", "right"].map(|name| Server::new(&dir, name));
    let mut terminal = Terminal::open(&dir);
    terminal.press("./nub run -r --parallel go left\n");
    if within(PATIENCE, || left.len("pid") > 0) {
        terminal.press("\n");
    }
    let both_run = left.runs() && right.runs();
    assert!(both_run, "never started: {}", terminal.screen());

    let pid = std::fs::read_to_string(left.0.with_extension("pid")).unwrap();
    // SAFETY: the group of a program that is still running.
    unsafe { libc::killpg(libc::getpgid(pid.parse().unwrap()), libc::SIGINT) };
    assert!(left.stops(), "the program ignored its own SIGINT");
    assert!(right.runs(), "the other program stopped too");
    assert_eq!(right.len("ints"), 0, "SIGINTs for the other program");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Bash carries on after a command that exits with 130, and stops after one that died
/// of Ctrl+C if it got the key too.
#[test]
fn ctrl_c_ends_the_script_that_runs_nub() {
    let dir = project("script");
    each_launch("idle", |how, command, row| {
        // `node --watch` ends with a success on Ctrl+C.
        if how == "nub watch" {
            return;
        }
        for reads in [false, true] {
            let name = format!("{row}-{reads}");
            let how = format!("{how}, reads the terminal: {reads}");
            let (server, script) = (Server::new(&dir, &name), format!("{name}.sh"));
            let text = format!("{command} \"$@\"\ntouch {name}.next\n");
            std::fs::write(dir.join(&script), text).unwrap();
            let mut terminal = Terminal::open(&dir);
            let started = terminal.start(&format!("bash {script}"), &server, reads);
            assert!(started, "{how} never started: {}", terminal.screen());
            terminal.press("\x03");
            assert!(terminal.has_prompt(), "{how}: {}", terminal.screen());
            assert!(server.stops(), "{how}: the program outlived Ctrl+C");
            let next = dir.join(format!("{name}.next"));
            assert!(!next.exists(), "{how}: the script went on");
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The program that died of Ctrl+C decides, also when another one shuts down cleanly after
/// it.
#[test]
fn ctrl_c_ends_the_script_that_runs_several_programs() {
    let dir = project("several");
    std::fs::write(dir.join("tidy.js"), SERVER.replace("exit(7)", "exit(0)")).unwrap();
    for (package, program) in [("left", "idle"), ("right", "tidy")] {
        let script = format!("exec node ../../{program}.js {package}");
        let manifest = format!(r#"{{"name":"{package}","scripts":{{"go":"{script}"}}}}"#);
        std::fs::write(
            dir.join(format!("packages/{package}/package.json")),
            manifest,
        )
        .unwrap();
    }
    let script = "./nub run -r --parallel go\ntouch next\n";
    std::fs::write(dir.join("both.sh"), script).unwrap();
    let servers = ["left", "right"].map(|name| Server::new(&dir, name));
    let mut terminal = Terminal::open(&dir);
    terminal.press("bash both.sh\n");
    let all_run = servers.iter().all(Server::runs);
    assert!(all_run, "never started: {}", terminal.screen());
    terminal.press("\x03");
    assert!(terminal.has_prompt(), "{}", terminal.screen());
    assert!(servers.iter().all(Server::stops), "one outlived Ctrl+C");
    assert_eq!(servers[1].len("ints"), 1, "SIGINTs for the clean one");
    assert!(!dir.join("next").exists(), "the script went on");
    let _ = std::fs::remove_dir_all(&dir);
}

/// npm and pnpm go on too: a program that shuts down cleanly on Ctrl+C has succeeded.
#[test]
fn a_handled_ctrl_c_is_followed_by_the_post_script() {
    let dir = project("post");
    std::fs::write(dir.join("tidy.js"), SERVER.replace("exit(7)", "exit(0)")).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","scripts":{"serve":"exec node tidy.js server","postserve":"touch post"}}"#,
    )
    .unwrap();
    let server = Server::new(&dir, "server");
    let mut terminal = Terminal::open(&dir);
    terminal.press("./nub run serve\n");
    assert!(server.runs(), "never started: {}", terminal.screen());
    terminal.press("\x03");
    assert!(terminal.has_prompt(), "{}", terminal.screen());
    assert!(server.stops(), "the program outlived Ctrl+C");
    assert!(dir.join("post").exists(), "postserve did not run");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without a terminal: a process manager signals nub alone, and a test runner's
/// teardown kills it outright, which nub cannot pass on.
#[test]
fn stopping_nub_stops_the_program() {
    let dir = project("kill");
    for (signal, name) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGKILL, "SIGKILL")] {
        each_launch("server", |how, line, row| {
            let server = Server::new(&dir, &format!("{row}-{name}"));
            let mut nub = command("sh", &dir)
                .args(["-c", &format!("exec {line} {row}-{name}")])
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
            assert!(server.runs(), "{how} never started");
            // SAFETY: a child this test has not reaped.
            unsafe { libc::kill(nub.id() as i32, signal) };
            nub.wait().unwrap();
            assert!(server.stops(), "{how}: still running after {name}");
        });
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Nub has the signal to itself then: the script is over, and what it left in the
/// background keeps nub reading its output, for good if that ignores the signal. It is
/// not Ctrl+C here, which a test run started in the background ignores as well.
#[test]
fn a_signal_after_a_program_has_ended_ends_the_run() {
    let dir = project("ended");
    for (package, script, after) in [
        (
            "left",
            "(trap '' USR1; exec sleep 60) & echo >../../$ROW",
            "",
        ),
        (
            "right",
            "echo >../../$ROW.next; exec sleep 60",
            r#","dependencies":{"left":"*"}"#,
        ),
    ] {
        let manifest = format!(r#"{{"name":"{package}","scripts":{{"go":"{script}"}}{after}}}"#);
        let file = dir.join(format!("packages/{package}/package.json"));
        std::fs::write(file, manifest).unwrap();
    }
    for (signal, row) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGUSR1, "SIGUSR1")] {
        let mut nub = command("./nub", &dir)
            .args(["run", "-r", "go"])
            .env("ROW", row)
            .spawn()
            .unwrap();
        let began = within(PATIENCE, || dir.join(row).exists());
        assert!(began, "{row}: never started");
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: a child this test has not reaped.
        unsafe { libc::kill(nub.id() as i32, signal) };
        let ended = within(PATIENCE, || nub.try_wait().unwrap().is_some());
        // Does nothing to one that ended.
        let _ = nub.kill();
        assert!(ended, "{row}: the run waited for the background program");
        let next = dir.join(format!("{row}.next"));
        assert!(!next.exists(), "{row}: the next script started");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same as a container's first process, which the kernel does not let die of a signal
/// of its own.
#[cfg(target_os = "linux")]
#[test]
fn a_signal_ends_the_run_of_a_containers_first_process() {
    let dir = project("first");
    for (package, script, after) in [
        ("left", "(sleep 0.3; kill -TERM 1) & echo >../../began", ""),
        (
            "right",
            "echo >../../next",
            r#","dependencies":{"left":"*"}"#,
        ),
    ] {
        let manifest = format!(r#"{{"name":"{package}","scripts":{{"go":"{script}"}}{after}}}"#);
        let file = dir.join(format!("packages/{package}/package.json"));
        std::fs::write(file, manifest).unwrap();
    }
    // SAFETY: neither can fail.
    let (user, group) = unsafe { (libc::getuid(), libc::getgid()) };
    let as_first = [
        "unshare --user --map-root-user --pid --fork --mount-proc".to_string(),
        format!(
            "sudo -n --preserve-env unshare --pid --fork --mount-proc \
             setpriv --reuid={user} --regid={group} --clear-groups"
        ),
    ];
    let start = |prefix: &str| {
        let mut words = prefix.split_whitespace();
        let mut first = command(words.next().unwrap(), &dir);
        first.args(words).arg("env");
        // sudo has a search path and a home of its own.
        let home = command("", &dir);
        let home = home.get_envs().filter_map(|(k, v)| Some((k, v?)));
        let path = std::env::var_os("PATH").unwrap_or_default();
        for (name, value) in home.chain([("PATH".as_ref(), path.as_os_str())]) {
            let mut pair = name.to_os_string();
            pair.push("=");
            pair.push(value);
            first.arg(pair);
        }
        first
    };
    let works = |prefix: &&String| {
        let output = start(prefix).arg("true").output();
        output.is_ok_and(|o| o.status.success())
    };
    let Some(prefix) = as_first.iter().find(works) else {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "no way in CI");
        return eprintln!("skipped: no pid namespace on this host");
    };
    let output = start(prefix)
        .args(["./nub", "run", "-r", "go"])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&output.stderr);
    assert!(dir.join("began").exists(), "never started: {shown}");
    assert!(!dir.join("next").exists(), "the next script started");
    assert_eq!(output.status.code(), Some(128 + libc::SIGTERM), "{shown}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `nohup` starts a program that way, and every one of the script's has to stay so.
#[test]
fn a_signal_nub_was_started_to_ignore_stays_ignored() {
    let dir = project("ignore");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","scripts":{"pregone":"kill -HUP $$; echo >pre","gone":"kill -HUP $$; echo >main"}}"#,
    )
    .unwrap();
    let status = command("sh", &dir)
        .args(["-c", "trap '' HUP; exec ./nub run gone"])
        .status()
        .unwrap();
    assert!(dir.join("pre").exists(), "the first program died: {status}");
    assert!(dir.join("main").exists(), "the second one died: {status}");
    let _ = std::fs::remove_dir_all(&dir);
}
