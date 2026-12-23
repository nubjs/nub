//! A script body on Windows runs under the bundled busybox-w32 `sh`, whose `ash`
//! rewrites `\` to `/` in every variable it imports unless started with `-X`. The
//! programs a script starts inherit what the shell holds, so two checks here read the
//! environment of a `node` the script starts: a path keeps its backslashes, as under
//! npm and pnpm, and Nub's preload appears in `NODE_OPTIONS` once. A rewritten
//! `NODE_OPTIONS` no longer matches the re-entrancy key, so that `node` augmented a
//! second time and its `NODE_OPTIONS` carried the preload twice.
//!
//! busybox also runs its own programs before the ones on `PATH`, and its `ping` takes
//! none of Windows' flags, so a script gets Windows' `ping`. Windows has neither
//! `$TMPDIR` nor `/tmp`, so a script gets both.
//!
//! The x64 package has two builds of busybox. The one for every Windows puts a `?` where
//! the system's code page lacks a character, so a newer Windows gets the Unicode build.
//!
//! CI points `__NUB_BUSYBOX_EXE` at the vendored busybox for the Windows test leg. The
//! tests of the choice itself run a Nub that has its shells beside it instead.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;

const PROBE_PATH: &str = r"C:\nub-probe\dir";

/// Writes what its `node` saw to `seen.json`.
const PROBE: &str = r#"const o = process.env.NODE_OPTIONS || "";
require("fs").writeFileSync("seen.json", JSON.stringify({
  path: process.env.ENV_PROBE_PATH,
  preloads: (o.match(/preload\.[cm]js/g) || []).length,
  nodeOptions: o,
}));
"#;

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

/// An offline project whose `probe` script and `postinstall` both run `body`.
fn fixture(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nub-win-env-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".npmrc"), "registry=http://127.0.0.1:1/\n").unwrap();
    std::fs::write(
        dir.join("nub.lock"),
        "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n",
    )
    .unwrap();
    std::fs::write(dir.join("probe.cjs"), PROBE).unwrap();
    std::fs::write(
        dir.join("package.json"),
        format!(
            r#"{{"name":"app","version":"1.0.0","packageManager":"nub@0.0.1","scripts":{{"probe":"{body}","postinstall":"{body}"}}}}"#
        ),
    )
    .unwrap();
    dir
}

/// A Nub in a folder of its own, with these vendored shells beside it under the names
/// they ship as.
fn nub_with_shells(name: &str, shells: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("nub-win-shell-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let vendored = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/busybox-w32");
    for (build, shipped) in shells {
        std::fs::copy(vendored.join(build), dir.join(shipped)).unwrap();
    }
    std::fs::hard_link(nub_binary(), dir.join("nub.exe")).unwrap();
    dir.join("nub.exe")
}

fn nub(dir: &Path, args: &[&str]) {
    run(Command::new(nub_binary()), dir, args);
}

fn run(mut nub: Command, dir: &Path, args: &[&str]) {
    let out = nub
        .args(args)
        .current_dir(dir)
        .env("ENV_PROBE_PATH", PROBE_PATH)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_COMPAT")
        .env("NUB_SELF_SHIM", "0")
        .env("XDG_DATA_HOME", dir.join("xdg-data"))
        .env("XDG_CACHE_HOME", dir.join("xdg-cache"))
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "nub {args:?} failed\nstdout: {stdout}\nstderr: {stderr}"
    );
}

fn assert_unchanged(dir: &Path, surface: &str) {
    let seen = std::fs::read_to_string(dir.join("seen.json")).expect("the script's `node` ran");
    let seen: serde_json::Value = serde_json::from_str(&seen).unwrap();
    assert_eq!(
        seen["path"], PROBE_PATH,
        "a `node` started by {surface} must see the environment as Windows set it; \
         busybox without `-X` rewrites `\\` to `/`. Saw {seen}"
    );
    assert_eq!(
        seen["preloads"], 1,
        "a `node` started by {surface} must carry Nub's preload once: a second token means \
         it did not recognize the parent's injection and augmented again. Saw {seen}"
    );
}

#[test]
fn a_script_hands_its_programs_the_environment_unchanged() {
    let dir = fixture("run", "node probe.cjs");
    nub(&dir, &["run", "probe"]);
    assert_unchanged(&dir, "`nub run`");
}

