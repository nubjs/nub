//! Windows self-owned upgrade e2e — the cfg(windows) twin of cli.rs's
//! `self_owned_upgrade_runs_end_to_end_against_a_local_fake_release`, driving
//! the REAL binary as a child process so the one property no in-process test
//! can reach is exercised: the running, memory-mapped `nub.exe` swaps ITSELF
//! via the per-file rename dance (`swap_bin_files_windows`). Runs on the
//! windows-latest CI leg; entirely against `file://` fixtures through the
//! internal `NUB_RELEASE_BASE_URL` seam, so it touches no network.
//!
//! The fake release's `bin/nub.exe` is marker BYTES, not a real executable —
//! the upgrade renames it into place without ever running it, so the asserts
//! can distinguish old from new content unambiguously.

#![cfg(windows)]

mod scratch;

use std::path::{Path, PathBuf};

fn target_token() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "win32-arm64"
    } else {
        "win32-x64"
    }
}

/// `file:///C:/…` form curl accepts on Windows.
fn file_url(p: &Path) -> String {
    format!("file:///{}", p.display().to_string().replace('\\', "/"))
}

fn tmp(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-upgrade-win-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

const FAKE_VERSION: &str = "9.9.9";
const NEW_BYTES: &[u8] = b"NEW-NUB-RELEASE-BYTES";
/// `bin/` carries more than the two verbs: both builds of the Windows script shell
/// and the `nub compile` launcher template. Windows swaps per-FILE instead of
/// renaming the whole dir, so these only travel if the swap refreshes them
/// explicitly — hence stale-vs-new marker bytes rather than a presence check.
const NEW_SIDECAR_BYTES: &[u8] = b"NEW-NUB-SIDECAR-BYTES";
const STALE_SIDECAR_BYTES: &[u8] = b"STALE-NUB-SIDECAR-BYTES";

fn sidecar_names() -> [String; 3] {
    [
        "busybox.exe".to_string(),
        "busybox-unicode.exe".to_string(),
        format!("nub-launcher-{}.exe", target_token()),
    ]
}

/// Build the fake release channel: `<root>/v9.9.9/nub-<target>.zip` (containing
/// `bin/nub.exe` = `NEW_BYTES`) + its `.sha256` sidecar. The zip is created with
/// the same System32 bsdtar the upgrade extracts with (`-a` picks zip from the
/// suffix), so the fixture proves the round-trip through the real tooling.
fn make_fake_release(root: &Path) -> String {
    let archive_name = format!("nub-{}.zip", target_token());
    let version_dir = root.join(format!("v{FAKE_VERSION}"));
    std::fs::create_dir_all(&version_dir).unwrap();

    let build = tmp("zip-build");
    std::fs::create_dir_all(build.join("bin")).unwrap();
    std::fs::write(build.join("bin").join("nub.exe"), NEW_BYTES).unwrap();
    for name in sidecar_names() {
        std::fs::write(build.join("bin").join(name), NEW_SIDECAR_BYTES).unwrap();
    }
    let zip_path = version_dir.join(&archive_name);
    let status = scratch::command("tar")
        .args(["-a", "-c", "-f"])
        .arg(&zip_path)
        .arg("bin")
        .current_dir(&build)
        .status()
        .expect("tar.exe must exist on Windows >= 10 1803");
    assert!(status.success(), "creating the fixture zip failed");

    let digest = sha256_hex(&std::fs::read(&zip_path).unwrap());
    std::fs::write(
        version_dir.join(format!("{archive_name}.sha256")),
        format!("{digest}  {archive_name}\n"),
    )
    .unwrap();
    archive_name
}

/// A self-owned install the running binary recognizes: `<root>/.nub/bin` with
/// the REAL nub.exe (it must execute `upgrade` itself), the nubx.exe copy
/// install.ps1 creates, and the `.nub-receipt` marker.
fn make_selfowned_install(root: &Path) -> PathBuf {
    let install = root.join(".nub");
    let bin = install.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    nub_core::test_support::copy_executable(&scratch::nub_binary(), &bin.join("nub.exe"));
    nub_core::test_support::copy_executable(&scratch::nub_binary(), &bin.join("nubx.exe"));
    for name in sidecar_names() {
        std::fs::write(bin.join(name), STALE_SIDECAR_BYTES).unwrap();
    }
    std::fs::write(install.join(".nub-receipt"), "# nub self-managed install\n").unwrap();
    install
}

#[test]
fn selfowned_upgrade_swaps_the_running_exe_via_the_rename_dance() {
    let root = tmp("swap");
    let release_root = tmp("swap-rel");
    make_fake_release(&release_root);
    let install = make_selfowned_install(&root);
    let bin = install.join("bin");
    let old_bytes = std::fs::read(scratch::nub_binary()).unwrap();

    // A stale .old from a "previous" upgrade must not block the dance — the
    // pre-swap GC removes (or the rename replaces) it.
    std::fs::write(bin.join("nub.exe.old"), b"stale-old-leftover").unwrap();

    let out = scratch::command(bin.join("nub.exe"))
        .args(["upgrade", "--version", FAKE_VERSION])
        .env("NUB_RELEASE_BASE_URL", file_url(&release_root))
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "upgrade failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // The live nub.exe is the release's bytes; the pre-upgrade binary moved
    // aside to .old (deletion is impossible while it was executing); the nubx
    // copy was refreshed from the new binary.
    assert_eq!(std::fs::read(bin.join("nub.exe")).unwrap(), NEW_BYTES);
    assert_eq!(std::fs::read(bin.join("nub.exe.old")).unwrap(), old_bytes);
    assert_eq!(std::fs::read(bin.join("nubx.exe")).unwrap(), NEW_BYTES);
    for name in sidecar_names() {
        assert_eq!(
            std::fs::read(bin.join(&name)).unwrap(),
            NEW_SIDECAR_BYTES,
            "{name} still holds the pre-upgrade bytes — the swap dropped it, so a \
             `nub compile` (or Windows script shell) would run against a stale sidecar"
        );
    }
}

/// Another process holding the live `nub.exe` without delete sharing (an
/// antivirus or indexer scanning a freshly written binary) fails every rename of
/// it with a sharing violation until it lets go. The swap waits that out instead
/// of failing the upgrade, as the rename-dance test above once did on CI (#1248).
#[test]
fn selfowned_upgrade_waits_out_a_transient_lock_on_the_running_exe() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    const FILE_SHARE_READ: u32 = 0x1;

    let root = tmp("lock");
    let release_root = tmp("lock-rel");
    make_fake_release(&release_root);
    let install = make_selfowned_install(&root);
    let bin = install.join("bin");

    // Read sharing only: the exe still starts, but no rename of it can succeed
    // until this handle closes.
    let scanner = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(bin.join("nub.exe"))
        .unwrap();
    let mut child = scratch::command(bin.join("nub.exe"))
        .args(["upgrade", "--version", FAKE_VERSION])
        .env("NUB_RELEASE_BASE_URL", file_url(&release_root))
        .current_dir(&root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The upgrade renames the extracted binary to `nub.exe.ready` in its staging
    // dir just before the live exe moves aside, so from then on it can only be
    // waiting on this handle.
    let ready = || {
        std::fs::read_dir(&install).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".nub-upgrade-")
                && entry.path().join("staged").join("nub.exe.ready").exists()
        })
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() && child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "the upgrade never reached the swap"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let blocked = child.try_wait().unwrap().is_none();
    drop(scanner);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "upgrade failed while another process briefly held nub.exe\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        blocked,
        "the upgrade finished while nub.exe was still held, so the swap never met the lock"
    );
    assert_eq!(std::fs::read(bin.join("nub.exe")).unwrap(), NEW_BYTES);
}

