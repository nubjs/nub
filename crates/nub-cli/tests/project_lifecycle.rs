//! The projects' own lifecycle hooks — the root's and each workspace
//! member's — and which of them each PM command runs, in pnpm's order
//! (pnpm's `PROJECT_LIFECYCLE_STAGES`, `PROJECT_INSTALL_STAGES` and the
//! uninstall stages, `exec/lifecycle`). Offline: the only dependencies are
//! local directories.

use std::path::{Path, PathBuf};
use std::process::Command;

const HOOKS: [&str; 10] = [
    "pnpm:devPreinstall",
    "preinstall",
    "install",
    "postinstall",
    "preprepare",
    "prepare",
    "postprepare",
    "preuninstall",
    "uninstall",
    "postuninstall",
];

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

fn tmpdir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nub-lifecycle-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A project whose every hook appends `<name>:<hook>` to `$LC_LOG`, with
/// `+dep` when `node_modules/dep` is linked at that moment.
fn project(dir: &Path, name: &str, dependencies: serde_json::Value) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("log.js"),
        "const fs = require('fs');\n\
         const linked = fs.existsSync('node_modules/dep') ? '+dep' : '';\n\
         fs.appendFileSync(process.env.LC_LOG, \
         `${process.env.npm_package_name}:${process.env.npm_lifecycle_event}${linked}\\n`);\n",
    )
    .unwrap();
    let scripts: serde_json::Map<String, serde_json::Value> = HOOKS
        .iter()
        .map(|hook| (hook.to_string(), "node log.js".into()))
        .collect();
    let manifest = serde_json::json!({
        "name": name,
        "version": "1.0.0",
        "private": true,
        "dependencies": dependencies,
        "scripts": scripts,
    });
    std::fs::write(
        dir.join("package.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

/// A dependency-free local package for `file:` specs to point at.
fn local_dep(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"dep","version":"1.0.0"}"#,
    )
    .unwrap();
}

