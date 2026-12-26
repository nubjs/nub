//! Cross-platform happy-path smoke tests for the `aube` binary.
//!
//! Deliberately small: a handful of hermetic checks that exercise the
//! CLI entry point, a no-op install, and the lifecycle script runner
//! without touching the network or the user's real store. The heavier
//! coverage lives in the BATS suite under `test/`, which only runs on
//! Unix. These tests fill the gap for the Windows CI job.

use assert_cmd::Command;
use predicates::boolean::PredicateBooleanExt;
use serde_json::json;
use std::fs;
use std::sync::{Mutex, MutexGuard, OnceLock};
use tempfile::TempDir;

/// Build an isolated project root plus private `HOME` / aube store /
/// cache so the test can't see or mutate the developer's real state.
struct Sandbox {
    _root: TempDir,
    project: std::path::PathBuf,
    home: std::path::PathBuf,
    store: std::path::PathBuf,
    cache: std::path::PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("aube-e2e-")
            .tempdir()
            .unwrap();
        let project = root.path().join("project");
        let home = root.path().join("home");
        let store = root.path().join("store");
        let cache = root.path().join("cache");
        for dir in [&project, &home, &store, &cache] {
            fs::create_dir_all(dir).unwrap();
        }
        Self {
            _root: root,
            project,
            home,
            store,
            cache,
        }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("aube").unwrap();
        cmd.current_dir(&self.project)
            .env_remove("AUBE_CONFIG")
            // Makes a bare `install` a frozen one.
            .env_remove("CI")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("AUBE_STORE_DIR", &self.store)
            .env("AUBE_CACHE_DIR", &self.cache)
            .env("XDG_CACHE_HOME", &self.cache)
            .env("NO_COLOR", "1");
        cmd
    }

    fn write_manifest(&self, contents: &str) {
        fs::write(self.project.join("package.json"), contents).unwrap();
    }

    fn write_file(&self, rel: &str, contents: &str) {
        let path = self.project.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
}

/// Whether any file named `marker` exists anywhere under `dir`. Used to
/// find a lifecycle script's output without hard-coding the hashed
/// virtual-store path it lands in.
fn marker_exists_under(dir: &std::path::Path, marker: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            if marker_exists_under(&path, marker) {
                return true;
            }
        } else if entry.file_name() == marker {
            return true;
        }
    }
    false
}

fn e2e_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    match LOCK.get_or_init(|| Mutex::new(())).lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[test]
fn version_flag_reports_binary_version() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicates::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_flag_lists_install_command() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("install"));
}

#[cfg(unix)]
#[test]
fn aubr_replaces_itself_with_the_final_script_shell() {
    use std::os::unix::fs::symlink;
    use std::process::Stdio;

    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(r#"{"name":"exec-handoff","private":true,"scripts":{"pid":"echo $$"}}"#);
    let aubr = sbx._root.path().join("aubr");
    symlink(assert_cmd::cargo::cargo_bin!("aube"), &aubr).unwrap();

    let child = std::process::Command::new(aubr)
        .args(["--no-install", "pid"])
        .current_dir(&sbx.project)
        .env_remove("AUBE_CONFIG")
        .env("HOME", &sbx.home)
        .env("AUBE_STORE_DIR", &sbx.store)
        .env("AUBE_CACHE_DIR", &sbx.cache)
        .env("XDG_CACHE_HOME", &sbx.cache)
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let child_pid = child.id();
    let output = child.wait_with_output().unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        child_pid.to_string()
    );
}

#[cfg(unix)]
#[test]
fn aubr_keeps_control_when_a_post_script_must_run() {
    use assert_cmd::assert::OutputAssertExt;
    use std::os::unix::fs::symlink;

    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(
        r#"{"name":"exec-handoff","private":true,"scripts":{"build":"echo build","postbuild":"echo postbuild"}}"#,
    );
    let aubr = sbx._root.path().join("aubr");
    symlink(assert_cmd::cargo::cargo_bin!("aube"), &aubr).unwrap();

    std::process::Command::new(aubr)
        .args(["--no-install", "build"])
        .current_dir(&sbx.project)
        .env_remove("AUBE_CONFIG")
        .env("HOME", &sbx.home)
        .env("AUBE_STORE_DIR", &sbx.store)
        .env("AUBE_CACHE_DIR", &sbx.cache)
        .env("XDG_CACHE_HOME", &sbx.cache)
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicates::str::contains("build\npostbuild\n"));
}

#[test]
fn dynamic_completion_keeps_stdout_when_use_stderr_is_configured() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    fs::write(sbx.project.join(".npmrc"), "use-stderr=true\n").unwrap();

    sbx.cmd()
        .args([
            "__complete_word__",
            "--shell",
            "bash",
            "--line",
            "aube config get ",
            "--cursor",
            "16",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("auto-install-peers"));
}

#[test]
fn dynamic_completion_rejects_an_invalid_dir() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(r#"{"dependencies":{"react":"^19"}}"#);

    sbx.cmd()
        .args([
            "__complete_word__",
            "--shell",
            "bash",
            "--line",
            "aube -C missing add ",
            "--cursor",
            "20",
            "--candidates",
            "package",
        ])
        .assert()
        .success()
        .stdout("");
}

#[test]
fn install_on_manifest_without_deps_creates_state_file() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(r#"{"name":"e2e-empty","version":"0.0.0"}"#);

    sbx.cmd().arg("install").assert().success();

    assert!(
        sbx.project.join("node_modules/.aube-state").exists(),
        "expected aube to drop a state file after install"
    );
}

#[test]
fn run_executes_a_simple_script() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(
        r#"{
            "name": "e2e-run",
            "version": "0.0.0",
            "scripts": { "greet": "echo aube-e2e-ok" }
        }"#,
    );

    sbx.cmd()
        .arg("run")
        .arg("greet")
        .assert()
        .success()
        .stdout(predicates::str::contains("aube-e2e-ok"));
}

// --- standalone exit-code contract ---------------------------------------
//
// The command layer (`aube::commands::*::run`) no longer calls
// `std::process::exit` directly: a failing command returns a propagatable
// exit code that the binary's single `std::process::exit` (in `main.rs`)
// applies. That keeps the layer embed-safe — a host driving aube as a
// library is handed the code instead of being hard-killed. These tests pin
// the *standalone* contract so the indirection stays byte-for-byte: the code
// the user sees on the command line must be unchanged by the refactor.

#[test]
fn run_propagates_a_failing_scripts_exact_exit_code() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(
        r#"{
            "name": "e2e-exit",
            "version": "0.0.0",
            "scripts": { "boom": "exit 7" }
        }"#,
    );

    // The child's exit code (7) must surface as aube's own exit code,
    // not be flattened to a generic 1 — this is the path that previously
    // called `std::process::exit(exit_code_from_status(status))` in place.
    sbx.cmd()
        .args(["run", "--no-install", "boom"])
        .assert()
        .code(7);
}

#[test]
fn run_if_present_on_missing_script_exits_zero() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(r#"{"name":"e2e-ifpresent","version":"0.0.0"}"#);

    // The `--if-present` no-op path returns `Ok(None)` (success) rather
    // than a non-zero code; pin it so the success side of the contract
    // can't silently start exiting non-zero.
    sbx.cmd()
        .args(["run", "--no-install", "--if-present", "nope"])
        .assert()
        .success();
}

#[test]
fn run_failing_pre_script_short_circuits_with_its_code() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(
        r#"{
            "name": "e2e-prescript",
            "version": "0.0.0",
            "scripts": { "prebuild": "exit 5", "build": "echo MAIN_RAN" }
        }"#,
    );

    // A failing pre-script propagates its exact code (5) AND stops the
    // chain before the main script runs — the previous in-place exit gave
    // the same ordering, so the short-circuit must be preserved.
    sbx.cmd()
        .args(["run", "--no-install", "build"])
        .assert()
        .code(5)
        .stdout(predicates::str::contains("MAIN_RAN").not());
}

#[test]
fn approve_builds_surfaces_and_runs_a_local_source_dep() {
    // Regression for the `file:`-dep approve-builds dead-end: install
    // reports a local-source dependency's build script, but
    // `ignored-builds` / `approve-builds` then reported nothing to
    // approve — the warned dep was keyed only in the install-recorded
    // set, never in the store the enumeration read. This pins the whole
    // contract: the dep is listed, approving it writes the *source* key
    // (a bare name never authorizes a source-backed build), and the
    // build runs during that same `approve-builds` call, then survives
    // the next install while the warning clears.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();

    // A directory dependency is fully offline — no registry, no network.
    // Its postinstall drops a marker so we can prove the script ran.
    sbx.write_file(
        "dep/package.json",
        r#"{
            "name": "dep",
            "version": "1.0.0",
            "scripts": { "postinstall": "node -e \"require('fs').writeFileSync('BUILT_527_MARKER','ok')\"" }
        }"#,
    );
    sbx.write_manifest(
        r#"{
            "name": "e2e-approve-local",
            "version": "0.0.0",
            "dependencies": { "dep": "file:./dep" }
        }"#,
    );

    // Install gates the build and, under the default `strictDepBuilds`,
    // fails naming the source key — after linking, so the dep is in place
    // and the next step is approving it. A repeat install from the
    // up-to-date state fails the same way.
    for _ in 0..2 {
        sbx.cmd()
            .arg("install")
            .assert()
            .code(1)
            .stderr(predicates::str::contains("ERR_AUBE_IGNORED_BUILDS"))
            .stderr(predicates::str::contains("dep@file:dep"));
    }
    let node_modules = sbx.project.join("node_modules");
    assert!(
        node_modules.join("dep/package.json").exists(),
        "the failing install must still link the dependency"
    );
    // Naming the package to `rebuild` does not approve it either.
    sbx.cmd()
        .args(["rebuild", "dep"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("ERR_AUBE_IGNORED_BUILDS"));
    assert!(
        !marker_exists_under(&node_modules, "BUILT_527_MARKER"),
        "postinstall must not run before approval"
    );

    // The dead-end: `ignored-builds` must now list the local dep by its
    // source key (it previously printed "No ignored builds").
    sbx.cmd()
        .arg("ignored-builds")
        .assert()
        .success()
        .stdout(predicates::str::contains("dep@file:dep"));

    // Approving records the source key AND runs the build in the same
    // invocation, exactly like a registry dep. The scoped rebuild reaches
    // the tree because approval cannot move a local dep's cell: the
    // build-state-sensitive graph hash is applied only by
    // `virtual_store_subdir` (the shared global store, which `file:` deps
    // never enter), never by the `aube_dir_entry_name` that
    // `materialized_pkg_dir` reconstructs.
    sbx.cmd()
        .args(["approve-builds", "--all"])
        .assert()
        .success();
    assert!(
        marker_exists_under(&node_modules, "BUILT_527_MARKER"),
        "approve-builds must run a local-source dep's build in the same invocation"
    );

    // Reinstalling keeps the build and clears the failure.
    sbx.cmd()
        .arg("install")
        .assert()
        .success()
        .stderr(predicates::str::contains("dep@file:dep").not());
    assert!(
        marker_exists_under(&node_modules, "BUILT_527_MARKER"),
        "the approved build must survive a reinstall"
    );
    sbx.cmd()
        .arg("ignored-builds")
        .assert()
        .success()
        .stdout(predicates::str::contains("No ignored builds"));
}

/// The packages a dependency bundles are not resolved, so they have to come
/// with its files.
#[test]
fn a_file_dependency_is_installed_with_what_it_bundles() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_file(
        "dep/package.json",
        r#"{ "name": "dep", "version": "1.0.0", "dependencies": { "bundled": "1.0.0" }, "bundleDependencies": ["bundled"] }"#,
    );
    sbx.write_file(
        "dep/node_modules/bundled/package.json",
        r#"{ "name": "bundled", "version": "1.0.0" }"#,
    );
    sbx.write_file("dep/node_modules/bundled/index.js", "first");
    sbx.write_manifest(r#"{ "name": "app", "dependencies": { "dep": "file:./dep" } }"#);
    let installed = sbx
        .project
        .join("node_modules/dep/node_modules/bundled/index.js");
    let bundled = || std::fs::read_to_string(&installed).unwrap_or_default();

    sbx.cmd().arg("install").assert().success();
    assert_eq!(bundled(), "first");
    sbx.write_file("dep/node_modules/bundled/index.js", "changed");
    sbx.cmd().arg("install").assert().success();
    assert_eq!(bundled(), "changed", "a change to the bundle is installed");
    sbx.cmd()
        .arg("install")
        .env("npm_config_deploy_all_files", "true")
        .assert()
        .success();
    assert_eq!(bundled(), "changed", "deployAllFiles keeps the bundle");
}

/// A `file:` dependency whose postinstall writes `marker` into its own dir.
fn write_marker_dep(sbx: &Sandbox, name: &str, marker: &str) {
    sbx.write_file(
        &format!("{name}/package.json"),
        &format!(
            r#"{{
                "name": "{name}",
                "version": "1.0.0",
                "scripts": {{ "postinstall": "node -e \"require('fs').writeFileSync('{marker}','ok')\"" }}
            }}"#
        ),
    );
}

