//! On Windows nub cannot `exec` Node, so nub and the program it runs are separate
//! processes that have to behave as one: killing nub ends the program, Ctrl+C is
//! the program's to handle, and what a script leaves running in the background
//! stays running. The Unix half of the same contract is `one_process_unix.rs`.
//!
//! Ctrl+Break stands in for Ctrl+C throughout. nub treats them alike, and it is
//! the only one Windows can send to a single process group, so it reaches the nub
//! under test and not the test runner's own console.

#![cfg(windows)]

mod scratch;

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Console::{
    AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent, GetConsoleWindow,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS, OpenProcess,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

/// Reports its pid in `<name>.pid`. On Ctrl+Break it shuts down the way a server
/// does, through the event loop, then leaves `<name>.closed` and exits 7. As
/// `bin` it also leaves a detached helper running, as a build daemon does.
const SERVER: &str = r#"const fs = require("fs");
const name = process.argv[2];
process.on("SIGBREAK", () => setTimeout(() => {
  fs.writeFileSync(`${name}.closed`, "");
  process.exit(7);
}, 500));
setTimeout(() => {}, 120000);
if (name === "bin") {
  const helper = "setTimeout(process.exit, 60000);" +
    "setInterval(() => fs.existsSync(process.argv[1]) || process.exit(), 100)";
  require("child_process").spawn(process.execPath, ["-e", helper, __filename],
    { detached: true, stdio: "ignore", cwd: require("os").tmpdir() }).unref();
}
fs.writeFileSync(`${name}.pid`, String(process.pid));
"#;

/// Puts a server in the background and returns once it is up, as a script that
/// starts a daemon does.
const DAEMONIZE: &str = r#"const fs = require("fs");
require("child_process")
  .spawn(process.execPath, ["server.js", "daemon"], { detached: true, stdio: "ignore" })
  .unref();
const poll = setInterval(() => fs.existsSync("daemon.pid") && clearInterval(poll), 50);
"#;

/// The `.cmd` nub writes for a dependency's bin.
const CMD_SHIM: &str = "@SETLOCAL\r\n\
    @GOTO start\r\n\
    :find_dp0\r\n\
    @SET \"dp0=%~dp0\"\r\n\
    @EXIT /B\r\n\
    :start\r\n\
    @CALL :find_dp0\r\n\
    @IF EXIST \"%dp0%\\node.exe\" (SET _prog=\"%dp0%\\node.exe\") \
    ELSE (SET _prog=node& SET PATHEXT=%PATHEXT:;.JS;=;%)\r\n\
    @SET \"dp0=\" & SET \"_prog=\" & %_prog% \"%dp0%\\..\\..\\server.js\" %*\r\n";

/// `STATUS_CONTROL_C_EXIT`, what Windows reports for a process Ctrl+C ended.
const CTRL_C_EXIT: i32 = 0xC000013A_u32 as i32;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn write(path: PathBuf, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn project(name: &str, scripts: &str) -> PathBuf {
    let dir = scratch::dir().join(format!("nub-one-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    write(
        dir.join("package.json"),
        &format!(
            r#"{{"name":"app","version":"1.0.0","workspaces":["packages/*"],"scripts":{scripts}}}"#
        ),
    );
    write(dir.join("server.js"), SERVER);
    dir
}

fn nub(exe: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut command = scratch::command(exe);
    command
        .args(args)
        .current_dir(dir)
        .env("NUB_SELF_SHIM", "0")
        // Open and silent, as a terminal is, so a prompt nobody answers hangs.
        .stdin(Stdio::piped());
    command
}

/// The same server, started each way a Windows user can reach it. Every entry puts
/// different processes between the one that gets killed and Node.
fn launches(dir: &Path) -> Vec<(&'static str, Command)> {
    write(dir.join("node_modules/.bin/serve"), "#!/bin/sh\n");
    write(dir.join("node_modules/.bin/serve.cmd"), CMD_SHIM);

    // As `npm i -g @nubjs/nub` lays it out, with the release zip's `nubx.exe` stub
    // beside the binary.
    let npm = dir.join("node_modules/@nubjs/nub");
    let source = repo().join("npm/nub");
    for file in ["package.json", "platform.js", "bin/nub", "bin/launch.js"] {
        write(
            npm.join(file),
            &std::fs::read_to_string(source.join(file)).unwrap(),
        );
    }
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let bin = dir.join(format!("node_modules/@nubjs/nub-win32-{arch}/bin"));
    std::fs::create_dir_all(&bin).unwrap();
    nub_core::test_support::copy_executable(&scratch::nub_binary(), &bin.join("nub.exe"));
    let built = scratch::command("rustc")
        .args(["--edition", "2024", "-o"])
        .arg(bin.join("nubx.exe"))
        .arg(repo().join("crates/nub-alias/src/main.rs"))
        .status()
        .expect("run rustc");
    assert!(built.success(), "the nubx.exe stub did not compile");

    let exe = &scratch::nub_binary();
    let launcher = npm.join("bin/nub");
    vec![
        ("nub <file>", nub(exe, dir, &["server.js", "file"])),
        ("nub run", nub(exe, dir, &["run", "serve"])),
        (
            "nubx.exe",
            nub(&bin.join("nubx.exe"), dir, &["serve", "bin"]),
        ),
        // The engine's own launch path, which a tool fetched for one run shares.
        ("nub dlx", nub(exe, dir, &["dlx", "serve", "dlx"])),
        (
            "the npm launcher",
            nub(
                Path::new("node"),
                dir,
                &[launcher.to_str().unwrap(), "server.js", "npm"],
            ),
        ),
    ]
}

/// The name each of [`launches`] gives its server, in order.
const SERVERS: [&str; 5] = ["file", "script", "bin", "dlx", "npm"];

/// A program known by the pid it reported. The open handle keeps that pid from
/// being reused, and dropping it ends the program, so a failure leaks nothing.
struct Program(OwnedHandle);

impl Program {
    fn reported_in(file: PathBuf) -> Self {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let pid = std::fs::read_to_string(&file).unwrap_or_default();
            if let Ok(pid) = pid.parse::<u32>() {
                // SAFETY: plain call; the handle is checked before it is owned.
                let handle =
                    unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
                assert!(!handle.is_null(), "{pid} was gone before the test began");
                // SAFETY: a fresh handle nothing else owns.
                return Self(unsafe { OwnedHandle::from_raw_handle(handle) });
            }
            assert!(Instant::now() < deadline, "no pid in {}", file.display());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn exits_within(&self, limit: Duration) -> bool {
        // SAFETY: the handle is live.
        unsafe {
            WaitForSingleObject(self.0.as_raw_handle(), limit.as_millis() as u32) == WAIT_OBJECT_0
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        // SAFETY: the handle is live; a program that already exited is an error to ignore.
        unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    }
}

fn ctrl_break(leader: &Child) {
    // SAFETY: plain call.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, leader.id()) };
    assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
}

/// Wait without hanging the suite when nub never comes back.
fn exit_code(mut child: Child, what: &str) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code().unwrap();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("{what}: nub was still running 30s later");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn killing_nub_ends_the_program_it_runs() {
    let dir = project("kill", r#"{"serve":"node server.js script"}"#);
    for ((how, mut command), name) in launches(&dir).into_iter().zip(SERVERS) {
        let mut leader = command.spawn().unwrap();
        let program = Program::reported_in(dir.join(format!("{name}.pid")));
        leader.kill().unwrap();
        leader.wait().unwrap();
        assert!(
            program.exits_within(Duration::from_secs(10)),
            "{how}: Node kept running after nub was killed"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_interrupted_program_finishes_shutting_down() {
    let dir = project("break", r#"{"serve":"node server.js script"}"#);
    for ((how, mut command), name) in launches(&dir).into_iter().zip(SERVERS) {
        let leader = command
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .unwrap();
        let program = Program::reported_in(dir.join(format!("{name}.pid")));
        ctrl_break(&leader);
        let code = exit_code(leader, how);
        assert!(
            program.exits_within(Duration::from_secs(10)),
            "{how}: Node outlived the interrupt"
        );
        assert!(
            dir.join(format!("{name}.closed")).exists(),
            "{how}: Node was ended partway through its shutdown (nub exited {code})"
        );
        // Behind a `.cmd` the program's status can be lost to `cmd`'s "Terminate
        // batch job (Y/N)?", which nub does not wait for.
        let expected: &[i32] = match name {
            "bin" | "dlx" => &[7, CTRL_C_EXIT],
            _ => &[7],
        };
        assert!(expected.contains(&code), "{how}: nub exited {code}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_interrupt_stops_a_recursive_run() {
    let dir = project("recursive", "{}");
    write(
        dir.join("packages/a/package.json"),
        r#"{"name":"a","version":"1.0.0","scripts":{"go":"node ../../server.js a"}}"#,
    );
    write(
        dir.join("packages/b/package.json"),
        r#"{"name":"b","version":"1.0.0","dependencies":{"a":"workspace:*"},"scripts":{"go":"node -e \"fs.writeFileSync('ran','')\""}}"#,
    );
    let leader = nub(
        &scratch::nub_binary(),
        &dir,
        &[
            "run",
            "-r",
            "--no-bail",
            "--workspace-concurrency",
            "1",
            "go",
        ],
    )
    .creation_flags(CREATE_NEW_PROCESS_GROUP)
    .spawn()
    .unwrap();
    let program = Program::reported_in(dir.join("packages/a/a.pid"));
    ctrl_break(&leader);
    let code = exit_code(leader, "nub run -r");
    assert!(program.exits_within(Duration::from_secs(10)));
    assert!(
        !dir.join("packages/b/ran").exists(),
        "nub went on to the next package after the interrupt (exit {code})"
    );
    assert_eq!(code, CTRL_C_EXIT, "an interrupted run must say so");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Under plain Node, `spawn` with `detached` opens no window for a console program.
#[test]
fn a_program_gets_no_console_window_when_nub_has_no_console() {
    const PROBED: &str = "CONSOLE_WINDOW_OF";
    if let Ok(pid) = std::env::var(PROBED) {
        // SAFETY: plain calls. This process is only here to change consoles.
        let window = unsafe {
            FreeConsole();
            AttachConsole(pid.parse().unwrap()) != 0 && !GetConsoleWindow().is_null()
        };
        std::process::exit(window.into());
    }
    let has_window = |pid_file: &str, dir: &Path| {
        let _program = Program::reported_in(dir.join(pid_file));
        let probe = scratch::command(std::env::current_exe().unwrap())
            .args(["a_program_gets_no_console_window", "--nocapture"])
            .env(PROBED, std::fs::read_to_string(dir.join(pid_file)).unwrap())
            .status()
            .unwrap();
        probe.code() == Some(1)
    };

    let dir = project("console", r#"{"serve":"node server.js script"}"#);
    for ((how, mut command), name) in launches(&dir).into_iter().zip(SERVERS) {
        // Node starts nub there, and opens the window itself.
        if name == "npm" {
            continue;
        }
        let leader = command.creation_flags(DETACHED_PROCESS).spawn().unwrap();
        assert!(!has_window(&format!("{name}.pid"), &dir), "{how}");
        exit_code(leader, how);
    }
    let leader = nub(&scratch::nub_binary(), &dir, &["server.js", "seen"])
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .unwrap();
    assert!(has_window("seen.pid", &dir), "the probe sees no window");
    exit_code(leader, "nub in a console of its own");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_program_left_in_the_background_outlives_nub() {
    let dir = project("daemon", r#"{"up":"node daemonize.js"}"#);
    write(dir.join("daemonize.js"), DAEMONIZE);
    let leader = nub(&scratch::nub_binary(), &dir, &["run", "up"])
        .spawn()
        .unwrap();
    let daemon = Program::reported_in(dir.join("daemon.pid"));
    assert_eq!(exit_code(leader, "nub run up"), 0);
    assert!(
        !daemon.exits_within(Duration::from_secs(2)),
        "nub's normal exit ended a program the script left running on purpose"
    );
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}