struct Fixture {
    dir: PathBuf,
    log: PathBuf,
    home: PathBuf,
    data: PathBuf,
    cache: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = tmpdir(tag);
        Fixture {
            dir: root.join("proj"),
            log: root.join("lc.log"),
            home: root.join("home"),
            data: root.join("xdg-data"),
            cache: root.join("xdg-cache"),
        }
    }

    /// Run `nub <args>` in `dir` and return the hooks it ran, in order.
    fn hooks(&self, args: &[&str]) -> Vec<String> {
        self.hooks_in(".", args)
    }

    /// `nub <args>` in the subdirectory `sub`, with the fixture's environment.
    fn command(&self, sub: &str, args: &[&str]) -> Command {
        let mut command = Command::new(nub_binary());
        command
            .args(args)
            .current_dir(self.dir.join(sub))
            .env("LC_LOG", &self.log)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_STATE_HOME", self.home.join("state"))
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_CACHE_HOME", &self.cache)
            .env_remove("NODE_COMPAT")
            .env("CI", "false");
        command
    }

    /// [`Self::hooks`] from the subdirectory `sub`.
    fn hooks_in(&self, sub: &str, args: &[&str]) -> Vec<String> {
        std::fs::write(&self.log, "").unwrap();
        let out = self
            .command(sub, args)
            .output()
            .expect("failed to spawn nub");
        assert!(
            out.status.success(),
            "nub {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn names(hooks: &[&str]) -> Vec<String> {
    hooks.iter().map(|hook| hook.to_string()).collect()
}

/// A workspace of `root` and members `a` and `b`, with no dependencies.
fn workspace(fx: &Fixture) {
    project(&fx.dir, "root", serde_json::json!({}));
    std::fs::write(
        fx.dir.join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\n",
    )
    .unwrap();
}

#[test]
fn install_runs_every_project_stage_after_linking_in_dependency_order() {
    let fx = Fixture::new("ws");
    workspace(&fx);
    // `a` depends on `b`, so `b`'s stages run first, against the
    // directories' sort order.
    project(
        &fx.dir.join("packages/a"),
        "a",
        serde_json::json!({ "b": "workspace:*" }),
    );
    project(&fx.dir.join("packages/b"), "b", serde_json::json!({}));
    let stages = |name: &str| {
        [
            "preinstall",
            "install",
            "postinstall",
            "preprepare",
            "prepare",
            "postprepare",
        ]
        .map(|stage| format!("{name}:{stage}"))
    };
    let mut expected = vec!["root:pnpm:devPreinstall".to_string()];
    expected.extend(stages("root"));
    expected.extend(stages("b"));
    expected.extend(stages("a"));
    assert_eq!(fx.hooks(&["install"]), expected);
}

#[test]
fn install_without_dev_dependencies_runs_only_the_install_stages() {
    let fx = Fixture::new("prod");
    project(&fx.dir, "root", serde_json::json!({}));
    assert_eq!(
        fx.hooks(&["install", "--prod"]),
        names(&["root:preinstall", "root:install", "root:postinstall"])
    );
}

#[test]
fn remove_runs_uninstall_stages_before_and_after_unlinking() {
    let fx = Fixture::new("remove");
    project(&fx.dir, "root", serde_json::json!({ "dep": "file:./dep" }));
    local_dep(&fx.dir.join("dep"));
    fx.hooks(&["install"]);
    assert_eq!(
        fx.hooks(&["remove", "dep"]),
        names(&[
            "root:pnpm:devPreinstall+dep",
            "root:preuninstall+dep",
            "root:uninstall+dep",
            "root:postuninstall",
        ])
    );
}

#[test]
fn update_of_everything_runs_the_project_stages_and_a_named_update_does_not() {
    let fx = Fixture::new("update");
    project(&fx.dir, "root", serde_json::json!({ "dep": "file:./dep" }));
    local_dep(&fx.dir.join("dep"));
    fx.hooks(&["install"]);
    assert_eq!(
        fx.hooks(&["update"]),
        names(&[
            "root:pnpm:devPreinstall+dep",
            "root:preinstall+dep",
            "root:install+dep",
            "root:postinstall+dep",
            "root:preprepare+dep",
            "root:prepare+dep",
            "root:postprepare+dep",
        ])
    );
    assert_eq!(
        fx.hooks(&["update", "dep"]),
        names(&["root:pnpm:devPreinstall+dep"])
    );
}

#[test]
fn update_stops_at_a_failing_root_preinstall_before_the_lockfile_changes() {
    let fx = Fixture::new("update-guard");
    project(&fx.dir, "root", serde_json::json!({ "dep": "file:./dep" }));
    local_dep(&fx.dir.join("dep"));
    fx.hooks(&["install"]);
    // A dependency the lockfile does not have yet, so the update has a
    // change to write, and a guard that fails while FAIL is set.
    let manifest_path = fx.dir.join("package.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["dependencies"]["dep2"] = "file:./dep2".into();
    manifest["scripts"]["preinstall"] = "node -e \"process.exit(process.env.FAIL ? 7 : 0)\"".into();
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();
    std::fs::create_dir_all(fx.dir.join("dep2")).unwrap();
    std::fs::write(
        fx.dir.join("dep2/package.json"),
        r#"{"name":"dep2","version":"1.0.0"}"#,
    )
    .unwrap();
    let lockfile_names_dep2 = || {
        std::fs::read_dir(&fx.dir).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name.ends_with(".lock") || name.ends_with("-lock.yaml"))
                && std::fs::read_to_string(&path).unwrap().contains("dep2")
        })
    };
    let out = fx
        .command(".", &["update"])
        .env("FAIL", "1")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(7),
        "the failing guard fails the update"
    );
    assert!(!lockfile_names_dep2(), "the lockfile is untouched");
    fx.hooks(&["update"]);
    assert!(
        lockfile_names_dep2(),
        "without the failure the update writes it"
    );
}