#[test]
fn allow_build_records_denials_and_never_overturns_one() {
    // pnpm 12's `--allow-build` grammar: `!pkg` records a denial, and an
    // approval of a package the project denies is refused rather than
    // silently flipping the entry.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    write_marker_dep(&sbx, "dep", "DENIED_DEP_BUILT");
    sbx.write_manifest(r#"{"name":"e2e-allow-build-denial","version":"0.0.0"}"#);

    sbx.cmd()
        .args(["add", "file:./dep", "--allow-build=!dep"])
        .assert()
        .success();
    let manifest = fs::read_to_string(sbx.project.join("package.json")).unwrap();
    assert!(
        manifest.contains(r#""dep": false"#),
        "`--allow-build=!dep` must record a denial:\n{manifest}"
    );

    sbx.cmd()
        .args(["add", "file:./dep", "--allow-build=dep"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains(
            "ERR_AUBE_OVERRIDING_IGNORED_BUILT_DEPENDENCIES",
        ));
    assert_eq!(
        fs::read_to_string(sbx.project.join("package.json")).unwrap(),
        manifest,
        "a refused approval must leave the denial in place"
    );
    assert!(!marker_exists_under(
        &sbx.project.join("node_modules"),
        "DENIED_DEP_BUILT"
    ));
}

#[test]
fn rebuild_and_ignored_builds_honor_a_workspace_members_approval() {
    // Install builds what a member's manifest approves. `rebuild` and
    // `ignored-builds` must read the same approvals: naming a package to
    // `rebuild` does not bypass the policy, so a root-only read would report
    // an approved package as unapproved.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    write_marker_dep(&sbx, "dep", "MEMBER_BUILT");
    sbx.write_manifest(
        r#"{"name":"e2e-member-approval","version":"0.0.0","private":true,"workspaces":["packages/*"]}"#,
    );
    sbx.write_file(
        "packages/a/package.json",
        r#"{
            "name": "a",
            "version": "1.0.0",
            "dependencies": { "dep": "file:../../dep" },
            "aube": { "allowBuilds": { "dep@file:dep": true } }
        }"#,
    );

    sbx.cmd().arg("install").assert().success();
    assert!(marker_exists_under(
        &sbx.project.join("node_modules"),
        "MEMBER_BUILT"
    ));
    sbx.cmd().args(["rebuild", "dep"]).assert().success();
    sbx.cmd()
        .arg("ignored-builds")
        .assert()
        .success()
        .stdout(predicates::str::contains("No ignored builds"));
}

#[test]
fn ignored_builds_reads_what_an_earlier_release_saved_of_a_git_package() {
    // The install state named a clone by the address in the lockfile, without
    // the `git+` that approvals are written with.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let repo = "https://git.example.com/acme/dep.git";
    let sha = "0123456789012345678901234567890123456789";
    sbx.write_manifest(&format!(
        r#"{{"name":"e2e-saved-git-build","version":"0.0.0","dependencies":{{"dep":"git+{repo}"}}}}"#
    ));
    sbx.write_file(
        "aube-lock.yaml",
        &format!(
            "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      dep:\n        specifier: git+{repo}\n        version: {repo}#{sha}\n\npackages:\n\n  dep@{repo}#{sha}:\n    resolution: {{commit: {sha}, repo: {repo}, type: git}}\n\nsnapshots:\n\n  dep@{repo}#{sha}: {{}}\n"
        ),
    );
    sbx.write_file(
        "node_modules/.aube-state/state.json",
        &format!(
            r#"{{"lockfile_hash":"","package_json_hashes":{{}},"aube_version":"0.0.0","unreviewed_builds":["dep@{repo}#{sha}"]}}"#
        ),
    );

    sbx.cmd()
        .arg("ignored-builds")
        .assert()
        .success()
        .stdout(predicates::str::contains(format!("dep@git+{repo}#{sha}")));
}

#[test]
fn remove_runs_postuninstall_before_reporting_an_unapproved_build() {
    // pnpm 12 runs `postuninstall` inside a remove's install and raises
    // `ERR_PNPM_IGNORED_BUILDS` only after it.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    write_marker_dep(&sbx, "dep", "DEP_BUILT");
    sbx.write_file(
        "other/package.json",
        r#"{"name":"other","version":"1.0.0"}"#,
    );
    sbx.write_manifest(
        r#"{
            "name": "e2e-remove-hooks",
            "version": "0.0.0",
            "dependencies": { "dep": "file:./dep", "other": "file:./other" },
            "scripts": { "postuninstall": "node -e \"require('fs').writeFileSync('POSTUNINSTALL_RAN','ok')\"" }
        }"#,
    );

    sbx.cmd().arg("install").assert().code(1);
    sbx.cmd()
        .args(["remove", "other"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("ERR_AUBE_IGNORED_BUILDS"));
    assert!(
        sbx.project.join("POSTUNINSTALL_RAN").exists(),
        "postuninstall must run before the unapproved build fails the remove"
    );
    let manifest = fs::read_to_string(sbx.project.join("package.json")).unwrap();
    assert!(!manifest.contains(r#""other""#), "{manifest}");
}

#[test]
fn filtered_rebuild_builds_only_the_selected_projects_dependencies() {
    // Members of a shared-lockfile workspace have no lockfile of their own,
    // so a filtered rebuild works from the root's, over the selected
    // projects' dependencies only.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let log = sbx.project.join("builds.log");
    let log_js = log.display().to_string().replace('\\', "/");
    for name in ["x", "y"] {
        sbx.write_file(
            &format!("{name}/package.json"),
            &format!(
                r#"{{
                    "name": "{name}",
                    "version": "1.0.0",
                    "scripts": {{ "postinstall": "node -e \"require('fs').appendFileSync('{log_js}','{name};')\"" }}
                }}"#
            ),
        );
    }
    sbx.write_manifest(
        r#"{
            "name": "e2e-filtered-rebuild",
            "version": "0.0.0",
            "private": true,
            "workspaces": ["packages/*"],
            "aube": { "allowBuilds": { "x@file:x": true, "y@file:y": true } }
        }"#,
    );
    sbx.write_file(
        "packages/a/package.json",
        r#"{"name":"a","version":"1.0.0","dependencies":{"x":"file:../../x"}}"#,
    );
    sbx.write_file(
        "packages/b/package.json",
        r#"{"name":"b","version":"1.0.0","dependencies":{"y":"file:../../y"}}"#,
    );

    sbx.cmd().arg("install").assert().success();
    assert_eq!(fs::read_to_string(&log).unwrap().len(), "x;y;".len());
    fs::write(&log, "").unwrap();
    sbx.cmd()
        .args(["--filter", "a", "rebuild"])
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&log).unwrap(), "x;");
}

#[test]
fn filtered_rebuild_keeps_the_dependency_groups_the_install_linked() {
    // After `install --prod`, a package one member uses only as a
    // devDependency is installed solely for the member that needs it in
    // production. pnpm rebuilds it only when that member is selected.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let log = sbx.project.join("builds.log");
    let log_js = log.display().to_string().replace('\\', "/");
    sbx.write_file(
        "x/package.json",
        &format!(
            r#"{{
                "name": "x",
                "version": "1.0.0",
                "scripts": {{ "postinstall": "node -e \"require('fs').appendFileSync('{log_js}','x;')\"" }}
            }}"#
        ),
    );
    sbx.write_manifest(
        r#"{
            "name": "e2e-filtered-rebuild-prod",
            "version": "0.0.0",
            "private": true,
            "workspaces": ["packages/*"],
            "aube": { "allowBuilds": { "x@file:x": true } }
        }"#,
    );
    sbx.write_file(
        "packages/a/package.json",
        r#"{"name":"a","version":"1.0.0","devDependencies":{"x":"file:../../x"}}"#,
    );
    sbx.write_file(
        "packages/b/package.json",
        r#"{"name":"b","version":"1.0.0","dependencies":{"x":"file:../../x"}}"#,
    );

    sbx.cmd().args(["install", "--prod"]).assert().success();
    fs::write(&log, "").unwrap();
    sbx.cmd()
        .args(["--filter", "a", "rebuild"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "",
        "a's devDependency was not installed"
    );
    sbx.cmd()
        .args(["--filter", "b", "rebuild"])
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&log).unwrap(), "x;");
}

#[test]
fn dangerously_allow_all_builds_from_npmrc_runs_builds_but_keeps_denials() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    write_marker_dep(&sbx, "open", "OPEN_BUILT");
    write_marker_dep(&sbx, "denied", "DENIED_BUILT");
    sbx.write_manifest(
        r#"{
            "name": "e2e-allow-all-npmrc",
            "version": "0.0.0",
            "dependencies": { "open": "file:./open", "denied": "file:./denied" },
            "aube": { "allowBuilds": { "denied": false } }
        }"#,
    );
    sbx.write_file(".npmrc", "dangerouslyAllowAllBuilds=true\n");

    sbx.cmd().arg("install").assert().success();
    let node_modules = sbx.project.join("node_modules");
    assert!(marker_exists_under(&node_modules, "OPEN_BUILT"));
    assert!(
        !marker_exists_under(&node_modules, "DENIED_BUILT"),
        "an explicit `false` must outrank dangerouslyAllowAllBuilds"
    );
}

#[test]
fn dependency_build_finishes_before_its_consumers_build_starts() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();

    sbx.write_file(
        "child/package.json",
        r#"{
            "name": "build-child",
            "version": "1.0.0",
            "scripts": {
                "postinstall": "node -e \"setTimeout(() => require('fs').writeFileSync('READY', 'ok'), 300)\""
            }
        }"#,
    );
    sbx.write_file(
        "parent/package.json",
        r#"{
            "name": "build-parent",
            "version": "1.0.0",
            "dependencies": { "build-child": "file:../child" },
            "scripts": {
                "postinstall": "node -e \"const fs=require('fs'), p=require('path').join(require('path').dirname(require.resolve('build-child/package.json')), 'READY'); if (!fs.existsSync(p)) process.exit(17); fs.writeFileSync('PARENT_READY', 'ok')\""
            }
        }"#,
    );
    sbx.write_manifest(
        r#"{
            "name": "dependency-build-order-e2e",
            "version": "1.0.0",
            "dependencies": { "build-parent": "file:./parent" }
        }"#,
    );

    sbx.cmd()
        .args(["install", "--dangerously-allow-all-builds"])
        .assert()
        .success();
    let node_modules = sbx.project.join("node_modules");
    assert!(
        marker_exists_under(&node_modules, "READY"),
        "build-child's postinstall never wrote READY under {}",
        node_modules.display()
    );
    // The parent's postinstall exits 17 when READY is missing, so reaching
    // PARENT_READY is the ordering assertion: without phases the parent starts
    // while the child is still inside its 300ms timer and the install fails.
    assert!(
        marker_exists_under(&node_modules, "PARENT_READY"),
        "build-parent's postinstall never wrote PARENT_READY under {}",
        node_modules.display()
    );
}

// --- optional-dependency build failures are non-fatal ---------------------
//
// A package reachable only through `optionalDependencies` is one the project
// declared it can live without, so npm (`_handleOptionalFailure`) and pnpm
// (`buildDependency`'s catch) both let its build fail without failing the
// install. Both tests use `file:` directory deps, so they are fully offline.

#[test]
fn a_failing_optional_dependency_build_does_not_fail_the_install() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_file(
        "required-dep/package.json",
        r#"{
            "name": "required-dep",
            "version": "1.0.0",
            "scripts": { "postinstall": "node -e \"require('fs').writeFileSync('REQUIRED_BUILT_MARKER','ok')\"" }
        }"#,
    );
    sbx.write_file(
        "optional-dep/package.json",
        r#"{
            "name": "optional-dep",
            "version": "1.0.0",
            "scripts": { "postinstall": "exit 1" }
        }"#,
    );
    sbx.write_manifest(
        r#"{
            "name": "e2e-optional-build",
            "version": "0.0.0",
            "dependencies": { "required-dep": "file:./required-dep" },
            "optionalDependencies": { "optional-dep": "file:./optional-dep" }
        }"#,
    );

    // The skip must be recorded, not hidden — a native addon that silently
    // never built is miserable to trace back from the runtime import error.
    // Pinned on the stable warning CODE, not the spec string: the underlying
    // build error names the package too, so a spec-only assertion would pass
    // even if the skip stopped being warned about at all. Referenced through
    // the constant rather than a literal — `aube-codes` is a normal dependency
    // of this package, so an integration test can name it, and no self-test
    // ties a constant's value to its identifier.
    sbx.cmd()
        .args(["install", "--dangerously-allow-all-builds"])
        .assert()
        .success()
        .stderr(predicates::str::contains(
            aube_codes::warnings::WARN_AUBE_OPTIONAL_BUILD_FAILED,
        ))
        .stderr(predicates::str::contains("optional-dep@1.0.0"));

    // Non-fatal must also mean non-blocking: the failure raises no
    // short-circuit, so a sibling's build still runs to completion.
    assert!(
        marker_exists_under(&sbx.project.join("node_modules"), "REQUIRED_BUILT_MARKER"),
        "a sibling package's build must still run after an optional build fails"
    );
}

#[test]
fn a_failing_required_dependency_build_still_fails_the_install() {
    // The control for the test above: if the optional carve-out ever widened to
    // swallow every build failure, this is what would stop passing.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_file(
        "required-dep/package.json",
        r#"{
            "name": "required-dep",
            "version": "1.0.0",
            "scripts": { "postinstall": "exit 3" }
        }"#,
    );
    sbx.write_manifest(
        r#"{
            "name": "e2e-required-build",
            "version": "0.0.0",
            "dependencies": { "required-dep": "file:./required-dep" }
        }"#,
    );

    // `.code(3)`, not `.failure()`: the script's own exit code is the
    // install's, as under npm, pnpm and `run` — neither the generic 1 nor
    // the exit table's 50 (nubjs/nub#670).
    sbx.cmd()
        .args(["install", "--dangerously-allow-all-builds"])
        .assert()
        .code(3)
        .stderr(predicates::str::contains("required-dep"));
}

#[test]
fn every_failed_required_build_is_reported_and_the_first_sets_the_exit_code() {
    // Three required builds fail in the same phase with distinct codes. All
    // three must be named — not whichever the scheduler drained first — and
    // the exit code is the FIRST failure's in build order, so the same
    // fixture answers the same way every run (nubjs/nub#670).
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    for (name, code) in [("failing-a", 3), ("failing-b", 4), ("failing-c", 7)] {
        sbx.write_file(
            &format!("{name}/package.json"),
            &format!(
                r#"{{
                    "name": "{name}",
                    "version": "1.0.0",
                    "scripts": {{ "postinstall": "exit {code}" }}
                }}"#
            ),
        );
    }
    sbx.write_manifest(
        r#"{
            "name": "e2e-many-failed-builds",
            "version": "0.0.0",
            "dependencies": {
                "failing-a": "file:./failing-a",
                "failing-b": "file:./failing-b",
                "failing-c": "file:./failing-c"
            }
        }"#,
    );

    sbx.cmd()
        .args(["install", "--dangerously-allow-all-builds"])
        .assert()
        .code(3)
        .stderr(predicates::str::contains("3 dependency builds failed"))
        .stderr(predicates::str::contains("failing-a@1.0.0"))
        .stderr(predicates::str::contains("exited with code 4"))
        .stderr(predicates::str::contains("failing-b@1.0.0"))
        .stderr(predicates::str::contains("exited with code 7"))
        .stderr(predicates::str::contains("failing-c@1.0.0"));
}

#[test]
fn a_failing_root_postinstall_exits_with_the_scripts_code() {
    // The root hook takes a different wrapper from a dependency build and
    // used to flatten the script error to a string the same way.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(
        r#"{
            "name": "e2e-root-postinstall",
            "version": "0.0.0",
            "scripts": { "postinstall": "exit 3" }
        }"#,
    );

    sbx.cmd()
        .args(["install"])
        .assert()
        .code(3)
        .stderr(predicates::str::contains("root postinstall script failed"));
}

#[test]
fn an_optional_dependency_that_is_also_required_still_fails_the_install() {
    // `optional-dep` is declared BOTH optional (by the root) and as a plain
    // dependency of `required-dep`, so one fully-required path reaches it and
    // npm/pnpm both treat it as required. This is the case where a
    // reachability bug would silently swallow a real failure.
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_file(
        "required-dep/package.json",
        r#"{
            "name": "required-dep",
            "version": "1.0.0",
            "dependencies": { "optional-dep": "file:../optional-dep" }
        }"#,
    );
    sbx.write_file(
        "optional-dep/package.json",
        r#"{
            "name": "optional-dep",
            "version": "1.0.0",
            "scripts": { "postinstall": "exit 1" }
        }"#,
    );
    sbx.write_manifest(
        r#"{
            "name": "e2e-dual-path-build",
            "version": "0.0.0",
            "dependencies": { "required-dep": "file:./required-dep" },
            "optionalDependencies": { "optional-dep": "file:./optional-dep" }
        }"#,
    );

    // Pinned on the lifecycle error, not a bare `.failure()`. `required-dep`
    // reaches `optional-dep` through `file:../optional-dep`, which points
    // outside its own directory — so if that ever stopped resolving, a bare
    // exit-code assertion would keep passing while testing nothing, and the
    // reachability regression this guards would go unnoticed.
    sbx.cmd()
        .args(["install", "--dangerously-allow-all-builds"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "lifecycle script postinstall failed",
        ))
        .stderr(predicates::str::contains("optional-dep@1.0.0"));

    // The same answer from the lockfile, which the run above never reads. The
    // reader re-keys the root's `file:./optional-dep` to a hashed key, and
    // `required-dep`'s edge has to follow it: when it did not, the required
    // path vanished, the failure was swallowed as an optional one, and
    // `required-dep`'s own `node_modules/optional-dep` link dangled.
    sbx.cmd()
        .args(["install", "--lockfile-only"])
        .assert()
        .success();
    let modules = sbx.project.join("node_modules");
    if modules.exists() {
        fs::remove_dir_all(&modules).unwrap();
    }
    sbx.cmd()
        .args([
            "install",
            "--frozen-lockfile",
            "--dangerously-allow-all-builds",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "lifecycle script postinstall failed for optional-dep@",
        ));
    let required_dir = fs::read_dir(modules.join(".aube"))
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("required-dep@")
        })
        .expect("required-dep is materialized in the virtual store")
        .path();
    assert!(
        required_dir
            .join("node_modules/optional-dep/package.json")
            .exists(),
        "required-dep's link to optional-dep must resolve after a lockfile install"
    );
}

#[test]
fn run_forwards_extra_args_verbatim() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    // A quote-free body takes the direct-exec path on Unix and the shell
    // on Windows, so this pins the same argv contract on both: forwarded
    // args reach the script as written, with nothing expanded or split.
    sbx.write_manifest(
        r#"{
            "name": "e2e-run-args",
            "version": "0.0.0",
            "scripts": { "probe": "node probe.js" }
        }"#,
    );
    fs::write(
        sbx.project.join("probe.js"),
        "console.log(JSON.stringify(process.argv.slice(2)))",
    )
    .unwrap();

    sbx.cmd()
        .args(["run", "--no-install", "probe", "--", "a b", "$HOME", "*"])
        .assert()
        .success()
        .stdout(predicates::str::contains(r#"["a b","$HOME","*"]"#));
}

#[test]
fn run_reports_a_missing_command_like_a_shell() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_manifest(
        r#"{
            "name": "e2e-run-missing",
            "version": "0.0.0",
            "scripts": { "nope": "aube-definitely-not-a-real-binary" }
        }"#,
    );

    // The body is shaped for direct exec, but the program does not
    // resolve, so it must fall back to the shell rather than inventing an
    // error — which is what keeps 127 (and the shell's own stderr) intact.
    let assert = sbx.cmd().args(["run", "--no-install", "nope"]).assert();
    if cfg!(unix) {
        assert.code(127);
    } else {
        assert.failure();
    }
}