#[test]
fn selfowned_upgrade_rejects_a_tampered_archive_and_leaves_the_install_untouched() {
    let root = tmp("tamper");
    let release_root = tmp("tamper-rel");
    let archive_name = make_fake_release(&release_root);
    let version_dir = release_root.join(format!("v{FAKE_VERSION}"));
    std::fs::write(
        version_dir.join(format!("{archive_name}.sha256")),
        format!("{}  {archive_name}\n", "0".repeat(64)),
    )
    .unwrap();

    let install = make_selfowned_install(&root);
    let bin = install.join("bin");
    let old_bytes = std::fs::read(scratch::nub_binary()).unwrap();

    let out = scratch::command(bin.join("nub.exe"))
        .args(["upgrade", "--version", FAKE_VERSION])
        .env("NUB_RELEASE_BASE_URL", file_url(&release_root))
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(!out.status.success(), "a tampered archive must be refused");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("checksum mismatch"),
        "expected a checksum refusal, got: {stderr}"
    );
    // Verification precedes any swap: the install is byte-identical, no .old.
    assert_eq!(std::fs::read(bin.join("nub.exe")).unwrap(), old_bytes);
    assert!(!bin.join("nub.exe.old").exists());
    for name in sidecar_names() {
        assert_eq!(
            std::fs::read(bin.join(&name)).unwrap(),
            STALE_SIDECAR_BYTES,
            "{name} was touched by a REFUSED upgrade — the sidecar refresh must sit \
             behind the checksum gate like every other swap"
        );
    }
}