#[test]
fn workspace_add_runs_the_install_stages_of_the_root_and_the_edited_project() {
    let fx = Fixture::new("add");
    workspace(&fx);
    // The root listed among the workspace packages, as `.`.
    std::fs::write(
        fx.dir.join("pnpm-workspace.yaml"),
        "packages:\n  - .\n  - packages/*\n",
    )
    .unwrap();
    project(&fx.dir.join("packages/a"), "a", serde_json::json!({}));
    project(&fx.dir.join("packages/b"), "b", serde_json::json!({}));
    local_dep(&fx.dir.join("dep"));
    fx.hooks(&["install"]);
    // The root, which pnpm pushes into every workspace run, runs its
    // `preinstall` before anything is linked; `b` was not edited.
    assert_eq!(
        fx.hooks_in("packages/a", &["add", "file:../../dep"]),
        names(&[
            "root:pnpm:devPreinstall",
            "root:preinstall",
            "root:install",
            "root:postinstall",
            "a:preinstall+dep",
            "a:install+dep",
            "a:postinstall+dep",
        ])
    );
    assert_eq!(
        fx.hooks(&["add", "-w", "file:./dep"]),
        names(&[
            "root:pnpm:devPreinstall",
            "root:preinstall",
            "root:install+dep",
            "root:postinstall+dep",
        ])
    );
    let dep_spec = format!("file:{}", fx.dir.join("dep").display());
    // Every member edited: with the root they cover the workspace, so pnpm
    // runs the root's hooks alone.
    assert_eq!(
        fx.hooks(&["add", "--filter", "a", "--filter", "b", &dep_spec]),
        names(&[
            "root:pnpm:devPreinstall+dep",
            "root:preinstall+dep",
            "root:install+dep",
            "root:postinstall+dep",
        ])
    );
}