/// What a `.bin/<name>` shim resolves to: the link target when it is a
/// symlink, else the wrapper's text (which names its target).
fn bin_shim_target(shim: &std::path::Path) -> String {
    match fs::read_link(shim) {
        Ok(target) => target.to_string_lossy().into_owned(),
        Err(_) => fs::read_to_string(shim).unwrap(),
    }
}

/// An importer's own `bin` never takes a name a dependency claimed. A
/// package that builds itself with its own released version (rollup's
/// `prepare` runs the devDependency `rollup`) was handed its own unbuilt
/// `dist/bin` instead, and the build died on the missing file. The
/// dependency's shim wins in both layouts; an own bin under a free name is
/// still linked.
#[test]
fn an_importers_own_bin_never_shadows_a_dependencys_bin() {
    let _guard = e2e_lock();
    for linker_args in [&[][..], &["--node-linker=hoisted"][..]] {
        let sbx = Sandbox::new();
        sbx.write_file(
            "vendor/tool/package.json",
            r#"{ "name": "tool", "version": "1.0.0", "bin": { "tool": "cli.js" } }"#,
        );
        sbx.write_file(
            "vendor/tool/cli.js",
            "#!/usr/bin/env node\nconsole.log('dep')\n",
        );
        sbx.write_manifest(
            r#"{
                "name": "tool",
                "version": "0.0.0",
                "bin": { "tool": "dist/tool.js", "tool-dev": "dev.js" },
                "devDependencies": { "tool": "file:./vendor/tool" }
            }"#,
        );
        sbx.cmd()
            .arg("install")
            .args(linker_args)
            .assert()
            .success();

        let bin_dir = sbx.project.join("node_modules/.bin");
        let shims: Vec<_> = ["tool", "tool.cmd"]
            .iter()
            .map(|name| bin_dir.join(name))
            .filter(|path| path.symlink_metadata().is_ok())
            .collect();
        assert!(
            !shims.is_empty(),
            "the dependency's bin is linked ({linker_args:?})"
        );
        for shim in shims {
            let target = bin_shim_target(&shim);
            assert!(
                target.contains("cli.js") && !target.contains("dist/tool.js"),
                "{} runs the dependency, not the importer's own unbuilt bin ({linker_args:?}):\n{target}",
                shim.display()
            );
        }
        assert!(
            bin_dir.join("tool-dev").symlink_metadata().is_ok()
                || bin_dir.join("tool-dev.cmd").symlink_metadata().is_ok(),
            "an own bin under a free name is still linked ({linker_args:?})"
        );
    }
}

/// The contents of the first file named `name` under `dir`, if any.
fn read_file_under(dir: &std::path::Path, name: &str) -> Option<String> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let file_type = entry.file_type().ok()?;
        if file_type.is_dir() {
            if let Some(found) = read_file_under(&path, name) {
                return Some(found);
            }
        } else if entry.file_name() == name {
            return fs::read_to_string(path).ok();
        }
    }
    None
}

/// Under `sharedWorkspaceLockfile: false` a member's lockfile is its own, but
/// install links its packages into the workspace root's virtual store and
/// takes approvals from the root. A member-scoped rebuild has to look there:
/// resolved against the member it found nothing and exited 0. The root may
/// also be config-only, a `pnpm-workspace.yaml` with no `package.json`.
#[test]
fn member_rebuild_with_per_project_lockfiles_runs_root_approved_builds() {
    let _guard = e2e_lock();
    for root_manifest in [true, false] {
        let sbx = Sandbox::new();
        sbx.write_file(
            "dep/package.json",
            r#"{
                "name": "rebuild-dep",
                "version": "1.0.0",
                "scripts": { "postinstall": "node -e \"require('fs').appendFileSync('RUNS', 'x')\"" }
            }"#,
        );
        sbx.write_file(
            "packages/a/package.json",
            r#"{ "name": "a", "version": "1.0.0", "dependencies": { "rebuild-dep": "file:../../dep" } }"#,
        );
        sbx.write_file(
            "pnpm-workspace.yaml",
            "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\nallowBuilds:\n  \"rebuild-dep@file:dep\": true\n",
        );
        if root_manifest {
            sbx.write_manifest(r#"{ "name": "root", "version": "1.0.0", "private": true }"#);
        }

        sbx.cmd().arg("install").assert().success();
        let node_modules = sbx.project.join("node_modules");
        assert_eq!(
            read_file_under(&node_modules, "RUNS").as_deref(),
            Some("x"),
            "install must build rebuild-dep once in the root virtual store \
             (root package.json: {root_manifest})"
        );

        sbx.cmd()
            .args(["--filter", "a", "rebuild"])
            .assert()
            .success();
        assert_eq!(
            read_file_under(&node_modules, "RUNS").as_deref(),
            Some("xx"),
            "`--filter a rebuild` must re-run rebuild-dep's postinstall where install put it \
             (root package.json: {root_manifest})"
        );
    }
}

/// Find `program` on the test's own `PATH`.
fn find_on_path(program: &str) -> std::path::PathBuf {
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{program}.exe"), format!("{program}.cmd")]
    } else {
        vec![program.to_string()]
    };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{program} must be on PATH for this test"))
}

/// The Node binary itself. `node` on the host's PATH may be a version
/// manager's shim, Nub's included, which looks `node` up on PATH again; linked
/// into a private bin dir it finds its own link and recurses.
fn real_node() -> std::path::PathBuf {
    let out = std::process::Command::new(find_on_path("node"))
        .args(["-p", "process.execPath"])
        .output()
        .expect("running node");
    assert!(
        out.status.success(),
        "node -p process.execPath failed: {out:?}"
    );
    std::path::PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

/// A `PATH` holding `node`, `git` and a shell, and no `cp`. On Unix the
/// tools are symlinked into a private dir, because the dir `git` lives in
/// (`/usr/bin`) carries `cp` too. On Windows each tool's own dir is used
/// as is, which is what a stock PowerShell session sees.
fn path_without_cp(sbx: &Sandbox) -> std::ffi::OsString {
    let dirs: Vec<std::path::PathBuf> = if cfg!(windows) {
        let system32 = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()),
        )
        .join("System32");
        vec![
            real_node().parent().unwrap().to_path_buf(),
            find_on_path("git").parent().unwrap().to_path_buf(),
            system32,
        ]
    } else {
        let bin = sbx.home.join("bin-without-cp");
        fs::create_dir_all(&bin).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(real_node(), bin.join("node")).unwrap();
            for tool in ["git", "sh"] {
                std::os::unix::fs::symlink(find_on_path(tool), bin.join(tool)).unwrap();
            }
        }
        vec![bin]
    };
    for dir in &dirs {
        assert!(
            !dir.join("cp").exists() && !dir.join("cp.exe").exists(),
            "{} must not provide cp, or the test proves nothing",
            dir.display()
        );
    }
    std::env::join_paths(dirs).unwrap()
}

/// A local git repo holding `files`, committed once, as a `git+file:` URL.
fn git_repo(sbx: &Sandbox, files: &[(&str, &str)]) -> String {
    git_commit(sbx, "prep-repo", files)
}

/// Runs git in the local repo `name` and returns what it prints.
fn git_in(sbx: &Sandbox, name: &str, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(sbx.home.join(name))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Commits `files` to the local git repo `name`, new or not, and returns its
/// `git+file:` URL.
fn git_commit(sbx: &Sandbox, name: &str, files: &[(&str, &str)]) -> String {
    let repo = sbx.home.join(name);
    fs::create_dir_all(&repo).unwrap();
    for (path, contents) in files {
        fs::write(repo.join(path), contents).unwrap();
    }
    git_in(sbx, name, &["init", "-q"]);
    git_in(sbx, name, &["add", "-A"]);
    git_in(sbx, name, &["commit", "-qm", "init"]);
    format!(
        "git+file:///{}",
        repo.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    )
}

/// What a command reported, without the line breaks that fit it to a terminal.
fn reported(run: &assert_cmd::assert::Assert) -> String {
    let stderr = String::from_utf8_lossy(&run.get_output().stderr);
    let words = stderr.split(|c: char| c.is_whitespace() || c == '│');
    words
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A local git repo whose `prepare` builds `dist/index.js`.
fn git_repo_with_prepare(sbx: &Sandbox) -> String {
    git_repo(
        sbx,
        &[
            (
                "package.json",
                r#"{
                    "name": "prep-demo",
                    "version": "1.0.0",
                    "main": "dist/index.js",
                    "files": ["dist"],
                    "scripts": { "prepare": "node build.js" }
                }"#,
            ),
            (
                "build.js",
                "require('fs').mkdirSync('dist', { recursive: true });\n\
                 require('fs').writeFileSync('dist/index.js', 'module.exports = 42;\\n');\n",
            ),
        ],
    )
}

/// Preparing a git dependency copies its checkout to a scratch dir before
/// the build runs. That copy used to spawn `cp`, which stock Windows has
/// no copy of, so any git dep with a `prepare` failed to install there.
#[test]
fn git_dep_prepare_runs_with_no_cp_on_path() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo_with_prepare(&sbx);
    // The commit-free repository key approves every commit of the repo.
    sbx.write_manifest(&format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "prep-demo": "{url}" }},
             "pnpm": {{ "allowBuilds": {{ "prep-demo@{url}": true }} }} }}"#
    ));

    sbx.cmd()
        .arg("install")
        .env("PATH", path_without_cp(&sbx))
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(sbx.project.join("node_modules/prep-demo/dist/index.js"))
            .unwrap_or_default(),
        "module.exports = 42;\n",
        "the dependency's prepare script built dist/ before it was linked"
    );
}

/// A git dependency is prepared by an install of its own, on a stack of its own. The threads
/// that wait for it have less here than an install takes, and a third of what Tokio gives.
#[test]
fn git_dep_prepare_takes_no_stack_from_the_install_that_waits_for_it() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo_with_prepare(&sbx);
    sbx.write_manifest(&format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "prep-demo": "{url}" }},
             "pnpm": {{ "allowBuilds": {{ "prep-demo@{url}": true }} }} }}"#
    ));

    sbx.cmd()
        .arg("install")
        .env("RUST_MIN_STACK", (640 * 1024).to_string())
        .assert()
        .success();
}

/// Offline, a git dependency comes from the cache or stops the install by its name,
/// whichever lockfile holds it: npm's records the commit alone, Bun's seven digits of
/// it, pnpm 10's the archive without its hash. The install that builds one is offline too.
#[test]
fn an_offline_install_has_only_the_cache_for_a_git_dependency() {
    let _guard = e2e_lock();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let short = &commit[..7];
    let tool = r#""tool": "github:acme/tool""#;
    let npm = format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "lockfileVersion": 3, "packages": {{
             "": {{ "name": "consumer", "version": "0.0.0", "dependencies": {{ {tool} }} }},
             "node_modules/tool": {{ "version": "1.0.0",
               "resolved": "git+ssh://git@github.com/acme/tool.git#{commit}" }} }} }}"#
    );
    let bun = format!(
        r#"{{ "lockfileVersion": 1, "workspaces": {{ "": {{ "name": "consumer",
             "dependencies": {{ {tool} }} }} }},
             "packages": {{ "tool": ["tool@github:acme/tool#{short}", {{}}, "acme-tool-{short}"] }} }}"#
    );
    let archive = format!("https://codeload.github.com/acme/tool/tar.gz/{commit}");
    let pnpm = format!(
        "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      tool:\n        \
         specifier: github:acme/tool\n        version: {archive}\n\npackages:\n\n  \
         tool@{archive}:\n    resolution: {{tarball: {archive}}}\n    version: 1.0.0\n\n\
         snapshots:\n\n  tool@{archive}: {{}}\n"
    );
    let lockfiles = [
        ("package-lock.json", &npm),
        ("bun.lock", &bun),
        ("pnpm-lock.yaml", &pnpm),
    ];
    let depends_on = |dependencies: &str| {
        format!(
            r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ {dependencies} }} }}"#
        )
    };
    let sbx = Sandbox::new();
    let offline = |lockfile: Option<(&str, &String)>, manifest: &str| {
        sbx.write_manifest(manifest);
        let _ = fs::remove_dir_all(sbx.project.join("node_modules"));
        for (name, _) in lockfiles {
            let _ = fs::remove_file(sbx.project.join(name));
        }
        if let Some((name, text)) = lockfile {
            fs::write(sbx.project.join(name), text).unwrap();
        }
        sbx.cmd().args(["install", "--offline"]).assert()
    };

    let nested = git_repo(
        &sbx,
        &[(
            "package.json",
            r#"{ "name": "prep-demo", "version": "1.0.0", "scripts": { "prepare": "exit 0" },
                 "devDependencies": { "builder": "^1.0.0" } }"#,
        )],
    );
    let nested = format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "prep-demo": "{nested}" }},
             "pnpm": {{ "allowBuilds": {{ "prep-demo@{nested}": true }} }} }}"#
    );
    let locked = depends_on(tool);
    let held = lockfiles.map(|lockfile| (Some(lockfile), &locked, "tool"));
    for (lockfile, manifest, lacks) in
        (held.into_iter()).chain([(None, &locked, "tool"), (None, &nested, "builder")])
    {
        let said = reported(&offline(lockfile, manifest).failure());
        assert!(
            said.contains(lacks) && said.contains("offline: ") && !said.contains("ls-remote"),
            "{:?}, {lacks}: {said}",
            lockfile.map(|(name, _)| name)
        );
        assert!(said.contains("ERR_AUBE_OFFLINE"), "{lacks}: {said}");
    }

    // Git replaces the start of a URL as its user has configured it.
    let (server, asked) = serve_through_proxy(Vec::new());
    let elsewhere = format!("[url \"http://{server}/\"]\n\tinsteadOf = file://\n");
    fs::write(sbx.home.join(".gitconfig"), elsewhere).unwrap();
    offline(None, &nested).failure();
    assert_eq!(*asked.lock().unwrap(), [""; 0]);

    let files = [("package.json", r#"{"name":"tool","version":"1.0.0"}"#)];
    let bytes = codeload_tarball(&format!("acme-tool-{short}"), &files, &[]);
    let hash = aube_store::sha512_integrity(&bytes);
    let cache = sbx.cache.join("aube/git");
    let repo = "https://github.com/acme/tool.git";
    aube_store::extract_codeload_tarball_at(&cache, &bytes, repo, commit, Some(&hash)).unwrap();
    sbx.write_file(
        "local/package.json",
        r#"{"name":"local","version":"1.0.0"}"#,
    );
    let edited = depends_on(&format!(r#"{tool}, "local": "file:./local""#));
    for lockfile in lockfiles {
        for manifest in [&locked, &edited] {
            offline(Some(lockfile), manifest).success();
            let installed = sbx.project.join("node_modules/tool/package.json");
            assert!(installed.exists(), "{}: {manifest}", lockfile.0);
        }
    }
}

/// A git dependency that has to be built runs its build only when the
/// allowlist names its source or repository, as pnpm's
/// `ERR_PNPM_GIT_DEP_PREPARE_NOT_ALLOWED` gate does. A bare package name
/// cannot approve it; a denial installs the checkout unbuilt.
#[test]
fn git_dep_prepare_is_refused_unless_the_allowlist_names_its_source() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo_with_prepare(&sbx);
    let install = |allow: &str| {
        let _ = fs::remove_dir_all(sbx.project.join("node_modules"));
        sbx.write_manifest(&format!(
            r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "prep-demo": "{url}" }},
                 "pnpm": {{ "allowBuilds": {{ {allow} }} }} }}"#
        ));
        sbx.cmd().arg("install").assert()
    };

    for allow in ["", r#""prep-demo": true"#] {
        let out = install(allow).code(1);
        let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert!(
            stderr.contains("ERR_AUBE_GIT_DEP_PREPARE_NOT_ALLOWED"),
            "allowBuilds {{{allow}}} refuses the build:\n{stderr}"
        );
        assert!(!sbx.project.join("node_modules/prep-demo").exists());
    }

    install(r#""prep-demo": false"#).success();
    let installed = sbx.project.join("node_modules/prep-demo");
    assert!(
        installed.join("package.json").exists()
            && !installed.join("build.js").exists()
            && !installed.join("dist").exists(),
        "a denied build installs the unbuilt checkout's packed files, as pnpm does"
    );
}

