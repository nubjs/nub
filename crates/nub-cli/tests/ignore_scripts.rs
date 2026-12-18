//! `ignore-scripts` as a setting: where it can be configured, that every verb
//! which runs install-time scripts obeys it, and what the first install after
//! it is lifted does.

use std::path::PathBuf;
use std::process::Command;

const OFF: &str = "ignore-scripts=true\n";
const ALL: [&str; 3] = ["preinstall", "build", "postinstall"];
const NONE: [&str; 0] = [];

/// A project with an approved dependency that has a build script (`extra` is a
/// second, not yet added), and a hook for each kind of verb that runs any.
/// Each script appends its name to `$RAN_LOG`, so "did not run" is read from
/// the same file "ran" is.
struct Project(PathBuf);

impl Project {
    fn new(tag: &str, package_manager: Option<&str>, files: &[(&str, &str)]) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nub-ignscr-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let this = Self(dir);
        let scripts = |hooks: &[(&str, &str)]| -> serde_json::Map<_, _> {
            let log = |name| {
                format!("node -e \"require('fs').appendFileSync(process.env.RAN_LOG,'{name} ')\"")
            };
            hooks
                .iter()
                .map(|(hook, name)| (hook.to_string(), log(name).into()))
                .collect()
        };
        let hooks = [
            "preinstall",
            "postinstall",
            "preuninstall",
            "prepack",
            "preversion",
        ];
        let mut app = serde_json::json!({
            "name": "app", "version": "1.0.0",
            "scripts": scripts(&hooks.map(|hook| (hook, hook))),
            "dependencies": { "built": "file:./built" },
            "allowScripts": { "built@file:./built": true, "extra@file:./extra": true },
        });
        if let Some(pin) = package_manager {
            app["packageManager"] = pin.into();
        }
        this.write("app/package.json", &app.to_string());
        for name in ["built", "extra"] {
            let dep = serde_json::json!({
                "name": name, "version": "1.0.0",
                "scripts": scripts(&[("postinstall", "build")]),
            });
            this.write(&format!("app/{name}/package.json"), &dep.to_string());
        }
        this.write("home/.npmrc", "");
        for (path, text) in files {
            this.write(path, text);
        }
        this
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Run `nub <args>`, which must succeed, and return the scripts that ran,
    /// in order, with the command's output.
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> (Vec<String>, String) {
        let log = self.0.join("ran.log");
        std::fs::write(&log, "").unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_nub"))
            .args(args)
            .current_dir(self.0.join("app"))
            .env("RAN_LOG", &log)
            .env("HOME", self.0.join("home"))
            .env("USERPROFILE", self.0.join("home"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            // Every dependency is local, so a request is a bug: fail it fast.
            .env("npm_config_registry", "http://127.0.0.1:1/")
            .env("npm_config_fetch_retries", "0")
            .envs(env.iter().copied())
            .output()
            .expect("failed to spawn nub");
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "nub {args:?} failed:\n{text}");
        let ran = std::fs::read_to_string(&log).unwrap();
        (ran.split_whitespace().map(str::to_string).collect(), text)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn each_configured_source_turns_scripts_off_and_the_flag_outranks_them() {
    let ran = |pm: Option<&str>, files: &[(&str, &str)], env: &[(&str, &str)], args: &[&str]| {
        let args = [&["install"], args].concat();
        Project::new("source", pm, files).run(&args, env).0
    };
    let project = [("app/.npmrc", OFF)];
    let user = [("home/.npmrc", OFF)];
    let env = [("npm_config_ignore_scripts", "true")];
    let yaml = [("app/pnpm-workspace.yaml", "ignoreScripts: true\n")];

    assert_eq!(ran(None, &[], &[], &[]), ALL, "nothing configured");
    assert_eq!(ran(None, &[], &[], &["--ignore-scripts"]), NONE, "flag");
    assert_eq!(ran(None, &project, &[], &[]), NONE, "project .npmrc");
    assert_eq!(ran(None, &user, &[], &[]), NONE, "user .npmrc");
    assert_eq!(ran(None, &[], &env, &[]), NONE, "npm_config_ environment");
    assert_eq!(
        ran(Some("pnpm@10.34.9"), &yaml, &[], &[]),
        NONE,
        "pnpm's workspace file"
    );

    let flag_off = ["--ignore-scripts=false"];
    assert_eq!(ran(None, &project, &env, &flag_off), ALL, "the flag wins");

    // pnpm's file belongs to pnpm projects, and aube's variable to nobody here.
    assert_eq!(
        ran(Some("npm@11.0.0"), &yaml, &[], &[]),
        ALL,
        "workspace file under npm"
    );
    let aube = [("AUBE_IGNORE_SCRIPTS", "true")];
    assert_eq!(ran(None, &[], &aube, &[]), ALL, "AUBE_IGNORE_SCRIPTS");
}

/// `LifecycleScripts` makes a new verb answer the question; this is the check
/// that the existing ones pass their own configuration into it. The second
/// round is the control: the same commands do run scripts when nothing is set.
#[test]
fn every_verb_that_runs_install_time_scripts_obeys_the_setting() {
    for (config, off) in [(OFF, true), ("", false)] {
        let app = Project::new("verbs", None, &[("app/.npmrc", config)]);
        for args in [
            &["install"][..],
            &["ci"],
            &["add", "file:./extra"],
            &["update"],
            &["remove", "extra"],
            &["pack"],
            &["version", "patch", "--no-git-tag-version"],
        ] {
            let (ran, text) = app.run(args, &[]);
            assert_eq!(
                ran.is_empty(),
                off,
                "nub {args:?} with .npmrc {config:?} ran {ran:?}\n{text}"
            );
        }
        // Asking for a script by name is not an install-time script.
        assert_eq!(
            app.run(&["rebuild"], &[]).0,
            ["build"],
            "rebuild with .npmrc {config:?}"
        );
        assert_eq!(app.run(&["run", "preversion"], &[]).0, ["preversion"]);
    }
}

#[test]
fn lifting_the_setting_runs_the_builds_it_skipped() {
    let app = Project::new("lifted", None, &[("app/.npmrc", OFF)]);
    let settled = |text: &str| text.contains("Already up to date");

    assert_eq!(app.run(&["install"], &[]).0, NONE);
    let (ran, text) = app.run(&["install"], &[]);
    assert!(
        ran.is_empty() && settled(&text),
        "a tree whose config skips builds is complete:\n{text}"
    );

    app.write("app/.npmrc", "");
    let (ran, text) = app.run(&["install"], &[]);
    assert!(!settled(&text), "the skipped build is still owed:\n{text}");
    assert_eq!(ran, ALL);
    assert!(settled(&app.run(&["install"], &[]).1), "and is owed once");
}
