//! The host guard and the profile rules, end to end through the built binary.
//!
//! Every location a test here could write to is a scratch directory: the temp
//! dir, or, for the "persistent" home the guard must refuse, a directory under
//! `CARGO_TARGET_TMPDIR` (outside temp, but inside the build's target dir and
//! never a real user location). No test needs the network: a refused download
//! is refused before any connection, and the one that is let through names a
//! host that cannot resolve.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

fn fresh(base: &Path, tag: &str) -> PathBuf {
    let dir = base.join(format!("nub-host-guard-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A stand-in for a real home: outside temp, so the guard treats it as
/// persistent, yet inside the build's target directory.
fn persistent_root(tag: &str) -> PathBuf {
    let root = fresh(Path::new(env!("CARGO_TARGET_TMPDIR")), tag);
    assert!(
        !aube_util::host_guard::is_inside_temp(&root),
        "{} is inside the temp dir, so it cannot stand in for a persistent home",
        root.display()
    );
    root
}

fn temp_root(tag: &str) -> PathBuf {
    fresh(&std::env::temp_dir(), tag)
}

/// nub with HOME at `home`, every data directory under `data`, a zsh `SHELL`,
/// and no marker naming the host disposable (GitHub Actions' included), so the
/// child sees a developer machine even on a CI runner.
fn nub(cwd: &Path, home: &Path, data: &Path) -> Command {
    let mut cmd = Command::new(nub_binary());
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("SHELL", "/bin/zsh")
        .env("XDG_DATA_HOME", data.join("data"))
        .env("XDG_CACHE_HOME", data.join("cache"))
        .env("XDG_CONFIG_HOME", data.join("config"))
        .env("XDG_STATE_HOME", data.join("state"))
        .env("LOCALAPPDATA", data.join("local"))
        .env_remove("ZDOTDIR")
        .env_remove("XDG_BIN_HOME")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("__NUB_DISPOSABLE_HOST");
    cmd
}

fn run(cmd: &mut Command) -> (Option<i32>, String) {
    let Output { status, stderr, .. } = cmd.output().expect("failed to spawn nub");
    (status.code(), String::from_utf8_lossy(&stderr).into_owned())
}

/// A project whose only dependency is a tarball URL on a host that cannot
/// resolve, with retries off so a fetch that is let through fails at once.
/// A project whose one dependency is a remote tarball, which `install` has to
/// download to resolve. (`add` would stop earlier, at its package-age check.)
fn tarball_project(tag: &str) -> PathBuf {
    let dir = temp_root(tag);
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"host-guard-fetch","version":"1.0.0","dependencies":{"probe":"https://registry.invalid/probe/-/probe-1.0.0.tgz"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join(".npmrc"), "fetch-retries=0\n").unwrap();
    dir
}

#[test]
fn a_shim_install_into_a_persistent_home_is_refused() {
    let root = persistent_root("pm-shim");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (code, stderr) = run(nub(&root, &home, &root).args(["pm", "shim"]));
    assert_ne!(code, Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("refusing to change the shim directory"),
        "stderr: {stderr}"
    );
    for profile in [".zshrc", ".zshenv"] {
        assert!(!home.join(profile).exists(), "{profile} was written");
    }
    assert!(
        !root.join("data").join("nub").join("shims").exists(),
        "a shim was linked into the persistent data dir"
    );
}

/// The incident shape: data directories in a scratch dir, HOME left alone. The
/// packages install into the scratch dir; the profiles under HOME stay untouched
/// and the PATH line is printed for the session instead.
#[cfg(unix)]
#[test]
fn a_global_install_with_scratch_data_dirs_leaves_the_profiles_alone() {
    let home = persistent_root("global-add").join("home");
    std::fs::create_dir_all(&home).unwrap();
    let scratch = temp_root("global-add");
    let pkg = scratch.join("pkg");
    std::fs::create_dir_all(pkg.join("bin")).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{"name":"host-guard-probe","version":"1.0.0","bin":{"host-guard-probe":"bin/probe.js"}}"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("bin/probe.js"),
        "#!/usr/bin/env node\nconsole.log('probe')\n",
    )
    .unwrap();
    let spec = format!("file:{}", pkg.display());
    let (code, stderr) = run(nub(&scratch, &home, &scratch).args(["add", "-g", &spec]));
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("is in the temporary directory, so it was not added to a shell profile"),
        "stderr: {stderr}"
    );
    for profile in [".zshrc", ".zshenv"] {
        assert!(!home.join(profile).exists(), "{profile} was written");
    }
    assert!(
        scratch.join("bin").join("host-guard-probe").exists(),
        "the bin was not linked into the scratch bin dir; stderr: {stderr}"
    );
}

/// A tarball download is refused off disposable hosts, and the builder's marker
/// lifts that everywhere but macOS, where only CI runners are disposable. The
/// two runs differ only in the marker, so the refusal in the first one is also
/// what proves the second reached the download.
#[test]
fn a_package_download_is_refused_unless_the_host_is_disposable() {
    let dir = tarball_project("fetch");
    let (code, stderr) = run(nub(&dir, &dir.join("home"), &dir).arg("install"));
    assert_ne!(code, Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("refusing to download a package tarball"),
        "stderr: {stderr}"
    );

    let (code, stderr) = run(nub(&dir, &dir.join("home"), &dir)
        .env("__NUB_DISPOSABLE_HOST", "1")
        .arg("install"));
    assert_ne!(code, Some(0), "the host does not resolve; stderr: {stderr}");
    assert_eq!(
        stderr.contains("refusing to download"),
        cfg!(target_os = "macos"),
        "stderr: {stderr}"
    );
}