/// A git dependency's own manifest is all pnpm has to describe it, so the
/// lockfile entry carries what a registry package's would, plus the version
/// its key leaves out.
#[test]
fn git_dep_is_locked_with_what_its_manifest_declares() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo(
        &sbx,
        &[
            (
                "package.json",
                r#"{ "name": "locked", "version": "1.2.0", "bin": "cli.js", "engines": { "node": ">=18" } }"#,
            ),
            ("cli.js", "#!/usr/bin/env node\n"),
        ],
    );
    sbx.write_manifest(&format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "locked": "{url}" }} }}"#
    ));

    sbx.cmd().arg("install").assert().success();
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(sbx.home.join("prep-repo"))
        .output()
        .unwrap();
    let sha = String::from_utf8(head.stdout).unwrap();
    let sha = sha.trim();
    let repo = url.strip_prefix("git+").unwrap();
    let entry = format!(
        "  locked@{url}#{sha}:\n    resolution: {{commit: {sha}, repo: {repo}, type: git}}\n    version: 1.2.0\n    engines: {{node: '>=18'}}\n    hasBin: true\n"
    );
    let lock = fs::read_to_string(sbx.project.join("aube-lock.yaml")).unwrap();
    assert!(lock.contains(&entry), "{lock}");

    fs::remove_dir_all(sbx.project.join("node_modules")).unwrap();
    sbx.cmd()
        .args(["install", "--frozen-lockfile"])
        .assert()
        .success();
    assert!(sbx.project.join("node_modules/locked/cli.js").is_file());
}

/// Yarn Berry pins a git dependency on an annotated tag by the tag object's
/// id, not the commit it tags. Checking that id out lands on the commit,
/// and the clone accepts it as the commit it was asked for. The tag sits on
/// a commit no branch reaches, as a release tag often does, so a fetch of
/// the branches alone would not bring it.
#[test]
fn git_dep_pinned_to_an_annotated_tag_object_installs() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo(
        &sbx,
        &[(
            "package.json",
            r#"{ "name": "tagged", "version": "1.0.0" }"#,
        )],
    );
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(sbx.home.join("prep-repo"))
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["checkout", "-q", "--detach"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "release",
    ]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "-c",
        "tag.gpgsign=false",
        "tag",
        "-a",
        "v1.0.0",
        "-m",
        "v1.0.0",
    ]);
    let tagged = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-q", "-"]);
    let tag = git(&["rev-parse", "v1.0.0"]);
    assert_ne!(tag, tagged, "an annotated tag is its own object");
    assert_eq!(
        git(&["branch", "--contains", &tagged]),
        "",
        "no branch reaches the tagged commit"
    );
    sbx.write_manifest(&format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "tagged": "{url}#{tag}" }} }}"#
    ));

    sbx.cmd().arg("install").assert().success();
    assert!(
        sbx.project
            .join("node_modules/tagged/package.json")
            .is_file(),
        "the tagged commit was installed"
    );
}

/// A git dependency with no `prepare` but a `prepack` and its `main`
/// missing is built too, and its publishing scripts run with their
/// `pre`/`post` hooks, as `npm run prepack` runs them for pnpm: here
/// `postprepack` writes the entry point.
#[test]
fn git_dep_prepack_runs_with_its_hooks_when_main_is_missing() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo(
        &sbx,
        &[
            (
                "package.json",
                r#"{
                    "name": "pack-demo",
                    "version": "1.0.0",
                    "main": "dist/index.js",
                    "files": ["dist"],
                    "scripts": { "prepack": "node -e 1", "postprepack": "node post.js" }
                }"#,
            ),
            (
                "post.js",
                "require('fs').mkdirSync('dist', { recursive: true });\n\
                 require('fs').writeFileSync('dist/index.js', 'module.exports = 9;\\n');\n",
            ),
        ],
    );
    sbx.write_manifest(&format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "pack-demo": "{url}" }},
             "pnpm": {{ "allowBuilds": {{ "pack-demo@{url}": true }} }} }}"#
    ));

    sbx.cmd().arg("install").assert().success();
    assert_eq!(
        fs::read_to_string(sbx.project.join("node_modules/pack-demo/dist/index.js"))
            .unwrap_or_default(),
        "module.exports = 9;\n",
        "postprepack built the entry point before the package was packed"
    );
}

/// A git dependency's build is decided under pnpm's exact key,
/// `<name>@git+<repository>#<commit>`, though the lockfile spells its
/// source without `git+`.
#[test]
fn git_dep_build_is_decided_under_pnpms_exact_key() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo(
        &sbx,
        &[(
            "package.json",
            r#"{ "name": "post-demo", "version": "1.0.0",
                 "scripts": { "postinstall": "node -e \"require('fs').writeFileSync('BUILT', '')\"" } }"#,
        )],
    );
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(sbx.home.join("prep-repo"))
        .output()
        .unwrap();
    let key = format!(
        "post-demo@{url}#{}",
        String::from_utf8_lossy(&head.stdout).trim()
    );
    for allowed in [true, false] {
        let _ = fs::remove_dir_all(sbx.project.join("node_modules"));
        sbx.write_manifest(&format!(
            r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "post-demo": "{url}" }},
                 "pnpm": {{ "allowBuilds": {{ "{key}": {allowed} }} }} }}"#
        ));
        sbx.cmd().arg("install").assert().success();
        assert_eq!(
            sbx.project.join("node_modules/post-demo/BUILT").exists(),
            allowed,
            "allowBuilds {{{key}: {allowed}}}"
        );
    }
}

/// Write a project whose packages are linked from the global virtual store.
fn shared_store_project(dir: &std::path::Path, manifest: &str) {
    fs::create_dir_all(dir).unwrap();
    let npmrc = "enableGlobalVirtualStore=true\nhoist=false\n";
    fs::write(dir.join(".npmrc"), npmrc).unwrap();
    fs::write(dir.join("package.json"), manifest).unwrap();
}

/// A git repository of a package whose `postinstall` appends to `ran.txt`.
fn git_repo_with_postinstall(sbx: &Sandbox) -> String {
    git_repo(
        sbx,
        &[(
            "package.json",
            r#"{ "name": "scripted", "version": "1.0.0",
                 "scripts": { "postinstall": "node -e \"require('fs').appendFileSync('ran.txt', '1')\"" } }"#,
        )],
    )
}

/// Projects that do not build a package share one directory for it in the
/// global virtual store. Approving its build in one of them moves that
/// project to a directory of its own before the scripts run, as pnpm does,
/// so the project that denies the build never sees their output.
#[test]
fn an_approved_build_stays_out_of_projects_that_deny_it() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo_with_postinstall(&sbx);
    let project = |name: &str, allow: &str| {
        let dir = sbx.home.join(name);
        let manifest = format!(
            r#"{{ "name": "{name}", "version": "0.0.0", "dependencies": {{ "scripted": "{url}" }},
                 "pnpm": {{ "allowBuilds": {{ {allow} }} }} }}"#
        );
        shared_store_project(&dir, &manifest);
        dir
    };
    let ran = |dir: &std::path::Path| {
        fs::read_to_string(dir.join("node_modules/scripted/ran.txt")).unwrap_or_default()
    };
    let aube =
        |dir: &std::path::Path, args: &[&str]| sbx.cmd().current_dir(dir).args(args).assert();

    let denies = project("denies", r#""scripted": false"#);
    let approves = project("approves", "");
    aube(&denies, &["install"]).success();
    aube(&approves, &["install"]).code(1);
    let shared =
        |dir: &std::path::Path| fs::canonicalize(dir.join("node_modules/scripted")).unwrap();
    assert_eq!(shared(&denies), shared(&approves), "neither builds it yet");

    aube(&approves, &["approve-builds", "--all"]).success();
    assert_eq!(ran(&approves), "1");
    assert_eq!(
        ran(&denies),
        "",
        "the build reached a project that denies it"
    );

    // The project's own directory from here on: scripts run again in place,
    // and an install finds them already run.
    aube(&approves, &["rebuild"]).success();
    assert_eq!(ran(&approves), "11");
    aube(&approves, &["install"]).success();
    assert_eq!(ran(&approves), "11");
    assert_eq!(ran(&denies), "");
}

/// A build approved for a member that the last install left out is kept from
/// the other projects too: the member is linked again if it can be as it was,
/// and the build is refused if it can't.
#[test]
fn an_approved_build_of_a_member_the_last_install_left_out_stays_in_its_project() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo_with_postinstall(&sbx);
    let dependencies = format!(r#""dependencies": {{ "scripted": "{url}" }}"#);
    let api = format!(r#"{dependencies}, "devDependencies": {{ "extra": "file:../extra" }}"#);
    let denies = sbx.home.join("denies");
    let manifest = format!(
        r#"{{ "name": "denies", "version": "0.0.0", {dependencies},
             "pnpm": {{ "allowBuilds": {{ "scripted": false }} }} }}"#
    );
    shared_store_project(&denies, &manifest);
    sbx.cmd()
        .current_dir(&denies)
        .arg("install")
        .assert()
        .success();
    let ran = |dir: &std::path::Path| {
        fs::read_to_string(dir.join("node_modules/scripted/ran.txt")).unwrap_or_default()
    };

    let not_frozen = "--prefer-frozen-lockfile";
    let web_only = ["--filter", "web", "install", not_frozen];
    let web_prod = ["--filter", "web", "install", not_frozen, "--prod"];
    for (name, first_install, last_install, builds) in [
        ("whole", &["install"][..], &web_only[..], true),
        ("web --prod", &["install"], &web_prod, false),
        ("api --prod", &["install", "--prod"], &web_only, false),
    ] {
        let root = sbx.home.join(name);
        shared_store_project(&root, r#"{ "name": "root", "version": "0.0.0" }"#);
        fs::write(root.join("pnpm-workspace.yaml"), "packages: [web, api]\n").unwrap();
        fs::create_dir_all(root.join("extra")).unwrap();
        fs::write(
            root.join("extra/package.json"),
            r#"{ "name": "extra", "version": "1.0.0" }"#,
        )
        .unwrap();
        for (member, fields) in [("web", ""), ("api", api.as_str())] {
            fs::create_dir_all(root.join(member)).unwrap();
            let comma = if fields.is_empty() { "" } else { "," };
            let manifest =
                format!(r#"{{ "name": "{member}", "version": "0.0.0"{comma} {fields} }}"#);
            fs::write(root.join(member).join("package.json"), manifest).unwrap();
        }
        let run = |args: &[&str]| sbx.cmd().current_dir(&root).args(args).assert();
        run(first_install).code(1);
        let dev_dependency = root.join("api/node_modules/extra");
        let has_dev_dependency = dev_dependency.exists();
        // A new dependency, or the filtered install finds nothing to link.
        fs::write(
            root.join("web/package.json"),
            r#"{ "name": "web", "version": "0.0.0", "dependencies": { "extra": "file:../extra" } }"#,
        )
        .unwrap();
        run(last_install).success();
        assert!(root.join("web/node_modules/extra").exists());
        fs::write(
            root.join("pnpm-workspace.yaml"),
            format!("packages: [web, api]\nallowBuilds:\n  \"scripted@{url}\": true\n"),
        )
        .unwrap();
        let rebuild = run(&["rebuild", "scripted"]);
        if builds {
            rebuild.success();
        } else {
            rebuild
                .failure()
                .stderr(predicates::str::contains("ERR_AUBE_REBUILD_NEEDS_INSTALL"));
        }
        assert_eq!(dev_dependency.exists(), has_dev_dependency, "{name}");
        assert_eq!(
            ran(&root.join("api")),
            if builds { "1" } else { "" },
            "{name}"
        );
        assert_eq!(
            ran(&denies),
            "",
            "{name}: the build reached the other project"
        );
    }
}

/// A package's scripts start its dependencies' commands from a directory that
/// projects share, reached by a link with another name. Node resolves `..` in the
/// text of a path and the kernel resolves it from the real directory, so one
/// command run by Node and one the kernel opens have to hold together.
#[test]
fn a_dependencys_commands_start_from_a_directory_projects_share() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let at_head = |url: &str| {
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(sbx.home.join("prep-repo"))
            .output()
            .unwrap();
        format!("{url}#{}", String::from_utf8_lossy(&head.stdout).trim())
    };
    // One commit per package, each the repository's next.
    let tool = |name: &str, file: &str, body: &str| {
        let manifest = format!(
            r#"{{ "name": "{name}", "version": "1.0.0", "bin": {{ "{name}": "{file}" }} }}"#
        );
        at_head(&git_repo(
            &sbx,
            &[("package.json", &manifest), (file, body)],
        ))
    };
    let node_tool = tool(
        "node-tool",
        "cli.js",
        "#!/usr/bin/env node\nrequire('fs').appendFileSync('ran.txt', 'node ');\n",
    );
    let sh_tool = tool("sh-tool", "cli.sh", "#!/bin/sh\nprintf 'sh ' >> ran.txt\n");
    let commands: &[&str] = if cfg!(windows) {
        &["node-tool"]
    } else {
        &["node-tool", "sh-tool"]
    };
    let host = format!(
        r#"{{ "name": "host", "version": "1.0.0", "scripts": {{ "postinstall": "{}" }},
             "dependencies": {{ "node-tool": "{node_tool}", "sh-tool": "{sh_tool}" }} }}"#,
        commands.join(" && ")
    );
    let host = git_repo(&sbx, &[("package.json", &host)]);
    let install = |name: &str| {
        let dir = sbx.home.join(name);
        let manifest = format!(
            r#"{{ "name": "{name}", "version": "0.0.0", "dependencies": {{ "host": "{host}" }},
                 "pnpm": {{ "allowBuilds": {{ "host@{host}": true }} }} }}"#
        );
        shared_store_project(&dir, &manifest);
        let npmrc = "enableGlobalVirtualStore=true\nhoist=false\nblockExoticSubdeps=false\n";
        fs::write(dir.join(".npmrc"), npmrc).unwrap();
        sbx.cmd()
            .current_dir(&dir)
            .arg("install")
            .assert()
            .success();
        fs::canonicalize(dir.join("node_modules/host")).unwrap()
    };

    let first = install("first");
    let ran = fs::read_to_string(first.join("ran.txt")).unwrap();
    assert_eq!(ran.split_whitespace().count(), commands.len(), "{ran}");
    let second = install("second");
    assert_eq!(first, second, "the projects share the directory");

    // What the second project has must not lead through the first one.
    fs::remove_dir_all(sbx.home.join("first")).unwrap();
    let linked = fs::read_link(sbx.home.join("second/node_modules/host")).unwrap();
    let linked = sbx.home.join("second/node_modules").join(linked);
    for package_dir in [&linked, &second] {
        for command in commands {
            let shim = package_dir.with_file_name(".bin").join(command);
            let shim = shim.with_extension(if cfg!(windows) { "cmd" } else { "" });
            let ran = std::process::Command::new(&shim)
                .current_dir(&sbx.home)
                .status()
                .unwrap();
            assert!(ran.success(), "{}", shim.display());
        }
    }
}

/// The link step before an approved build runs with scripts off, except the
/// ones that make a dependency's files: a git dependency's `prepare`, and the
/// generator of a Yarn `exec:` one.
#[test]
fn approving_a_build_keeps_the_files_that_scripts_made() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo_with_prepare(&sbx);
    write_marker_dep(&sbx, "scripted", "ran.txt");
    sbx.write_file(
        "make.js",
        r#"require("fs").writeFileSync(execEnv.buildDir + "/package.json", '{"name":"made","version":"1.0.0"}');"#,
    );
    let manifest = format!(
        r#"{{ "name": "consumer", "version": "0.0.0",
             "dependencies": {{ "prep-demo": "{url}", "made": "exec:./make.js", "scripted": "file:./scripted" }},
             "pnpm": {{ "allowBuilds": {{ "prep-demo@{url}": true }} }} }}"#
    );
    shared_store_project(&sbx.project, &manifest);
    let modules = sbx.project.join("node_modules");
    let made =
        || ["prep-demo/dist/index.js", "made/package.json"].map(|file| modules.join(file).exists());

    sbx.cmd().arg("install").assert().code(1);
    assert_eq!(made(), [true, true]);
    sbx.cmd()
        .args(["approve-builds", "--all"])
        .assert()
        .success();
    assert!(modules.join("scripted/ran.txt").exists());
    assert_eq!(made(), [true, true], "after the link step");
}

