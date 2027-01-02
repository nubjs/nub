//! The shims of `nub pm shim` and `nub node shim` follow the nub binary they come from,
//! whoever updates it.
//!
//! The newer "nub" is this test program: it runs everywhere, and it lists its tests when
//! asked, which nub doesn't.

mod scratch;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aube_util::fs_atomic::{rename_with_retry, sibling_tempdir};

const THIS_TEST: &str = "the_first_command_after_an_update_is_the_new_version";

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn shim(name: &str) -> PathBuf {
    let leaf = if name == "node" { "node-shim" } else { "shims" };
    let data = scratch::home().join(".local").join("share");
    data.join("nub").join(leaf).join(exe(name))
}

/// Put `program` at `path` in one step, as a package manager does.
fn put(program: &Path, path: &Path, written: SystemTime) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let staged = path.with_extension("staged");
    nub_core::test_support::copy_executable(program, &staged);
    // Windows asks for a handle that can write, and Unix doesn't.
    let mut open = fs::File::options();
    let file = open.read(true).write(cfg!(windows)).open(&staged).unwrap();
    file.set_modified(written).unwrap();
    drop(file);
    // As `nub upgrade` does it, because a scanner can hold a program that just ran or was
    // just written. Windows says so when the old one is moved, and `rename_with_retry` waits.
    // When it is replaced, the error is "access denied", which can also mean never.
    if cfg!(windows) && path.exists() {
        rename_with_retry(path, &sibling_tempdir(path)).unwrap();
    }
    rename_with_retry(&staged, path).unwrap();
}

/// An installed nub with both kinds of shims.
fn install() -> PathBuf {
    let nub = scratch::dir().join("app").join(exe("nub"));
    let written = SystemTime::now() - Duration::from_secs(7200);
    put(&scratch::nub_binary(), &nub, written);
    for kind in ["pm", "node"] {
        run(scratch::command(&nub).args([kind, "shim", "--no-modify-path"]));
    }
    nub
}

fn run(command: &mut std::process::Command) -> String {
    let out = command.output().unwrap();
    let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{command:?}\n{stdout}\n{stderr}");
    stdout
}

/// Whether `shim` is `program`, which its size tells.
fn is(shim: &Path, program: &Path) -> bool {
    let size = |path: &Path| path.metadata().unwrap().len();
    size(shim) == size(program)
}

#[test]
fn the_first_command_after_an_update_is_the_new_version() {
    let nub = install();
    rename_with_retry(&shim("yarn"), &scratch::dir().join("yarn")).unwrap();

    let newer = std::env::current_exe().unwrap();
    put(&newer, &nub, SystemTime::now() - Duration::from_secs(3600));
    for name in ["pnpm", "node"] {
        let said = run(scratch::command(shim(name)).arg("--list"));
        assert!(
            said.contains(THIS_TEST),
            "{name} still is the old one: {said}"
        );
    }
    assert!(is(&shim("npx"), &newer), "one start is for all");
    assert!(!shim("yarn").exists(), "it was taken out");

    // On Windows, the shim that ran had to be moved aside, and goes with the next update.
    let older = scratch::nub_binary();
    for name in ["pnpm", "node"] {
        let mut command = scratch::command(&older);
        command.args([
            if name == "node" { "node" } else { "pm" },
            "shim",
            "--no-modify-path",
        ]);
        run(&mut command);
        let shim = shim(name);
        let files = fs::read_dir(shim.parent().unwrap()).unwrap();
        let left = files
            .flatten()
            .filter(|file| file.path().extension() == Some("old".as_ref()));
        assert_eq!(left.count(), 0, "{name}");
    }
}

/// npm writes the binary in place. The next start after it is done takes the update.
#[test]
fn a_binary_that_was_written_just_now_is_left_alone() {
    let nub = install();
    let newer = std::env::current_exe().unwrap();
    // A clock ahead of this one, so that a slow machine doesn't outlast the wait.
    put(&newer, &nub, SystemTime::now() + Duration::from_secs(3600));
    let mut old = scratch::command(shim("pnpm"));
    let said = run(old.env("__NUB_ARGV0", "nub").arg("--version"));
    assert!(said.contains(env!("CARGO_PKG_VERSION")), "{said}");
}

/// The shims of a version that kept no record, or of a nub that is installed elsewhere.
#[test]
fn an_installer_and_the_npm_launcher_link_shims_of_any_origin() {
    let nub = install();
    let older = std::env::current_exe().unwrap();
    for asked in ["by a verb", "by a variable"] {
        for name in ["pnpm", "node"] {
            let shim = shim(name);
            fs::remove_file(shim.with_file_name(".nub-binary")).unwrap();
            put(&older, &shim, SystemTime::now());
        }
        let mut command = scratch::command(&nub);
        match asked {
            "by a verb" => command.arg("__renew-shims"),
            _ => command.env("__NUB_RENEW_SHIMS", "1").arg("--version"),
        };
        run(&mut command);
        for name in ["pnpm", "node"] {
            assert!(is(&shim(name), &nub), "{name}, asked {asked}");
        }
    }
}