/// The outer run holds the project's lock and waits for the script, so a run
/// inside the script must not wait for that lock. Nor may it start any of the
/// project's scripts again, or one that runs the package manager would never end.
#[test]
fn a_project_script_can_run_nub_in_its_own_project() {
    for (sub, args) in [
        (".", r#"["install"]"#),
        (".", r#"["dedupe"]"#),
        (".", r#"["add", "-W", "file:./late"]"#),
        ("packages/a", r#"["install"]"#),
        (".", r#"["update"]"#),
        (".", r#"["update", "--filter", "a"]"#),
        (".", r#"["remove", "dep"]"#),
        (".", r#"["remove", "--filter", "a", "dep"]"#),
    ] {
        let fx = Fixture::new("nested");
        workspace(&fx);
        let dep = serde_json::json!({ "dep": "file:../../late" });
        project(&fx.dir.join("packages/a"), "a", dep);
        let manifest = fx.dir.join("package.json");
        let mut root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest).unwrap()).unwrap();
        root["dependencies"] = serde_json::json!({ "dep": "file:./late" });
        std::fs::write(&manifest, root.to_string()).unwrap();
        local_dep(&fx.dir.join("late"));
        std::fs::write(
            fx.dir.join("log.js"),
            format!(
                "const fs = require('fs');\n\
                 fs.appendFileSync(process.env.LC_LOG, process.env.npm_lifecycle_event + '\\n');\n\
                 if (process.env.npm_lifecycle_event !== 'postinstall') process.exit(0);\n\
                 const nested = require('child_process').spawnSync(\n\
                 process.env.LC_NUB, {args}, {{ cwd: '{sub}', stdio: 'inherit' }});\n\
                 process.exit(nested.status ?? 1);\n"
            ),
        )
        .unwrap();
        std::fs::write(&fx.log, "").unwrap();
        let mut outer = fx
            .command(".", &["install"])
            .env("LC_NUB", nub_binary())
            .spawn()
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let status = loop {
            if let Some(status) = outer.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                outer.kill().unwrap();
                panic!("`nub {args}` in {sub} waits for the install that waits for it");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };

        assert!(status.success(), "nested {args} in {sub}");
        let log = std::fs::read_to_string(&fx.log).unwrap();
        let mut ran = std::collections::BTreeSet::new();
        for hook in log.lines() {
            let again = !ran.insert(hook) || hook.contains("uninstall");
            assert!(!again, "nested {args} in {sub} ran {hook}:\n{log}");
        }
        assert!(ran.contains("postinstall"), "{log}");
    }
}

/// npm builds each linked directory in its link pass. A run inside the root's
/// `postinstall` comes after the outer run's pass, so it builds the directory
/// it adds, and leaves the outer run's to the outer run, and a second run in
/// the same `postinstall` leaves the first one's to the first.
#[test]
fn the_directories_a_project_script_links_are_each_built_once() {
    let f = Fixture::new("link-pass");
    for dir in ["old", "first", "second"] {
        project(&f.dir.join(dir), dir, serde_json::json!({}));
    }
    let manifest = serde_json::json!({
        "name": "app",
        "version": "1.0.0",
        "dependencies": { "old": "file:./old" },
        "scripts": { "postinstall": "node add.js" },
    });
    std::fs::write(f.dir.join("package.json"), manifest.to_string()).unwrap();
    std::fs::write(
        f.dir.join("package-lock.json"),
        r#"{"name":"app","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"app","version":"1.0.0"}}}"#,
    )
    .unwrap();
    std::fs::write(
        f.dir.join("add.js"),
        "const fs = require('fs');
         if (JSON.parse(fs.readFileSync('package.json')).dependencies.first) process.exit(0);
         for (const dir of ['first', 'second']) {
           const add = require('child_process').spawnSync(
             process.env.LC_NUB, ['add', `file:./${dir}`], { stdio: 'inherit' });
           if (add.status !== 0) process.exit(add.status ?? 1);
         }
",
    )
    .unwrap();
    std::fs::write(&f.log, "").unwrap();

    let out = f
        .command(".", &["install"])
        .env("LC_NUB", nub_binary())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = std::fs::read_to_string(&f.log).unwrap();
    let mut ran = std::collections::BTreeSet::new();
    for hook in log.lines() {
        assert!(ran.insert(hook), "{hook} ran twice:\n{log}");
    }
    for built in ["old:prepare", "first:prepare", "second:prepare"] {
        assert!(ran.contains(built), "{built}:\n{log}");
    }
}

/// A run inside the project's script notes a directory once its hooks have
/// run, so an add retried after the directory's `prepare` failed builds it.
#[test]
fn a_retried_add_builds_the_directory_whose_hook_failed() {
    let f = Fixture::new("link-retry");
    project(&f.dir.join("dep"), "dep", serde_json::json!({}));
    std::fs::write(
        f.dir.join("dep/log.js"),
        "const fs = require('fs');
         const hook = process.env.npm_lifecycle_event;
         if (hook === 'prepare' && !fs.existsSync('failed')) {
           fs.writeFileSync('failed', '');
           process.exit(1);
         }
         fs.appendFileSync(process.env.LC_LOG, `dep:${hook}\n`);
",
    )
    .unwrap();
    let manifest = serde_json::json!({
        "name": "app",
        "version": "1.0.0",
        "scripts": { "postinstall": "node add.js" },
    });
    std::fs::write(f.dir.join("package.json"), manifest.to_string()).unwrap();
    std::fs::write(
        f.dir.join("package-lock.json"),
        r#"{"name":"app","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"app","version":"1.0.0"}}}"#,
    )
    .unwrap();
    std::fs::write(
        f.dir.join("add.js"),
        "if (process.env.LC_RETRY) process.exit(0);
         const add = () => require('child_process').spawnSync(
           process.env.LC_NUB, ['add', 'file:./dep'],
           { stdio: 'inherit', env: { ...process.env, LC_RETRY: '1' } }).status;
         process.exit(add() === 0 || add() === 0 ? 0 : 1);
",
    )
    .unwrap();
    std::fs::write(&f.log, "").unwrap();

    let out = f
        .command(".", &["install"])
        .env("LC_NUB", nub_binary())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = std::fs::read_to_string(&f.log).unwrap();
    let prepared = log.lines().filter(|line| *line == "dep:prepare").count();
    assert_eq!(prepared, 1, "{log}");
}

/// The install state describes the last install that finished. One that failed
/// after it relinked the tree, followed by putting `package.json` back, leaves
/// that state matching every input while `node_modules` holds the other tree.
#[test]
fn an_install_that_failed_is_not_up_to_date_once_its_edit_is_reverted() {
    let f = Fixture::new("unfinished");
    let manifest = |dep: &str, postinstall: &str| {
        serde_json::json!({
            "name": "app",
            "version": "1.0.0",
            "private": true,
            "dependencies": { "dep": format!("file:./{dep}") },
            "scripts": { "postinstall": postinstall, "hi": "echo hi" },
        })
        .to_string()
    };
    for dep in ["one", "two"] {
        local_dep(&f.dir.join(dep));
        std::fs::write(f.dir.join(dep).join("which"), dep).unwrap();
    }
    let run = |args: &[&str]| {
        let out = f.command(".", args).output().expect("failed to spawn nub");
        let text = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    };
    let installed = || std::fs::read_to_string(f.dir.join("node_modules/dep/which")).unwrap();

    std::fs::write(f.dir.join("package.json"), manifest("one", "exit 0")).unwrap();
    assert!(run(&["install"]).0);
    let lockfile = std::fs::read(f.dir.join("nub.lock")).unwrap();
    let (_, settled) = run(&["install"]);
    assert!(settled.contains("Already up to date"), "control: {settled}");

    std::fs::write(f.dir.join("package.json"), manifest("two", "exit 1")).unwrap();
    assert!(!run(&["install"]).0, "the postinstall fails");
    assert_eq!(installed(), "two", "the failed install changed the tree");

    std::fs::write(f.dir.join("package.json"), manifest("one", "exit 0")).unwrap();
    std::fs::write(f.dir.join("nub.lock"), lockfile).unwrap();
    let (_, ran) = run(&["run", "hi"]);
    assert!(ran.contains("did not finish"), "nub run: {ran}");
    let (_, healed) = run(&["install"]);
    assert_eq!(installed(), "one", "nub install: {healed}");

    let (_, ran) = run(&["run", "hi"]);
    assert!(!ran.contains("out of date"), "nub run, healed: {ran}");
    let (_, settled) = run(&["install"]);
    assert!(settled.contains("Already up to date"), "healed: {settled}");
}

/// `stateDir` moves the install's state, and with it the mark an install that
/// did not finish leaves. `nub run` has to look for the mark where it is.
#[test]
fn nub_run_finds_an_unfinished_install_in_the_configured_state_dir() {
    let f = Fixture::new("state-dir");
    for dep in ["one", "two"] {
        local_dep(&f.dir.join(dep));
    }
    std::fs::write(f.dir.join(".npmrc"), "stateDir=install-state\n").unwrap();
    let manifest = |dep: &str, postinstall: &str| {
        serde_json::json!({
            "name": "app",
            "version": "1.0.0",
            "private": true,
            "dependencies": { "dep": format!("file:./{dep}") },
            "scripts": { "postinstall": postinstall, "hi": "echo hi" },
        })
        .to_string()
    };
    let run = |args: &[&str]| {
        let out = f.command(".", args).output().expect("failed to spawn nub");
        let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        (out.status.success(), text)
    };

    std::fs::write(f.dir.join("package.json"), manifest("one", "exit 0")).unwrap();
    assert!(run(&["install"]).0);
    assert!(
        f.dir.join("install-state/.nub-state").is_dir(),
        "the state is in the configured directory"
    );
    std::fs::write(f.dir.join("package.json"), manifest("two", "exit 1")).unwrap();
    assert!(!run(&["install"]).0, "the postinstall fails");

    let (_, ran) = run(&["run", "hi"]);
    assert!(ran.contains("did not finish"), "nub run: {ran}");
}

/// The install records the `package.json` it resolved from. One edited while
/// the install ran, here by the install's own `postinstall`, was not installed,
/// so the next install must not call the project up to date.
#[test]
fn an_edit_made_during_an_install_is_installed_by_the_next() {
    let f = Fixture::new("edit-during");
    for dep in ["one", "two"] {
        local_dep(&f.dir.join(dep));
    }
    std::fs::write(
        f.dir.join("edit.js"),
        "const fs = require('fs');\n\
         const manifest = JSON.parse(fs.readFileSync('package.json'));\n\
         manifest.dependencies.two = 'file:./two';\n\
         fs.writeFileSync('package.json', JSON.stringify(manifest));\n",
    )
    .unwrap();
    let manifest = serde_json::json!({
        "name": "app",
        "version": "1.0.0",
        "private": true,
        "dependencies": { "one": "file:./one" },
        "scripts": { "postinstall": "node edit.js" },
    });
    std::fs::write(f.dir.join("package.json"), manifest.to_string()).unwrap();
    let install = || {
        let out = f
            .command(".", &["install"])
            .output()
            .expect("failed to spawn nub");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };

    install();
    assert!(
        !f.dir.join("node_modules/two").exists(),
        "edited after the read"
    );
    let next = install();
    assert!(f.dir.join("node_modules/two").exists(), "{next}");
}

/// A `virtualStoreOnly` install links no tree and records none, so it cannot
/// settle what the install before it left unfinished.
#[test]
fn a_store_only_install_does_not_settle_an_unfinished_tree() {
    let f = Fixture::new("store-only");
    for dep in ["one", "two"] {
        local_dep(&f.dir.join(dep));
        std::fs::write(f.dir.join(dep).join("which"), dep).unwrap();
    }
    let write = |file: &str, text: &str| std::fs::write(f.dir.join(file), text).unwrap();
    let manifest = |dep: &str, postinstall: &str| {
        write(
            "package.json",
            &serde_json::json!({
                "name": "app",
                "version": "1.0.0",
                "private": true,
                "dependencies": { "dep": format!("file:./{dep}") },
                "scripts": { "postinstall": postinstall },
            })
            .to_string(),
        );
    };
    let install = || f.command(".", &["install"]).output().unwrap();
    let installed = || std::fs::read_to_string(f.dir.join("node_modules/dep/which")).unwrap();

    manifest("one", "exit 0");
    assert!(install().status.success());
    let lockfile = std::fs::read_to_string(f.dir.join("nub.lock")).unwrap();

    manifest("two", "exit 1");
    assert!(!install().status.success(), "the postinstall fails");
    assert_eq!(installed(), "two", "the failed install changed the tree");
    write(".npmrc", "virtualStoreOnly=true\n");
    let store_only = install();
    assert!(store_only.status.success(), "{store_only:?}");

    std::fs::remove_file(f.dir.join(".npmrc")).unwrap();
    manifest("one", "exit 0");
    write("nub.lock", &lockfile);
    let healed = install();
    assert_eq!(installed(), "one", "{healed:?}");
}

/// A script that installs leaves its own tree, so its own state must stay too.
/// The outer install's would match the old inputs once the script's edit is
/// reverted, over a `node_modules` that holds the script's version.
#[test]
fn a_tree_that_a_script_changed_keeps_the_state_of_that_change() {
    for linker in ["isolated", "hoisted"] {
        let f = Fixture::new("nested-state");
        for dep in ["one", "two"] {
            local_dep(&f.dir.join(dep));
            std::fs::write(f.dir.join(dep).join("which"), dep).unwrap();
        }
        std::fs::write(f.dir.join(".npmrc"), format!("node-linker={linker}\n")).unwrap();
        std::fs::write(
            f.dir.join("nest.js"),
            "if (!process.env.LC_NEST) process.exit(0);\n\
             const args = ['add', 'dep@file:./two'];\n\
             const nested = require('child_process').spawnSync(\n\
             process.env.LC_NEST, args, { stdio: 'inherit' });\n\
             process.exit(nested.status ?? 1);\n",
        )
        .unwrap();
        let manifest = serde_json::json!({
            "name": "app",
            "version": "1.0.0",
            "private": true,
            "dependencies": { "dep": "file:./one" },
            "scripts": { "postinstall": "node nest.js" },
        });
        let inputs = ["package.json", "nub.lock"].map(|name| f.dir.join(name));
        std::fs::write(&inputs[0], manifest.to_string()).unwrap();
        let install = |nest: bool| {
            let mut cmd = f.command(".", &["install"]);
            if nest {
                cmd.env("LC_NEST", nub_binary());
            }
            let out = cmd.output().expect("failed to spawn nub");
            assert!(out.status.success(), "{linker}: {out:?}");
            String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
        };
        let installed = || std::fs::read_to_string(f.dir.join("node_modules/dep/which")).unwrap();

        install(false);
        let before = inputs.clone().map(|path| std::fs::read(path).unwrap());
        std::fs::remove_dir_all(f.dir.join("node_modules")).unwrap();
        install(true);
        assert_eq!(installed(), "two", "{linker}: the script's install");
        let settled = install(false);
        assert!(
            settled.contains("Already up to date"),
            "{linker}: {settled}"
        );

        for (path, text) in inputs.iter().zip(before) {
            std::fs::write(path, text).unwrap();
        }
        let reverted = install(false);
        assert_eq!(installed(), "one", "{linker}: {reverted}");
    }
}

/// A `--prod` install inside a script relinks the tree and writes no state. The
/// outer install writes none either, since its own tree is gone, so no state
/// describes the tree and it has to stay marked unfinished.
#[test]
fn a_tree_a_script_relinked_without_recording_it_stays_unfinished() {
    let f = Fixture::new("nested-prod");
    for dep in ["one", "two"] {
        local_dep(&f.dir.join(dep));
        std::fs::write(f.dir.join(dep).join("which"), dep).unwrap();
    }
    std::fs::write(
        f.dir.join("nest.js"),
        "if (!process.env.LC_NEST) process.exit(0);\n\
         const nested = require('child_process').spawnSync(\n\
         process.env.LC_NEST, ['install', '--prod'], { stdio: 'inherit' });\n\
         process.exit(nested.status ?? 1);\n",
    )
    .unwrap();
    let manifest = |dep: &str| {
        serde_json::json!({
            "name": "app",
            "version": "1.0.0",
            "private": true,
            "dependencies": { "dep": format!("file:./{dep}") },
            "scripts": { "postinstall": "node nest.js" },
        })
        .to_string()
    };
    let inputs = ["package.json", "nub.lock"].map(|name| f.dir.join(name));
    let install = |nest: bool| {
        let mut cmd = f.command(".", &["install"]);
        if nest {
            cmd.env("LC_NEST", nub_binary());
        }
        let out = cmd.output().expect("failed to spawn nub");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };
    let installed = || std::fs::read_to_string(f.dir.join("node_modules/dep/which")).unwrap();

    std::fs::write(&inputs[0], manifest("one")).unwrap();
    install(false);
    let before = inputs.clone().map(|path| std::fs::read(path).unwrap());
    std::fs::write(&inputs[0], manifest("two")).unwrap();
    install(true);
    assert_eq!(installed(), "two", "the script's install");

    for (path, text) in inputs.iter().zip(before) {
        std::fs::write(path, text).unwrap();
    }
    let reverted = install(false);
    assert_eq!(installed(), "one", "{reverted}");
}

/// Released versions keep project locks in `fslock/` under the temp directory,
/// made by the first user of the machine for themselves. A directory this user
/// cannot write to stands in for theirs.
#[cfg(unix)]
#[test]
fn an_install_gets_past_a_lock_directory_it_cannot_write_to() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("foreign-locks");
    project(&f.dir, "app", serde_json::json!({}));
    let temp = f.dir.with_file_name("tmp");
    std::fs::create_dir_all(temp.join("fslock")).unwrap();
    std::fs::set_permissions(temp.join("fslock"), std::fs::Permissions::from_mode(0o555)).unwrap();

    let mut install = f.command(".", &["install"]);
    let out = install.env("TMPDIR", &temp).output().unwrap();

    assert!(out.status.success(), "{out:?}");
}