/// A package's path in the shared store names what it depends on, so approving
/// a build moves the packages above it too. One that was built is built again
/// where it went.
#[test]
fn approving_a_build_keeps_what_the_packages_above_it_built() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let url = git_repo_with_postinstall(&sbx);
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(sbx.home.join("prep-repo"))
        .output()
        .unwrap();
    let scripted = format!("{url}#{}", String::from_utf8_lossy(&head.stdout).trim());
    // The repository's next commit is the package that depends on the first.
    let above = format!(
        r#"{{ "name": "above", "version": "1.0.0", "dependencies": {{ "scripted": "{scripted}" }},
             "scripts": {{ "postinstall": "node -e \"require('fs').writeFileSync('built.txt', '1')\"" }} }}"#
    );
    git_repo(&sbx, &[("package.json", &above)]);
    let manifest = format!(
        r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "above": "{url}" }},
             "pnpm": {{ "allowBuilds": {{ "above@{url}": true }} }} }}"#
    );
    shared_store_project(&sbx.project, &manifest);
    sbx.write_file(
        ".npmrc",
        "enableGlobalVirtualStore=true\nhoist=false\nblockExoticSubdeps=false\n",
    );
    let built = || {
        let above = fs::canonicalize(sbx.project.join("node_modules/above")).unwrap();
        ["above/built.txt", "scripted/ran.txt"]
            .map(|file| above.parent().unwrap().join(file).exists())
    };

    sbx.cmd().arg("install").assert().code(1);
    assert_eq!(built(), [true, false]);
    sbx.cmd()
        .args(["approve-builds", "--all"])
        .assert()
        .success();
    assert_eq!(built(), [true, true]);
}

/// `rebuild` runs the scripts of a package that builds by default as this
/// project's last install did, and never for a project that skipped them, though
/// the two share the directory. On another Node it builds in a directory of its
/// own first.
#[cfg(unix)]
#[test]
fn a_rebuild_of_a_package_that_builds_by_default_follows_the_last_install() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let tarball = codeload_tarball(
        "package",
        &[(
            "package.json",
            r#"{ "name": "esbuild", "version": "1.0.0", "scripts": { "postinstall": "node -v >> ran.txt" } }"#,
        )],
        &[],
    );
    let (registry, _) = serve_flaky_registry("esbuild", json!({}), tarball, Default::default());
    // Without the age gate nothing builds by default.
    let settings = format!("registry={registry}\ndefaultTrust=true\nminimumReleaseAge=0\n");
    let project = |name: &str, manifest: &str| {
        let dir = sbx.home.join(name);
        shared_store_project(&dir, manifest);
        let npmrc = fs::read_to_string(dir.join(".npmrc")).unwrap();
        fs::write(dir.join(".npmrc"), npmrc + &settings).unwrap();
        dir
    };
    let esbuild =
        r#"{ "name": "app", "version": "0.0.0", "dependencies": { "esbuild": "1.0.0" } }"#;
    let ran = |dir: &std::path::Path| {
        fs::read_to_string(dir.join("node_modules/esbuild/ran.txt")).unwrap_or_default()
    };
    let run = |dir: &std::path::Path, args: &[&str]| sbx.cmd().current_dir(dir).args(args).assert();

    let builds = project("builds", esbuild);
    sbx.cmd()
        .current_dir(&builds)
        .env("npm_config_minimum_release_age", "1440")
        .arg("install")
        .assert()
        .success();
    let first = ran(&builds);
    assert_eq!(first.lines().count(), 1);
    let skips = project("skips", esbuild);
    run(&skips, &["install"]).code(1);
    assert_eq!(ran(&skips), first, "the two share the directory");
    run(&skips, &["rebuild"]).code(1);
    assert_eq!(ran(&skips), first);

    // An older version's install left no record of what it trusted, and the
    // relink for the approved build decides nothing for it.
    let url = git_repo_with_postinstall(&sbx);
    let upgraded = project(
        "upgraded",
        &format!(
            r#"{{ "name": "app", "version": "0.0.0",
                 "dependencies": {{ "esbuild": "1.0.0", "scripted": "{url}" }},
                 "pnpm": {{ "allowBuilds": {{ "scripted@{url}": true }} }} }}"#
        ),
    );
    run(&upgraded, &["install"]).code(1);
    let record = upgraded.join("node_modules/.aube-state/build-keys.json");
    fs::remove_file(&record).unwrap();
    for _ in 0..2 {
        sbx.cmd()
            .current_dir(&upgraded)
            .env("npm_config_minimum_release_age", "1440")
            .arg("rebuild")
            .assert()
            .code(1);
        assert!(record.exists(), "the project was linked again");
        assert_eq!(ran(&upgraded), first);
    }

    let bin = sbx.home.join("other-node");
    fs::create_dir_all(&bin).unwrap();
    let node = format!(
        "#!/bin/sh\ncase \"$1\" in -v|--version) echo $FAKE_NODE;; *) exec '{}' \"$@\";; esac\n",
        real_node().display()
    );
    fs::write(bin.join("node"), node).unwrap();
    fs::set_permissions(bin.join("node"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)));
    let path = path.unwrap();
    // With the settings of the install, then without the gate it ran.
    for (node, age) in [("v99.0.0", "1440"), ("v98.0.0", "0")] {
        for times in 1..=2 {
            sbx.cmd()
                .current_dir(&builds)
                .env("PATH", &path)
                .env("FAKE_NODE", node)
                .env("npm_config_minimum_release_age", age)
                .arg("rebuild")
                .assert()
                .success();
            assert_eq!(ran(&builds), format!("{node}\n").repeat(times));
            assert_eq!(
                ran(&skips),
                first,
                "the other Node's build is in its directory"
            );
        }
    }
}

/// `deployAllFiles` decides which files of a `file:` directory install, so
/// turning it on or off leaves a warm project out of date. `.npmrc` bytes are
/// part of the freshness hash already; the environment is not, so this sets it
/// there.
#[test]
fn turning_deploy_all_files_on_or_off_reinstalls_a_file_directory() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_file(
        "dep/package.json",
        r#"{ "name": "dep", "version": "1.0.0", "files": ["index.js"] }"#,
    );
    sbx.write_file("dep/index.js", "");
    sbx.write_file("dep/extra.js", "");
    sbx.write_manifest(
        r#"{ "name": "consumer", "version": "0.0.0", "dependencies": { "dep": "file:dep" } }"#,
    );
    let extra = || sbx.project.join("node_modules/dep/extra.js").exists();

    sbx.cmd().arg("install").assert().success();
    assert!(!extra(), "pack's selection leaves extra.js out");
    sbx.cmd()
        .arg("install")
        .env("npm_config_deploy_all_files", "true")
        .assert()
        .success();
    assert!(extra(), "deployAllFiles installs every file");
    sbx.cmd().arg("install").assert().success();
    assert!(!extra(), "turning it off again drops extra.js");
}

/// A gzipped tarball shaped like a codeload archive: every entry under one
/// `<owner>-<repo>-<sha>/` wrapper dir, `links` before the files.
fn codeload_tarball(wrapper: &str, files: &[(&str, &str)], links: &[(&str, &str)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(gz);
    for (path, target) in links {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, format!("{wrapper}/{path}"), target)
            .unwrap();
    }
    for (path, contents) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                format!("{wrapper}/{path}"),
                contents.as_bytes(),
            )
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// An archive as GitHub makes it with `git archive`: the commit is in a pax header for
/// the whole archive.
fn github_archive(commit: &str, wrapper: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let mut comment = format!("52 comment={commit}\n").into_bytes();
    assert_eq!(comment.len(), 52);
    let mut header = tar::Header::new_ustar();
    header.set_path("pax_global_header").unwrap();
    header.set_entry_type(tar::EntryType::XGlobalHeader);
    header.set_size(comment.len() as u64);
    header.set_cksum();
    comment.resize(512, 0);
    let mut archive = [header.as_bytes(), &comment[..]].concat();
    let entries = codeload_tarball(wrapper, files, &[]);
    let mut entries = flate2::read::GzDecoder::new(&entries[..]);
    std::io::Read::read_to_end(&mut entries, &mut archive).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &archive).unwrap();
    gz.finish().unwrap()
}

/// Serve `https://codeload.github.com/<path>` through a proxy on loopback, also with more
/// digits of the id it ends in, and 404 for any other path or host. Records each request
/// to GitHub as `<host><path>`: an install also opens a connection to each registry ahead
/// of time. The certificate is signed by nobody.
fn serve_codeload(
    path: String,
    body: Vec<u8>,
) -> (std::net::SocketAddr, std::sync::Arc<Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    use tokio_rustls::rustls;
    let host = "codeload.github.com";
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed([host.to_string()]).unwrap();
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(signing_key.serialize_der().into());
    let mut config = rustls::ServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let config = std::sync::Arc::new(config);

    fn request_line(reader: &mut impl BufRead) -> Option<String> {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut header = String::new();
        while reader.read_line(&mut header).ok()? > 0 && header != "\r\n" {
            header.clear();
        }
        Some(line.split(' ').nth(1)?.to_string())
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = BufReader::new(stream);
            let Some(target) = request_line(&mut stream) else {
                continue;
            };
            let target = target.trim_end_matches(":443").to_string();
            if target != host {
                if target.contains("github") {
                    seen.lock().unwrap().push(target);
                }
                let _ = stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 404 Not Found\r\n\r\n");
                continue;
            }
            let _ = stream.get_mut().write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            let tls = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut tls = BufReader::new(rustls::StreamOwned::new(tls, stream.into_inner()));
            let Some(asked) = request_line(&mut tls) else {
                continue;
            };
            let (status, body) = match asked.starts_with(&path) {
                true => ("200 OK", &body[..]),
                false => ("404 Not Found", &[][..]),
            };
            seen.lock().unwrap().push(format!("{target}{asked}"));
            let length = body.len();
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
            );
            let tls = tls.get_mut();
            let _ = tls.write_all(&[head.as_bytes(), body].concat());
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    });
    (addr, requests)
}

/// What `package.json` and the lockfiles say of a project with `github:acme/tool`.
const WITH_TOOL: &str = r#""name": "consumer", "dependencies": { "tool": "github:acme/tool" }"#;

/// A project with `github:acme/tool`. GitHub is behind `proxy`, and its repositories are at
/// `github`.
fn with_tool(sbx: &Sandbox, proxy: std::net::SocketAddr, github: &str) {
    let npmrc = format!("https-proxy=http://{proxy}/\nstrict-ssl=false\n");
    fs::write(sbx.home.join(".npmrc"), npmrc).unwrap();
    let gitconfig = format!(
        "[url \"{github}\"]\n insteadOf = https://github.com/\n \
         insteadOf = ssh://git@github.com/\n"
    );
    fs::write(sbx.home.join(".gitconfig"), gitconfig).unwrap();
    sbx.write_manifest(&format!(r#"{{ {WITH_TOOL}, "version": "0.0.0" }}"#));
}

/// [`with_tool`], and `entry` for it in a `bun.lock`.
fn locked_by_bun(sbx: &Sandbox, proxy: std::net::SocketAddr, github: &str, entry: &str) {
    with_tool(sbx, proxy, github);
    sbx.write_file(
        "bun.lock",
        &format!(
            r#"{{ "lockfileVersion": 1, "workspaces": {{ "": {{ {WITH_TOOL} }} }},
                 "packages": {{ "tool": {entry} }} }}"#
        ),
    );
}