#[test]
fn a_lifecycle_script_hands_its_programs_the_environment_unchanged() {
    let dir = fixture("install", "node probe.cjs");
    nub(&dir, &["install"]);
    assert_unchanged(&dir, "a `postinstall`");
}

#[test]
fn a_script_and_a_lifecycle_script_get_windows_own_ping() {
    // `-n <count>` is Windows' flag: busybox's `ping` takes the 1 for a second host and fails.
    let dir = fixture("ping", "ping -n 1 127.0.0.1");
    nub(&dir, &["run", "probe"]);
    nub(&dir, &["install"]);
}

#[test]
fn a_script_and_a_lifecycle_script_have_a_temp_dir() {
    let dir = fixture(
        "tmp",
        r#"cp probe.cjs \"${TMPDIR:?}/nub-probe.cjs\" && mv \"$TMPDIR/nub-probe.cjs\" /tmp/ && rm /tmp/nub-probe.cjs"#,
    );
    // Windows takes `TMP` first, so a machine can do without a `TEMP`.
    for args in [["run", "probe"].as_slice(), &["install"]] {
        let mut command = Command::new(nub_binary());
        command.env("TMP", std::env::temp_dir()).env_remove("TEMP");
        run(command, &dir, args);
    }
}

/// An installed program that writes its arguments to `seen.txt`.
fn tool(dir: &Path) {
    let bin = dir.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("tool.cmd"), "@node \"%~dp0tool.cjs\" %*\r\n").unwrap();
    std::fs::write(
        bin.join("tool.cjs"),
        "require('fs').writeFileSync('seen.txt', JSON.stringify(process.argv.slice(2)));",
    )
    .unwrap();
}

/// The program is in the project's `node_modules/.bin`, so its folder reaches it through
/// `PATH`, and its argument through the shell.
#[test]
fn a_script_keeps_names_the_system_code_page_lacks() {
    let shells: &[(&str, &str)] = if cfg!(target_arch = "aarch64") {
        &[("busybox64a.exe", "busybox.exe")]
    } else {
        &[
            ("busybox64.exe", "busybox.exe"),
            ("busybox64u.exe", "busybox-unicode.exe"),
        ]
    };
    let nub = nub_with_shells("unicode", shells);
    let dir = fixture("\u{17e}lu\u{165} \u{4f60}\u{597d}", "tool \u{4f60}\u{597d}");
    tool(&dir);

    let mut command = Command::new(nub);
    command.env_remove("__NUB_BUSYBOX_EXE");
    run(command, &dir, &["run", "probe"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("seen.txt")).unwrap(),
        "[\"\u{4f60}\u{597d}\"]"
    );
}

/// `cmd` reads its command line with rules of its own, and a `.cmd` program hands its
/// arguments to `cmd` a second time. The `'` tells the shells apart: only `sh` drops it.
#[test]
fn a_script_and_a_lifecycle_script_run_in_cmd_when_it_is_the_script_shell() {
    let dir = fixture("cmd", r#"tool \"%OS% b\" 'x'"#);
    tool(&dir);
    std::fs::write(
        dir.join(".npmrc"),
        "registry=http://127.0.0.1:1/\nscript-shell=cmd\n",
    )
    .unwrap();
    for (args, seen) in [
        (&["install"][..], r#"["Windows_NT b","'x'"]"#),
        (
            &["run", "probe", "c&d", "%OS%"],
            r#"["Windows_NT b","'x'","c&d","%OS%"]"#,
        ),
    ] {
        nub(&dir, args);
        assert_eq!(
            std::fs::read_to_string(dir.join("seen.txt")).unwrap(),
            seen,
            "nub {args:?}"
        );
        std::fs::remove_file(dir.join("seen.txt")).unwrap();
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn a_script_runs_without_the_unicode_shell() {
    let nub = nub_with_shells("ansi", &[("busybox64.exe", "busybox.exe")]);
    let dir = fixture("ansi", "node probe.cjs");
    let mut command = Command::new(nub);
    command.env_remove("__NUB_BUSYBOX_EXE");
    run(command, &dir, &["run", "probe"]);
    assert_unchanged(&dir, "`nub run` under the other x64 build");
}
