//! Which files of the user's Nub reads and writes where `HOME` and `USERPROFILE` are two
//! folders, as in an MSYS2 shell on Windows, or where neither is set. Off Windows only
//! `HOME` counts. The rules by themselves are in `crates/nub-home/tests/rules.rs`.

mod scratch;

use std::path::PathBuf;
use std::process::Command;

/// A folder of this test's, by name. `home` is the one in `HOME`, `profile` the one in
/// `USERPROFILE`.
fn folder(name: &str) -> PathBuf {
    let dir = scratch::dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Nub in the `project` folder.
fn nub(args: &[&str]) -> Command {
    let mut nub = scratch::nub();
    nub.args(args)
        .current_dir(folder("project"))
        .env("HOME", folder("home"))
        .env("USERPROFILE", folder("profile"));
    nub
}

/// What `nub` printed, and whether it succeeded.
fn run(nub: &mut Command) -> (String, bool) {
    let out = nub.output().unwrap();
    let text = [out.stdout, out.stderr].concat();
    (String::from_utf8(text).unwrap(), out.status.success())
}

#[test]
fn the_users_bunfig_is_the_one_bun_reads() {
    let manifest = r#"{ "name": "app", "packageManager": "bun@1.5.0" }"#;
    std::fs::write(folder("project").join("package.json"), manifest).unwrap();
    for home in ["home", "profile"] {
        let bunfig = format!("[install]\nregistry = \"https://{home}.example/\"\n");
        std::fs::write(folder(home).join(".bunfig.toml"), bunfig).unwrap();
    }
    // Bun looks there before the home.
    let (registry, _) = run(nub(&["config", "get", "registry"]).env_remove("XDG_CONFIG_HOME"));
    let read = if cfg!(windows) { "profile" } else { "home" };
    assert_eq!(registry.trim(), format!("https://{read}.example/"));
}

#[test]
fn a_global_script_shell_applies_to_nub_run() {
    let manifest = r#"{ "name": "app", "scripts": { "go": "echo ran" } }"#;
    std::fs::write(folder("project").join("package.json"), manifest).unwrap();
    let (text, ok) = run(&mut nub(&["run", "go"]));
    assert!(ok, "{text}");

    let set = ["config", "set", "--global", "script-shell", "no-such-shell"];
    let (text, ok) = run(&mut nub(&set));
    assert!(ok, "{text}");
    let (text, ok) = run(&mut nub(&["run", "go"]));
    assert!(!ok, "the script ran in the default shell: {text}");
}

#[test]
fn the_global_packages_are_found_without_a_home() {
    let packages = folder("packages").join("global");
    for command in ["root", "list", "outdated", "ignored-builds"] {
        let mut nub = nub(&[command, "-g"]);
        for name in ["HOME", "USERPROFILE", "XDG_DATA_HOME", "XDG_BIN_HOME"] {
            nub.env_remove(name);
        }
        let (text, ok) = run(nub.env("npm_config_global_dir", folder("packages")));
        assert!(ok, "{command}: {text}");
        if command == "root" {
            assert_eq!(text.trim(), packages.to_str().unwrap());
        }
    }
}