/// `bun.lock` has seven digits of a commit, or of an annotated tag's own id, and the hash
/// of the archive that Bun installs. The same archive is enough here, where nothing can be
/// cloned: for a frozen install, for one after an edit, and offline from then on. Other
/// bytes stop the install. Without a hash the digits alone don't identify a commit, and
/// the archive isn't asked for.
#[test]
fn a_github_package_from_a_bun_lockfile_takes_one_archive() {
    let _guard = e2e_lock();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let files = [("package.json", r#"{"name":"tool","version":"1.0.0"}"#)];
    let tool = r#""tool": "github:acme/tool""#;
    let edited = format!(r#"{tool}, "local": "file:./local""#);
    let manifest = |dependencies: &str| {
        format!(
            r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ {dependencies} }} }}"#
        )
    };
    for id in [&commit[..7], "fedcba9"] {
        let bytes = github_archive(commit, &format!("acme-tool-{id}"), &files);
        let hash = aube_store::sha512_integrity(&bytes);
        let path = format!("/acme/tool/legacy.tar.gz/{id}");
        let archive = format!("codeload.github.com{path}");
        let entry =
            |hash: &str| format!(r#"["tool@github:acme/tool#{id}", {{}}, "acme-tool-{id}"{hash}]"#);
        let good = entry(&format!(r#", "{hash}""#));
        let other = aube_store::sha512_integrity(b"other");
        let other = entry(&format!(r#", "{other}""#));
        let (proxy, requests) = serve_codeload(path, bytes);
        let sandbox = |entry: &str| {
            let sbx = Sandbox::new();
            // No clone leaves this machine.
            locked_by_bun(&sbx, proxy, "file:///nowhere/", entry);
            sbx.write_file(
                "local/package.json",
                r#"{"name":"local","version":"1.0.0"}"#,
            );
            sbx
        };
        let install = |sbx: &Sandbox, args: &[&str]| {
            let _ = fs::remove_dir_all(sbx.project.join("node_modules"));
            let out = sbx.cmd().arg("install").args(args).assert();
            let asked = std::mem::take(&mut *requests.lock().unwrap());
            (out, asked)
        };

        let sbx = sandbox(&good);
        let (out, asked) = install(&sbx, &["--frozen-lockfile"]);
        out.success();
        assert_eq!(asked, std::slice::from_ref(&archive), "{id}");
        assert!(sbx.project.join("node_modules/tool/package.json").exists());
        if commit.starts_with(id) {
            let edit = |sbx: &Sandbox, args: &[&str]| {
                sbx.write_manifest(&manifest(&edited));
                let (out, asked) = install(sbx, args);
                let out = reported(&out.success());
                assert!(!out.contains("WARN"), "{out}");
                let written = fs::read_to_string(sbx.project.join("bun.lock")).unwrap();
                let one_line = written.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(one_line.contains(&good), "{good} in\n{written}");
                assert!(sbx.project.join("node_modules/tool/package.json").exists());
                asked
            };
            assert_eq!(edit(&sbx, &["--offline"]), [""; 0]);
            assert_eq!(edit(&sandbox(&good), &[]), std::slice::from_ref(&archive));
        }

        let (out, _) = install(&sandbox(&other), &["--frozen-lockfile"]);
        let said = reported(&out.failure());
        assert!(said.contains("integrity"), "{id}: {said}");
        let (out, asked) = install(&sandbox(&entry("")), &["--frozen-lockfile"]);
        out.failure();
        assert_eq!(asked, [""; 0], "{id}");
    }
}

/// A conversion takes the whole commit from the archive that `bun.lock` has the digits and
/// the hash of. The new lockfile has the archive of that commit, as a resolve writes it, and
/// an install then needs no other. One that was made where GitHub couldn't be reached has
/// the digits and the hash instead, and Bun's archive is enough for it. Other bytes stop the
/// install. Resolved again, the package gets the archive of its whole commit too.
#[test]
fn a_github_package_from_a_converted_bun_lockfile_takes_buns_archive() {
    let _guard = e2e_lock();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let files = [("package.json", r#"{"name":"tool","version":"1.0.0"}"#)];
    // The digits of the commit, and of an annotated tag.
    for id in [&commit[..7], "fedcba9"] {
        let wrapper = format!("acme-tool-{id}");
        let bytes = github_archive(commit, &wrapper, &files);
        let hash = aube_store::sha512_integrity(&bytes);
        let (proxy, requests) = serve_codeload("/acme/tool/".to_string(), bytes);
        let sandbox = |hash: &str, reachable: bool| {
            let sbx = Sandbox::new();
            let entry = format!(r#"["tool@github:acme/tool#{id}", {{}}, "{wrapper}", "{hash}"]"#);
            // No clone leaves this machine.
            locked_by_bun(&sbx, proxy, "file:///nowhere/", &entry);
            let npmrc = sbx.home.join(".npmrc");
            let through_proxy = fs::read_to_string(&npmrc).unwrap();
            if !reachable {
                fs::write(&npmrc, "https-proxy=http://127.0.0.1:9/\nfetch-retries=0\n").unwrap();
            }
            sbx.cmd().arg("import").assert().success();
            fs::write(&npmrc, through_proxy).unwrap();
            fs::remove_file(sbx.project.join("bun.lock")).unwrap();
            sbx
        };
        let lockfile = |sbx: &Sandbox| {
            let written = fs::read_to_string(sbx.project.join("aube-lock.yaml")).unwrap();
            let words: Vec<_> = written.split_whitespace().collect();
            words.join(" ").replace('\'', "")
        };
        let install = |sbx: &Sandbox, how: &str| {
            let _ = fs::remove_dir_all(sbx.project.join("node_modules"));
            let out = sbx.cmd().args(["install", how]).assert();
            let asked = std::mem::take(&mut *requests.lock().unwrap());
            (out, asked)
        };

        let archive = format!("codeload.github.com/acme/tool/legacy.tar.gz/{id}");
        let whole = format!("codeload.github.com/acme/tool/tar.gz/{commit}");
        let resolved = format!("integrity: {hash}, tarball: https://{whole}");
        let sbx = sandbox(&hash, true);
        let converted = lockfile(&sbx);
        assert!(converted.contains(&resolved), "{resolved} in {converted}");
        let (out, asked) = install(&sbx, "--frozen-lockfile");
        out.success();
        assert_eq!(asked, [archive.clone(), whole.clone()], "{id}");
        assert_eq!(lockfile(&sbx), converted);
        assert!(sbx.project.join("node_modules/tool/package.json").exists());

        let sbx = sandbox(&hash, false);
        let converted = lockfile(&sbx);
        let recorded = format!("{{commit: {id}, integrity: {hash}, repo: ");
        assert!(converted.contains(&recorded), "{recorded} in {converted}");
        let (out, asked) = install(&sbx, "--frozen-lockfile");
        out.success();
        assert_eq!(asked, [archive], "{id}");
        let (out, asked) = install(&sbx, "--frozen-lockfile");
        out.success();
        assert_eq!(asked, [""; 0], "{id}");
        assert_eq!(lockfile(&sbx), converted);
        if commit.starts_with(id) {
            let (out, asked) = install(&sbx, "--no-frozen-lockfile");
            out.success();
            assert_eq!(asked, [whole]);
            let written = lockfile(&sbx);
            assert!(written.contains(&resolved), "{resolved} in {written}");
        }

        let other = sandbox(&aube_store::sha512_integrity(b"other"), true);
        let said = reported(&install(&other, "--frozen-lockfile").0.failure());
        assert!(said.contains("integrity"), "{id}: {said}");
    }
}

/// `package-lock.json` has the SSH address of a GitHub package, and it can have the hash of
/// what npm packed itself, which no archive has. A lockfile made from that one has GitHub's
/// archive with its own hash, as a resolve writes it: pnpm clones what it finds an SSH
/// address of. Where GitHub can't be reached it has the commit without a hash. One that an
/// earlier release wrote with npm's hash installs too.
#[test]
fn a_github_package_from_a_converted_npm_lockfile_is_an_archive() {
    let _guard = e2e_lock();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let files = [("package.json", r#"{"name":"tool","version":"1.0.0"}"#)];
    let bytes = github_archive(commit, &format!("tool-{commit}"), &files);
    let archived = aube_store::sha512_integrity(&bytes);
    let (proxy, _) = serve_codeload("/acme/tool/".to_string(), bytes);
    let hash = aube_store::sha512_integrity(b"packed by npm");
    // No clone leaves this machine.
    let sandbox = || {
        let sbx = Sandbox::new();
        with_tool(&sbx, proxy, "file:///nowhere/");
        sbx
    };
    let lockfile = |sbx: &Sandbox| fs::read_to_string(sbx.project.join("aube-lock.yaml")).unwrap();
    let converted = |reachable: bool| {
        let sbx = sandbox();
        sbx.write_file(
            "package-lock.json",
            &format!(
                r#"{{ {WITH_TOOL}, "version": "0.0.0", "lockfileVersion": 3, "packages": {{
                     "": {{ {WITH_TOOL}, "version": "0.0.0" }},
                     "node_modules/tool": {{ "version": "1.0.0", "integrity": "{hash}",
                       "resolved": "git+ssh://git@github.com/acme/tool.git#{commit}" }} }} }}"#
            ),
        );
        if !reachable {
            let nowhere = "https-proxy=http://127.0.0.1:9/\nfetch-retries=0\n";
            fs::write(sbx.home.join(".npmrc"), nowhere).unwrap();
        }
        sbx.cmd().arg("import").assert().success();
        lockfile(&sbx)
    };

    let archive = converted(true);
    let expected =
        format!("{archived}, tarball: https://codeload.github.com/acme/tool/tar.gz/{commit}");
    assert!(archive.contains(&expected), "{expected} in {archive}");
    let cloned = converted(false);
    assert!(cloned.contains("type: git"), "{cloned}");
    assert!(!cloned.contains("integrity"), "{cloned}");
    let earlier = cloned.replace("type: git", &format!("type: git, integrity: {hash}"));
    for locked in [&archive, &cloned, &earlier] {
        let sbx = sandbox();
        sbx.write_file("aube-lock.yaml", locked);
        sbx.cmd()
            .args(["install", "--frozen-lockfile"])
            .assert()
            .success();
        assert!(sbx.project.join("node_modules/tool/package.json").exists());
        assert_eq!(&lockfile(&sbx), locked);
    }
}

/// The rule for a GitHub package names all of the id that a `bun.lock` has seven digits
/// of. The archive has a commit's, and its repository an annotated tag's. A machine that
/// has nothing yet installs and builds the package by that rule, from the archive too. The
/// commit that a tag leads to does in the rule as well.
#[test]
fn a_github_package_from_a_bun_lockfile_is_approved_by_its_whole_id() {
    let _guard = e2e_lock();
    for tagged in [false, true] {
        let sbx = Sandbox::new();
        let files = [("package.json", r#"{"name":"tool","version":"0.0.0"}"#)];
        let repo = git_commit(&sbx, "acme/tool.git", &files);
        let tag = ["-c", "tag.gpgsign=false", "tag", "-a", "v1", "-m", "v1"];
        git_in(&sbx, "acme/tool.git", &tag);
        let commit = git_in(&sbx, "acme/tool.git", &["rev-parse", "HEAD"]);
        let of = if tagged { "v1" } else { "HEAD" };
        let whole = git_in(&sbx, "acme/tool.git", &["rev-parse", of]);
        let id = &whole[..7];

        let manifest = r#"{ "name": "tool", "version": "1.0.0", "scripts": {
            "postinstall": "node -e \"require('fs').writeFileSync('ran.txt', '')\"" } }"#;
        let wrapper = format!("acme-tool-{id}");
        let bytes = github_archive(&commit, &wrapper, &[("package.json", manifest)]);
        let hash = aube_store::sha512_integrity(&bytes);
        let path = format!("/acme/tool/legacy.tar.gz/{id}");
        let archive = format!("codeload.github.com{path}");
        let (proxy, requests) = serve_codeload(path, bytes);
        let asked = || std::mem::take(&mut *requests.lock().unwrap());
        let entry = format!(r#"["tool@github:acme/tool#{id}", {{}}, "{wrapper}", "{hash}"]"#);
        let github = repo.trim_start_matches("git+");
        let github = github.trim_end_matches("acme/tool.git");
        locked_by_bun(&sbx, proxy, github, &entry);
        let ran = sbx.project.join("node_modules/tool/ran.txt");

        let install = ["install", "--frozen-lockfile"];
        sbx.cmd().args(install).assert().code(1);
        assert_eq!(asked(), std::slice::from_ref(&archive), "tagged: {tagged}");
        let listed = sbx.cmd().arg("ignored-builds").assert().success();
        listed.stdout(predicates::str::contains(format!("tool.git#{whole}")));
        let approved = sbx.cmd().args(["approve-builds", "--all"]).assert();
        approved.success();
        assert!(ran.exists(), "tagged: {tagged}");

        for dir in [&sbx.cache, &sbx.store, &sbx.project.join("node_modules")] {
            fs::remove_dir_all(dir).unwrap();
        }
        sbx.cmd().args(install).assert().success();
        assert!(ran.exists(), "tagged: {tagged}");
        assert_eq!(asked(), [archive.replace(id, &whole)], "tagged: {tagged}");

        let ruled = fs::read_to_string(sbx.project.join("package.json")).unwrap();
        assert!(ruled.contains(&whole), "{ruled}");
        sbx.write_manifest(&ruled.replace(&whole, &commit));
        // Resolved again, the package goes by the address of an archive.
        for from in ["--frozen-lockfile", "--no-frozen-lockfile"] {
            fs::remove_dir_all(sbx.project.join("node_modules")).unwrap();
            let again = sbx.cmd().args(["install", from, "--offline"]).assert();
            again.success();
            assert!(ran.exists(), "tagged: {tagged}, {from}");
        }
        assert_eq!(asked(), [""; 0], "tagged: {tagged}");
    }
}

/// Serve `body` to every request through a plain-HTTP forward proxy on
/// loopback, recording each request line. Lets a test reach a URL on a
/// real host name (the codeload host is what marks a tarball as a git
/// checkout) without the network.
fn serve_through_proxy(
    body: Vec<u8>,
) -> (std::net::SocketAddr, std::sync::Arc<Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            seen.lock().unwrap().push(line.trim_end().to_string());
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if header == "\r\n" || header == "\n" => break,
                    Ok(_) => {}
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    (addr, requests)
}

fn install_through_proxy(sbx: &Sandbox, proxy: std::net::SocketAddr) -> Command {
    let mut cmd = sbx.cmd();
    cmd.arg("install")
        .env_remove("https_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("no_proxy")
        .env_remove("NO_PROXY")
        .env_remove("http_proxy")
        // Last: Windows env names are case-insensitive, so removing
        // `http_proxy` after this would remove it too.
        .env("HTTP_PROXY", format!("http://{proxy}/"));
    cmd
}

/// A hosted git dependency pinned to a commit is fetched and recorded as
/// its codeload archive rather than as a git clone, and that route used
/// to skip the `prepare` build the clone route runs: the install exited 0
/// with no `dist/`. `rimraf@github:isaacs/rimraf#v6.1.3` was the reported
/// case.
#[test]
fn hosted_git_tarball_dep_runs_its_prepare_script() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let tarball = codeload_tarball(
        &format!("acme-demo-{sha}"),
        &[
            (
                "package.json",
                r#"{
                    "name": "demo",
                    "version": "1.0.0",
                    "main": "dist/index.js",
                    "files": ["dist"],
                    "scripts": { "prepare": "node build.js" }
                }"#,
            ),
            (
                "build.js",
                "require('fs').mkdirSync('dist', { recursive: true });\n\
                 require('fs').writeFileSync('dist/index.js', 'module.exports = 7;\\n');\n",
            ),
        ],
        &[],
    );
    let (proxy, requests) = serve_through_proxy(tarball);
    let url = format!("http://codeload.github.com/acme/demo/tar.gz/{sha}");
    let manifest = |allow: &str| {
        sbx.write_manifest(&format!(
            r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{ "demo": "{url}" }},
                 "pnpm": {{ "allowBuilds": {{ {allow} }} }} }}"#
        ))
    };
    let install = |args: &[&str]| {
        let _ = fs::remove_dir_all(sbx.project.join("node_modules"));
        install_through_proxy(&sbx, proxy).args(args).assert()
    };

    manifest("");
    let out = install(&[]).code(1);
    assert!(
        String::from_utf8_lossy(&out.get_output().stderr)
            .contains("ERR_AUBE_GIT_DEP_PREPARE_NOT_ALLOWED"),
        "an archive nobody approved is not built"
    );

    // The archive is approved under the repository it was cut from.
    manifest(r#""demo@git+https://github.com/acme/demo.git": true"#);
    install(&[]).success();
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains(&url)),
        "the archive was fetched through the proxy: {:?}",
        requests.lock().unwrap()
    );
    assert_eq!(
        fs::read_to_string(sbx.project.join("node_modules/demo/dist/index.js")).unwrap_or_default(),
        "module.exports = 7;\n",
        "the archive's prepare script built dist/ before it was linked"
    );
    assert!(
        !sbx.project.join("node_modules/demo/build.js").exists(),
        "the prepared package is what `files` publishes, not the raw archive"
    );

    // Unbuilt, with scripts disabled or the build denied, it installs the
    // archive's packed files, as the same dependency recorded as a git
    // clone does and as pnpm's git-hosted tarball fetcher does.
    let unbuilt = |what: &str| {
        let installed = sbx.project.join("node_modules/demo");
        assert!(
            installed.join("package.json").exists()
                && !installed.join("build.js").exists()
                && !installed.join("dist").exists(),
            "{what} installs the unbuilt archive's packed files"
        );
    };
    install(&["--ignore-scripts"]).success();
    unbuilt("--ignore-scripts");
    manifest(r#""demo@git+https://github.com/acme/demo.git": false"#);
    install(&[]).success();
    unbuilt("a denied build");
}

/// The archive holds the links the repository tracks, and a `prepare` reads
/// through them as it does in a clone. The package it packs has none.
#[cfg(unix)]
#[test]
fn a_hosted_git_dep_prepare_reads_through_a_tracked_link() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let manifest = r#"{
        "name": "demo", "version": "1.0.0", "main": "dist/index.js",
        "scripts": { "prepare": "mkdir -p dist && cat build/shared/value.js > dist/index.js" }
    }"#;
    let tarball = codeload_tarball(
        &format!("acme-demo-{sha}"),
        &[
            ("package.json", manifest),
            ("src/shared/value.js", "module.exports = 7;\n"),
        ],
        &[("build/shared", "../src/shared"), ("home", "/etc")],
    );
    let (proxy, requests) = serve_through_proxy(tarball);
    sbx.write_manifest(&format!(
        r#"{{ "name": "consumer", "version": "0.0.0",
             "dependencies": {{ "demo": "http://codeload.github.com/acme/demo/tar.gz/{sha}" }},
             "pnpm": {{ "allowBuilds": {{ "demo@git+https://github.com/acme/demo.git": true }} }} }}"#
    ));
    let installed = sbx.project.join("node_modules/demo");
    let is_built_without_links = |when: &str| {
        assert_eq!(
            fs::read_to_string(installed.join("dist/index.js")).unwrap(),
            "module.exports = 7;\n",
            "{when}"
        );
        for link in ["build/shared", "home"] {
            assert!(
                fs::symlink_metadata(installed.join(link)).is_err(),
                "{link} {when}"
            );
        }
    };
    install_through_proxy(&sbx, proxy).assert().success();
    is_built_without_links("on the first install");

    // A CI runner restores the store and nothing else.
    fs::remove_dir_all(sbx.project.join("node_modules")).unwrap();
    fs::remove_dir_all(&sbx.cache).unwrap();
    requests.lock().unwrap().clear();
    install_through_proxy(&sbx, proxy)
        .arg("--frozen-lockfile")
        .assert()
        .success();
    is_built_without_links("from the store alone");
    assert!(
        requests.lock().unwrap().is_empty(),
        "the store has the archive: {:?}",
        requests.lock().unwrap()
    );
}

