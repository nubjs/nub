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

/// Make `project` one of `manager`, with a script to run.
fn project_of(manager: Option<&str>) {
    let manager = manager.map(|it| format!(r#""packageManager": "{it}", "#));
    let manifest = format!(
        r#"{{ {}"scripts": {{ "go": "echo ran" }} }}"#,
        manager.unwrap_or_default()
    );
    std::fs::write(folder("project").join("package.json"), manifest).unwrap();
}

/// Give both homes a `file` with a registry of their own.
fn registries(file: &str, content: &str) {
    for home in ["home", "profile"] {
        let content = content.replace("{home}", home);
        std::fs::write(folder(home).join(file), content).unwrap();
    }
}

#[test]
fn the_users_config_is_the_one_the_package_manager_reads() {
    for (manager, file, content) in [
        (
            "bun@1.5.0",
            ".bunfig.toml",
            "[install]\nregistry = \"https://{home}.example/\"\n",
        ),
        (
            "yarn@1.22.22",
            ".yarnrc",
            "registry \"https://{home}.example/\"\n",
        ),
        (
            "yarn@4.19.0",
            ".yarnrc.yml",
            "npmRegistryServer: \"https://{home}.example/\"\n",
        ),
    ] {
        project_of(Some(manager));
        registries(file, content);
        // Bun looks there before the home.
        let (registry, _) = run(nub(&["config", "get", "registry"]).env_remove("XDG_CONFIG_HOME"));
        let read = if cfg!(windows) { "profile" } else { "home" };
        let read = format!("https://{read}.example/");
        assert_eq!(registry.trim(), read, "{manager}");
    }
}

#[test]
fn the_users_npmrc_is_the_one_the_package_manager_reads() {
    let token = folder("token").join("stdin");
    std::fs::write(&token, "secret\n").unwrap();
    let logins = || {
        let mut homes = vec!["home", "profile"];
        homes.retain(|home| {
            let npmrc = std::fs::read_to_string(folder(home).join(".npmrc"));
            npmrc.unwrap().contains("_authToken=secret")
        });
        homes
    };

    let this_nub = concat!("nub@", env!("CARGO_PKG_VERSION"));
    for (manager, on_windows) in [
        (None, "home"),
        (Some(this_nub), "home"),
        (Some("npm@11.21.3"), "home"),
        (Some("pnpm@10.34.10"), "profile"),
        (Some("pnpm@12.30.1"), "profile"),
        (Some("yarn@1.22.22"), "profile"),
        (Some("yarn@4.19.0"), "profile"),
        (Some("bun@1.5.0"), "profile"),
    ] {
        let read = if cfg!(windows) { on_windows } else { "home" };
        project_of(manager);
        registries(".npmrc", "registry=https://{home}.example/\n");
        let (registry, _) = run(&mut nub(&["config", "get", "registry"]));
        let expected = format!("https://{read}.example/");
        assert_eq!(registry.trim(), expected, "{manager:?}");

        let stdin = std::fs::File::open(&token).unwrap();
        let (text, _) = run(nub(&["login"]).stdin(stdin));
        assert_eq!(logins(), [read], "{manager:?}: {text}");
        let (text, _) = run(&mut nub(&["logout"]));
        assert_eq!(logins(), [""; 0], "{manager:?}: {text}");

        let (text, ok) = run(&mut nub(&["run", "go"]));
        assert!(ok, "{manager:?}: {text}");
        let set = ["config", "set", "--global", "script-shell", "no-such-shell"];
        let (text, ok) = run(&mut nub(&set));
        assert!(ok, "{manager:?}: {text}");
        let (text, ok) = run(&mut nub(&["run", "go"]));
        // From pnpm 11 on, `.npmrc` is for registries and logins only.
        let ignored = manager == Some("pnpm@12.30.1");
        assert_eq!(ok, ignored, "{manager:?}: {text}");
    }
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