#[test]
fn selfowned_dry_run_prints_the_zip_artifact() {
    let root = tmp("dry");
    let install = make_selfowned_install(&root);
    let bin = install.join("bin");

    let out = scratch::command(bin.join("nub.exe"))
        .args(["upgrade", "--dry-run", "--version", FAKE_VERSION])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("via self-owned"),
        "expected the self-owned channel, got: {stdout}"
    );
    let expected = format!("nub-{}.zip", target_token());
    assert!(
        stdout.contains(&expected),
        "expected the {expected} artifact URL, got: {stdout}"
    );
}

/// Where npm installed nub, the upgrade starts the npm on `PATH`, whatever the folder it
/// runs in holds, and npm gets a version range as it was typed.
#[test]
fn npm_upgrade_starts_the_npm_on_path_with_the_range_as_typed() {
    let root = tmp("npm");
    let bin = root
        .join("node_modules")
        .join("@nubjs")
        .join("nub")
        .join("bin");
    let tools = root.join("tools");
    let project = root.join("project");
    for dir in [&bin, &tools, &project] {
        std::fs::create_dir_all(dir).unwrap();
    }
    nub_core::test_support::copy_executable(&scratch::nub_binary(), &bin.join("nub.exe"));
    // The project's two are never started. One has the name of the npm on `PATH`, the
    // other has a name that `PATH` can't answer for.
    for npm in [
        tools.join("npm.cmd"),
        project.join("npm.bat"),
        project.join("npm.cmd"),
    ] {
        std::fs::write(npm, "@> \"%~dp0started.txt\" echo %*\r\n").unwrap();
    }

    // Windows skips the empty entry a doubled `;` leaves in `PATH`.
    let system = std::env::var_os("SystemRoot").unwrap();
    let path = [
        PathBuf::new(),
        tools.clone(),
        Path::new(&system).join("System32"),
    ];
    let out = scratch::command(bin.join("nub.exe"))
        .args(["upgrade", "--version", "^1.0.0 || >=2"])
        .env("PATH", std::env::join_paths(path).unwrap())
        .current_dir(&project)
        .output()
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(tools.join("started.txt"))
            .unwrap_or_default()
            .trim_end(),
        r#"install -g "@nubjs/nub@^1.0.0 || >=2""#,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut left: Vec<_> = std::fs::read_dir(&project)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["npm.bat", "npm.cmd"]);
}