/// A member's lockfile records a `file:` dep relative to the member, which
/// hashes to a different package key than the root-relative path install
/// materialized it under. A rebuild from the member has to read the lockfile
/// back in the workspace frame, or it looks up a store entry that does not
/// exist and skips the build. The virtual store is pinned to one absolute
/// directory so the member and the root resolve the same store.
#[test]
fn member_rebuild_finds_a_local_dep_installed_under_per_project_lockfiles() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let store = sbx.cache.join("vstore");
    let npmrc = format!("virtual-store-dir={}\n", store.display());
    sbx.write_file(".npmrc", &npmrc);
    sbx.write_file("packages/app/.npmrc", &npmrc);
    sbx.write_file(
        "pnpm-workspace.yaml",
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\nallowBuilds:\n  \"ldir@file:vendor/ldir\": true\n",
    );
    sbx.write_manifest(r#"{ "name": "root", "version": "1.0.0", "private": true }"#);
    sbx.write_file(
        "vendor/ldir/package.json",
        r#"{
            "name": "ldir",
            "version": "1.0.0",
            "scripts": { "postinstall": "node -e \"require('fs').appendFileSync('RUNS', 'x')\"" }
        }"#,
    );
    sbx.write_file(
        "packages/app/package.json",
        r#"{ "name": "app", "version": "1.0.0", "dependencies": { "ldir": "file:../../vendor/ldir" } }"#,
    );

    sbx.cmd()
        .args(["install", "--ignore-scripts"])
        .assert()
        .success();
    let lock = fs::read_to_string(sbx.project.join("packages/app/aube-lock.yaml")).unwrap();
    assert!(
        lock.contains("file:../../vendor/ldir"),
        "the member lockfile must record the dep from the member:\n{lock}"
    );

    sbx.cmd()
        .current_dir(sbx.project.join("packages/app"))
        .args(["rebuild", "ldir"])
        .assert()
        .success();
    assert_eq!(
        read_file_under(&store, "RUNS").as_deref(),
        Some("x"),
        "`rebuild ldir` from the member must run the build of the installed copy"
    );
}

/// A per-project-lockfile member's graph holds its local paths relative to the
/// workspace root, so `licenses` from the member has to resolve them there. A
/// linked sibling's license is read live, so changing it after install shows
/// which directory answered.
#[test]
fn member_licenses_read_a_linked_sibling_under_per_project_lockfiles() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    sbx.write_file(
        "pnpm-workspace.yaml",
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
    );
    sbx.write_manifest(r#"{ "name": "root", "version": "1.0.0", "private": true }"#);
    sbx.write_file(
        "packages/a/package.json",
        r#"{ "name": "a", "version": "1.0.0", "license": "MIT" }"#,
    );
    sbx.write_file(
        "packages/b/package.json",
        r#"{ "name": "b", "version": "1.0.0", "dependencies": { "a": "workspace:*" } }"#,
    );
    sbx.cmd().arg("install").assert().success();
    sbx.write_file(
        "packages/a/package.json",
        r#"{ "name": "a", "version": "1.0.0", "license": "Apache-2.0" }"#,
    );

    for args in [&["licenses"][..], &["licenses", "--long"][..]] {
        let output = sbx
            .cmd()
            .current_dir(sbx.project.join("packages/b"))
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("Apache-2.0"),
            "{args:?} must read the sibling's current license:\n{stdout}"
        );
        assert!(
            !stdout.contains("packages/b/packages/a"),
            "{args:?} resolved the sibling against the member:\n{stdout}"
        );
    }
}

/// Serve a registry of one package, `name`, on loopback: its packument on any
/// path but its tarball's, with one version that has `dependencies`. While
/// `cut` is set, the next tarball response promises the whole body and closes
/// the connection halfway through it, as a dropped download does. Returns the
/// registry URL and the path of every tarball request.
fn serve_flaky_registry(
    name: &str,
    dependencies: serde_json::Value,
    tarball: Vec<u8>,
    cut: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
    use base64::Engine as _;
    use sha2::Digest as _;
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let integrity = format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(&tarball))
    );
    // Old enough for the default `minimumReleaseAge`.
    let published = "2020-01-01T00:00:00.000Z";
    let packument = serde_json::json!({
        "name": name,
        "dist-tags": { "latest": "1.0.0" },
        "modified": published,
        "time": { "created": published, "modified": published, "1.0.0": published },
        "versions": {
            "1.0.0": {
                "name": name,
                "version": "1.0.0",
                "dependencies": dependencies,
                "dist": {
                    "tarball": format!("{url}{name}/-/{name}-1.0.0.tgz"),
                    "integrity": integrity,
                },
            },
        },
    })
    .to_string();
    let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if header == "\r\n" || header == "\n" => break,
                    Ok(_) => {}
                }
            }
            let path = line.split_whitespace().nth(1).unwrap_or_default();
            let is_tarball = path.ends_with(".tgz");
            let body = if is_tarball {
                seen.lock().unwrap().push(path.to_string());
                tarball.as_slice()
            } else {
                packument.as_bytes()
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let sent = if is_tarball && cut.swap(false, std::sync::atomic::Ordering::SeqCst) {
                &body[..body.len() / 2]
            } else {
                body
            };
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(sent);
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
    });
    (url, requests)
}

/// A tarball download the connection cuts off is downloaded again, on both
/// paths that fetch one: the fresh resolve, which fetches as it resolves, and
/// the install from a lockfile. The streaming fetch used to fail the install
/// on the first broken body.
#[test]
fn a_tarball_download_cut_off_mid_body_is_retried() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let tarball = codeload_tarball(
        "package",
        &[
            ("package.json", r#"{ "name": "flaky", "version": "1.0.0" }"#),
            ("index.js", "module.exports = 7;\n"),
        ],
        &[],
    );
    let cut = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (registry, requests) = serve_flaky_registry("flaky", json!({}), tarball, cut.clone());
    sbx.write_manifest(
        r#"{ "name": "consumer", "version": "0.0.0", "dependencies": { "flaky": "1.0.0" } }"#,
    );
    sbx.write_file(".npmrc", &format!("registry={registry}\n"));
    for (shape, from_lockfile) in [("fresh resolve", false), ("lockfile install", true)] {
        for dir in [&sbx.store, &sbx.cache] {
            let _ = fs::remove_dir_all(dir);
            fs::create_dir_all(dir).unwrap();
        }
        let _ = fs::remove_dir_all(sbx.project.join("node_modules"));
        assert_eq!(
            sbx.project.join("aube-lock.yaml").exists(),
            from_lockfile,
            "{shape}"
        );
        requests.lock().unwrap().clear();
        cut.store(true, std::sync::atomic::Ordering::SeqCst);

        let out = sbx.cmd().arg("install").output().unwrap();
        assert!(
            out.status.success(),
            "{shape}: install failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(sbx.project.join("node_modules/flaky/index.js")).unwrap(),
            "module.exports = 7;\n",
            "{shape}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            2,
            "{shape}: the cut-off download and the one after it"
        );
    }
}

/// A workspace whose members keep their own lockfiles
/// (`sharedWorkspaceLockfile: false`), with members `a` and `b`; `b` takes a
/// `file:` dependency so the graph is non-trivial without a registry.
fn per_project_lockfile_workspace(sbx: &Sandbox, a_deps: &str) {
    sbx.write_file(
        "pnpm-workspace.yaml",
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
    );
    sbx.write_manifest(r#"{ "name": "root", "version": "1.0.0", "private": true }"#);
    sbx.write_file(
        "packages/a/package.json",
        &format!(r#"{{ "name": "a", "version": "1.0.0", "dependencies": {{ {a_deps} }} }}"#),
    );
    sbx.write_file(
        "dep/package.json",
        r#"{ "name": "local-dep", "version": "1.0.0" }"#,
    );
    sbx.write_file(
        "packages/b/package.json",
        r#"{ "name": "b", "version": "1.0.0", "dependencies": { "a": "workspace:*", "local-dep": "file:../../dep" } }"#,
    );
}

/// The root lockfile of a per-project-lockfile workspace holds only the root
/// importer, so a frozen install has to read the members' own lockfiles
/// before judging them. Read against the root alone, every member looked like
/// a manifest with no lockfile entry, and a frozen install of a tree the
/// previous install had just written failed as out of date.
#[test]
fn frozen_install_accepts_per_project_lockfiles_it_wrote() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    per_project_lockfile_workspace(&sbx, r#""local-dep": "file:../../dep""#);

    sbx.cmd().arg("install").assert().success();
    fs::remove_dir_all(sbx.project.join("node_modules")).unwrap();
    fs::remove_dir_all(sbx.project.join("packages/b/node_modules")).unwrap();
    sbx.cmd()
        .args(["install", "--frozen-lockfile"])
        .assert()
        .success();
    assert!(
        sbx.project
            .join("packages/b/node_modules/local-dep/package.json")
            .exists(),
        "the frozen install must relink member b's dependencies"
    );
}

/// pnpm records a catalog entry only in the lockfile of the project that
/// uses it, so a frozen install has to check the member's lockfile against
/// the workspace catalog, as pnpm 10 does (`ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`).
/// The lockfiles are pnpm 10's own; the check fails before anything is fetched.
#[test]
fn frozen_install_checks_a_catalog_only_a_member_lockfile_records() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let header = "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\n";
    sbx.write_manifest(r#"{ "name": "root", "version": "1.0.0", "private": true }"#);
    sbx.write_file(
        "pnpm-workspace.yaml",
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\ncatalog:\n  pinned-pkg: ^2.0.0\n",
    );
    sbx.write_file(
        "pnpm-lock.yaml",
        &format!("{header}importers:\n\n  .: {{}}\n"),
    );
    // Nothing may be fetched: an install that accepts the lockfile fails here.
    sbx.write_file(".npmrc", "registry=http://127.0.0.1:9/\n");
    sbx.write_file(
        "packages/a/package.json",
        r#"{ "name": "a", "version": "1.0.0", "dependencies": { "pinned-pkg": "catalog:" } }"#,
    );
    sbx.write_file(
        "packages/a/pnpm-lock.yaml",
        &format!(
            "{header}catalogs:\n  default:\n    pinned-pkg:\n      specifier: ^1.0.0\n      version: 1.0.0\n\n\
             importers:\n\n  .:\n    dependencies:\n      pinned-pkg:\n        specifier: 'catalog:'\n        version: 1.0.0\n\n\
             packages:\n\n  pinned-pkg@1.0.0:\n    resolution: {{integrity: sha512-AAAA}}\n\n\
             snapshots:\n\n  pinned-pkg@1.0.0: {{}}\n"
        ),
    );
    sbx.cmd()
        .args(["install", "--frozen-lockfile"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("ERR_AUBE_OUTDATED_LOCKFILE"))
        .stderr(predicates::str::contains("lockfile says ^1.0.0"));
}

/// `devEngines.runtime` belongs to one project, so a member can pin a runtime
/// the root doesn't. The lockfiles are pnpm 10's, which frozen-installs this
/// tree, with the pin's platform list cut to one entry.
#[test]
fn frozen_install_accepts_a_runtime_pin_only_a_member_records() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let header = "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\n";
    sbx.write_manifest(r#"{ "name": "root", "version": "1.0.0", "private": true }"#);
    sbx.write_file(
        "pnpm-workspace.yaml",
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
    );
    sbx.write_file(
        "pnpm-lock.yaml",
        &format!("{header}importers:\n\n  .: {{}}\n"),
    );
    sbx.write_file(
        "packages/a/package.json",
        r#"{ "name": "a", "version": "1.0.0", "devEngines": { "runtime": { "name": "node", "version": "24.4.0", "onFail": "download" } } }"#,
    );
    sbx.write_file(
        "packages/a/pnpm-lock.yaml",
        &format!(
            "{header}importers:\n\n  .:\n    devDependencies:\n      node:\n        specifier: runtime:24.4.0\n        version: runtime:24.4.0\n\n\
             packages:\n\n  node@runtime:24.4.0:\n    resolution:\n      type: variations\n      variants:\n        - resolution:\n            archive: tarball\n            bin: bin/node\n            integrity: sha256-19sOUBfWj040QF9cma04lUgXk8xkIFUOWCt+7fkReA8=\n            type: binary\n            url: https://nodejs.org/download/release/v24.4.0/node-v24.4.0-darwin-arm64.tar.gz\n          targets:\n            - cpu: arm64\n              os: darwin\n    hasBin: true\n\n\
             snapshots:\n\n  node@runtime:24.4.0: {{}}\n"
        ),
    );
    sbx.cmd()
        .args(["install", "--frozen-lockfile"])
        .assert()
        .success();
}

/// A registry that serves one packument, `pinned-pkg`, whose versions the
/// test can change between installs. `--lockfile-only` installs read only
/// packuments, so no tarballs are needed.
fn packument_registry() -> (String, std::sync::Arc<Mutex<Vec<&'static str>>>) {
    use std::io::{Read, Write};
    let versions = std::sync::Arc::new(Mutex::new(vec!["1.0.0"]));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let served = versions.clone();
    let base = url.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = Vec::new();
            let mut buf = [0_u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let path = String::from_utf8_lossy(&request)
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            let body = if path == "/pinned-pkg" {
                let list = served.lock().unwrap().clone();
                let entries: Vec<String> = list
                    .iter()
                    .map(|v| {
                        format!(
                            r#""{v}": {{ "name": "pinned-pkg", "version": "{v}", "dist": {{ "tarball": "{base}pinned-pkg-{v}.tgz", "integrity": "sha512-AAAA" }} }}"#
                        )
                    })
                    .collect();
                let times: Vec<String> = list
                    .iter()
                    .map(|v| format!(r#""{v}": "2020-01-01T00:00:00.000Z""#))
                    .collect();
                Some(format!(
                    r#"{{ "name": "pinned-pkg", "dist-tags": {{ "latest": "{}" }}, "versions": {{ {} }}, "time": {{ "modified": "2020-01-01T00:00:00.000Z", {} }} }}"#,
                    list.last().unwrap(),
                    entries.join(", "),
                    times.join(", ")
                ))
            } else {
                None
            };
            let (status, body) = match body {
                Some(body) => ("200 OK", body),
                None => ("404 Not Found", "{}".to_string()),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.read_to_end(&mut Vec::new());
        }
    });
    (url, versions)
}

/// A member's locked version survives an install once a newer version is
/// published, as with pnpm. The members' lockfiles used to be read only
/// after the drift check, which compared the root-only lockfile against every
/// member and re-resolved them all to the newest match.
#[test]
fn install_keeps_member_versions_locked_in_per_project_lockfiles() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let (registry, versions) = packument_registry();
    per_project_lockfile_workspace(&sbx, r#""pinned-pkg": ">=1.0.0""#);
    sbx.write_file(".npmrc", &format!("registry={registry}\n"));
    let locked = |sbx: &Sandbox| {
        let lock = fs::read_to_string(sbx.project.join("packages/a/aube-lock.yaml")).unwrap();
        ["1.0.0", "2.0.0"]
            .into_iter()
            .find(|v| lock.contains(&format!("pinned-pkg@{v}:")))
            .unwrap_or_else(|| panic!("no pinned-pkg entry in:\n{lock}"))
    };

    sbx.cmd()
        .args(["install", "--lockfile-only"])
        .assert()
        .success();
    assert_eq!(locked(&sbx), "1.0.0");

    versions.lock().unwrap().push("2.0.0");
    // Drop the cached packument, so every later resolve sees 2.0.0.
    fs::remove_dir_all(&sbx.cache).unwrap();
    fs::create_dir_all(&sbx.cache).unwrap();
    sbx.cmd()
        .args(["install", "--lockfile-only"])
        .assert()
        .success();
    assert_eq!(
        locked(&sbx),
        "1.0.0",
        "the member's locked version must be kept"
    );

    // Control: without the member's lockfile the same install does see 2.0.0,
    // so the assertion above is not a stale packument cache.
    fs::remove_file(sbx.project.join("packages/a/aube-lock.yaml")).unwrap();
    sbx.cmd()
        .args(["install", "--lockfile-only"])
        .assert()
        .success();
    assert_eq!(locked(&sbx), "2.0.0");
}

fn local_deps_project(sbx: &Sandbox) {
    sbx.write_manifest(
        r#"{ "name": "fmt", "version": "1.0.0", "dependencies": { "llink": "link:./llink", "ldir": "file:./ldir" } }"#,
    );
    sbx.write_file(
        "llink/package.json",
        r#"{ "name": "llink", "version": "1.0.0" }"#,
    );
    sbx.write_file(
        "ldir/package.json",
        r#"{ "name": "ldir", "version": "1.0.0" }"#,
    );
}

/// Lockfiles written before local paths were normalized spell them as the
/// manifest does (`file:./ldir`). A frozen install still reads them, and
/// leaves the file as it was.
#[test]
fn frozen_install_reads_unnormalized_local_paths() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    local_deps_project(&sbx);
    let lockfile = "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\n\
        importers:\n\n  .:\n    dependencies:\n      ldir:\n        specifier: file:./ldir\n        version: file:./ldir\n      \
        llink:\n        specifier: link:./llink\n        version: link:./llink\n\n\
        packages:\n\n  ldir@file:./ldir:\n    resolution: {directory: ./ldir, type: directory}\n\n\
        snapshots:\n\n  ldir@file:./ldir: {}\n";
    sbx.write_file("pnpm-lock.yaml", lockfile);
    sbx.cmd()
        .args(["install", "--frozen-lockfile"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(sbx.project.join("pnpm-lock.yaml")).unwrap(),
        lockfile
    );
    for name in ["ldir", "llink"] {
        assert!(
            sbx.project
                .join("node_modules")
                .join(name)
                .join("package.json")
                .exists(),
            "{name} must be linked"
        );
    }
}

/// A local package is named as pnpm names it, which is how the lockfile hands
/// it back (`dep@file:.deps/dep`). A policy key spelled from the manifest has
/// to keep its meaning through that round trip.
const LOCAL_PATH_SPELLINGS: [(&str, &str); 4] = [
    ("./dep", "dep"),
    ("./.deps/dep", ".deps/dep"),
    ("./../dep", "../dep"),
    ("unused/../dep", "dep"),
];

fn local_build_project(sbx: &Sandbox, spelled: &str, on_disk: &str, marker: &str, allow: bool) {
    write_marker_dep(sbx, on_disk, marker);
    fs::create_dir_all(sbx.project.join("unused")).unwrap();
    // `write_marker_dep` names the package after its path.
    let manifest = sbx.project.join(on_disk).join("package.json");
    let contents = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        contents.replace(&format!("\"name\": \"{on_disk}\""), "\"name\": \"dep\""),
    )
    .unwrap();
    sbx.write_manifest(&format!(
        r#"{{
            "name": "root",
            "version": "1.0.0",
            "dependencies": {{ "dep": "file:{spelled}" }},
            "aube": {{ "allowBuilds": {{ "dep@file:{spelled}": {allow} }} }}
        }}"#
    ));
}

#[test]
fn source_approval_spelled_from_the_manifest_holds_on_an_install_from_lockfile() {
    let _guard = e2e_lock();
    for (spelled, on_disk) in LOCAL_PATH_SPELLINGS {
        let sbx = Sandbox::new();
        local_build_project(&sbx, spelled, on_disk, "SPELLED_APPROVED", true);
        let node_modules = sbx.project.join("node_modules");
        sbx.cmd().arg("install").assert().success();
        assert!(
            marker_exists_under(&node_modules, "SPELLED_APPROVED"),
            "{spelled}: a fresh install runs the approved build"
        );
        fs::remove_dir_all(&node_modules).unwrap();
        sbx.cmd()
            .args(["install", "--frozen-lockfile"])
            .assert()
            .success();
        assert!(
            marker_exists_under(&node_modules, "SPELLED_APPROVED"),
            "{spelled}: the approval must match the path the lockfile hands back"
        );
    }
}

/// An explicit denial outranks allow-all, so one that stopped matching after
/// the round trip would run a script somebody forbade.
#[test]
fn source_denial_spelled_from_the_manifest_holds_on_an_install_from_lockfile() {
    let _guard = e2e_lock();
    for (spelled, on_disk) in LOCAL_PATH_SPELLINGS {
        let sbx = Sandbox::new();
        local_build_project(&sbx, spelled, on_disk, "SPELLED_DENIED", false);
        sbx.write_file(".npmrc", "dangerouslyAllowAllBuilds=true\n");
        let node_modules = sbx.project.join("node_modules");
        sbx.cmd().arg("install").assert().success();
        assert!(
            !marker_exists_under(&node_modules, "SPELLED_DENIED"),
            "{spelled}: a fresh install must not run the denied build"
        );
        fs::remove_dir_all(&node_modules).unwrap();
        sbx.cmd()
            .args(["install", "--frozen-lockfile"])
            .assert()
            .success();
        assert!(
            !marker_exists_under(&node_modules, "SPELLED_DENIED"),
            "{spelled}: the denial must match the path the lockfile hands back"
        );
    }
}

/// The lockfile records no version for a local package, so an install from
/// it lists the installed version, as the install that wrote it did.
#[test]
fn install_from_lockfile_lists_local_packages_at_their_version() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    local_deps_project(&sbx);
    sbx.cmd().arg("install").assert().success();
    fs::remove_dir_all(sbx.project.join("node_modules")).unwrap();
    let output = sbx.cmd().arg("install").output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    for line in ["+ ldir@1.0.0", "+ llink@1.0.0"] {
        assert!(stderr.contains(line), "missing {line:?} in:\n{stderr}");
    }
}

