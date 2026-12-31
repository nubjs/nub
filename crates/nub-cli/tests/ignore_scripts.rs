//! `ignore-scripts` as a setting: where it can be configured, that every verb
//! which runs install-time scripts obeys it, and what the first install after
//! it is lifted does.

mod scratch;

use std::path::PathBuf;

const OFF: &str = "ignore-scripts=true\n";
#[cfg(unix)]
const PNPM_11: &str = r#"{"name":"other","packageManager":"pnpm@11.28.10"}"#;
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
        let dir = scratch::dir().join(format!("nub-ignscr-{tag}-{n}"));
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
        let out = scratch::nub()
            .args(args)
            .current_dir(self.0.join("app"))
            .env("RAN_LOG", &log)
            .envs(scratch::home_env(&self.0.join("home")))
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

/// A stand-in for the pinned release sits where a provisioned one is kept and
/// logs its arguments as [`Project`]'s scripts log their names, so what a run
/// returns is the command line it was handed.
#[cfg(unix)]
#[test]
fn a_pinned_release_that_reads_only_the_flag_is_handed_it() {
    use std::os::unix::fs::PermissionsExt;
    let handed = |pin: &str, files: &[(&str, &str)], env: &[(&str, &str)], args: &[&str]| {
        let manifest = format!(r#"{{"name":"other","packageManager":"nub@{pin}"}}"#);
        let files = [&[("other/package.json", manifest.as_str())], files].concat();
        let project = Project::new("pinned", Some(&format!("nub@{pin}")), &files);
        let bin = format!("home/.cache/nub/self/{pin}/bin/nub");
        project.write(&bin, "#!/bin/sh\nprintf '%s ' \"$@\" >> \"$RAN_LOG\"\n");
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(project.0.join(bin), executable).unwrap();
        project.run(args, env).0.join(" ")
    };
    let user = [("home/.npmrc", OFF)];
    let env = [("npm_config_ignore_scripts", "true")];

    assert_eq!(handed("0.8.3", &[], &[], &["install"]), "install");
    let install = "install --ignore-scripts";
    assert_eq!(handed("0.8.3", &user, &[], &["install"]), install);
    assert_eq!(handed("0.8.3", &[], &env, &["install"]), install);
    // The settings are those of the project installed, wherever the line names
    // it from, and the release applies the directory itself.
    let other = [("other/.npmrc", OFF)];
    let below = [("app/.npmrc", OFF), ("app/src/index.js", "")];
    for (files, line) in [
        (&other[..], ["--cwd", "../other", "install"]),
        (&other[..], ["install", "--dir", "../other"]),
        (&below[..], ["--cwd", "src", "install"]),
    ] {
        let expected = format!("{} --ignore-scripts", line.join(" "));
        assert_eq!(handed("0.8.3", files, &[], &line), expected);
    }
    // A global command takes the user's settings, not the project's.
    let global = ["update", "-g"];
    let project = [("app/.npmrc", OFF)];
    assert_eq!(handed("0.11.5", &project, &[], &global), "update -g");
    let lifted = [user[0], ("app/.npmrc", "ignore-scripts=false\n")];
    assert_eq!(
        handed("0.11.5", &lifted, &[], &global),
        "update -g --ignore-scripts"
    );
    // pnpm 11 reads no such key from `.npmrc`, which is its own project's rule.
    let pnpm = [user[0], ("pnpm/package.json", PNPM_11)];
    let line = ["update", "-g", "--dir", "../pnpm"];
    assert_eq!(
        handed("0.11.5", &pnpm, &[], &line),
        "update -g --dir ../pnpm --ignore-scripts"
    );
    // The command line outranks the setting.
    let lifted = ["install", "--ignore-scripts=false"];
    assert_eq!(handed("0.8.3", &user, &[], &lifted), lifted.join(" "));
    // This one reads the setting.
    assert_eq!(handed("0.11.6", &user, &[], &["install"]), "install");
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
            &["dedupe"],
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

/// To pnpm a dedupe is an install of every project, also when nothing changes. npm's only
/// builds dependencies.
#[test]
fn a_dedupe_runs_the_projects_own_hooks_where_pnpm_would() {
    for (package_manager, expected) in [
        (None, &["preinstall", "postinstall"][..]),
        (Some("pnpm@10.34.10"), &["preinstall", "postinstall"]),
        (Some("pnpm@12.30.1"), &["preinstall", "postinstall"]),
        (Some("npm@11.0.0"), &[]),
    ] {
        let app = Project::new("dedupe", package_manager, &[]);
        app.run(&["install"], &[]);
        let own_hooks = |args: &[&str]| {
            let (mut ran, text) = app.run(args, &[]);
            ran.retain(|script| script != "build");
            (
                ran,
                format!("nub {args:?} with {package_manager:?}\n{text}"),
            )
        };
        for args in [&["dedupe", "--check"][..], &["dedupe", "--ignore-scripts"]] {
            let (ran, text) = own_hooks(args);
            assert_eq!(ran, NONE, "{text}");
        }
        let (ran, text) = own_hooks(&["dedupe"]);
        assert_eq!(ran, expected, "{text}");
    }
}

/// How a test's git dependency reaches the install.
#[derive(Clone, Copy, Debug)]
enum Via {
    /// A `git+file:` clone of a local repository.
    Clone,
    /// A hosted git dependency recorded as its codeload archive, served by a
    /// proxy on loopback: the host name is what marks a tarball as a checkout.
    Archive,
}

/// `app/package.json` gains the approved git dependency `prep`, from a repo
/// holding `files` beside its manifest, whose `prepare` logs itself and writes
/// the `index.js` it would generate. Returns the environment that reaches it.
fn add_git_dependency(
    app: &Project,
    via: Via,
    files: &[(&str, &str)],
) -> Vec<(&'static str, String)> {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let repo = match via {
        Via::Clone => "repo".to_string(),
        Via::Archive => format!("acme-prep-{sha}"),
    };
    let prepare = "node -e \"require('fs').appendFileSync(process.env.RAN_LOG,'prepare ');require('fs').writeFileSync('index.js','')\"";
    let dep = serde_json::json!({
        "name": "prep", "version": "1.0.0", "scripts": { "prepare": prepare },
    });
    app.write(&format!("{repo}/package.json"), &dep.to_string());
    for (path, text) in files {
        app.write(&format!("{repo}/{path}"), text);
    }
    let mut env = vec![("GIT_CONFIG_NOSYSTEM", "1".to_string())];
    let (spec, approved) = match via {
        Via::Clone => {
            let repo = app.0.join(repo);
            for args in [
                &["init", "-q", "--template="][..],
                &["add", "-A"],
                &["-c", "user.name=t", "-c", "user.email=t@example.com"],
            ] {
                let commit = ["-c", "commit.gpgsign=false", "commit", "-qm", "init"];
                let status = scratch::command("git")
                    .args(args)
                    .args(if args[0] == "-c" { &commit[..] } else { &[] })
                    .current_dir(&repo)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", app.0.join("gitconfig"))
                    .status()
                    .unwrap();
                assert!(status.success(), "git {args:?}");
            }
            let url = format!(
                "git+file:///{}",
                repo.to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches('/')
            );
            (url.clone(), url)
        }
        Via::Archive => {
            // Relative paths: GNU tar reads a drive letter's colon as a host.
            let status = scratch::command("tar")
                .args(["-czf", "prep.tgz", &repo])
                .current_dir(&app.0)
                .status()
                .unwrap();
            assert!(status.success(), "tar");
            let body = std::fs::read(app.0.join("prep.tgz")).unwrap();
            let path = format!("/acme/prep/tar.gz/{sha}");
            let proxy = serve_through_proxy(path.clone(), body);
            env.push(("npm_config_proxy", format!("http://{proxy}/")));
            let url = format!("http://codeload.github.com{path}");
            (url, "git+https://github.com/acme/prep.git".to_string())
        }
    };
    let path = app.0.join("app/package.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["dependencies"]["prep"] = spec.into();
    manifest["allowScripts"][format!("prep@{approved}")] = true.into();
    std::fs::write(&path, manifest.to_string()).unwrap();
    env
}

/// Serves `body` at `path` through a plain-HTTP forward proxy on loopback, so
/// an install reaches a URL on a real host name without the network. Any other
/// request gets a 404.
fn serve_through_proxy(path: String, body: Vec<u8>) -> std::net::SocketAddr {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let mut header = String::new();
            while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                header.clear();
            }
            let found = request
                .split(' ')
                .nth(1)
                .is_some_and(|url| url.ends_with(&path));
            let (status, body) = if found {
                ("200 OK", &body[..])
            } else {
                ("404 Not Found", &[][..])
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    addr
}

fn refs<'a>(env: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    env.iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect()
}

/// A git dependency's `prepare` runs in a nested install of its checkout,
/// which resolves the setting again, so the command line has to reach it.
#[test]
fn the_flag_reaches_a_git_dependency_prepare() {
    let ran = |env: &[(&str, &str)], args: &[&str]| {
        let app = Project::new("git", None, &[]);
        let git = add_git_dependency(&app, Via::Clone, &[]);
        let env = [env, &refs(&git)].concat();
        let ran = app.run(&[&["install"], args].concat(), &env).0;
        ran.contains(&"prepare".to_string())
    };
    let env = [("npm_config_ignore_scripts", "true")];

    assert!(ran(&[], &[]), "nothing configured");
    assert!(!ran(&env, &[]), "npm_config_ environment");
    assert!(ran(&env, &["--ignore-scripts=false"]), "the flag wins");
}

/// What `prepare` builds is loaded by the project, so it runs on the project's Node
/// whatever the checkout pins for its own work.
#[test]
fn a_git_dependency_is_prepared_on_the_projects_node() {
    for via in [Via::Clone, Via::Archive] {
        let app = Project::new("git-node", None, &[]);
        let env = add_git_dependency(&app, via, &[(".node-version", "1.0.0\n")]);
        let (ran, text) = app.run(&["install"], &refs(&env));
        assert!(ran.contains(&"prepare".to_string()), "{via:?}: {text}");
    }
}

/// A checkout whose own `.npmrc` turns scripts off skips its `prepare`, which
/// leaves a project that is up to date for the next plain install and not for
/// one whose `--ignore-scripts=false` would run it.
#[test]
fn an_up_to_date_project_prepares_a_git_dependency_the_flag_turns_on() {
    for via in [Via::Clone, Via::Archive] {
        let app = Project::new("git-warm", None, &[]);
        let env = add_git_dependency(&app, via, &[(".npmrc", OFF)]);
        let env = refs(&env);
        let prepared = || app.0.join("app/node_modules/prep/index.js").exists();

        let (ran, text) = app.run(&["install"], &env);
        assert!(!ran.contains(&"prepare".to_string()), "{via:?}: {text}");
        assert!(!prepared(), "{via:?}");
        let (ran, text) = app.run(&["install"], &env);
        assert!(
            ran.is_empty() && text.contains("Already up to date"),
            "{via:?}: {text}"
        );

        let (ran, text) = app.run(&["install", "--ignore-scripts=false"], &env);
        assert!(ran.contains(&"prepare".to_string()), "{via:?}: {text}");
        assert!(prepared(), "{via:?}: {text}");
    }
}

/// An install that ignores scripts packs a git dependency without its
/// `prepare`, and both copies are filed under one commit. Outside the global
/// virtual store, the next install that prepares it has to replace the copy
/// on disk rather than keep it.
#[test]
fn a_git_dependency_prepared_later_replaces_its_unprepared_copy() {
    for via in [Via::Clone, Via::Archive] {
        for linker in ["isolated", "hoisted"] {
            let npmrc = format!("node-linker={linker}\n");
            let app = Project::new("git-local", None, &[("app/.npmrc", &npmrc)]);
            let mut env = add_git_dependency(&app, via, &[]);
            env.push(("CI", "true".to_string()));
            let env = refs(&env);
            let prepared = || app.0.join("app/node_modules/prep/index.js").exists();

            app.run(&["install"], &env);
            assert!(prepared(), "{via:?} {linker}");
            std::fs::remove_dir_all(app.0.join("app/node_modules")).unwrap();
            app.run(&["install", "--ignore-scripts"], &env);
            assert!(!prepared(), "{via:?} {linker}");
            let (ran, text) = app.run(&["install"], &env);
            assert!(
                ran.contains(&"prepare".to_string()),
                "{via:?} {linker}: {text}"
            );
            assert!(prepared(), "{via:?} {linker}: {text}");
        }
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