/// The npm launcher puts `nub.exe`, `nubx.exe` and `nubr.exe` beside npm's own files, and
/// cmd starts those from then on. They have to run the Nub that npm installed, and the
/// one it installs next.
#[test]
fn cmd_runs_and_upgrades_the_nub_that_npm_installed() {
    let prefix = tmp("cmd");
    let package = prefix.join(r"node_modules\@nubjs\nub");
    let platform = package
        .join(r"node_modules\@nubjs")
        .join(format!("nub-{}", target_token()));
    let tools = prefix.join("tools");
    for dir in ["bin", "alias"].map(|dir| platform.join(dir)) {
        std::fs::create_dir_all(dir).unwrap();
    }
    for dir in [package.join("bin"), tools.clone(), prefix.join("nub-sh")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for file in ["platform.js", "bin/launch.js", "bin/nub", "bin/nubx"] {
        std::fs::copy(repo.join("npm/nub").join(file), package.join(file)).unwrap();
    }
    let compile = |source: &Path, program: &Path| {
        let built = scratch::command("rustc")
            .args(["--edition", "2024", "-o"])
            .args([program, source])
            .status()
            .expect("run rustc");
        assert!(built.success(), "{} did not compile", source.display());
    };
    let binary = platform.join(r"bin\nub.exe");
    nub_core::test_support::copy_executable(&scratch::nub_binary(), &binary);
    compile(
        &repo.join("crates/nub-alias/src/main.rs"),
        &platform.join(r"alias\nub-alias.exe"),
    );
    for verb in ["nub", "nubx"] {
        let shim = format!(
            "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\n\
             SETLOCAL\r\nCALL :find_dp0\r\n\
             \"node\"  \"%dp0%\\node_modules\\@nubjs\\nub\\bin\\{verb}\" %*\r\n"
        );
        std::fs::write(prefix.join(format!("{verb}.cmd")), shim).unwrap();
    }
    // An older version left itself there.
    std::fs::write(prefix.join("nub.exe"), "an older nub").unwrap();

    let path = std::env::var_os("PATH").unwrap();
    let path = [tools.clone(), prefix.clone()]
        .into_iter()
        .chain(std::env::split_paths(&path));
    let path = std::env::join_paths(path).unwrap();
    let run = |program: &str, args: &[&str]| {
        let out = scratch::command(program)
            .args(args)
            .env("PATH", &path)
            .current_dir(&tools)
            .output()
            .unwrap();
        String::from_utf8([out.stdout, out.stderr].concat()).unwrap()
    };

    // PowerShell and Git Bash take npm's own files, which start the launcher.
    let launcher = package.join(r"bin\nub");
    let version = run("node", &[launcher.to_str().unwrap(), "--version"]);
    assert!(!prefix.join("nub-sh").exists());
    assert_eq!(run("cmd", &["/d", "/c", "nub --version"]), version);
    let help = run("cmd", &["/d", "/c", "nubx --help"]);
    assert!(prefix.join("nubx.exe").exists());
    assert!(help.contains("Usage: nubx "), "{help}");

    std::fs::write(tools.join("npm.cmd"), "@> \"%~dp0started.txt\" echo %*\r\n").unwrap();
    let upgrade = run("cmd", &["/d", "/c", "nub upgrade --version 9.9.9"]);
    let started = std::fs::read_to_string(tools.join("started.txt")).unwrap_or_default();
    assert_eq!(
        started.trim_end(),
        "install -g @nubjs/nub@9.9.9",
        "{upgrade}"
    );

    let next = tools.join("next.rs");
    std::fs::write(&next, r#"fn main() { println!("the next nub"); }"#).unwrap();
    compile(&next, &binary);
    assert_eq!(run("cmd", &["/d", "/c", "nub"]), "the next nub\n");

    std::fs::remove_file(&binary).unwrap();
    let gone = run("cmd", &["/d", "/c", "nub"]);
    assert!(gone.contains("nub isn't installed here any more"), "{gone}");
}