/// The edge to a git package holds its URL, not its key. Every command that
/// walks the lockfile has to follow it, a later install has to leave the link it
/// made, and a git package beside it can have it as a peer.
#[test]
fn a_git_package_under_another_is_found_and_stays_linked() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    // One repository, whose every commit is another package.
    let commit = |manifest: &str| {
        let url = git_repo(&sbx, &[("package.json", manifest), ("index.js", "")]);
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(sbx.home.join("prep-repo"))
            .output()
            .unwrap();
        format!("{url}#{}", String::from_utf8_lossy(&head.stdout).trim())
    };
    let leaf = commit(r#"{ "name": "leaf", "version": "1.0.0" }"#);
    let beside = commit(
        r#"{ "name": "beside", "version": "1.0.0", "peerDependencies": { "leaf": "^1.0.0" } }"#,
    );
    let mid = commit(&format!(
        r#"{{ "name": "mid", "version": "1.0.0",
             "dependencies": {{ "leaf": "{leaf}", "beside": "{beside}" }} }}"#
    ));
    sbx.write_file(
        ".npmrc",
        "enableGlobalVirtualStore=true\nhoist=false\nblockExoticSubdeps=false\nstrictPeerDependencies=true\n",
    );
    sbx.write_file(
        "extra/package.json",
        r#"{ "name": "extra", "version": "1.0.0" }"#,
    );
    let manifest = |more: &str| {
        sbx.write_manifest(&format!(
            r#"{{ "name": "consumer", "version": "0.0.0",
                 "dependencies": {{ "mid": "{mid}"{more} }} }}"#
        ));
    };
    let modules = sbx.project.join("node_modules");
    let run = |args: &[&str]| {
        let out = sbx.cmd().args(args).assert().success();
        let out = out.get_output();
        String::from_utf8_lossy(&[&out.stdout[..], &out.stderr].concat()).into_owned()
    };

    for (lockfile, seed) in [
        ("aube-lock.yaml", None),
        (
            "bun.lock",
            Some(
                r#"{ "lockfileVersion": 1, "workspaces": { "": { "name": "consumer" } }, "packages": {} }"#,
            ),
        ),
    ] {
        let _ = fs::remove_dir_all(&modules);
        let _ = fs::remove_file(sbx.project.join("aube-lock.yaml"));
        if let Some(seed) = seed {
            sbx.write_file(lockfile, seed);
        }
        for (pass, more) in [
            ("fresh", ""),
            ("clean", ""),
            ("second clean", ""),
            ("changed", r#", "extra": "file:./extra""#),
        ] {
            manifest(more);
            let _ = fs::remove_dir_all(&modules);
            run(&["install", "--prefer-frozen-lockfile"]);
            assert!(sbx.project.join(lockfile).exists());
            let beside_mid = |package: &std::path::Path, name: &str| {
                let modules = fs::canonicalize(package).unwrap();
                fs::canonicalize(modules.parent().unwrap().join(name)).unwrap_or_else(|_| {
                    panic!("{lockfile}: {name} is not linked after the {pass} install")
                })
            };
            let mid = modules.join("mid");
            let leaf = beside_mid(&mid, "leaf");
            let beside = beside_mid(&mid, "beside");
            assert_eq!(beside_mid(&beside, "leaf"), leaf, "{lockfile}: {pass}");
        }

        let why = run(&["why", "leaf"]);
        assert!(why.contains("mid"), "{lockfile}: why finds leaf:\n{why}");
        let query = run(&["query", "leaf", "--parseable"]);
        assert!(
            query.contains("leaf@"),
            "{lockfile}: query finds leaf:\n{query}"
        );
        let fetch = run(&["fetch", "--prod"]);
        assert!(
            fetch.contains("Fetching 4 of 4 packages"),
            "{lockfile}: fetch counts leaf:\n{fetch}"
        );
    }
}

/// A git dependency on a branch stays at the commit the lockfile holds until an update
/// lets it go or the project asks for something else, as the package manager each
/// lockfile belongs to has it. `tool` is the project's own, and `child` belongs to
/// `parent`, another git package, whose own branch never moves.
#[test]
fn a_git_dependency_keeps_its_commit_until_an_update() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let release = |name: &str, version: &str| {
        let manifest = format!(r#"{{ "name": "{name}", "version": "{version}" }}"#);
        git_commit(&sbx, name, &[("package.json", &manifest)])
    };
    let tool = release("tool", "1.0.0");
    let child = release("child", "1.0.0");
    let main = git_in(&sbx, "tool", &["branch", "--show-current"]);
    let parent = git_commit(
        &sbx,
        "parent",
        &[(
            "package.json",
            &format!(
                r#"{{ "name": "parent", "version": "1.0.0", "dependencies": {{ "child": "{child}#{main}" }} }}"#
            ),
        )],
    );
    let manifest = |branch: &str, more: &str| {
        format!(
            r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{
                 "tool": "{tool}#{branch}", "parent": "{parent}#{main}"{more} }} }}"#
        )
    };

    let npm = r#"{ "name": "consumer", "version": "0.0.0", "lockfileVersion": 3, "requires": true,
                   "packages": { "": { "name": "consumer", "version": "0.0.0" } } }"#;
    let bun =
        r#"{ "lockfileVersion": 1, "workspaces": { "": { "name": "consumer" } }, "packages": {} }"#;
    let pnpm = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n";
    let lockfiles = [
        ("aube-lock.yaml", None),
        ("pnpm-lock.yaml", Some(pnpm)),
        ("package-lock.json", Some(npm)),
        ("bun.lock", Some(bun)),
    ];
    let write = |lockfile: &str, file: &str, contents: &str| {
        sbx.write_file(&format!("{lockfile}.d/{file}"), contents);
    };
    let run = |lockfile: &str, args: &[&str]| {
        let mut cmd = sbx.cmd();
        cmd.current_dir(sbx.project.join(format!("{lockfile}.d")));
        cmd.args(args).assert().success();
    };
    // Which release of each the project has.
    let has = |lockfile: &str| {
        ["tool", "child"].map(|name| {
            let installed = format!("{lockfile}.d/node_modules/{name}/package.json");
            let manifest = fs::read(sbx.project.join(&installed)).unwrap_or_else(|_| {
                panic!("{installed} is missing");
            });
            let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
            manifest["version"].as_str().unwrap()[..1].to_string()
        })
    };
    for (lockfile, seed) in lockfiles {
        write(lockfile, "package.json", &manifest(&main, ""));
        write(
            lockfile,
            ".npmrc",
            "nodeLinker=hoisted\nblockExoticSubdeps=false\n",
        );
        write(
            lockfile,
            "extra/package.json",
            r#"{ "name": "extra", "version": "1.0.0" }"#,
        );
        if let Some(seed) = seed {
            write(lockfile, lockfile, seed);
        }
        run(lockfile, &["install"]);
        assert_eq!(has(lockfile), ["1", "1"], "{lockfile}");
    }

    git_in(&sbx, "tool", &["checkout", "-q", "-b", "dev"]);
    release("tool", "3.0.0");
    git_in(&sbx, "tool", &["checkout", "-q", &main]);
    release("tool", "2.0.0");
    release("child", "2.0.0");

    let tool_again = format!("{tool}#{main}");
    let mut wrong = Vec::new();
    for (lockfile, _) in lockfiles {
        let locked = fs::read_to_string(sbx.project.join(format!("{lockfile}.d/{lockfile}")));
        let locked = locked.unwrap();
        let npm = lockfile == "package-lock.json";
        let extra = r#", "extra": "file:./extra""#;
        let elsewhere =
            r#", "extra": "file:./extra" }, "overrides": { "other>tool": "1.0.0", "a": "1.0.0""#;
        for (branch, more, args, expected) in [
            (&*main, extra, &["install"][..], ["1", "1"]),
            (&main, elsewhere, &["install"], ["1", "1"]),
            (&main, "", &["add", "./extra"], ["1", "1"]),
            (&main, "", &["update", "tool"], ["2", "1"]),
            // npm keeps what an updated git package brings.
            (
                &main,
                "",
                &["update", "parent"],
                ["1", if npm { "1" } else { "2" }],
            ),
            (&main, "", &["update"], ["2", "2"]),
            ("dev", "", &["install"], ["3", "1"]),
            (&main, "", &["add", &tool_again], ["1", "1"]),
            (
                &main,
                "",
                &["dedupe"],
                match lockfile {
                    "package-lock.json" | "bun.lock" => ["1", "1"],
                    _ => ["2", "2"],
                },
            ),
        ] {
            write(lockfile, lockfile, &locked);
            write(lockfile, "package.json", &manifest(branch, more));
            run(lockfile, args);
            let found = has(lockfile);
            if found != expected {
                wrong.push(format!(
                    "{lockfile}, {args:?} on {branch}: tool and child at {found:?}, not {expected:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A force-push can take the commit a lockfile holds out of the repository. An install
/// from the lockfile says so and how to go on, and one that resolves goes on by itself,
/// with a warning. The dependency is the project's own and one of a registry package.
#[test]
fn a_locked_commit_that_is_gone_is_replaced_with_a_word() {
    let _guard = e2e_lock();
    let sbx = Sandbox::new();
    let repo = |version: &str| {
        let manifest = format!(r#"{{ "name": "tool", "version": "{version}" }}"#);
        git_commit(&sbx, "tool", &[("package.json", &manifest)])
    };
    let tool = repo("1.0.0");
    let gone = git_in(&sbx, "tool", &["rev-parse", "HEAD"]);
    let dependencies = json!({ "tool": tool });
    let packed = json!({ "name": "parent", "version": "1.0.0", "dependencies": dependencies });
    let packed = codeload_tarball("package", &[("package.json", &packed.to_string())], &[]);
    let (registry, _) = serve_flaky_registry("parent", dependencies, packed, Default::default());
    let settings = format!("registry={registry}\nblockExoticSubdeps=false\n");
    sbx.write_file(".npmrc", &settings);
    let manifest = |more: &str| {
        format!(
            r#"{{ "name": "consumer", "version": "0.0.0", "dependencies": {{
                 "parent": "1.0.0", "tool": "{tool}"{more} }} }}"#
        )
    };
    sbx.write_manifest(&manifest(""));
    sbx.write_file(
        "extra/package.json",
        r#"{ "name": "extra", "version": "1.0.0" }"#,
    );
    sbx.cmd().arg("install").assert().success();

    repo("2.0.0");
    let rewritten = git_in(&sbx, "tool", &["commit-tree", "HEAD^{tree}", "-m", "again"]);
    git_in(&sbx, "tool", &["reset", "-q", "--hard", &rewritten]);
    git_in(&sbx, "tool", &["reflog", "expire", "--expire=now", "--all"]);
    git_in(&sbx, "tool", &["gc", "-q", "--prune=now"]);
    let lockfile = sbx.project.join("aube-lock.yaml");
    let locked = fs::read_to_string(&lockfile).unwrap();
    // Another machine, which has nothing of the old commit.
    let clone = || {
        for dir in [&sbx.store, &sbx.cache, &sbx.project.join("node_modules")] {
            let _ = fs::remove_dir_all(dir);
        }
        fs::write(&lockfile, &locked).unwrap();
    };

    clone();
    for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
        let said = reported(&sbx.cmd().args(args).assert().code(33));
        let commit = format!("no commit {gone}");
        for part in ["ERR_AUBE_GIT_ERROR", &commit, "update tool"] {
            assert!(said.contains(part), "{args:?}: {part} in {said}");
        }
    }

    let moved = format!("tool moved from commit {gone} to {rewritten}");
    let edited = manifest(r#", "extra": "file:./extra""#);
    for (manifest, args, warning) in [
        (manifest(""), &["update", "tool"][..], ""),
        (edited, &["install"], &*moved),
    ] {
        clone();
        sbx.write_manifest(&manifest);
        let said = reported(&sbx.cmd().args(args).assert().success());
        assert!(said.contains(warning), "{said}");
        let written = fs::read_to_string(&lockfile).unwrap();
        assert!(
            written.contains(&rewritten) && !written.contains(&gone),
            "{args:?}: {written}"
        );
    }
}
