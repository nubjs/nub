//! Orphan-regression for #480: SIGKILL of the nub process GROUP must not orphan the
//! workload. Nub plants a watcher process inside the workload's own process group
//! (`Watcher` in `unix_child.rs`) that tears the group down when nub's end of a pipe
//! closes. These tests exercise the three halves of that contract: the kill path, the
//! no-leak normal path, and the disarm (don't kill deliberate survivors) path.
//! `one_process_unix.rs` covers a kill of nub alone for every way it starts a program.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

fn write_fixture(dir: &Path, script: &str) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        format!(r#"{{"name":"f","version":"1.0.0","scripts":{{"serve":"{script}"}}}}"#),
    )
    .unwrap();
}

/// Spawn `nub run serve` in the fixture as its OWN process-group leader (the
/// supervised topology from #480) and return the handle.
fn spawn_nub_run(dir: &Path) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(nub_binary());
    cmd.args(["run", "serve"])
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setpgid(0, 0) between fork and exec is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    cmd.spawn().expect("spawn nub run")
}

/// Poll `path` for a pid written by the script (bounded).
fn read_pid(path: &Path) -> i32 {
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(path)
            && let Ok(pid) = s.trim().parse::<i32>()
        {
            return pid;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("script never wrote its pid to {}", path.display());
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The #480 repro: SIGKILL the whole nub GROUP (which nub never sees) → the watcher must tear the workload down
/// within a grace window instead of leaving it running under PID 1.
#[test]
fn sigkill_on_nub_group_terminates_the_script_child() {
    let dir = std::env::temp_dir().join(format!("nub-pdw-kill-{}", std::process::id()));
    // `$$` is the sh pid; `exec sleep` replaces sh in-place, so child.pid names
    // the surviving sleeper (the workload group's leader).
    write_fixture(&dir, "echo $$ > child.pid && exec sleep 30");
    let mut nub = spawn_nub_run(&dir);
    let child_pid = read_pid(&dir.join("child.pid"));
    assert!(alive(child_pid), "sleeper must be alive before the kill");

    // SIGKILL the entire nub process group — the unforwardable supervisor path.
    unsafe { libc::kill(-(nub.id() as i32), libc::SIGKILL) };
    let _ = nub.wait();

    let mut died = false;
    for _ in 0..50 {
        if !alive(child_pid) {
            died = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !died {
        // Never leak a 30s sleeper into the test environment on failure.
        unsafe { libc::kill(child_pid, libc::SIGKILL) };
    }
    assert!(
        died,
        "script child (pid {child_pid}) survived SIGKILL of the nub group — \
         group-reaper backstop missing"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Normal completion must not leak a watcher: the guard disarms and reaps it
/// before nub exits.
#[test]
fn normal_exit_leaves_no_watcher_process() {
    let dir = std::env::temp_dir().join(format!("nub-pdw-clean-{}", std::process::id()));
    write_fixture(&dir, "echo $$ > child.pid");
    let mut nub = spawn_nub_run(&dir);
    let status = nub.wait().expect("wait nub");
    assert!(status.success(), "nub run must succeed");

    let child_pid = read_pid(&dir.join("child.pid"));
    assert!(
        !alive(-child_pid),
        "something still runs in the exited child's group {child_pid}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The disarm half of the contract: a background process the script
/// DELIBERATELY leaves behind survives nub's normal exit, exactly as it would
/// under plain sh/node — the watcher must stand down, not sweep the group.
#[test]
fn deliberate_background_survivor_outlives_normal_exit() {
    let dir = std::env::temp_dir().join(format!("nub-pdw-bg-{}", std::process::id()));
    // The backgrounded sleeper stays in the script's process group; sh writes
    // its pid and exits, then nub exits normally.
    write_fixture(&dir, "sleep 30 & echo $! > survivor.pid");
    let mut nub = spawn_nub_run(&dir);
    let status = nub.wait().expect("wait nub");
    assert!(status.success(), "nub run must succeed");

    let survivor = read_pid(&dir.join("survivor.pid"));
    // Give a mis-armed watcher's SIGTERM time to land before asserting.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let survived = alive(survivor);
    unsafe { libc::kill(survivor, libc::SIGKILL) }; // always reap the sleeper
    assert!(
        survived,
        "deliberate background survivor (pid {survivor}) was killed on nub's \
         normal exit — the watcher failed to disarm"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spawn `nub watch <file>` as its own process-group leader, mirroring
/// [`spawn_nub_run`]'s topology.
fn spawn_nub_watch(dir: &Path, file: &str) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(nub_binary());
    cmd.args(["watch", file])
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setpgid(0, 0) between fork and exec is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    cmd.spawn().expect("spawn nub watch")
}

/// The watch-path twin of [`sigkill_on_nub_group_terminates_the_script_child`],
/// and a regression for the leak it did not cover.
///
/// `run_watch` was the one long-lived spawn in nub that called `Command::status()`
/// directly, so its `node --watch` supervisor was never placed in nub's process
/// group and never covered by the #480 reaper. That matters more here than
/// anywhere else: `node --watch` is designed never to exit, so a leader death left
/// it — and the grandchild it supervises — running under PID 1 forever, each
/// holding an fsevents watch on a source tree. They accumulated monotonically;
/// 99 such orphans were found on one dev host, the oldest 17 hours old.
#[test]
fn sigkill_on_nub_group_terminates_the_watched_node() {
    let dir = std::env::temp_dir().join(format!("nub-pdw-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // The watched script records its own pid, then idles. `node --watch` keeps
    // supervising it after it exits, which is precisely the process that leaked.
    std::fs::write(
        dir.join("w.js"),
        "require('fs').writeFileSync('child.pid', String(process.pid));\nsetTimeout(() => {}, 30000);\n",
    )
    .unwrap();

    let mut nub = spawn_nub_watch(&dir, "w.js");
    let child_pid = read_pid(&dir.join("child.pid"));
    assert!(
        alive(child_pid),
        "watched child must be alive before the kill"
    );

    // SIGKILL the nub LEADER ONLY — deliberately not the group.
    //
    // This distinction is the whole test. Killing the GROUP proves nothing here: on
    // the unfixed code the watched node INHERITS nub's process group, so a group
    // signal reaches it directly and the test passes without any reaper at all
    // (verified — that version passed against unfixed code). Once fixed, node is its
    // own group leader via `group_on_spawn`, so a group signal cannot reach it and
    // only the reaper can.
    //
    // Killing the leader alone is also the shape of the real leak: an agent session
    // or test harness dies, nub goes with it, and `node --watch` — which never exits
    // on its own — reparents to launchd and runs forever.
    unsafe { libc::kill(nub.id() as i32, libc::SIGKILL) };
    let _ = nub.wait();

    let mut died = false;
    for _ in 0..80 {
        if !alive(child_pid) {
            died = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !died {
        // Never leak a watcher into the test environment on failure.
        unsafe { libc::kill(child_pid, libc::SIGKILL) };
    }
    assert!(
        died,
        "watched node (pid {child_pid}) survived SIGKILL of the nub LEADER — \
         run_watch is bypassing the group reaper again, so a dying session leaks a \
         watcher that never exits on its own"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
