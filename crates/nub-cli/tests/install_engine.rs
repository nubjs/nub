//! `nub install` / `nub ci` through the embedded aube engine, end-to-end
//! through the binary: real fixtures, real node_modules, real lockfiles.
//! The layout policy and the yarn write gate live in
//! `crates/nub-cli/src/pm_engine.rs`.
//!
//! Installing tests whose packages are seeded in the offline test registry
//! run against it (`registry/mod.rs`) — run via
//! `source tests/registry/start.bash` then
//! `cargo test -p nub-cli --test install_engine`. The rest are `#[ignore]`
//! (network) per the provisioning-test convention — run via
//! `cargo test -p nub-cli --test install_engine -- --ignored` with
//! `NUB_TEST_REGISTRY` unset — and self-skip when the npm registry is
//! unreachable so an offline `--ignored` sweep doesn't report false failures.

use std::path::{Path, PathBuf};

mod registry;
mod scratch;
use registry::{apply_test_registry, registry_or_skip};

/// A unique temp project dir under the system temp root (never under $HOME,
/// so manifest/lockfile walk-ups can't escape into stray ancestors).
fn pm_tmpdir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-install-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Spawn `nub <args>` in `dir`. All runs of a test share its store and cache.
fn run_install(dir: &Path, args: &[&str]) -> (String, String, i32) {
    let mut cmd = scratch::nub();
    cmd.args(args).current_dir(dir);
    apply_test_registry(&mut cmd, dir);
    let out = cmd.output().expect("failed to spawn nub");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

/// Like [`run_install`], but with `CI=true` in the environment so the
/// install hits nub's CI-aware frozen-mode auto-default.
fn run_install_ci(dir: &Path, args: &[&str]) -> (String, String, i32) {
    let mut cmd = scratch::nub();
    cmd.args(args).current_dir(dir).env("CI", "true");
    apply_test_registry(&mut cmd, dir);
    let out = cmd.output().expect("failed to spawn nub");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

/// Offline guard for the `#[ignore]` network tests: true when the registry
/// answers a TCP connect within 3s.
fn registry_reachable() -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    "registry.npmjs.org:443"
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .is_some_and(|addr| {
            TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(3)).is_ok()
        })
}

#[test]
fn install_dir_initializes_one_project_snapshot_from_final_cwd() {
    let outer = pm_tmpdir("dir-snapshot-outer");
    let target = outer.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(
        target.join("package.json"),
        r#"{"name":"target","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(target.join("nub.jsonc"), r#"{ "conditions": [] }"#).unwrap();

    // `--dir` and its `-C` alias are the same verb-local chdir.
    for flag in ["--dir", "-C"] {
        let log = outer.join(format!("snapshot-{}.log", flag.trim_start_matches('-')));
        let output = scratch::nub()
            .args(["install", flag, "target", "--lockfile-only", "--offline"])
            .current_dir(&outer)
            .env("__NUB_TEST_CONFIG_SNAPSHOT_LOG", &log)
            .output()
            .expect("run install with verb-local cwd");
        assert_eq!(
            output.status.code(),
            Some(0),
            "install {flag} should succeed; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let lines: Vec<_> = std::fs::read_to_string(&log)
            .expect("snapshot log")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "install {flag}: one snapshot init: {lines:?}"
        );
        let logged = lines[0]
            .strip_prefix("cwd=")
            .and_then(|rest| rest.strip_suffix(" project=loaded"))
            .unwrap_or_else(|| panic!("unexpected snapshot log line: {}", lines[0]));
        // Compare resolved directories, not spellings. Windows hands the child
        // whatever form the environment carried — an 8.3 short name under a
        // RUNNER~1 home — while `canonicalize` yields the extended-length `\\?\`
        // form. Both name the same directory, and the contract under test is
        // which directory the snapshot resolved from.
        assert_eq!(
            Path::new(logged).canonicalize().expect("logged cwd exists"),
            target.canonicalize().expect("target exists"),
            "install {flag}: snapshot must resolve from the verb-local cwd"
        );
    }
}

/// Truly-fresh project (no lockfile, no PM declaration, no pnpm-named file):
/// nub claims identity via the neutral lockfile only. The engine resolves, links
/// the isolated (pnpm-style) layout under `node_modules/.store`, and writes nub's
/// neutral `nub.lock` — the quiet identity marker. It must NOT auto-stamp
/// `packageManager` / `devEngines` into `package.json`: that exclusivity claim
/// is reserved for the explicit `nub pm use nub` command.
#[test]
fn install_truly_fresh_project_claims_nub_identity() {
    if registry_or_skip().is_none() {
        return;
    }
    let dir = pm_tmpdir("fresh");
    // The impossible `engines.aube` pin proves the embedder toggle: stock
    // aube would warn (or hard-fail under engine-strict) on the mismatch;
    // nub skips the field entirely — its users aren't running that tool.
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fresh","version":"1.0.0","engines":{"aube":"999.0.0"},"dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stderr.to_lowercase().contains("engine"),
        "engines.aube must be ignored, not warned about: {stderr}"
    );

    // Isolated layout: the top-level entry is a symlink into the virtual
    // store, which nub relocates to `node_modules/.store`.
    let dep = dir.join("node_modules/is-positive");
    assert!(
        dep.join("package.json").is_file(),
        "is-positive must be installed: stderr: {stderr}"
    );
    assert!(
        dep.symlink_metadata().unwrap().file_type().is_symlink(),
        "no-lockfile projects default to the isolated layout (symlink into .store)"
    );
    let target = std::fs::read_link(&dep).unwrap();
    assert!(
        target.to_string_lossy().contains(".store/"),
        "the virtual store must live under node_modules/.store, got: {}",
        target.display()
    );
    assert!(
        !dir.join("node_modules/.aube").exists(),
        "no .aube directory may materialize"
    );

    // A patch-free install writes no applied-patches sidecar (an empty `{}`
    // manifest is information-free clutter; a missing file reads back the same).
    assert!(
        !dir.join("node_modules/.nub-applied-patches.json").exists(),
        "a patch-free install must not write an empty applied-patches sidecar"
    );

    assert!(
        dir.join("nub.lock").is_file(),
        "truly-fresh install writes nub's neutral nub.lock"
    );
    assert!(
        !dir.join("pnpm-lock.yaml").exists() && !dir.join("aube-lock.yaml").exists(),
        "neither pnpm-lock.yaml nor aube-lock.yaml may appear on the truly-fresh path"
    );

    // A virgin install stamps a caret RANGE into `devEngines.packageManager`
    // (the non-locking PM signal nub's neutral nub.lock withholds) — never
    // the hard, corepack-visible `packageManager: nub@<v>` pin, which stays the
    // opt-in of an explicit `nub pm use nub@<exact>`. Identity is also
    // self-reinforcing via the lockfile: the next install sees nub.lock and is
    // no longer virgin, so it never re-stamps.
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert_eq!(
        manifest.pointer("/devEngines/packageManager"),
        Some(&serde_json::json!({
            "name": "nub",
            "version": concat!("^", env!("CARGO_PKG_VERSION")),
            "onFail": "ignore"
        })),
        "a virgin install stamps a devEngines.packageManager caret range: {manifest}"
    );
    assert!(
        manifest.get("packageManager").is_none(),
        "the virgin stamp writes only the devEngines range, never the exact packageManager pin: {manifest}"
    );
}

/// `node_modules/.modules.yaml` names Nub as its `packageManager`. VS Code's
/// npm task detection (through `which-pm`) indexes that field unguarded, so a
/// file without it throws in every editor that opens the project (#1185). A
/// file left by a release that never wrote the field must be repaired by the
/// next plain install, not skipped by the warm path.
#[test]
fn install_names_nub_as_the_modules_yaml_package_manager() {
    if registry_or_skip().is_none() {
        return;
    }
    let dir = pm_tmpdir("modules-yaml-pm");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"modules-yaml-pm","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();
    let install = || {
        let mut cmd = scratch::nub();
        cmd.arg("install").current_dir(&dir);
        apply_test_registry(&mut cmd, &dir);
        let out = cmd.output().expect("failed to spawn nub");
        assert!(
            out.status.success(),
            "install failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let metadata_path = dir.join("node_modules/.modules.yaml");
    let read_metadata = || -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap()
    };
    let expected = concat!("nub@", env!("CARGO_PKG_VERSION"));

    install();
    let mut metadata = read_metadata();
    assert_eq!(metadata["packageManager"], expected, "{metadata:?}");

    metadata.remove("packageManager");
    std::fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    install();
    assert_eq!(read_metadata()["packageManager"], expected);
}

/// `--silent` (and its spellings) quiet the install: nothing on stderr but a
/// fatal error, matching `pnpm install --silent` (#179). The default install,
/// by contrast, prints the dependency summary + the `✓ installed` line. We
/// assert the silent contract (empty stderr, success, deps actually linked) and
/// that the default is NOT empty — so a regression that silences the default,
/// or one that fails to silence `--silent`, both fail.
#[test]
fn install_silent_flag_suppresses_all_nonerror_output() {
    if registry_or_skip().is_none() {
        return;
    }
    let manifest = r#"{"name":"q","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#;

    // Baseline: the default install writes a human summary to stderr.
    let base = pm_tmpdir("silent-base");
    std::fs::write(base.join("package.json"), manifest).unwrap();
    let (_, default_stderr, default_code) = run_install(&base, &["install"]);
    assert_eq!(default_code, 0, "default install failed: {default_stderr}");
    assert!(
        !default_stderr.trim().is_empty(),
        "the default install should print a summary on stderr (guards against \
         over-silencing): got empty output"
    );

    // Every silent spelling produces empty stderr while still linking the dep —
    // both AFTER the verb (per-verb clap surface) and BEFORE it (the pre-verb
    // global position, recorded as a process default in cli::dispatch).
    for form in [
        &["install", "--silent"][..],
        &["install", "-s"][..],
        &["install", "--reporter=silent"][..],
        &["install", "--loglevel=silent"][..],
        &["--silent", "install"][..],
        &["-s", "install"][..],
        &["--reporter=silent", "install"][..],
        &["--loglevel=silent", "install"][..],
    ] {
        let dir = pm_tmpdir(&format!("silent-{}", form.join("-").replace('=', "")));
        std::fs::write(dir.join("package.json"), manifest).unwrap();
        let (stdout, stderr, code) = run_install(&dir, form);
        assert_eq!(code, 0, "nub {form:?} failed: {stdout}\n{stderr}");
        assert!(
            stderr.is_empty(),
            "nub {form:?} must write nothing to stderr, got: {stderr:?}"
        );
        assert!(
            dir.join("node_modules/is-positive/package.json").is_file(),
            "nub {form:?} still installs the dependency"
        );
    }
}

/// Tightening `minimumReleaseAge` invalidates the warm install state, but that
/// miss must also make a normal prefer-frozen install revalidate the versions
/// pinned in the existing lockfile. Before the fix, bare `nub install` trusted
/// the lockfile and merely rewrote the new settings hash while `--force`
/// correctly failed the same pinned version under the hard age gate.
#[test]
fn release_age_policy_drift_bare_install_matches_force_validation() {
    if registry_or_skip().is_none() {
        return;
    }

    let dir = pm_tmpdir("release-age-drift");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"release-age-drift","version":"1.0.0","dependencies":{"is-number":"7"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join(".npmrc"), "minimum-release-age=0\n").unwrap();

    let run = |args: &[&str]| {
        let mut cmd = scratch::nub();
        cmd.args(args).current_dir(&dir).env("CI", "false");
        apply_test_registry(&mut cmd, &dir);
        cmd.output().expect("run release-age install")
    };

    let baseline = run(&["install"]);
    assert_eq!(
        baseline.status.code(),
        Some(0),
        "baseline install failed: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );

    let state_path = dir.join("node_modules/.store/.nub-state/fresh.json");
    let state_before = std::fs::read(&state_path).expect("baseline freshness state");
    std::fs::write(dir.join(".npmrc"), "minimum-release-age=10069920\n").unwrap();

    let lockfile_only = run(&["install", "--lockfile-only"]);
    let lockfile_only_stderr = String::from_utf8_lossy(&lockfile_only.stderr);
    assert_eq!(
        lockfile_only.status.code(),
        Some(21),
        "lockfile-only stderr: {lockfile_only_stderr}"
    );
    assert!(
        lockfile_only_stderr.contains("ERR_NUB_NO_MATURE_MATCHING_VERSION"),
        "lockfile-only must enforce the tightened policy: {lockfile_only_stderr}"
    );
    assert_eq!(
        std::fs::read(&state_path).expect("freshness state after failed lockfile-only install"),
        state_before,
        "failed lockfile-only validation must not bless the new settings hash"
    );

    let bare = run(&["install"]);
    let bare_stderr = String::from_utf8_lossy(&bare.stderr);
    assert_eq!(bare.status.code(), Some(21), "bare stderr: {bare_stderr}");
    assert!(
        bare_stderr.contains("ERR_NUB_NO_MATURE_MATCHING_VERSION"),
        "bare install must enforce the tightened policy: {bare_stderr}"
    );
    assert_eq!(
        std::fs::read(&state_path).expect("freshness state after failed install"),
        state_before,
        "a failed policy revalidation must not bless the new settings hash"
    );

    let forced = run(&["install", "--force"]);
    let forced_stderr = String::from_utf8_lossy(&forced.stderr);
    assert_eq!(
        forced.status.code(),
        Some(21),
        "forced stderr: {forced_stderr}"
    );
    assert!(
        forced_stderr.contains("ERR_NUB_NO_MATURE_MATCHING_VERSION"),
        "bare and forced installs must enforce the same policy: {forced_stderr}"
    );
}

/// Regression (non-network): a PRE-verb `--reporter`/`--loglevel`/`--silent`
/// reaches the PM verb instead of falling through the dispatch scan to the file
/// runner — which shipped it to Node as `node: bad option: --reporter=silent`
/// before the fix. A no-dependency manifest installs fully offline, so the only
/// thing under test is that the global form parses and dispatches to `install`.
#[test]
fn pre_verb_output_flags_reach_install_not_node() {
    for form in [
        &["--reporter=silent", "install"][..],
        &["--loglevel=error", "install"][..],
        &["--silent", "install"][..],
    ] {
        let dir = pm_tmpdir(&format!("preverb-{}", form.join("-").replace('=', "")));
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"q","version":"1.0.0"}"#,
        )
        .unwrap();
        let (stdout, stderr, code) = run_install(&dir, form);
        let combined = format!("{stdout}\n{stderr}");
        assert!(
            !combined.contains("bad option") && !combined.contains("is not a nub command"),
            "nub {form:?} misrouted instead of dispatching to install: {combined}"
        );
        assert_eq!(
            code, 0,
            "nub {form:?} (no deps) should install cleanly offline: {combined}"
        );
    }
}

/// pnpm takes its four reporters on either side of any command. `install` refuses
/// `ndjson`, since it has no JSON to write.
#[test]
fn a_reporter_means_the_same_on_either_side_of_a_command() {
    let dir = pm_tmpdir("reporter-sides");
    let manifest = r#"{"name":"q","version":"1.0.0","scripts":{"hi":"echo hi"}}"#;
    std::fs::write(dir.join("package.json"), manifest).unwrap();
    for reporter in ["default", "append-only", "silent", "ndjson"] {
        let option = &*format!("--reporter={reporter}");
        for line in [[option, "run", "hi"], ["run", option, "hi"]] {
            let (stdout, stderr, code) = run_install(&dir, &line);
            assert_eq!(code, 0, "nub {line:?}: {stderr}");
            assert!(stdout.contains("hi"), "nub {line:?}: {stdout}");
        }
        for line in [[option, "install"], ["install", option]] {
            let (_, stderr, code) = run_install(&dir, &line);
            let json = reporter == "ndjson";
            assert_eq!(code, if json { 2 } else { 0 }, "nub {line:?}: {stderr}");
            assert_eq!(
                stderr.contains("only command that writes"),
                json,
                "{stderr}"
            );
        }
    }
    // The help of each lists what it takes.
    for (command, json) in [("run", true), ("install", false)] {
        let (help, _, _) = run_install(&dir, &[command, "--help"]);
        assert_eq!(help.contains("silent, ndjson]"), json, "{help}");
    }
    // A command without the option reads the same list.
    for (line, want) in [
        (["--reporter=append-only", "list"], 0),
        (["--reporter=ndjson", "list"], 2),
        (["--reporter=other", "list"], 2),
        (["--loglevel=other", "list"], 2),
    ] {
        let (_, stderr, code) = run_install(&dir, &line);
        assert_eq!(code, want, "nub {line:?}: {stderr}");
    }
}

/// Precedence (non-network): a per-verb `--reporter` overrides a PRE-verb
/// `--silent`. `--silent` folds into the same `--reporter=silent` process
/// default as a pre-verb `--reporter`, so the "per-verb always wins" invariant
/// holds for every pre-verb spelling — a pre-verb global is only a fallback.
#[test]
fn per_verb_reporter_overrides_pre_verb_silent() {
    let manifest = r#"{"name":"q","version":"1.0.0"}"#;

    // Pre-verb --silent alone silences (empty stderr).
    let quiet = pm_tmpdir("prec-quiet");
    std::fs::write(quiet.join("package.json"), manifest).unwrap();
    let (_, s1, c1) = run_install(&quiet, &["--silent", "install"]);
    assert_eq!(c1, 0, "pre-verb --silent install failed: {s1}");
    assert!(
        s1.is_empty(),
        "pre-verb --silent should silence, got: {s1:?}"
    );

    // A per-verb --reporter=default un-silences it: per-verb wins over the
    // pre-verb default.
    let loud = pm_tmpdir("prec-loud");
    std::fs::write(loud.join("package.json"), manifest).unwrap();
    let (_, s2, c2) = run_install(&loud, &["--silent", "install", "--reporter=default"]);
    assert_eq!(c2, 0, "install failed: {s2}");
    assert!(
        !s2.trim().is_empty(),
        "per-verb --reporter=default must override pre-verb --silent: got empty stderr"
    );
}

/// A `pnpm-workspace.yaml` with no lockfile is a genuine pnpm signal, NOT a
/// truly-fresh project: nub stays pnpm-shaped — writes `pnpm-lock.yaml` and
/// does NOT stamp the manifest.
#[test]
fn install_with_pnpm_workspace_stays_pnpm_shaped_no_stamp() {
    if registry_or_skip().is_none() {
        return;
    }
    let dir = pm_tmpdir("pnpm-ws");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"pnpmws","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("pnpm-workspace.yaml"), "packages: []\n").unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        dir.join("pnpm-lock.yaml").is_file(),
        "a pnpm-workspace.yaml project writes pnpm-lock.yaml"
    );
    assert!(
        !dir.join("nub.lock").exists(),
        "a pnpm-incumbent project must not get nub's nub.lock"
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert!(
        manifest.get("packageManager").is_none(),
        "a pnpm-incumbent project must not be stamped: {manifest}"
    );
}

/// A project with a (frozen-satisfiable) package-lock.json: the layout policy
/// defaults to the isolated layout (the GVS flip — npm/yarn/bun incumbents no
/// longer force hoisted), and the lockfile format is preserved — no
/// aube-lock.yaml appears next to package-lock.json.
#[test]
#[ignore = "network: fetches is-positive@3.1.0 (resolution comes from the lockfile)"]
fn install_with_package_lock_isolates_and_preserves_the_npm_lockfile() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("npmlock");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"npmlock","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();
    // In-sync npm v3 lockfile for is-positive@3.1.0 (integrity is the
    // published registry value — stable forever for a published version).
    let package_lock = r#"{
  "name": "npmlock",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "npmlock",
      "version": "1.0.0",
      "dependencies": { "is-positive": "3.1.0" }
    },
    "node_modules/is-positive": {
      "version": "3.1.0",
      "resolved": "https://registry.npmjs.org/is-positive/-/is-positive-3.1.0.tgz",
      "integrity": "sha512-8ND1j3y9/HP94TOvGzr69/FgbkX2ruOldhLEsTWwcJVfo4oRjwemJmJxt7RJkKYH8tz7vYBP9JcKQY8CLuJ90Q==",
      "engines": { "node": ">=0.10.0" }
    }
  }
}
"#;
    std::fs::write(dir.join("package-lock.json"), package_lock).unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let dep = dir.join("node_modules/is-positive");
    assert!(
        dep.join("package.json").is_file(),
        "is-positive must be installed: stderr: {stderr}"
    );
    // npm/yarn/bun incumbents now default to the isolated layout (the GVS flip):
    // a declared dep is a top-level SYMLINK into the `.store` virtual store, not a
    // real directory. (GVS engagement itself is off-CI-gated, but the isolated
    // symlink layout holds regardless.)
    assert!(
        dep.symlink_metadata().unwrap().file_type().is_symlink(),
        "package-lock projects default to the isolated layout (a symlink into .store)"
    );
    assert!(
        dir.join("package-lock.json").is_file(),
        "the npm lockfile must be preserved"
    );
    assert!(
        !dir.join("aube-lock.yaml").exists() && !dir.join("pnpm-lock.yaml").exists(),
        "no foreign lockfile may appear next to package-lock.json"
    );
}

#[test]
#[ignore = "network: fetches commander@5.1.0 and commander@12.1.0 from a package-lock v3 workspace"]
fn ci_with_package_lock_keeps_workspace_local_conflicting_dep() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("npmlock-workspace-conflict");
    std::fs::create_dir_all(dir.join("packages/cli")).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"npm-workspace-conflict","version":"1.0.0","private":true,"packageManager":"npm@11.13.0","workspaces":["packages/*"],"dependencies":{"commander":"^5.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/cli/package.json"),
        r#"{"name":"tempo","version":"1.0.0","dependencies":{"commander":"^12.1.0"}}"#,
    )
    .unwrap();
    let package_lock = r#"{
  "name": "npm-workspace-conflict",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "npm-workspace-conflict",
      "version": "1.0.0",
      "workspaces": ["packages/*"],
      "dependencies": { "commander": "^5.0.0" }
    },
    "node_modules/commander": {
      "version": "5.1.0",
      "resolved": "https://registry.npmjs.org/commander/-/commander-5.1.0.tgz",
      "integrity": "sha512-P0CysNDQ7rtVw4QIQtm+MRxV66vKFSvlsQvGYXZWR3qFU0jlMKHZZZgw8e+8DSah4UDKMqnknRDQz+xuQXQ/Zg==",
      "license": "MIT",
      "engines": { "node": ">= 6" }
    },
    "node_modules/tempo": {
      "resolved": "packages/cli",
      "link": true
    },
    "packages/cli": {
      "name": "tempo",
      "version": "1.0.0",
      "dependencies": { "commander": "^12.1.0" }
    },
    "packages/cli/node_modules/commander": {
      "version": "12.1.0",
      "resolved": "https://registry.npmjs.org/commander/-/commander-12.1.0.tgz",
      "integrity": "sha512-Vw8qHK3bZM9y/P10u3Vib8o/DdkvA2OtPtZvD871QKjy74Wj1WSKFILMPRPSdUSx5RFK1arlJzEtA4PkFgnbuA==",
      "license": "MIT",
      "engines": { "node": ">=18" }
    }
  }
}
"#;
    std::fs::write(dir.join("package-lock.json"), package_lock).unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["ci"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let root_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("node_modules/commander/package.json")).unwrap(),
    )
    .unwrap();
    let workspace_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("packages/cli/node_modules/commander/package.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(root_manifest["version"].as_str(), Some("5.1.0"));
    assert_eq!(workspace_manifest["version"].as_str(), Some("12.1.0"));
}

/// The yarn write gate, both trigger paths — no network either way:
/// a drifted yarn.lock is refused at pre-flight (before any resolution), and
/// `--no-frozen-lockfile` (an explicit "rewrite the lockfile" request) is
/// refused upfront. yarn.lock must be byte-identical afterwards.
#[test]
fn install_refuses_to_mutate_a_drifted_yarn_lock() {
    let dir = pm_tmpdir("yarngate");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"yarngate","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();
    // Valid yarn-classic lockfile that does NOT satisfy the manifest
    // (only left-pad) — installing would require a re-resolve + rewrite.
    let yarn_lock = "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n\
                     # yarn lockfile v1\n\n\n\
                     left-pad@^1.3.0:\n\
                     \x20\x20version \"1.3.0\"\n\
                     \x20\x20resolved \"https://registry.yarnpkg.com/left-pad/-/left-pad-1.3.0.tgz#5b8a3a7765dfe001261dde915589e782f8c94d1e\"\n\
                     \x20\x20integrity sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==\n";
    std::fs::write(dir.join("yarn.lock"), yarn_lock).unwrap();

    // Drifted lockfile → the gate, with the drift reason and the remedy.
    let (_, stderr, code) = run_install(&dir, &["install"]);
    assert_ne!(code, 0, "a drifted yarn.lock must be refused: {stderr}");
    assert!(
        stderr.contains("refusing to modify yarn.lock") && stderr.contains("yarn install"),
        "the gate must name the refusal and the yarn remedy: {stderr}"
    );
    assert!(
        !dir.join("node_modules/is-positive").exists(),
        "nothing may be installed past the gate"
    );

    // Explicit rewrite request → refused upfront, same gate.
    let (_, stderr2, code2) = run_install(&dir, &["install", "--no-frozen-lockfile"]);
    assert_ne!(code2, 0, "--no-frozen-lockfile must be refused: {stderr2}");
    assert!(
        stderr2.contains("refusing to modify yarn.lock"),
        "the explicit-rewrite path must hit the same gate: {stderr2}"
    );
    let (_, stderr3, code3) = run_install(&dir, &["install", "--fix-lockfile"]);
    assert_ne!(code3, 0, "--fix-lockfile must be refused: {stderr3}");
    assert!(
        stderr3.contains("refusing to modify yarn.lock"),
        "--fix-lockfile must hit the same gate: {stderr3}"
    );

    assert_eq!(
        std::fs::read_to_string(dir.join("yarn.lock")).unwrap(),
        yarn_lock,
        "yarn.lock must be byte-identical after refused installs"
    );
    assert!(
        !dir.join("aube-lock.yaml").exists(),
        "the gate must not leave an aube-lock.yaml behind"
    );
}

/// A lockfile whose specifiers all match reads as up to date, and one whose
/// resolved graph is unchanged is never rewritten, whatever else in it is wrong.
/// `--fix-lockfile` writes it anyway, with or without `--lockfile-only`, and keeps
/// the pins: `is-odd` stays at 0.1.2 under a range that 3.0.1 also satisfies.
#[test]
fn fix_lockfile_rewrites_an_up_to_date_lockfile_and_keeps_its_pins() {
    if registry_or_skip().is_none() {
        return;
    }
    let manifest = |range: &str| {
        format!(
            r#"{{"name":"fixlock","version":"1.0.0","packageManager":"npm@10.8.2","devDependencies":{{"is-odd":"{range}"}}}}"#
        )
    };
    let dir = pm_tmpdir("fixlock");
    std::fs::write(dir.join("package.json"), manifest("0.1.2")).unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--lockfile-only"]);
    assert_eq!(code, 0, "generating the lockfile failed: {stderr}");

    let lockfile = dir.join("package-lock.json");
    let mut lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
    lock["packages"][""]["devDependencies"]["is-odd"] = ">=0.1.2".into();
    let entry = lock["packages"]["node_modules/is-odd"]
        .as_object_mut()
        .expect("is-odd is in the lockfile");
    entry.remove("dev");
    entry.insert("devOptional".to_string(), true.into());
    let stale = serde_json::to_string_pretty(&lock).unwrap();
    std::fs::write(dir.join("package.json"), manifest(">=0.1.2")).unwrap();

    std::fs::write(&lockfile, &stale).unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--lockfile-only"]);
    assert_eq!(code, 0, "plain --lockfile-only failed: {stderr}");
    assert_eq!(
        std::fs::read_to_string(&lockfile).unwrap(),
        stale,
        "without the flag an up-to-date lockfile must stay as it is"
    );

    // The last row runs over the tree the row before it linked.
    for (args, links) in [
        (&["install", "--fix-lockfile", "--lockfile-only"][..], false),
        (&["install", "--fix-lockfile"][..], true),
        (&["install", "--fix-lockfile"][..], true),
    ] {
        std::fs::write(&lockfile, &stale).unwrap();
        let (_, stderr, code) = run_install(&dir, args);
        assert_eq!(code, 0, "{args:?} failed: {stderr}");
        let fixed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
        let entry = &fixed["packages"]["node_modules/is-odd"];
        assert_eq!(entry["version"], "0.1.2", "{args:?} moved the pin: {entry}");
        assert_eq!(entry["dev"], true, "{args:?} left the flag: {entry}");
        assert!(
            entry.get("devOptional").is_none(),
            "{args:?} left devOptional: {entry}"
        );
        assert_eq!(
            dir.join("node_modules/is-odd").exists(),
            links,
            "{args:?} linked the wrong tree"
        );
    }
}

/// `--fix-lockfile` keeps the version each importer is locked to even when an
/// earlier version of the same name, nested under another package, also
/// satisfies the importer's range.
#[test]
fn fix_lockfile_keeps_a_root_pin_over_a_nested_copy() {
    if registry_or_skip().is_none() {
        return;
    }
    let manifest = |range: &str| {
        format!(
            r#"{{"name":"fixpin","version":"1.0.0","packageManager":"npm@10.8.2","dependencies":{{"is-number":"{range}","is-odd":"0.1.2"}}}}"#
        )
    };
    let dir = pm_tmpdir("fixpin");
    std::fs::write(dir.join("package.json"), manifest("7.0.0")).unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--lockfile-only"]);
    assert_eq!(code, 0, "generating the lockfile failed: {stderr}");

    let lockfile = dir.join("package-lock.json");
    let mut lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
    lock["packages"][""]["dependencies"]["is-number"] = ">=3.0.0".into();
    assert_eq!(
        lock["packages"]["node_modules/is-odd/node_modules/is-number"]["version"], "3.0.0",
        "the fixture needs the nested copy: {lock}"
    );
    std::fs::write(&lockfile, serde_json::to_string_pretty(&lock).unwrap()).unwrap();
    std::fs::write(dir.join("package.json"), manifest(">=3.0.0")).unwrap();

    let (_, stderr, code) = run_install(&dir, &["install", "--fix-lockfile", "--lockfile-only"]);
    assert_eq!(code, 0, "--fix-lockfile failed: {stderr}");
    let fixed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
    assert_eq!(
        fixed["packages"]["node_modules/is-number"]["version"], "7.0.0",
        "the root pin moved: {}",
        fixed["packages"]
    );
}

/// The pin does not outlive the package: retargeting an alias re-resolves it even
/// when the locked version also satisfies the new range.
#[test]
fn fix_lockfile_follows_a_retargeted_alias() {
    if registry_or_skip().is_none() {
        return;
    }
    let manifest = |spec: &str| {
        format!(
            r#"{{"name":"fixalias","version":"1.0.0","packageManager":"npm@10.8.2","dependencies":{{"x":"{spec}"}}}}"#
        )
    };
    let dir = pm_tmpdir("fixalias");
    std::fs::write(dir.join("package.json"), manifest("npm:is-number@3.0.0")).unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--lockfile-only"]);
    assert_eq!(code, 0, "generating the lockfile failed: {stderr}");

    std::fs::write(dir.join("package.json"), manifest("npm:is-odd@>=0.1.0")).unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--fix-lockfile", "--lockfile-only"]);
    assert_eq!(code, 0, "--fix-lockfile failed: {stderr}");
    let fixed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package-lock.json")).unwrap())
            .unwrap();
    let entry = &fixed["packages"]["node_modules/x"];
    assert_eq!(
        entry["name"], "is-odd",
        "the alias kept its old target: {entry}"
    );
}

/// A lockfile missing a required child's entry reads as broken rather than up to
/// date: a plain install repairs it, and a frozen one fails instead of exiting 0
/// with a tree that cannot load.
#[test]
fn a_missing_required_entry_is_repaired_or_refused() {
    if registry_or_skip().is_none() {
        return;
    }
    let dir = pm_tmpdir("missingentry");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"missingentry","version":"1.0.0","packageManager":"npm@10.8.2","dependencies":{"is-odd":"0.1.2"}}"#,
    )
    .unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--lockfile-only"]);
    assert_eq!(code, 0, "generating the lockfile failed: {stderr}");

    let lockfile = dir.join("package-lock.json");
    let mut lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
    lock["packages"]
        .as_object_mut()
        .unwrap()
        .remove("node_modules/is-number")
        .expect("is-number is in the lockfile");
    let broken = serde_json::to_string_pretty(&lock).unwrap();

    for args in [&["install", "--frozen-lockfile"][..], &["ci"][..]] {
        std::fs::write(&lockfile, &broken).unwrap();
        let (_, stderr, code) = run_install(&dir, args);
        assert_ne!(code, 0, "{args:?} must refuse a broken lockfile: {stderr}");
        assert!(
            stderr.contains("ERR_NUB_OUTDATED_LOCKFILE") && stderr.contains("is-number"),
            "{args:?} must name the missing entry: {stderr}"
        );
        assert!(
            !dir.join("node_modules/is-odd").exists(),
            "{args:?} must link nothing"
        );
        assert_eq!(
            std::fs::read_to_string(&lockfile).unwrap(),
            broken,
            "{args:?} must not write the lockfile"
        );
    }

    // Explicit, because a plain install is frozen when `CI` is set.
    std::fs::write(&lockfile, &broken).unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--prefer-frozen-lockfile"]);
    assert_eq!(code, 0, "a plain install must repair it: {stderr}");
    let fixed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
    assert_eq!(
        fixed["packages"]["node_modules/is-number"]["version"], "3.0.0",
        "the entry must come back: {}",
        fixed["packages"]
    );
    let parent = std::fs::canonicalize(dir.join("node_modules/is-odd")).unwrap();
    assert!(
        parent.with_file_name("is-number/package.json").exists(),
        "the child must be linked beside {}",
        parent.display()
    );
}

/// A package-lock.json missing a required child's entry gets the child back from
/// `--fix-lockfile`, in the lockfile and on disk, with the parent's edge intact.
#[test]
fn fix_lockfile_restores_a_missing_required_entry() {
    if registry_or_skip().is_none() {
        return;
    }
    let dir = pm_tmpdir("fixmissing");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fixmissing","version":"1.0.0","packageManager":"npm@10.8.2","dependencies":{"is-odd":"0.1.2"}}"#,
    )
    .unwrap();
    let (_, stderr, code) = run_install(&dir, &["install", "--lockfile-only"]);
    assert_eq!(code, 0, "generating the lockfile failed: {stderr}");

    let lockfile = dir.join("package-lock.json");
    let mut lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
    lock["packages"]
        .as_object_mut()
        .unwrap()
        .remove("node_modules/is-number")
        .expect("is-number is in the lockfile");
    let broken = serde_json::to_string_pretty(&lock).unwrap();

    for (args, links) in [
        (&["install", "--fix-lockfile", "--lockfile-only"][..], false),
        (&["install", "--fix-lockfile"][..], true),
    ] {
        std::fs::write(&lockfile, &broken).unwrap();
        let (_, stderr, code) = run_install(&dir, args);
        assert_eq!(code, 0, "{args:?} failed: {stderr}");
        let fixed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&lockfile).unwrap()).unwrap();
        let packages = &fixed["packages"];
        assert_eq!(
            packages["node_modules/is-number"]["version"], "3.0.0",
            "{args:?} did not restore the child: {packages}"
        );
        assert_eq!(
            packages["node_modules/is-odd"]["dependencies"]["is-number"], "^3.0.0",
            "{args:?} lost the parent's edge: {packages}"
        );
        if links {
            let parent = std::fs::canonicalize(dir.join("node_modules/is-odd")).unwrap();
            assert!(
                parent.with_file_name("is-number/package.json").exists(),
                "{args:?} did not link the child beside {}",
                parent.display()
            );
        }
    }
}

#[test]
fn frozen_yarn_berry_installs_reject_a_drifted_workspace_member() {
    let fixture = |tag: &str| {
        let dir = pm_tmpdir(tag);
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"berry-drift-root","private":true,"packageManager":"yarn@4.17.0","workspaces":["packages/*"]}"#,
        )
        .unwrap();
        std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        for (member, manifest) in [
            (
                "app",
                r#"{"name":"@fixture/app","version":"1.0.0","dependencies":{"@fixture/utils":"workspace:*","is-odd":"3.0.1"}}"#,
            ),
            ("utils", r#"{"name":"@fixture/utils","version":"1.0.0"}"#),
        ] {
            let member_dir = dir.join("packages").join(member);
            std::fs::create_dir_all(&member_dir).unwrap();
            std::fs::write(member_dir.join("package.json"), manifest).unwrap();
        }
        let yarn_lock = r#"__metadata:
  version: 10
  cacheKey: 10c0

"@fixture/app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "@fixture/app@workspace:packages/app"
  dependencies:
    "@fixture/utils": "workspace:*"
  languageName: unknown
  linkType: soft

"@fixture/utils@workspace:*, @fixture/utils@workspace:packages/utils":
  version: 0.0.0-use.local
  resolution: "@fixture/utils@workspace:packages/utils"
  languageName: unknown
  linkType: soft

"berry-drift-root@workspace:.":
  version: 0.0.0-use.local
  resolution: "berry-drift-root@workspace:."
  languageName: unknown
  linkType: soft
"#;
        std::fs::write(dir.join("yarn.lock"), yarn_lock).unwrap();
        (dir, yarn_lock)
    };

    for (tag, args) in [
        (
            "berry-member-drift-install",
            &["install", "--frozen-lockfile", "--ignore-scripts"][..],
        ),
        ("berry-member-drift-ci", &["ci", "--ignore-scripts"][..]),
    ] {
        let (dir, yarn_lock) = fixture(tag);
        let (_, stderr, code) = run_install(&dir, args);
        assert_ne!(
            code, 0,
            "{args:?} must reject member manifest drift: {stderr}"
        );
        assert!(
            stderr.contains("packages/app: is-odd@3.0.1 is not satisfied by yarn.lock"),
            "the failure must identify the drifted member dependency: {stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("yarn.lock")).unwrap(),
            yarn_lock,
            "{args:?} must leave yarn.lock byte-identical"
        );
        assert!(
            !dir.join("node_modules").exists() && !dir.join("packages/app/node_modules").exists(),
            "{args:?} must fail before linking any dependency"
        );
    }
}

/// A Yarn Berry lockfile lists optional platform bindings under
/// `dependencies:`, flags them in `dependenciesMeta`, and records each
/// binding's platform as `conditions:`. The isolated layout must link
/// transitive deps by version and install only the host's binding.
#[test]
fn yarn_berry_lockfile_links_transitive_deps_and_only_the_host_binding() {
    if registry_or_skip().is_none() {
        return;
    }
    let bindings = [
        ("darwin-arm64", "os=darwin & cpu=arm64"),
        ("darwin-x64", "os=darwin & cpu=x64"),
        ("linux-arm64", "os=linux & cpu=arm64"),
        ("linux-x64", "os=linux & cpu=x64"),
        ("win32-x64", "os=win32 & cpu=x64"),
    ];
    // The offline registry stores tarballs only for the suite's hosts
    // (`tests/registry/seed.mts`); the other bindings are packument-only and
    // must be pruned without a fetch.
    let seeded_hosts = [
        ("darwin-arm64", "macos", "aarch64"),
        ("linux-arm64", "linux", "aarch64"),
        ("linux-x64", "linux", "x86_64"),
    ];
    let Some(host) = seeded_hosts
        .iter()
        .find(|(_, os, arch)| *os == std::env::consts::OS && *arch == std::env::consts::ARCH)
        .map(|(name, ..)| *name)
    else {
        eprintln!("skipping: the offline registry has no esbuild binding for this host");
        return;
    };

    let dir = pm_tmpdir("yarn-berry-optional-binding");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"berry-optional","private":true,"packageManager":"yarn@4.9.2","dependencies":{"esbuild":"0.21.5","is-odd":"3.0.1"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
    let mut lock = String::from("__metadata:\n  version: 8\n  cacheKey: 10c0\n\n");
    for (name, conditions) in bindings {
        lock.push_str(&format!(
            "\"@esbuild/{name}@npm:0.21.5\":\n  version: 0.21.5\n  resolution: \"@esbuild/{name}@npm:0.21.5\"\n  conditions: {conditions}\n  languageName: node\n  linkType: hard\n\n"
        ));
    }
    lock.push_str("\"esbuild@npm:0.21.5\":\n  version: 0.21.5\n  resolution: \"esbuild@npm:0.21.5\"\n  dependencies:\n");
    for (name, ..) in bindings {
        lock.push_str(&format!("    \"@esbuild/{name}\": \"npm:0.21.5\"\n"));
    }
    lock.push_str("  dependenciesMeta:\n");
    for (name, ..) in bindings {
        lock.push_str(&format!("    \"@esbuild/{name}\":\n      optional: true\n"));
    }
    lock.push_str("  languageName: node\n  linkType: hard\n\n");
    lock.push_str(
        "\"is-number@npm:^6.0.0\":\n  version: 6.0.0\n  resolution: \"is-number@npm:6.0.0\"\n  languageName: node\n  linkType: hard\n\n\
\"is-odd@npm:3.0.1\":\n  version: 3.0.1\n  resolution: \"is-odd@npm:3.0.1\"\n  dependencies:\n    is-number: \"npm:^6.0.0\"\n  languageName: node\n  linkType: hard\n\n\
\"berry-optional@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"berry-optional@workspace:.\"\n  dependencies:\n    esbuild: \"npm:0.21.5\"\n    is-odd: \"npm:3.0.1\"\n  languageName: unknown\n  linkType: soft\n",
    );
    std::fs::write(dir.join("yarn.lock"), &lock).unwrap();

    let (_, stderr, code) = run_install(&dir, &["install", "--ignore-scripts"]);
    assert_eq!(code, 0, "install from a berry yarn.lock failed: {stderr}");
    let store = dir.join("node_modules/.store");
    for (name, ..) in bindings {
        let installed = store.join(format!("@esbuild+{name}@0.21.5")).exists();
        assert_eq!(
            installed,
            name == host,
            "@esbuild/{name} installed={installed} on host binding {host}"
        );
    }
    let is_number = dir.join("node_modules/is-odd/../is-number/package.json");
    assert!(
        std::fs::canonicalize(&is_number).is_ok(),
        "is-odd's sibling link to is-number must resolve: {}",
        is_number.display()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("yarn.lock")).unwrap(),
        lock,
        "a matching install must leave yarn.lock byte-identical"
    );
}

/// pnpm parity (`opts.ci && !opts.lockfileOnly`): under `CI=true` nub
/// auto-selects frozen mode for a plain install, but a `--lockfile-only`
/// run is exempt — it exists to regenerate the lock, so it re-resolves a
/// drifted manifest and rewrites the lock instead of erroring. Regression
/// for the CI-frozen-default swallowing `--lockfile-only`. The contrast
/// arm proves the auto-default is unchanged for a non-lockfile-only run.
#[test]
#[ignore = "network: resolves is-positive@{1.0.0,3.1.0} from the npm registry"]
fn ci_lockfile_only_regenerates_a_drifted_lock() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }

    // Seed a project whose nub.lock pins is-positive@1.0.0, then bump the
    // manifest to 3.1.0 so the lock is drifted (stale) relative to it.
    let seed = |tag: &str| -> PathBuf {
        let dir = pm_tmpdir(tag);
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"drift","version":"1.0.0","dependencies":{"is-positive":"1.0.0"}}"#,
        )
        .unwrap();
        let (out, err, code) = run_install(&dir, &["install"]);
        assert_eq!(code, 0, "seed install must succeed: {out}\n{err}");
        assert!(
            dir.join("nub.lock").is_file(),
            "seed writes nub.lock: {err}"
        );
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"drift","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
        )
        .unwrap();
        dir
    };

    // `--lockfile-only` under CI: exempt from the frozen auto-default, so
    // it re-resolves the bumped 3.1.0 spec and rewrites the lock, rc=0.
    let dir = seed("lockonly");
    let (out, err, code) = run_install_ci(&dir, &["install", "--lockfile-only"]);
    assert_eq!(
        code, 0,
        "CI=true install --lockfile-only must regenerate a drifted lock, not error: {out}\n{err}"
    );
    let lock = std::fs::read_to_string(dir.join("nub.lock")).unwrap();
    assert!(
        lock.contains("3.1.0"),
        "the lock must be re-resolved to the bumped 3.1.0 spec: {lock}"
    );

    // Contrast: a plain install under CI stays frozen and rejects the same
    // drift — the auto-default is unchanged for non-lockfile-only runs.
    let dir2 = seed("plain");
    let (_out2, err2, code2) = run_install_ci(&dir2, &["install"]);
    assert_ne!(
        code2, 0,
        "CI=true plain install must still auto-freeze and reject a drifted lock: {err2}"
    );
    // Pin the failure to the frozen-drift path (not an unrelated network/store
    // error), so the contrast can't pass vacuously.
    assert!(
        err2.contains("ERR_NUB_OUTDATED_LOCKFILE"),
        "the rejection must be the frozen outdated-lockfile error: {err2}"
    );
}

/// A truly-fresh `nub add` claims nub identity exactly like a fresh `install`:
/// the add resolves + writes nub's neutral `nub.lock` and adds the dep, and —
/// because the project is virgin (nub is the first PM to touch it) — stamps the
/// non-locking `devEngines.packageManager` caret range. Never the exact
/// `packageManager: nub@<v>` pin (that is `nub pm use nub@<exact>`'s opt-in).
/// This is the common case the stamp targets: `nub add <pkg>` as the first
/// command on a fresh project.
#[test]
#[ignore = "network: resolves + fetches is-positive@3.1.0 from the npm registry"]
fn add_on_a_truly_fresh_project_claims_nub_identity() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("fresh-add");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fresh-add","version":"1.0.0"}"#,
    )
    .unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["add", "is-positive@3.1.0"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    assert!(
        dir.join("nub.lock").is_file(),
        "a truly-fresh add writes nub's neutral nub.lock: {stderr}"
    );
    assert!(
        !dir.join("pnpm-lock.yaml").exists() && !dir.join("aube-lock.yaml").exists(),
        "neither pnpm-lock.yaml nor aube-lock.yaml may appear on the truly-fresh path"
    );

    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert_eq!(
        manifest.pointer("/devEngines/packageManager"),
        Some(&serde_json::json!({
            "name": "nub",
            "version": concat!("^", env!("CARGO_PKG_VERSION")),
            "onFail": "ignore"
        })),
        "a virgin add stamps a devEngines.packageManager caret range: {manifest}"
    );
    assert!(
        manifest.get("packageManager").is_none(),
        "the virgin stamp writes only the devEngines range, never the exact packageManager pin: {manifest}"
    );
    assert_eq!(
        manifest["dependencies"]["is-positive"].as_str(),
        Some("3.1.0"),
        "the added dep must land in dependencies: {manifest}"
    );
}

/// The yarn `yarn-offline-mirror` fail-loud gate fires only for STRICT offline.
/// `--offline` (yarn `enableNetwork:false` / Berry `--offline`) aborts upfront —
/// nub can't read a configured mirror directory, so silently hitting the registry
/// would diverge. `--prefer-offline` PERMITS network fallback, so it is not strict
/// offline and must pass the mirror preflight (it then hits the ordinary yarn
/// write-gate, never the mirror fatal). No network: both paths fail before any
/// fetch, so this test needs no registry.
#[test]
fn prefer_offline_does_not_trip_the_yarn_offline_mirror_fatal() {
    let dir = pm_tmpdir("mirror");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"mirror","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();
    // A yarn project (yarn.lock present) with a classic-yarnrc offline mirror.
    std::fs::write(
        dir.join("yarn.lock"),
        "# yarn lockfile v1\n\n\nis-positive@3.1.0:\n  version \"3.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".yarnrc"),
        "yarn-offline-mirror \"./npm-packages-offline-cache\"\n",
    )
    .unwrap();

    const MIRROR_FATAL: &str = "yarn-offline-mirror";

    // Strict --offline → the mirror fatal fires.
    let (_, stderr_strict, code_strict) = run_install(&dir, &["install", "--offline"]);
    assert_ne!(
        code_strict, 0,
        "strict --offline + a configured mirror must abort: {stderr_strict}"
    );
    assert!(
        stderr_strict.contains(MIRROR_FATAL),
        "strict --offline must surface the offline-mirror fatal: {stderr_strict}"
    );

    // --prefer-offline → past the mirror preflight (it permits network fallback).
    // It then hits the ordinary yarn write-gate, NOT the mirror fatal.
    let (_, stderr_prefer, code_prefer) = run_install(&dir, &["install", "--prefer-offline"]);
    assert!(
        !stderr_prefer.contains(MIRROR_FATAL),
        "--prefer-offline must NOT trip the offline-mirror fatal: {stderr_prefer}"
    );
    // Whatever it does next, it didn't abort over the mirror — code is governed
    // by the yarn gate / install path, never the mirror preflight.
    let _ = code_prefer;
}

/// Workspace-member linking under a YARN incumbent. A classic yarn.lock never
/// records workspace members (they aren't registry packages), so a member that
/// depends on a SIBLING member has no resolution entry. nub must still symlink
/// the sibling into the consumer's node_modules so it resolves — matching what
/// reference yarn does (and what nub already does under pnpm/npm incumbents).
///
/// No network: every dep is a local member, the yarn.lock is empty, and the
/// install is a frozen read (yarn.lock left byte-identical). Before the fix
/// nub printed "✓ Already up to date" and linked nothing, so `@x/app` could not
/// resolve `@x/utils`. Real yarn 1.x links both; this guards the nub side.
#[test]
fn install_links_yarn_workspace_member_into_consumer() {
    let dir = pm_tmpdir("yarn-ws-link");
    // Root: a yarn incumbent (packageManager + an on-disk yarn.lock), workspaces.
    std::fs::write(
        dir.join("package.json"),
        r#"{ "name": "root", "private": true, "packageManager": "yarn@1.13.0", "workspaces": ["packages/*"] }"#,
    )
    .unwrap();
    // An empty-but-valid classic yarn.lock — the members are the only deps, so
    // it genuinely satisfies the manifest (no drift, no write).
    std::fs::write(dir.join("yarn.lock"), "# yarn lockfile v1\n").unwrap();
    for (member, body, index) in [
        (
            "utils",
            r#"{ "name": "@x/utils", "version": "1.0.0", "main": "index.js" }"#,
            "module.exports = 'utils-ok';",
        ),
        (
            "app",
            r#"{ "name": "@x/app", "version": "1.0.0", "dependencies": { "@x/utils": "1.0.0" } }"#,
            "console.log(require('@x/utils'));",
        ),
    ] {
        let mdir = dir.join("packages").join(member);
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::write(mdir.join("package.json"), body).unwrap();
        std::fs::write(mdir.join("index.js"), index).unwrap();
    }

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "install must succeed: {stdout}{stderr}");

    // The sibling must be linked where node resolves it from the consumer.
    // nub's isolated linker hoists into the consumer's own node_modules
    // (`packages/app/node_modules/@x/utils`), the same shape it produces under a
    // pnpm incumbent; reference yarn hoists to the top level. Either resolves —
    // assert the resolution outcome, the contract, not the exact hoist site.
    let app = dir.join("packages").join("app");
    let resolved = scratch::command("node")
        .args(["-e", "process.stdout.write(require.resolve('@x/utils'))"])
        .current_dir(&app)
        .output()
        .expect("failed to spawn node");
    assert!(
        resolved.status.success(),
        "`@x/utils` must resolve from `@x/app` after install — it did not.\n\
         stdout: {}\nstderr: {}\ninstall said: {stdout}{stderr}",
        String::from_utf8_lossy(&resolved.stdout),
        String::from_utf8_lossy(&resolved.stderr),
    );
    // And it must resolve to the local member, not a stray copy.
    let resolved_path = String::from_utf8_lossy(&resolved.stdout);
    assert!(
        std::fs::canonicalize(resolved_path.trim()).unwrap()
            == std::fs::canonicalize(dir.join("packages/utils/index.js")).unwrap(),
        "`@x/utils` must resolve to the local member, got: {resolved_path}"
    );

    // yarn.lock is read-only — the install must not have rewritten it.
    assert_eq!(
        std::fs::read_to_string(dir.join("yarn.lock")).unwrap(),
        "# yarn lockfile v1\n",
        "yarn.lock must be byte-identical after a read-only workspace install"
    );
}

/// [`run_install`] against a CALLER-OWNED store/cache, for a test that looks into
/// them or needs a cold one.
fn run_install_in_store(dir: &Path, store: &Path, cache: &Path, args: &[&str]) -> (String, i32) {
    let mut cmd = scratch::nub();
    cmd.args(args)
        .current_dir(dir)
        .env("XDG_DATA_HOME", store)
        .env("XDG_CACHE_HOME", cache);
    apply_test_registry(&mut cmd, dir);
    let out = cmd.output().expect("failed to spawn nub");
    (
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

/// A second `nub install` on an unchanged, fully-satisfied tree short-circuits
/// to the instant "Already up to date" exit — even online under the default
/// `trustPolicy=no-downgrade`. The lockfile is the trust boundary: the policy is
/// enforced when a version is NEWLY resolved, and a version already recorded in
/// the lockfile is trusted without re-fetching its publishing evidence. The
/// short-circuit is the load-independent signal: `emit_up_to_date` fires ONLY on
/// the fast path, and it does so here with a fresh (empty) packument cache,
/// proving nothing was re-resolved or re-fetched. The security half (a new pick
/// still trips the gate) is covered by
/// `cold_install_with_trust_downgrade_still_aborts`.
#[test]
fn warm_satisfied_install_short_circuits_under_no_downgrade() {
    if registry_or_skip().is_none() {
        return;
    }
    let dir = pm_tmpdir("warm-satisfied");
    let store = pm_tmpdir("warm-store");
    let cache = pm_tmpdir("warm-cache");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"warm","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();

    // Cold install populates node_modules + the freshness state sidecar.
    let (cold_stderr, cold_code) = run_install_in_store(&dir, &store, &cache, &["install"]);
    assert_eq!(cold_code, 0, "cold install must succeed: {cold_stderr}");
    assert!(
        dir.join("node_modules/is-positive/package.json").is_file(),
        "is-positive must be installed by the cold pass: {cold_stderr}"
    );
    assert!(
        !cold_stderr.contains("Already up to date"),
        "the COLD install must NOT report up-to-date (it did real work): {cold_stderr}"
    );

    // Second install, online, default trust posture — must short-circuit.
    let (warm_stderr, warm_code) = run_install_in_store(&dir, &store, &cache, &["install"]);
    assert_eq!(warm_code, 0, "warm install must succeed: {warm_stderr}");
    assert!(
        warm_stderr.contains("Already up to date"),
        "a warm-satisfied online install must short-circuit to 'Already up to date' \
         under the default trustPolicy=no-downgrade, got: {warm_stderr}"
    );
}

/// A pnpm 12 pin makes pnpm's `--frozen-lockfile` require the pin's env
/// document at the head of `pnpm-lock.yaml`. A lockfile left without one —
/// by an older Nub, or by an install whose sync failed offline — must not
/// count as up to date: the next online `nub install` records it, from the
/// project root or a workspace member alike, and the install after that is
/// a byte-for-byte no-op on the warm path.
#[test]
#[ignore = "network: resolves is-number@7.0.0 and pnpm@12.16.1 from the npm registry"]
fn install_records_a_missing_pnpm_pin_then_stays_up_to_date() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    const PIN: &str = r#""packageManager":"pnpm@12.16.1",
        "devEngines":{"packageManager":{"name":"pnpm","version":"^12.16.1","onFail":"warn"}}"#;
    const DEPS: &str = r#""dependencies":{"is-number":"7.0.0"}"#;
    // "settings-only yaml": pnpm 11+'s usual layout, a single project whose
    // `pnpm-workspace.yaml` carries settings and no `packages:`. It is not a
    // workspace, so `sharedWorkspaceLockfile: false` must not waive the pin.
    for layout in ["project", "settings-only yaml", "workspace member"] {
        let root = pm_tmpdir("pnpm-pin");
        let store = pm_tmpdir("pnpm-pin-store");
        let cache = pm_tmpdir("pnpm-pin-cache");
        let dir = if layout != "workspace member" {
            std::fs::write(
                root.join("package.json"),
                format!(r#"{{"name":"pin",{DEPS},{PIN}}}"#),
            )
            .unwrap();
            if layout == "settings-only yaml" {
                std::fs::write(
                    root.join("pnpm-workspace.yaml"),
                    "sharedWorkspaceLockfile: false\n",
                )
                .unwrap();
            }
            root.clone()
        } else {
            // The pin sits in the root manifest, the install runs in a member.
            std::fs::write(
                root.join("package.json"),
                format!(r#"{{"name":"root",{PIN}}}"#),
            )
            .unwrap();
            std::fs::write(
                root.join("pnpm-workspace.yaml"),
                "packages:\n  - packages/*\n",
            )
            .unwrap();
            let member = root.join("packages/a");
            std::fs::create_dir_all(&member).unwrap();
            std::fs::write(
                member.join("package.json"),
                format!(r#"{{"name":"a",{DEPS}}}"#),
            )
            .unwrap();
            member
        };
        let lockfile = root.join("pnpm-lock.yaml");
        let (stderr, code) = run_install_in_store(&dir, &store, &cache, &["install"]);
        assert_eq!(code, 0, "{layout}: first install must succeed: {stderr}");

        // Drop the env document, leaving the lockfile an older Nub wrote.
        let written = std::fs::read_to_string(&lockfile).unwrap();
        let (_, project) = written
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .unwrap_or_else(|| panic!("{layout}: install must record the pin:\n{written}"));
        std::fs::write(&lockfile, project).unwrap();
        // Offline with nothing cached, the sync fails: it warns and writes
        // nothing rather than reach the registry.
        let cold_cache = pm_tmpdir("pnpm-pin-cold-cache");
        let (stderr, code) =
            run_install_in_store(&dir, &store, &cold_cache, &["install", "--offline"]);
        assert_eq!(code, 0, "{layout}: offline install must succeed: {stderr}");
        assert!(
            stderr.contains("PACKAGE_MANAGER_PIN_NOT_RECORDED"),
            "{layout}: an offline sync must warn rather than reach the registry: {stderr}"
        );
        assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), project);
        // A frozen install stays lenient (it neither fails nor writes), and
        // leaves install state current for the document-less lockfile: the
        // state a failed sync or an older Nub leaves behind, which the warm
        // path must not accept. (`--offline` itself is part of the state's
        // flag hash, so it alone would not reach the warm path.)
        let (stderr, code) =
            run_install_in_store(&dir, &store, &cache, &["install", "--frozen-lockfile"]);
        assert_eq!(
            code, 0,
            "{layout}: frozen must not reject the lockfile: {stderr}"
        );
        assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), project);

        let (stderr, code) = run_install_in_store(&dir, &store, &cache, &["install"]);
        assert_eq!(code, 0, "{layout}: re-install must succeed: {stderr}");
        let recorded = std::fs::read_to_string(&lockfile).unwrap();
        assert!(
            recorded.starts_with("---\n")
                && recorded.contains(
                    "    packageManagerDependencies:\n      pnpm:\n        specifier: ^12.16.1\n        version: 12.16.1\n"
                ),
            "{layout}: a lockfile missing the pin is not up to date; install must record it:\n{recorded}"
        );

        let (stderr, code) = run_install_in_store(&dir, &store, &cache, &["install"]);
        assert_eq!(code, 0, "{layout}: warm install must succeed: {stderr}");
        assert!(
            stderr.contains("Already up to date") && !stderr.contains("package)"),
            "{layout}: the install after recording must take the warm path: {stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(&lockfile).unwrap(),
            recorded,
            "{layout}: the warm install must leave the lockfile byte-identical"
        );
    }
}

/// With `lockfile: false` the install writes no lockfile, so it never
/// records the pnpm pin either, and a stale `pnpm-lock.yaml` must not keep
/// it off the warm path: the second install is up to date.
#[test]
#[ignore = "network: resolves is-number@7.0.0 and pnpm@12.16.1 from the npm registry"]
fn lockfile_false_does_not_demand_the_pnpm_pin() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("pnpm-pin-nolock");
    let store = pm_tmpdir("pnpm-pin-nolock-store");
    let cache = pm_tmpdir("pnpm-pin-nolock-cache");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"pin","dependencies":{"is-number":"7.0.0"},"packageManager":"pnpm@12.16.1"}"#,
    )
    .unwrap();
    let (stderr, code) = run_install_in_store(&dir, &store, &cache, &["install"]);
    assert_eq!(code, 0, "first install must succeed: {stderr}");
    let lockfile = dir.join("pnpm-lock.yaml");
    let written = std::fs::read_to_string(&lockfile).unwrap();
    let (_, project) = written
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .unwrap_or_else(|| panic!("install must record the pin:\n{written}"));
    std::fs::write(&lockfile, project).unwrap();
    std::fs::write(dir.join("pnpm-workspace.yaml"), "lockfile: false\n").unwrap();

    let (stderr, code) = run_install_in_store(&dir, &store, &cache, &["install"]);
    assert_eq!(code, 0, "install must succeed: {stderr}");
    let (stderr, code) = run_install_in_store(&dir, &store, &cache, &["install"]);
    assert_eq!(code, 0, "second install must succeed: {stderr}");
    assert!(
        stderr.contains("Already up to date") && !stderr.contains("package)"),
        "with lockfile: false the missing pin must not block the warm path: {stderr}"
    );
    assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), project);
}

/// SECURITY INVARIANT: trusting versions already in the lockfile must NOT weaken
/// the gate on a version this install NEWLY resolves. There is no lockfile here,
/// so every pick is new — including `node-gyp@10.3.0`, which dropped the
/// provenance attestation `10.3.1` carried — and `trustPolicy=no-downgrade`
/// aborts during resolution, before anything is linked. (Depends on
/// `node-gyp@10.3.0`'s live registry provenance metadata staying a downgrade vs
/// `10.3.1`.)
#[test]
#[ignore = "network: resolves node-gyp@10.3.0 from the npm registry to assert the trust-downgrade abort"]
fn cold_install_with_trust_downgrade_still_aborts() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("trust-downgrade");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"dg","version":"1.0.0","dependencies":{"node-gyp":"10.3.0"}}"#,
    )
    .unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(
        code, 23,
        "a trust-downgrade install must abort with the trust exit code (23), got {code}: \
         {stdout}{stderr}"
    );
    assert!(
        stderr.contains("ERR_NUB_TRUST_DOWNGRADE"),
        "the abort must carry the trust-downgrade code: {stderr}"
    );
    assert!(
        !dir.join("node_modules/node-gyp").exists(),
        "no package may be linked when the trust gate aborts resolution"
    );
}

/// Regression (Expo/RN out-of-box failure): an auto-installed WILDCARD peer
/// must bind to a major already present in the resolved graph, never a
/// registry-highest major nothing declared a dependency on.
///
/// `react-native-worklets@0.10.1` declares `@babel/core: "*"` as a peer with
/// no co-declared dependency, while `react-native@0.86.0` hard-deps
/// `@babel/core: "^7.25.2"` (→ a 7.x). pnpm binds the `*` peer to that 7.x.
/// nub used to resolve the auto-installed peer inline mid-BFS, racing the hard
/// dep; when the peer won it fetched the registry-highest `@babel/core` (8.x)
/// that no range asked for, so Metro's Worklets babel plugin rejected the tree
/// (`Requires Babel "^7.0.0-0", but was loaded with "8.0.1"`) and `expo
/// export` failed. The fix parks auto-installed peers until the tree resolves,
/// so the peer reuses the graph's 7.x. Assert no `@babel/core` 8.x lands.
#[test]
#[ignore = "network: installs react-native + react-native-worklets from the npm registry"]
fn wildcard_peer_binds_resolved_major_not_registry_highest() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("wildcard-peer");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"wp","version":"1.0.0","dependencies":{"react-native":"0.86.0","react-native-worklets":"0.10.1"}}"#,
    )
    .unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "install must succeed: {stdout}{stderr}");

    // The isolated store keys every resolved version as `@babel+core@<ver>`;
    // @babel/core declares no peers so its own dirs carry no peer suffix.
    let store = dir.join("node_modules/.store");
    let babel_majors: Vec<String> = std::fs::read_dir(&store)
        .expect("virtual store must exist under node_modules/.store")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| n.strip_prefix("@babel+core@").map(str::to_string))
        .collect();
    assert!(
        !babel_majors.is_empty(),
        "react-native hard-deps @babel/core, so a version must resolve: {stderr}"
    );
    assert!(
        babel_majors.iter().all(|v| v.starts_with("7.")),
        "the `*` @babel/core peer must reuse the resolved 7.x, never introduce \
         a higher major; store held: {babel_majors:?}"
    );
}

/// The dep-build fan-out used to bootstrap node-gyp *before* running anything,
/// for every approved build and without checking whether the graph wanted it.
/// A cold tool dir plus an unreachable registry therefore aborted an install
/// whose only build was a plain `node -e` — and the tool dir lives in the cache,
/// not the store, so restoring a store cache in CI did not help. The bootstrap
/// is lazy now: nothing is fetched until a script actually runs `node-gyp`.
///
/// Hermetic by construction — a `file:` dep needs no registry, and neither must
/// the node-gyp path. Holds whether or not the host happens to have a node-gyp
/// on PATH: with one, no shim is written; without, the shim is written but never
/// invoked. Either way the bootstrap bucket must not appear.
/// The build allowlist moved from a top-level `allowBuilds` map to
/// `allowScripts` (npm 12's own field). Honoring neither would silently drop
/// the old map's explicit `false` denials, so the stale key is a hard refusal
/// naming the rename. The paired positive control is the test below, which
/// runs a build off an `allowScripts` entry.
#[test]
fn a_stale_top_level_allow_builds_map_is_refused_with_the_rename() {
    let dir = pm_tmpdir("legacy-allow-builds");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"allowBuilds":{"esbuild":false}}"#,
    )
    .unwrap();

    let out = scratch::nub()
        .arg("install")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "a stale allowBuilds map must fail the install: {output}"
    );
    assert!(
        output.contains("ERR_NUB_ALLOW_BUILDS_RENAMED"),
        "the refusal must carry its code: {output}"
    );
    assert!(
        output.contains("allowScripts"),
        "the refusal must name the field to rename to: {output}"
    );
}

#[test]
fn approved_build_that_never_calls_node_gyp_installs_with_no_registry() {
    let dir = pm_tmpdir("no-gyp-bootstrap");
    let dep = dir.join("plainbuild");
    std::fs::create_dir_all(&dep).unwrap();
    // Writes relative to its own cwd (the materialized package dir) rather than
    // through an env var — the build jail scrubs the environment, so a marker
    // path passed as env would not survive.
    std::fs::write(
        dep.join("package.json"),
        r#"{"name":"plainbuild","version":"1.0.0","scripts":{"postinstall":"node -e \"require('fs').writeFileSync('built-ok','ok')\""}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"plainbuild":"file:./plainbuild"},"allowScripts":{"plainbuild@file:./plainbuild":true}}"#,
    )
    .unwrap();
    // `fetch-retries=0` so a regression fails fast instead of burning the
    // retry backoff (the original bug took ~70s to surface).
    std::fs::write(
        dir.join(".npmrc"),
        "registry=http://127.0.0.1:1/\nfetch-retries=0\n",
    )
    .unwrap();

    let out = scratch::nub()
        .arg("install")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a non-gyp build must not need a registry: {stderr}"
    );
    assert!(
        dir.join("node_modules/plainbuild/built-ok").exists(),
        "the approved build script must actually have run: {stderr}"
    );
    assert!(
        !scratch::home()
            .join(".cache/nub/pm/tools/node-gyp/v12")
            .exists(),
        "nothing invoked node-gyp, so it must not have been bootstrapped: {stderr}"
    );
}

/// `engines` in a dependency says what it supports, not which Node to download for its
/// scripts. What they build is for the Node of the project.
#[test]
fn a_dependency_does_not_choose_the_node_its_scripts_run_on() {
    let dir = pm_tmpdir("dependency-engines");
    std::fs::create_dir(dir.join("dep")).unwrap();
    std::fs::write(
        dir.join("dep/package.json"),
        r#"{"name":"dep","version":"1.0.0","engines":{"node":"1.x"},"scripts":{"postinstall":"node -e \"require('fs').writeFileSync('ran','')\""}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"dep":"file:./dep"},"allowScripts":{"dep@file:./dep":true}}"#,
    )
    .unwrap();

    let (_, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(dir.join("node_modules/dep/ran").exists(), "{stderr}");
}

/// A package in the shared store isn't below the project, so its scripts can't find the
/// project's pin on their own. They used to run on the Node of `PATH`, and the build was
/// filed under the pinned one.
#[cfg(unix)]
#[test]
fn a_build_in_the_shared_store_runs_on_the_node_that_the_project_pins() {
    if registry_or_skip().is_none() {
        return;
    }
    let dir = pm_tmpdir("shared-store-node");
    let (data, cache) = (pm_tmpdir("xdg-data"), pm_tmpdir("xdg-cache"));
    std::fs::write(dir.join(".node-version"), "24.0.0\n").unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"esbuild":"0.21.5"},"allowScripts":{"esbuild":true}}"#,
    )
    .unwrap();
    std::fs::write(dir.join(".npmrc"), "enableGlobalVirtualStore=true\n").unwrap();
    let bin = cache.join("nub/node/24.0.0/bin");
    std::fs::create_dir_all(&bin).unwrap();
    nub_core::test_support::write_executable(
        &bin.join("node"),
        "#!/bin/sh\n[ \"$1\" = --version ] && echo v24.0.0 || echo \"$@\" > ran\n",
    );

    let (stderr, code) = run_install_in_store(&dir, &data, &cache, &["install"]);
    assert_eq!(code, 0, "{stderr}");
    let package = dir.join("node_modules/esbuild").canonicalize().unwrap();
    assert!(
        package.starts_with(cache.canonicalize().unwrap()),
        "{package:?} must be in the shared store"
    );
    let ran = std::fs::read_to_string(package.join("ran")).unwrap_or_default();
    assert!(ran.contains("install.js"), "{ran:?}: {stderr}");
}

/// Builds from before a script ran on the Node they are filed under can be for another
/// one, so the first install after an upgrade makes them again. Where that fails, as
/// without a network, the project keeps what it had. A project that builds nothing has
/// nothing to do.
#[test]
fn an_upgrade_builds_the_dependencies_again_once() {
    let (data, cache) = (pm_tmpdir("xdg-data"), pm_tmpdir("xdg-cache"));
    let project = |tag: &str, allowed: bool| {
        let dir = pm_tmpdir(tag);
        std::fs::create_dir(dir.join("dep")).unwrap();
        std::fs::write(
            dir.join("dep/package.json"),
            r#"{"name":"dep","version":"1.0.0","scripts":{"postinstall":"node build.js"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("dep/build.js"),
            r#"
const fs = require("fs");
const root = process.env.INIT_CWD;
if (fs.existsSync(`${root}/offline`)) process.exit(1);
fs.appendFileSync(`${root}/builds`, "x");
fs.copyFileSync(`${root}/builds`, "addon");
"#,
        )
        .unwrap();
        let manifest = serde_json::json!({
            "name": "app",
            "version": "1.0.0",
            "private": true,
            "scripts": { "hi": "node -p 40+2" },
            "dependencies": { "dep": "file:./dep" },
            "allowScripts": { "dep@file:./dep": allowed },
        });
        std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
        // Builds are filed under the shell too, unless it is `sh` on macOS and Linux.
        if cfg!(unix) {
            std::fs::write(dir.join(".npmrc"), "script-shell=bash\n").unwrap();
        }
        dir
    };
    let install = |dir: &Path| {
        let mut nub = scratch::nub();
        let out = nub
            .arg("install")
            .current_dir(dir)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .unwrap();
        let text = [out.stdout, out.stderr].concat();
        let text = String::from_utf8_lossy(&text).into_owned();
        assert!(out.status.success(), "{text}");
        text
    };
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();

    let builds = project("upgrade-builds", true);
    let addon = || read(builds.join("node_modules/dep/addon"));
    install(&builds);
    assert_eq!(addon(), "x");
    as_before_the_engines_number(&builds);
    let cached = paths_in(&cache.join("nub/pm/side-effects-v1"));
    let [cached] = cached.as_slice() else {
        panic!("the build is cached: {cached:?}");
    };
    for engine in paths_in(cached) {
        let before = without_number(engine.file_name().unwrap().to_str().unwrap());
        assert!(before.ends_with(if cfg!(unix) { "-bash" } else { "-sh" }));
        std::fs::rename(&engine, cached.join(before)).unwrap();
    }

    std::fs::write(builds.join("offline"), "").unwrap();
    // The earlier version filed a build under the Node on `PATH` while the pinned one
    // wasn't there, and no install gets this one.
    std::fs::write(builds.join(".node-version"), "1.0.0\n").unwrap();
    for pinned in [true, false, false] {
        let text = install(&builds);
        assert!(text.contains("WARN_NUB_EARLIER_BUILD_KEPT"), "{text}");
        assert_eq!(addon(), "x", "{text}");
        if pinned {
            std::fs::remove_file(builds.join(".node-version")).unwrap();
        }
    }
    let (stdout, stderr, code) = run_install(&builds, &["run", "hi"]);
    assert_eq!((code, stdout.trim()), (0, "42"), "{stderr}");
    assert!(!stderr.contains("EARLIER_BUILD"), "{stderr}");

    std::fs::remove_file(builds.join("offline")).unwrap();
    let text = install(&builds);
    assert_eq!(addon(), "xx", "{text}");
    let text = install(&builds);
    assert!(text.contains("Already up to date"), "{text}");

    let builds_nothing = project("upgrade-no-builds", false);
    install(&builds_nothing);
    as_before_the_engines_number(&builds_nothing);
    let text = install(&builds_nothing);
    assert!(text.contains("Already up to date"), "{text}");
}

fn paths_in(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    entries.map(|entry| entry.unwrap().path()).collect()
}

/// `<os>-<arch>-node<major>-2` without the 2. On Windows the script shell follows it.
fn without_number(engine: &str) -> String {
    let (before, after) = engine.rsplit_once("-2").expect("a numbered engine");
    format!("{before}{after}")
}

/// Turn what an install recorded in `project` into what a version before the number in
/// the name of a build's engine did.
fn as_before_the_engines_number(project: &Path) {
    fn age(json: &mut serde_json::Value) {
        let Some(fields) = json.as_object_mut() else {
            return;
        };
        for (name, value) in fields {
            match name.as_str() {
                "links_revision" => *value = 8.into(),
                "dep_build_policy_hash" => *value = "blake3:before".into(),
                "engine" => *value = without_number(value.as_str().unwrap()).into(),
                _ => age(value),
            }
        }
    }
    let state = project.join("node_modules/.store/.nub-state");
    for name in ["state.json", "fresh.json", "build-keys.json"] {
        let path = state.join(name);
        let text = std::fs::read_to_string(&path).unwrap();
        let mut json = serde_json::from_str(&text).unwrap();
        age(&mut json);
        assert_ne!(
            json,
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        );
        std::fs::write(path, json.to_string()).unwrap();
    }
}

/// nubjs/nub#670: several failed dependency builds are ALL reported, in build
/// order, and the install exits with the first failing script's own exit code
/// — the contract npm, pnpm and `nub run` already keep. Pinned through the
/// real binary because the exit code is resolved in nub's presentation layer,
/// which the engine's own e2e suite never exercises.
#[test]
fn failed_dependency_builds_are_all_reported_and_exit_with_the_first_scripts_code() {
    let dir = pm_tmpdir("many-failed-builds");
    for (name, code) in [("failing-a", 3), ("failing-b", 4), ("failing-c", 7)] {
        let dep = dir.join(name);
        std::fs::create_dir_all(&dep).unwrap();
        // `exit N` is spelled the same for sh and cmd.exe.
        std::fs::write(
            dep.join("package.json"),
            format!(
                r#"{{"name":"{name}","version":"1.0.0","scripts":{{"postinstall":"exit {code}"}}}}"#
            ),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"failing-a":"file:./failing-a","failing-b":"file:./failing-b","failing-c":"file:./failing-c"},"allowScripts":{"failing-a@file:./failing-a":true,"failing-b@file:./failing-b":true,"failing-c@file:./failing-c":true}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".npmrc"),
        "registry=http://127.0.0.1:1/\nfetch-retries=0\n",
    )
    .unwrap();

    let (_, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(
        code, 3,
        "the first failing script's exit code (3) must be the install's, not a generic 1 or the table's 50: {stderr}"
    );
    for expected in [
        "3 dependency builds failed",
        "failing-a@1.0.0",
        "exited with code 4",
        "failing-b@1.0.0",
        "exited with code 7",
        "failing-c@1.0.0",
    ] {
        assert!(
            stderr.contains(expected),
            "every failed build must be named with its code; missing {expected:?}: {stderr}"
        );
    }
}

/// `jailBuilds` is the one case the lazy shim cannot serve on its own: the jail
/// clears the environment and substitutes a temporary HOME, so a shim re-entry
/// resolves the tool dir under *that* home, finds nothing, and cannot refetch
/// because the jail denies network too. Jailed jobs therefore get node-gyp
/// resolved up front — but best-effort, so failing to reach a registry cannot
/// sink an install whose builds never wanted node-gyp.
///
/// Hermetic in both directions, which took two tries to get right. The dep is a
/// `file:` dep and the registry is deliberately dead, so the attempt fails on
/// every run — but the attempt only HAPPENS when node-gyp is not already
/// resolvable, so `PATH` is scrubbed of it. Without that scrub this passed
/// vacuously on any machine with a node-gyp installed (nothing was ever
/// bootstrapped, so nothing warned). The build script is a shell `echo`, not
/// `node`, so scrubbing cannot take the interpreter with it.
#[test]
fn jailed_build_that_never_needs_node_gyp_survives_a_failed_bootstrap() {
    let dir = pm_tmpdir("jail-no-gyp");
    let dep = dir.join("plainbuild");
    std::fs::create_dir_all(&dep).unwrap();
    // `echo x > file` is spelled the same for sh and cmd.exe, so this needs no
    // interpreter on PATH and no inline quoting that either shell re-parses.
    std::fs::write(
        dep.join("package.json"),
        r#"{"name":"plainbuild","version":"1.0.0","scripts":{"postinstall":"echo ok > built-ok"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"plainbuild":"file:./plainbuild"},"allowScripts":{"plainbuild@file:./plainbuild":true}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".npmrc"),
        "jail-builds=true\nregistry=http://127.0.0.1:1/\nfetch-retries=0\n",
    )
    .unwrap();

    // Drop every directory that provides a node-gyp, so the up-front resolve is
    // actually attempted rather than short-circuiting on the host's own copy.
    let names: &[&str] = if cfg!(windows) {
        &["node-gyp.cmd", "node-gyp.exe", "node-gyp"]
    } else {
        &["node-gyp"]
    };
    let scrubbed = std::env::var_os("PATH").map(|p| {
        let keep: Vec<_> = std::env::split_paths(&p)
            .filter(|d| !names.iter().any(|n| d.join(n).exists()))
            .collect();
        std::env::join_paths(keep).expect("rejoin PATH")
    });

    let mut cmd = scratch::nub();
    cmd.arg("install").current_dir(&dir);
    if let Some(p) = scrubbed {
        cmd.env("PATH", p);
    }
    let out = cmd.output().expect("failed to spawn nub");
    let stderr = String::from_utf8_lossy(&out.stderr);

    // What this test actually owns: the bootstrap failure was DEMOTED to a
    // warning instead of propagating. The presenter rebrands `WARN_AUBE_*` to
    // `WARN_NUB_*` on the way out, so match either spelling — grepping only the
    // raw aube one silently finds nothing.
    assert!(
        stderr.contains("WARN_AUBE_NODE_GYP_BOOTSTRAP_FAILED")
            || stderr.contains("WARN_NUB_NODE_GYP_BOOTSTRAP_FAILED"),
        "the failed up-front resolve must warn rather than abort the install: {stderr}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "an unreachable registry must not fail a jailed install that never uses node-gyp: {stderr}"
    );
    assert!(
        dir.join("node_modules/plainbuild/built-ok").exists(),
        "the approved build script must still have run: {stderr}"
    );
}

/// A script in the build jail runs Node and an installed tool, for which it needs the
/// system's variables on Windows, and gets the user's certificates and switches. What can
/// hold a secret stays out, and so do proxies where the jail closes the network. On
/// Windows it closes nothing, and the install says so.
#[test]
fn a_jailed_build_gets_the_variables_that_programs_need() {
    let dir = pm_tmpdir("jail-variables");
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "package.json",
        r#"{"name":"app","version":"1.0.0","private":true,"packageManager":"pnpm@10.20.0","dependencies":{"closed":"file:./closed","open":"file:./open"}}"#,
    );
    write(
        "pnpm-workspace.yaml",
        "packages: []\ndangerouslyAllowAllBuilds: true\njailBuilds: true\njailBuildPermissions:\n  open:\n    network: true\n",
    );
    write(".npmrc", "registry=http://127.0.0.1:1/\nfetch-retries=0\n");
    write(
        "tool/package.json",
        r#"{"name":"tool","version":"1.0.0","bin":"tool.js"}"#,
    );
    write(
        "tool/tool.js",
        "#!/usr/bin/env node\nconsole.log('the tool ran');\n",
    );
    for name in ["closed", "open"] {
        write(
            &format!("{name}/package.json"),
            &format!(
                r#"{{"name":"{name}","version":"1.0.0","dependencies":{{"tool":"file:../tool"}},"scripts":{{"postinstall":"node record.js"}}}}"#
            ),
        );
        write(
            &format!("{name}/record.js"),
            "const tool = require('child_process').execSync('tool', { encoding: 'utf8' }).trim();\n\
             require('fs').writeFileSync('record.json', JSON.stringify({ tool, env: process.env }));\n",
        );
    }

    let warning = "WARN_NUB_JAIL_LIMITS_ONLY_VARIABLES";
    let out = scratch::nub()
        .arg("install")
        .current_dir(&dir)
        .env("SSL_CERT_FILE", "/acme/ca.pem")
        .env("ACME_SKIP_DOWNLOAD", "1")
        .env("ACME_LICENSE", "hunter2")
        .env("HTTPS_PROXY", "http://127.0.0.1:2")
        .output()
        .expect("failed to spawn nub");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    for (name, reaches_network) in [("closed", cfg!(windows)), ("open", true)] {
        let record = std::fs::read(dir.join("node_modules").join(name).join("record.json"))
            .unwrap_or_else(|error| panic!("{name}'s script left no record: {error}\n{stderr}"));
        let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
        assert_eq!(record["tool"], "the tool ran");
        let env = |variable: &str| record["env"][variable].as_str();
        assert_eq!(env("SSL_CERT_FILE"), Some("/acme/ca.pem"), "{name}");
        assert_eq!(env("ACME_SKIP_DOWNLOAD"), Some("1"), "{name}");
        assert_eq!(env("ACME_LICENSE"), None, "{name}");
        let proxy = reaches_network.then_some("http://127.0.0.1:2");
        assert_eq!(env("HTTPS_PROXY"), proxy, "{name}");
    }
    let once = if cfg!(windows) { 1 } else { 0 };
    assert_eq!(stderr.matches(warning).count(), once, "{stderr}");
}

/// Nub keeps the Node that a project pins in the user's cache, which a script in the build
/// jail can't find from its temporary home. node-gyp's cache is empty there too, and it
/// has no network to fill it.
#[cfg(unix)]
#[test]
fn a_jailed_build_runs_the_node_that_the_project_pins_and_has_its_headers() {
    let dir = pm_tmpdir("jail-pinned-node");
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(".node-version", "24.0.0\n");
    write(
        "package.json",
        r#"{"name":"app","version":"1.0.0","private":true,"packageManager":"pnpm@10.20.0","dependencies":{"dep":"file:./dep"}}"#,
    );
    write(
        "pnpm-workspace.yaml",
        "packages: []\ndangerouslyAllowAllBuilds: true\njailBuilds: true\n",
    );
    write(".npmrc", "registry=http://127.0.0.1:1/\nfetch-retries=0\n");
    write(
        "dep/package.json",
        r#"{"name":"dep","version":"1.0.0","scripts":{"install":"node build.js","postinstall":"node node-gyp.js rebuild"}}"#,
    );
    let node = scratch::home().join(".cache/nub/node/24.0.0");
    std::fs::create_dir_all(node.join("bin")).unwrap();
    std::fs::create_dir_all(node.join("include/node")).unwrap();
    std::fs::write(
        node.join("include/node/node_version.h"),
        "#define NODE_MAJOR_VERSION 24\n#define NODE_MINOR_VERSION 0\n#define NODE_PATCH_VERSION 0\n",
    )
    .unwrap();
    let gyp_cache = if cfg!(target_os = "macos") {
        "Library/Caches"
    } else {
        ".cache"
    };
    nub_core::test_support::write_executable(
        &node.join("bin/node"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && echo v24.0.0 && exit\necho \"$@\" >> ran\n\
             cp -RL \"$HOME/{gyp_cache}/node-gyp/24.0.0\" headers 2>/dev/null\nexit 0\n"
        ),
    );

    let (_, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "{stderr}");
    let dep = dir.join("node_modules/dep");
    let ran = std::fs::read_to_string(dep.join("ran")).unwrap_or_default();
    assert!(ran.contains("build.js"), "{ran:?}: {stderr}");
    for file in ["installVersion", "include/node/node_version.h"] {
        assert!(dep.join("headers").join(file).is_file(), "{file}: {stderr}");
    }
}

/// A cold CI install must link only the optional platform variants it actually
/// materializes. The resolver widens the graph with every platform's optional
/// native dep so the committed lockfile stays portable, and the virtual-store
/// prewarm writes one symlink per optional edge — so a prewarm running on the
/// unfiltered graph leaves a DANGLING link for every variant the host filter
/// drops (25 of esbuild's 26 `@esbuild/*`). CI is what auto-selects the
/// isolated layout that prewarm feeds, so this is the shape CI shipped. The
/// lockfile-reuse path filters before the prewarm and was never affected.
#[test]
#[ignore = "network: installs esbuild from the npm registry"]
fn ci_install_links_only_the_optional_platform_variants_it_materializes() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("optional-platform-links");
    // esbuild ships 26 platform-specific optional deps, exactly one of which is
    // installable on any given host — the widest cheap fixture for this.
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"opt","private":true,"dependencies":{"esbuild":"0.25.10"}}"#,
    )
    .unwrap();
    let (_out, err, code) = run_install_ci(&dir, &["install"]);
    assert_eq!(code, 0, "cold CI install must succeed: {err}");

    let nested = dir.join("node_modules/.store/esbuild@0.25.10/node_modules/@esbuild");
    let entries: Vec<_> = std::fs::read_dir(&nested)
        .unwrap_or_else(|e| panic!("no nested @esbuild dir at {}: {e}: {err}", nested.display()))
        .map(|e| e.unwrap().path())
        .collect();

    // Positive control: without this the dangling assertion below passes
    // vacuously on an empty or absent directory.
    assert!(
        !entries.is_empty(),
        "the host's own @esbuild variant must be linked: {err}"
    );

    // `Path::exists` follows symlinks, so a link whose target was never
    // materialized reads as absent — which is exactly the defect.
    let dangling: Vec<_> = entries
        .iter()
        .filter(|p| !p.exists())
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert!(
        dangling.is_empty(),
        "every linked @esbuild variant must be materialized; {} dangling: {dangling:?}",
        dangling.len()
    );
}

/// `nub ci` carries the dep axis (#747). pnpm 11 builds `ci` out of `clean` +
/// `install --frozen-lockfile` over install's whole option table, so `-P`/`-D`
/// are pnpm's own `ci` surface rather than a nub extension. The payoff is the
/// multi-stage Dockerfile: `ci` already forces a project-local virtual store so
/// `node_modules` survives a `COPY --from`, and `-P` is what makes the copied
/// tree production-only.
///
/// Each leg asserts a presence beside its absence, so neither half can pass on
/// an install that did nothing; the bare-`ci` leg is the control that both
/// packages are installable from this lockfile at all.
///
/// Both dependencies are `file:` paths written by the test, so this runs
/// offline and stays un-ignored — verified against a closed-port registry.
#[test]
fn ci_dep_axis_flags_select_which_dependency_sets_link() {
    let dir = pm_tmpdir("ci-dep-axis");
    let store = pm_tmpdir("ci-dep-axis-store");
    let cache = pm_tmpdir("ci-dep-axis-cache");
    // One local package per dep set, each with no dependencies of its own, so
    // a missing directory means the set was skipped and never a
    // transitive-pruning artifact.
    for name in ["prod-pkg", "dev-pkg"] {
        let pkg = dir.join("vendored").join(name);
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"ci-dep-axis","private":true,"dependencies":{"prod-pkg":"file:./vendored/prod-pkg"},"devDependencies":{"dev-pkg":"file:./vendored/dev-pkg"}}"#,
    )
    .unwrap();
    let (err, code) = run_install_in_store(&dir, &store, &cache, &["install", "--lockfile-only"]);
    assert_eq!(code, 0, "lockfile seed must succeed: {err}");

    let (err, code) = run_install_in_store(&dir, &store, &cache, &["ci", "-P"]);
    assert_eq!(code, 0, "`nub ci -P` must succeed: {err}");
    assert!(
        dir.join("node_modules/prod-pkg").exists(),
        "`ci -P` must still link dependencies: {err}"
    );
    assert!(
        !dir.join("node_modules/dev-pkg").exists(),
        "`ci -P` must omit devDependencies: {err}"
    );

    let (err, code) = run_install_in_store(&dir, &store, &cache, &["ci", "-D"]);
    assert_eq!(code, 0, "`nub ci -D` must succeed: {err}");
    assert!(
        dir.join("node_modules/dev-pkg").exists(),
        "`ci -D` must link devDependencies: {err}"
    );
    assert!(
        !dir.join("node_modules/prod-pkg").exists(),
        "`ci -D` must omit dependencies: {err}"
    );

    // pnpm 10 and 11 let `--prod` win over `--dev` rather than refuse the pair.
    for args in [
        &["ci", "-PD"][..],
        &["ci", "--dev", "--prod"],
        &["install", "-DP", "--frozen-lockfile"],
    ] {
        let _ = std::fs::remove_dir_all(dir.join("node_modules"));
        let (err, code) = run_install_in_store(&dir, &store, &cache, args);
        assert_eq!(code, 0, "`nub {}` must succeed: {err}", args.join(" "));
        assert!(
            dir.join("node_modules/prod-pkg").exists()
                && !dir.join("node_modules/dev-pkg").exists(),
            "`nub {}` must link only dependencies: {err}",
            args.join(" ")
        );
    }

    // `ci` deletes node_modules first, so this re-links from scratch.
    let (err, code) = run_install_in_store(&dir, &store, &cache, &["ci"]);
    assert_eq!(code, 0, "bare `nub ci` must succeed: {err}");
    assert!(
        dir.join("node_modules/prod-pkg").exists() && dir.join("node_modules/dev-pkg").exists(),
        "bare `ci` must link both dep sets: {err}"
    );
}

/// A production install from a lockfile fetches only what it links. The
/// devDependency is a local tarball whose marker can reach the store only
/// through the fetch, so finding it there means the fetch walked the whole
/// lockfile graph while `node_modules` linked the filtered one (#1120).
#[test]
fn prod_install_leaves_dev_dependencies_out_of_the_store() {
    let root = pm_tmpdir("prod-fetch");
    let src = root.join("src/package");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("package.json"),
        r#"{"name":"dev-pkg","version":"1.0.0"}"#,
    )
    .unwrap();
    let marker = format!("prod-fetch-dev-marker-{}", std::process::id());
    std::fs::write(src.join("marker.txt"), &marker).unwrap();
    let status = scratch::command("tar")
        .args(["-czf", "dev.tgz", "package"])
        .current_dir(root.join("src"))
        .status()
        .expect("failed to spawn tar");
    assert!(status.success(), "tar must pack the fixture tarball");
    let prod = root.join("prod-pkg");
    std::fs::create_dir_all(&prod).unwrap();
    std::fs::write(
        prod.join("package.json"),
        r#"{"name":"prod-pkg","version":"1.0.0"}"#,
    )
    .unwrap();
    let proj = root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(
        proj.join("package.json"),
        r#"{"name":"app","private":true,"dependencies":{"prod-pkg":"file:../prod-pkg"},"devDependencies":{"dev-pkg":"file:../src/dev.tgz"}}"#,
    )
    .unwrap();
    let (err, code) = run_install_in_store(
        &proj,
        &pm_tmpdir("prod-fetch-seed-store"),
        &pm_tmpdir("prod-fetch-seed-cache"),
        &["install", "--lockfile-only"],
    );
    assert_eq!(code, 0, "lockfile seed must succeed: {err}");

    fn tree_contains(dir: &Path, needle: &str) -> bool {
        std::fs::read_dir(dir).into_iter().flatten().any(|e| {
            let path = e.unwrap().path();
            if path.is_dir() {
                tree_contains(&path, needle)
            } else {
                std::fs::read(&path)
                    .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            }
        })
    }

    for args in [
        &["install", "--prod", "--frozen-lockfile"][..],
        &["ci", "--prod"][..],
    ] {
        let store = pm_tmpdir("prod-fetch-store");
        let cache = pm_tmpdir("prod-fetch-cache");
        let (err, code) = run_install_in_store(&proj, &store, &cache, args);
        assert_eq!(code, 0, "`nub {}` must succeed: {err}", args.join(" "));
        assert!(
            proj.join("node_modules/prod-pkg").exists()
                && !proj.join("node_modules/dev-pkg").exists(),
            "`nub {}` must link only the production dependency: {err}",
            args.join(" ")
        );
        assert!(
            !tree_contains(&store, &marker) && !tree_contains(&cache, &marker),
            "`nub {}` imported the devDependency into the store",
            args.join(" ")
        );
        let _ = std::fs::remove_dir_all(proj.join("node_modules"));
    }

    // Positive control: the same lockfile without `--prod` does import it,
    // so the absence above is the filter and not a broken probe.
    let store = pm_tmpdir("prod-fetch-full-store");
    let cache = pm_tmpdir("prod-fetch-full-cache");
    let (err, code) = run_install_in_store(&proj, &store, &cache, &["ci"]);
    assert_eq!(code, 0, "bare `nub ci` must succeed: {err}");
    assert!(
        tree_contains(&store, &marker) || tree_contains(&cache, &marker),
        "bare `nub ci` must import the devDependency, or the probe above proves nothing"
    );
}

/// Two projects whose `file:` dependencies share a relative path — a tarball
/// and a directory — but not their contents must each install their OWN
/// files from one shared store. A local package's dep path hashes its
/// relative path, so a store cache keyed by it handed the second project the
/// first project's files with no error.
///
/// The store is shared across the two installs on purpose; offline, since
/// both dependencies are written by the test.
#[test]
fn file_deps_at_the_same_relative_path_install_their_own_content() {
    let root = pm_tmpdir("file-dep-content");
    let store = pm_tmpdir("file-dep-content-store");
    let cache = pm_tmpdir("file-dep-content-cache");
    for project in ["a", "b"] {
        let side = root.join(project);
        for (name, dir) in [("tgz-dep", "tgz-src/package"), ("dir-dep", "dir-dep")] {
            let pkg = side.join(dir);
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("package.json"),
                format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
            )
            .unwrap();
            std::fs::write(
                pkg.join("index.js"),
                format!("module.exports='{project}'\n"),
            )
            .unwrap();
        }
        let status = scratch::command("tar")
            .args(["-czf", "../p.tgz", "package"])
            .current_dir(side.join("tgz-src"))
            .status()
            .expect("failed to spawn tar");
        assert!(status.success(), "tar must pack the fixture tarball");
        let proj = side.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("package.json"),
            r#"{"name":"app","private":true,"dependencies":{"tgz-dep":"file:../p.tgz","dir-dep":"file:../dir-dep"}}"#,
        )
        .unwrap();

        let (err, code) = run_install_in_store(&proj, &store, &cache, &["install"]);
        assert_eq!(code, 0, "install in project {project} must succeed: {err}");
        for dep in ["tgz-dep", "dir-dep"] {
            let got = std::fs::read_to_string(proj.join("node_modules").join(dep).join("index.js"))
                .unwrap();
            assert_eq!(
                got,
                format!("module.exports='{project}'\n"),
                "project {project} must get its own {dep} content"
            );
        }
    }
}

/// `--os`/`--cpu` select which platform-specific optional deps get installed,
/// overriding host detection for the run. The assertion is host-independent by
/// construction: it names platforms explicitly and never mentions the host, so
/// it reads the same on every CI leg.
///
/// The override is per AXIS — naming `--os` must leave a configured `cpu`
/// alone. That is the behavior pnpm pins too, and it is the one a union
/// implementation would silently get wrong (it would install darwin AND linux
/// here instead of linux only).
#[test]
#[ignore = "network: installs esbuild from the npm registry"]
fn platform_flags_override_the_named_axis_and_leave_the_others_configured() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("platform-flags");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"pf","private":true,"packageManager":"pnpm@10.15.1",
            "dependencies":{"esbuild":"0.25.10"},
            "pnpm":{"supportedArchitectures":{"os":["darwin"],"cpu":["arm64","x64"]}}}"#,
    )
    .unwrap();
    let (_out, err, code) = run_install(&dir, &["install", "--os", "linux"]);
    assert_eq!(code, 0, "flagged install must succeed: {err}");

    let mut got: Vec<String> = std::fs::read_dir(dir.join("node_modules/.store"))
        .unwrap_or_else(|e| panic!("no virtual store: {e}: {err}"))
        .filter_map(|e| {
            let name = e.unwrap().file_name().to_string_lossy().to_string();
            name.strip_prefix("@esbuild+")
                .and_then(|rest| rest.split('@').next())
                .map(str::to_string)
        })
        .collect();
    got.sort();

    // `os` came from the flag and replaced `darwin`; `cpu` was never named, so
    // both configured values survive. A union would also install darwin-*.
    assert_eq!(
        got,
        vec!["linux-arm64".to_string(), "linux-x64".to_string()],
        "--os must replace the configured os and leave cpu alone: {err}"
    );
}

/// A platform selection has to invalidate the install-freshness fast path in
/// BOTH directions. The selection changes which prebuilt is correct, exactly as
/// swapping machines does, but the host bytes are identical across a flagged
/// and a bare run — so a flagged install on an already-installed tree reported
/// "up to date" and fetched nothing, and dropping the flags again left the
/// foreign tree in place. Neither is visible from a fresh-fixture test, which
/// is why this one installs twice.
#[test]
#[ignore = "network: installs esbuild from the npm registry"]
fn changing_the_platform_selection_re_materializes_an_already_installed_tree() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("platform-rematerialize");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"pr","private":true,"packageManager":"pnpm@10.15.1",
            "dependencies":{"esbuild":"0.25.10"}}"#,
    )
    .unwrap();

    // Whichever variant the host earns. Named rather than assumed, so the
    // assertions below stay true on every CI leg.
    let (_o, err, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "baseline install must succeed: {err}");
    let host_variants = linked_esbuild_variants(&dir);
    assert_eq!(
        host_variants.len(),
        1,
        "a plain install links exactly the host's variant, got {host_variants:?}: {err}"
    );

    // win32/x64 is never the host on any leg we run, so this is a real change.
    let (_o, err, code) = run_install(&dir, &["install", "--os", "win32", "--cpu", "x64"]);
    assert_eq!(
        code, 0,
        "flagged install over a warm tree must succeed: {err}"
    );
    assert_eq!(
        linked_esbuild_variants(&dir),
        vec!["win32-x64".to_string()],
        "the warm tree must be re-materialized for the named platform: {err}"
    );

    // ...and back. The state a flagged install writes must not read as
    // up-to-date for a bare one.
    let (_o, err, code) = run_install(&dir, &["install"]);
    assert_eq!(
        code, 0,
        "install after dropping the flags must succeed: {err}"
    );
    assert_eq!(
        linked_esbuild_variants(&dir),
        host_variants,
        "dropping the flags must restore the host's own variant: {err}"
    );
}

/// The `@esbuild/*` variants actually linked under the `esbuild` package —
/// resolvable ones only, so a dangling link never counts as present.
fn linked_esbuild_variants(dir: &Path) -> Vec<String> {
    let nested = dir.join("node_modules/.store/esbuild@0.25.10/node_modules/@esbuild");
    let mut out: Vec<String> = std::fs::read_dir(&nested)
        .unwrap_or_else(|e| panic!("no nested @esbuild dir at {}: {e}", nested.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.exists())
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    out.sort();
    out
}

/// Build a workspace whose consumer `app` declares `deps`, alongside members
/// `lib` (name `lib`, 1.0.0, bin `lib-cli`), `@acme/scoped` (2.0.0) and
/// `shadow` (9.9.9). Each member's `main` returns its own name, so a test can
/// assert WHICH package answered rather than that something did.
fn workspace_alias_fixture(tag: &str, deps: &str) -> PathBuf {
    let dir = pm_tmpdir(tag);
    std::fs::write(
        dir.join("package.json"),
        r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
    )
    .unwrap();
    for (member, name, version) in [
        ("lib", "lib", "1.0.0"),
        ("scoped", "@acme/scoped", "2.0.0"),
        ("shadow", "shadow", "9.9.9"),
    ] {
        let mdir = dir.join("packages").join(member);
        std::fs::create_dir_all(&mdir).unwrap();
        let bin = if member == "lib" {
            r#", "bin": { "lib-cli": "cli.js" }"#
        } else {
            ""
        };
        std::fs::write(
            mdir.join("package.json"),
            format!(r#"{{ "name": "{name}", "version": "{version}", "main": "index.js"{bin} }}"#),
        )
        .unwrap();
        std::fs::write(mdir.join("index.js"), format!("module.exports = '{name}';")).unwrap();
        std::fs::write(mdir.join("cli.js"), "#!/usr/bin/env node\n").unwrap();
    }
    let app = dir.join("packages/app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("package.json"),
        format!(r#"{{ "name": "app", "version": "1.0.0", "dependencies": {{ {deps} }} }}"#),
    )
    .unwrap();
    dir
}

/// What `require(spec)` returns from `packages/app`, or the node error.
fn require_from_app(dir: &Path, spec: &str) -> String {
    let out = scratch::command("node")
        .args(["-e", &format!("process.stdout.write(require({spec:?}))")])
        .current_dir(dir.join("packages/app"))
        .output()
        .expect("failed to spawn node");
    if out.status.success() {
        String::from_utf8_lossy(&out.stdout).to_string()
    } else {
        format!("<require failed: {}>", String::from_utf8_lossy(&out.stderr))
    }
}

/// `workspace:<member>@<range>` aliases a workspace package under a different
/// dependency key, and `workspace:<relative-path>` addresses one by directory.
/// Both are documented pnpm spec forms (nubjs/nub#713) that resolve against the
/// workspace, never the registry.
///
/// The `shadow` case is the one that matters most: the dependency key names a
/// member too, and the ALIAS TARGET has to win. Real pnpm 10 resolves it to
/// `lib`; before the fix nub silently linked `shadow` to itself, returned the
/// wrong package with exit 0, and wrote that wrong answer to the lockfile.
#[test]
fn workspace_alias_resolves_the_target_member_not_the_dependency_key() {
    let dir = workspace_alias_fixture(
        "ws-alias",
        r#""lib-alias": "workspace:lib@*",
           "pinned": "workspace:lib@^1.0.0",
           "s-alias": "workspace:@acme/scoped@*",
           "by-path": "workspace:../lib",
           "shadow": "workspace:lib@*""#,
    );

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "install must succeed: {stdout}{stderr}");

    for (key, want) in [
        ("lib-alias", "lib"),
        ("pinned", "lib"),
        ("s-alias", "@acme/scoped"),
        ("by-path", "lib"),
        ("shadow", "lib"),
    ] {
        assert_eq!(
            require_from_app(&dir, key),
            want,
            "`require({key:?})` must load the aliased member `{want}`"
        );
    }

    // pnpm records both the plain and the aliased form as `link:<rel>` while
    // keeping the `workspace:` text as the specifier. Matching that shape is
    // what keeps the lockfile readable by pnpm.
    let lock = std::fs::read_to_string(dir.join("nub.lock")).unwrap();
    for needle in [
        "specifier: workspace:lib@*",
        "specifier: workspace:@acme/scoped@*",
        "specifier: workspace:../lib",
        "version: link:../lib",
        "version: link:../scoped",
    ] {
        assert!(
            lock.contains(needle),
            "nub.lock must contain `{needle}`, got:\n{lock}"
        );
    }

    // An aliased member's bins reach the consumer's `.bin/` like any other
    // workspace dep's — the alias is a rename, not a downgrade.
    let bin = dir.join("packages/app/node_modules/.bin/lib-cli");
    assert!(
        bin.exists(),
        "`lib-cli` must be shimmed into packages/app/node_modules/.bin, found: {:?}",
        std::fs::read_dir(dir.join("packages/app/node_modules/.bin"))
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default()
    );
}

/// `nub up` run INSIDE a workspace member must leave every workspace-local
/// dependency resolving exactly where the root install left it.
///
/// A member-scoped update merges its graph into the workspace-root lockfile,
/// so it has to resolve in the workspace-root frame. Anchored at the member
/// instead (nubjs/nub#721) it broke two ways at once, one loud and one silent:
///
///   - `workspace:lib@*` — the alias rewrite looks the target member's
///     directory up among the manifests it was handed, and a member-scoped
///     resolve is handed only its own, so every sibling was missing and the
///     update died with `ERR_NUB_WORKSPACE_PKG_NOT_FOUND` while the error
///     itself listed the member as present.
///   - `link:../lib` — `LocalSource` paths are stored relative to the
///     resolver's project root, so a member anchor made them member-relative
///     and the lockfile writer rebased them a SECOND time against the
///     root-relative importer key. `link:../lib` was written `link:../../../lib`
///     and the symlink pointed clean out of the workspace, with exit 0.
///
/// Asserting on the post-`up` lockfile AND on `require` catches both: the
/// version strings pin the anchoring, `require` proves the tree on disk still
/// resolves rather than dangling.
#[test]
fn member_scoped_update_keeps_workspace_local_deps_anchored_at_the_root() {
    let dir = workspace_alias_fixture(
        "ws-alias-up",
        r#""lib-alias": "workspace:lib@*",
           "by-path": "workspace:../lib",
           "linked": "link:../lib""#,
    );

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "install must succeed: {stdout}{stderr}");

    // The update runs from the member, which is the whole point.
    let app = dir.join("packages/app");
    let (stdout, stderr, code) = run_install(&app, &["up"]);
    assert_eq!(
        code, 0,
        "`nub up` inside packages/app must succeed: {stdout}{stderr}"
    );

    let lock = std::fs::read_to_string(dir.join("nub.lock")).unwrap();
    for needle in [
        "specifier: workspace:lib@*",
        "specifier: workspace:../lib",
        "specifier: link:../lib",
        "version: link:../lib",
    ] {
        assert!(
            lock.contains(needle),
            "after a member-scoped `up`, nub.lock must still contain `{needle}`, got:\n{lock}"
        );
    }
    assert!(
        !lock.contains("link:../../"),
        "a `link:` target must stay anchored at the workspace root — an extra `../` \
         walks out of the workspace entirely, got:\n{lock}"
    );

    for key in ["lib-alias", "by-path", "linked"] {
        assert_eq!(
            require_from_app(&dir, key),
            "lib",
            "after a member-scoped `up`, `require({key:?})` must still load `lib`"
        );
    }
}

/// The alias rewrite needs the workspace's members in EVERY frame, not just
/// the workspace-root one a shared-lockfile member resolves in.
///
/// Both configurations here keep the resolve at the `"."` importer, so an
/// earlier cut of the #721 fix — which supplied the member map only when it
/// switched frames — left the reported `ERR_NUB_WORKSPACE_PKG_NOT_FOUND`
/// reproducing in exactly these two, while closing the issue.
#[test]
fn workspace_alias_resolves_for_updates_that_stay_in_the_dot_frame() {
    // A member whose graph does NOT merge into a shared root lockfile:
    // it writes its own, so it resolves at `.` anchored on itself, and
    // the alias target has to come out `../lib` rather than `packages/lib`.
    let dir = workspace_alias_fixture("ws-alias-unshared", r#""lib-alias": "workspace:lib@*""#);
    std::fs::write(dir.join(".npmrc"), "shared-workspace-lockfile=false\n").unwrap();

    let (stdout, stderr, code) = run_install(&dir, &["install"]);
    assert_eq!(code, 0, "install must succeed: {stdout}{stderr}");
    let (stdout, stderr, code) = run_install(&dir.join("packages/app"), &["up"]);
    assert_eq!(
        code, 0,
        "`up` in a member with its own lockfile must resolve the alias: {stdout}{stderr}"
    );
    assert_eq!(
        require_from_app(&dir, "lib-alias"),
        "lib",
        "the aliased member must still load after an unshared-lockfile `up`"
    );

    // An alias declared in the workspace ROOT's own manifest. `up` at the
    // root is already the `.` frame, so nothing switches — but the root
    // still needs the member map to find `lib`.
    let root_dir = workspace_alias_fixture("ws-alias-rootdep", r#""x": "workspace:lib@*""#);
    let root_manifest = root_dir.join("package.json");
    std::fs::write(
        &root_manifest,
        r#"{ "name": "root", "private": true, "workspaces": ["packages/*"],
             "dependencies": { "lib-at-root": "workspace:lib@*" } }"#,
    )
    .unwrap();

    let (stdout, stderr, code) = run_install(&root_dir, &["install"]);
    assert_eq!(code, 0, "install must succeed: {stdout}{stderr}");
    let (stdout, stderr, code) = run_install(&root_dir, &["up"]);
    assert_eq!(
        code, 0,
        "`up` at the workspace root must resolve an alias the root declares: {stdout}{stderr}"
    );
    let lock = std::fs::read_to_string(root_dir.join("nub.lock")).unwrap();
    assert!(
        lock.contains("version: link:packages/lib"),
        "the root's own alias must link to the member directory, got:\n{lock}"
    );
}

/// `workspace:` only ever resolves against the workspace, so a spec naming a
/// package that is not a member is a hard error — never a silent fall-through
/// to the registry, which used to report the confusing
/// `no version of <key> matches range \`workspace:*\``.
#[test]
fn workspace_spec_naming_a_non_member_fails_without_reaching_the_registry() {
    for (deps, expect_code, expect_text) in [
        // The alias form: the message must name the TARGET, not the key.
        (
            r#""lib-alias": "workspace:nosuchpkg@*""#,
            "ERR_NUB_WORKSPACE_PKG_NOT_FOUND",
            "nosuchpkg",
        ),
        // The plain form, where the key itself is not a member.
        (
            r#""ms": "workspace:*""#,
            "ERR_NUB_WORKSPACE_PKG_NOT_FOUND",
            "ms",
        ),
        // An aliased range the local copy cannot satisfy.
        (
            r#""lib-alias": "workspace:lib@^2.0.0""#,
            "ERR_NUB_NO_MATCHING_VERSION",
            "^2.0.0",
        ),
    ] {
        let dir = workspace_alias_fixture("ws-alias-err", deps);
        let (stdout, stderr, code) = run_install(&dir, &["install"]);
        let all = format!("{stdout}{stderr}");
        assert_ne!(code, 0, "`{deps}` must fail the install, got 0:\n{all}");
        assert!(
            all.contains(expect_code) && all.contains(expect_text),
            "`{deps}` must fail with {expect_code} mentioning `{expect_text}`, got:\n{all}"
        );
    }
}

/// A lockfile that records the root importer with ZERO direct deps while
/// `package.json` declares one must read as drift, in every format
/// (nubjs/nub#657). Two shapes reach it: a `package-lock.json` whose root
/// entry declares a dep with no matching `node_modules/<name>` package node,
/// and a `pnpm-lock.yaml` written as `importers: { .: {} }`. Both used to
/// satisfy the drift check's `all(specifier.is_none())` guard vacuously, so
/// `nub ci` exited 0 having linked nothing and printed "Already up to date" —
/// a green CI run with an empty `node_modules`. `npm ci` rejects the same
/// input with `EUSAGE`, `pnpm install --frozen-lockfile` with
/// `ERR_PNPM_OUTDATED_LOCKFILE`.
///
/// No network: the frozen drift check runs before any resolution, so the
/// rejection is reached without touching a registry.
#[test]
fn ci_rejects_lockfile_whose_root_importer_is_empty() {
    for (tag, lockfile, body) in [
        (
            "npm-no-package-node",
            "package-lock.json",
            r#"{"name":"empty-importer","version":"1.0.0","lockfileVersion":3,"requires":true,
                "packages":{"":{"name":"empty-importer","version":"1.0.0",
                "dependencies":{"is-odd":"3.0.1"}}}}"#,
        ),
        (
            "pnpm-empty-importer",
            "pnpm-lock.yaml",
            "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n",
        ),
    ] {
        let dir = pm_tmpdir(tag);
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"empty-importer","version":"1.0.0","dependencies":{"is-odd":"3.0.1"}}"#,
        )
        .unwrap();
        std::fs::write(dir.join(lockfile), body).unwrap();

        let (out, err, code) = run_install(&dir, &["ci"]);
        assert_ne!(
            code, 0,
            "{tag}: `nub ci` must reject a lockfile that resolves none of the \
             manifest's deps, not report success: {out}\n{err}"
        );
        // Pin the failure to the drift path so it cannot pass on an unrelated
        // network or store error.
        assert!(
            err.contains("ERR_NUB_OUTDATED_LOCKFILE"),
            "{tag}: the rejection must be the outdated-lockfile error: {err}"
        );
        assert!(
            !dir.join("node_modules").join("is-odd").exists(),
            "{tag}: nothing may be linked when the frozen install is rejected"
        );
    }
}

/// A dependency build the previous install could not run leaves the tree
/// incomplete, so the next install must not report it up to date
/// (nubjs/nub#764). Before the fix nothing recorded that a build was owed:
/// `check_needs_install` compared only inputs describing what the tree was
/// built FROM, found them all unchanged, printed "Already up to date" and
/// exited 0 — permanently, on every later install, with no way out but
/// `--force` or deleting `node_modules`.
///
/// The assertion is the install's own verdict rather than the build's output,
/// and that is not a shortcut. Three earlier drafts asserted on a marker file
/// and each answered the wrong question. A marker written inside the dependency
/// is part of a `file:` package's content, so deleting it to set up the retry
/// changes the very input the install compares — and the side-effects cache
/// restores it whether the script re-ran or not. A marker written outside the
/// dependency never survives the build jail, which scrubs the environment and
/// confines writes. The verdict has neither problem: it is exactly what the
/// issue reports and exactly what the fix changes.
///
/// This lives nub-side rather than in aube's own e2e suite because the warm
/// short-circuit is not reachable there at all — measured: under aube's
/// defaults a `file:` dependency takes the full path on every install, with or
/// without a build script, so only a dependency-free project ever goes warm.
#[test]
fn an_owed_dependency_build_stops_the_next_install_reporting_up_to_date() {
    let dir = pm_tmpdir("owed-build-retry");
    let dep = dir.join("plainbuild");
    std::fs::create_dir_all(&dep).unwrap();
    std::fs::write(
        dep.join("package.json"),
        r#"{"name":"plainbuild","version":"1.0.0","scripts":{"postinstall":"node -e \"process.exit(0)\""}}"#,
    )
    .unwrap();
    // The approval is keyed by SOURCE (`name@file:./path`), not bare name — a
    // bare-name entry never authorizes a source-backed build.
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"plainbuild":"file:./plainbuild"},"allowScripts":{"plainbuild@file:./plainbuild":true}}"#,
    )
    .unwrap();
    // Dead registry + no retries: the fixture is entirely local, so any
    // network attempt is a regression and must fail fast rather than hang.
    std::fs::write(
        dir.join(".npmrc"),
        "registry=http://127.0.0.1:1/\nfetch-retries=0\n",
    )
    .unwrap();

    // Run an install and report whether it took the warm short-circuit.
    let up_to_date = || -> bool {
        let out = scratch::nub()
            .arg("install")
            .current_dir(&dir)
            .output()
            .expect("failed to spawn nub");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "install failed unexpectedly\nstdout: {stdout}\nstderr: {stderr}"
        );
        format!("{stdout}{stderr}").contains("Already up to date")
    };

    assert!(!up_to_date(), "the first install has work to do");

    // CONTROL. Without it every "not up to date" below would also pass on a
    // fixture that simply never reaches the warm path — which is precisely how
    // three earlier drafts of this test managed to prove nothing.
    assert!(
        up_to_date(),
        "control: a settled tree must take the warm path, or the assertions below are vacuous"
    );

    let state_dir = dir.join("node_modules/.store/.nub-state");
    assert!(
        state_dir.is_dir(),
        "expected install state at {}",
        state_dir.display()
    );

    // Record a build as owed, exactly as an install that could not run one
    // does. `None` strips the field entirely: state written before it existed,
    // which is the shape a tree already sealed in the wild carries.
    let strand = |deferred: Option<&str>| {
        let mut touched = 0;
        for name in ["state.json", "fresh.json"] {
            let path = state_dir.join(name);
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
            match deferred {
                Some(key) => doc["deferred_dep_builds"] = serde_json::json!([key]),
                None => {
                    doc.as_object_mut().unwrap().remove("deferred_dep_builds");
                }
            }
            std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();
            touched += 1;
        }
        assert!(
            touched > 0,
            "no install state found at {}",
            state_dir.display()
        );
    };

    strand(Some("plainbuild@file:./plainbuild"));
    assert!(
        !up_to_date(),
        "an install that recorded an owed build must re-run the pipeline rather than report \
         the tree up to date — that verdict is the seal this issue is about"
    );
    assert!(
        up_to_date(),
        "and the retry must clear the record: an owed build costs one install, not a full \
         install forever"
    );

    strand(None);
    assert!(
        !up_to_date(),
        "install state predating the field cannot say what it deferred, so it must re-check \
         once rather than read as nothing owed — that is what heals an already-sealed tree"
    );
    assert!(
        up_to_date(),
        "and that migration must be one-time: the re-check writes the field, so it cannot repeat"
    );
}

/// With `hoist=true` the linker keeps every package in the project, and the
/// install must record that. It recorded the requested shared store instead, so
/// every install after the first read the tree as the other mode, removed
/// `node_modules`, and ran each approved build again.
#[test]
fn an_add_in_a_hoisted_project_keeps_the_tree() {
    let dir = pm_tmpdir("hoist-add");
    for name in ["one", "other"] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(
            dir.join(name).join("package.json"),
            format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"one":"file:./one"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".npmrc"),
        "hoist=true\nregistry=http://127.0.0.1:1/\nfetch-retries=0\n",
    )
    .unwrap();
    let nub = |args: &[&str]| -> String {
        let out = scratch::nub()
            .args(args)
            .current_dir(&dir)
            .env("CI", "false")
            .output()
            .expect("failed to spawn nub");
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(0), "nub {args:?} failed: {output}");
        output
    };

    nub(&["install"]);
    let metadata = std::fs::read_to_string(dir.join("node_modules/.modules.yaml")).unwrap();
    assert!(
        !metadata.contains(".cache"),
        "the packages are in the project, so .modules.yaml must not name the shared store: {metadata}"
    );
    let kept = dir.join("node_modules/.kept");
    std::fs::write(&kept, "").unwrap();

    let output = nub(&["add", "file:./other"]);
    assert!(
        !output.contains("GVS_MODE_CHANGED"),
        "the add must not see a store-mode change: {output}"
    );
    assert!(dir.join("node_modules/other/package.json").exists());
    assert!(kept.exists(), "the add must keep node_modules: {output}");
}

/// The three manifest-ROOT install keys nub used to read, and no longer does.
///
/// No package manager reads a top-level `auditConfig`, `allowUnusedPatches` or
/// `allowNonAppliedPatches` — npm 12 makes its own patch relax flag CLI-only on
/// purpose and has no audit-ignore at all — so these were nub-only names held on
/// an un-namespaced `package.json` key. Removing the read is the point of the
/// change; the two halves asserted here are that the key no longer DOES
/// anything, and that a project carrying it is told so rather than left to
/// wonder why its install started failing.
///
/// Offline and dependency-free: the unused-patch check runs before any fetch,
/// so this needs no registry.
#[test]
fn a_manifest_root_allow_unused_patches_no_longer_relaxes_the_patch_check() {
    let dir = pm_tmpdir("root-allow-unused-patches");
    std::fs::create_dir_all(dir.join("patches")).unwrap();
    std::fs::write(dir.join("patches/ghost.patch"), "").unwrap();
    let manifest = |extra: &str| {
        std::fs::write(
            dir.join("package.json"),
            format!(
                r#"{{"name":"probe","version":"1.0.0",
                     "patchedDependencies":{{"ghost@1.0.0":"patches/ghost.patch"}}{extra}}}"#
            ),
        )
        .unwrap();
    };

    // The control: with no allowance anywhere the install fails. Without it a
    // read that still worked would be indistinguishable from one that never ran.
    manifest("");
    let (_, stderr, code) = run_install(&dir, &["install", "--offline"]);
    assert_eq!(
        code, 1,
        "an unused patch key must fail the install: {stderr}"
    );
    assert!(
        stderr.contains("ERR_NUB_UNUSED_PATCH"),
        "expected the unused-patch refusal, got: {stderr}"
    );

    // The root key must not change that verdict, and must say why it did not.
    manifest(r#","allowUnusedPatches":true"#);
    let (_, stderr, code) = run_install(&dir, &["install", "--offline"]);
    assert_eq!(
        code, 1,
        "a top-level allowUnusedPatches must no longer relax the check: {stderr}"
    );
    assert!(
        stderr.contains("ERR_NUB_UNUSED_PATCH"),
        "expected the unused-patch refusal, got: {stderr}"
    );
    assert!(
        stderr.contains("sets a top-level `allowUnusedPatches`"),
        "a project carrying the dropped key must be told it does nothing, got: {stderr}"
    );
}

/// The same notice for the other two, and silence for a manifest carrying none.
/// One run per key rather than one manifest holding all three, so a notice that
/// fired for the wrong key cannot hide behind its neighbours.
#[test]
fn the_other_dropped_root_install_keys_are_announced_and_only_when_present() {
    for (key, value) in [
        ("auditConfig", r#"{"ignoreGhsas":["GHSA-xxxx-yyyy-zzzz"]}"#),
        ("allowNonAppliedPatches", "true"),
    ] {
        let dir = pm_tmpdir(&format!("dropped-{key}"));
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"probe","version":"1.0.0","{key}":{value}}}"#),
        )
        .unwrap();
        let (_, stderr, code) = run_install(&dir, &["install", "--offline"]);
        assert_eq!(code, 0, "the notice must not fail the install: {stderr}");
        assert!(
            stderr.contains(&format!("sets a top-level `{key}`")),
            "{key} must be announced, got: {stderr}"
        );
    }

    let clean = pm_tmpdir("dropped-none");
    std::fs::write(
        clean.join("package.json"),
        r#"{"name":"probe","version":"1.0.0"}"#,
    )
    .unwrap();
    let (_, stderr, _) = run_install(&clean, &["install", "--offline"]);
    assert!(
        !stderr.contains("sets a top-level"),
        "a manifest carrying none of the keys must say nothing, got: {stderr}"
    );
}

/// `nub install` in a project whose tsconfig `extends` a package that is not
/// installed yet. The install is what makes that target exist (ava's
/// `"extends": "@sindresorhus/tsconfig"` is a devDependency), so the run-path
/// rule that an unreadable tsconfig is fatal (#731) cannot apply to the PM verbs
/// — it left every fresh clone unable to install — and the config is not
/// announced either: a warning about the user's own devDependency on every CI
/// run is noise, not a finding.
#[test]
fn install_tolerates_a_tsconfig_whose_extends_target_is_not_installed_yet() {
    let dir = pm_tmpdir("tsconfig-extends-uninstalled");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"extends-uninstalled","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"extends":"@sindresorhus/tsconfig","compilerOptions":{"strict":true}}"#,
    )
    .unwrap();

    let (out, err, code) = run_install(&dir, &["install"]);
    assert_eq!(
        code, 0,
        "an unreadable tsconfig must not stop an install: {out}\n{err}"
    );
    assert!(
        !err.contains("tsconfig"),
        "the install must not report the tsconfig it does not need: {err}"
    );
}

/// The lifecycle script is what makes the `extends` target exist — sveltekit's
/// `prepare: svelte-kit sync` writes the `./.svelte-kit/tsconfig.json` its config
/// extends. The script's `node` is nub's PATH shim, which re-derives its own
/// options, so the tolerant gate has to reach it or the script dies on the
/// missing target before it can write it (#804). The script is TypeScript so the
/// addon in that child reads the same config, and stays as quiet as the verb.
#[test]
fn a_lifecycle_script_can_generate_the_tsconfig_extends_target() {
    let dir = pm_tmpdir("tsconfig-extends-generated");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"extends-generated","version":"1.0.0","scripts":{"prepare":"node prepare.ts"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("prepare.ts"),
        r#"import fs from "node:fs";
const target: string = ".svelte-kit/tsconfig.json";
fs.mkdirSync(".svelte-kit", { recursive: true });
fs.writeFileSync(target, JSON.stringify({ compilerOptions: { strict: true } }));"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"extends":"./.svelte-kit/tsconfig.json"}"#,
    )
    .unwrap();

    let (out, err, code) = run_install(&dir, &["install"]);
    assert_eq!(
        code, 0,
        "prepare must run past the missing target: {out}\n{err}"
    );
    assert!(
        dir.join(".svelte-kit/tsconfig.json").is_file(),
        "prepare should have generated the extends target: {out}\n{err}"
    );
    assert!(
        !err.contains("tsconfig"),
        "the install must not report the tsconfig the script generates: {err}"
    );
}

/// A yarn v1 lockfile records every platform binding under the parent's
/// `optionalDependencies:` with no `os`/`cpu`, so the install must read those
/// edges and then install only the host's binding, and none under
/// `--no-optional` (nubjs/nub#1153). An older lockfile that pins each tarball
/// only by a `#<sha1>` URL fragment must prune the same way, and an offline
/// reinstall must find the binding in the store it was installed into, going
/// by the stored package over cached registry metadata that disagrees.
#[test]
fn yarn_classic_lockfile_installs_only_the_host_optional_binding() {
    if registry_or_skip().is_none() {
        return;
    }
    // The offline registry stores tarballs only for the suite's hosts
    // (`tests/registry/seed.mts`); the other bindings are packument-only and
    // must be pruned without a fetch.
    let bindings = [
        "darwin-arm64",
        "darwin-x64",
        "linux-arm64",
        "linux-x64",
        "win32-x64",
    ];
    let seeded_hosts = [
        ("darwin-arm64", "macos", "aarch64"),
        ("linux-arm64", "linux", "aarch64"),
        ("linux-x64", "linux", "x86_64"),
    ];
    let Some(host) = seeded_hosts
        .iter()
        .find(|(_, os, arch)| *os == std::env::consts::OS && *arch == std::env::consts::ARCH)
        .map(|(name, _, _)| *name)
    else {
        eprintln!("skipping: the offline registry has no esbuild binding for this host");
        return;
    };
    let storage = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/registry/storage");
    let dist = |name: &str, field: &str| -> String {
        let doc: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(storage.join(name).join("package.json")).unwrap(),
        )
        .unwrap();
        doc["versions"]["0.21.5"]["dist"][field]
            .as_str()
            .unwrap()
            .to_string()
    };
    let integrity = |name: &str| dist(name, "integrity");
    let mut lock = String::from("# yarn lockfile v1\n\n\n");
    for name in bindings {
        let pkg = format!("@esbuild/{name}");
        lock.push_str(&format!(
            "\"{pkg}@0.21.5\":\n  version \"0.21.5\"\n  resolved \"https://registry.yarnpkg.com/{pkg}/-/{name}-0.21.5.tgz\"\n  integrity {}\n\n",
            integrity(&pkg)
        ));
    }
    lock.push_str(&format!(
        "esbuild@0.21.5:\n  version \"0.21.5\"\n  resolved \"https://registry.yarnpkg.com/esbuild/-/esbuild-0.21.5.tgz\"\n  integrity {}\n  optionalDependencies:\n",
        integrity("esbuild")
    ));
    for name in bindings {
        lock.push_str(&format!("    \"@esbuild/{name}\" \"0.21.5\"\n"));
    }

    for (tag, args, expect_host) in [
        (
            "yarn-classic-optional",
            &["install", "--ignore-scripts"][..],
            true,
        ),
        (
            "yarn-classic-no-optional",
            &["install", "--ignore-scripts", "--no-optional"][..],
            false,
        ),
    ] {
        let dir = pm_tmpdir(tag);
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"yarn-classic-optional","private":true,"dependencies":{"esbuild":"0.21.5"}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("yarn.lock"), &lock).unwrap();
        let (_, stderr, code) = run_install(&dir, args);
        assert_eq!(code, 0, "{args:?} from yarn.lock failed: {stderr}");
        let store = dir.join("node_modules/.store");
        assert!(
            store.join("esbuild@0.21.5").exists(),
            "{args:?} must install esbuild"
        );
        for name in bindings {
            let installed = store.join(format!("@esbuild+{name}@0.21.5")).exists();
            assert_eq!(
                installed,
                expect_host && name == host,
                "{args:?}: @esbuild/{name} installed={installed} on host binding {host}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("yarn.lock")).unwrap(),
            lock,
            "{args:?} must leave yarn.lock byte-identical"
        );
    }

    let mut legacy = String::from("# yarn lockfile v1\n\n\n");
    for name in bindings {
        let pkg = format!("@esbuild/{name}");
        legacy.push_str(&format!(
            "\"{pkg}@0.21.5\":\n  version \"0.21.5\"\n  resolved \"https://registry.yarnpkg.com/{pkg}/-/{name}-0.21.5.tgz#{}\"\n\n",
            dist(&pkg, "shasum")
        ));
    }
    legacy.push_str(&format!(
        "esbuild@0.21.5:\n  version \"0.21.5\"\n  resolved \"https://registry.yarnpkg.com/esbuild/-/esbuild-0.21.5.tgz#{}\"\n  optionalDependencies:\n",
        dist("esbuild", "shasum")
    ));
    for name in bindings {
        legacy.push_str(&format!("    \"@esbuild/{name}\" \"0.21.5\"\n"));
    }
    let dir = pm_tmpdir("yarn-classic-sha1");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"yarn-classic-sha1","private":true,"dependencies":{"esbuild":"0.21.5"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("yarn.lock"), &legacy).unwrap();
    let (data, cache) = (pm_tmpdir("xdg-data"), pm_tmpdir("xdg-cache"));
    let install = |args: &[&str]| {
        let mut cmd = scratch::nub();
        cmd.args(args)
            .current_dir(&dir)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache);
        apply_test_registry(&mut cmd, &dir);
        cmd.output().expect("failed to spawn nub")
    };
    let offline = [
        "install",
        "--ignore-scripts",
        "--offline",
        "--frozen-lockfile",
    ];
    for (step, args) in [&["install", "--ignore-scripts"][..], &offline[..]]
        .into_iter()
        .enumerate()
    {
        if step == 1 {
            assert!(
                retarget_cached_os(&cache, &format!("@esbuild/{host}")) > 0,
                "the cached packument for @esbuild/{host} must be found under {cache:?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir.join("node_modules"));
        let out = install(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{args:?} from a sha1 yarn.lock failed: {stderr}"
        );
        assert!(
            !stderr.contains("SKIPPED_OPTIONAL_OFFLINE"),
            "{args:?} must find the stored binding: {stderr}"
        );
        let store = dir.join("node_modules/.store");
        for name in bindings {
            let installed = store.join(format!("@esbuild+{name}@0.21.5")).exists();
            assert_eq!(
                installed,
                name == host,
                "{args:?}: @esbuild/{name} installed={installed} on host binding {host}"
            );
        }
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("yarn.lock")).unwrap(),
        legacy,
        "a sha1 yarn.lock must stay byte-identical"
    );
}

/// Rewrite every cached packument version of `name` under `dir` to claim
/// `os: ["aix"]`, returning how many versions were changed.
fn retarget_cached_os(dir: &Path, name: &str) -> usize {
    fn walk(value: &mut serde_json::Value, name: &str) -> usize {
        match value {
            serde_json::Value::Object(map) => {
                let mut n = 0;
                if map.get("name").and_then(|v| v.as_str()) == Some(name) && map.contains_key("os")
                {
                    map.insert("os".into(), serde_json::json!(["aix"]));
                    n += 1;
                }
                n + map.values_mut().map(|v| walk(v, name)).sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter_mut().map(|v| walk(v, name)).sum(),
            _ => 0,
        }
    }
    let mut changed = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            changed += retarget_cached_os(&path, name);
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let n = walk(&mut doc, name);
        if n > 0 {
            // A manifest linked out of the store shares the store's inode.
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();
            changed += n;
        }
    }
    changed
}

/// The file a lockfile of `kind` lives in, and the one the kind's own package
/// manager wrote for `peer-lockfiles/package.json`. Exhaustive, so a new kind
/// has to bring its lockfile to the test below.
fn peer_lockfile(kind: aube_lockfile::LockfileKind) -> (&'static str, &'static str) {
    use aube_lockfile::LockfileKind;
    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../../../tests/fixtures/peer-lockfiles/", $name))
        };
    }
    match kind {
        LockfileKind::Aube => ("nub.lock", fixture!("pnpm-lock.yaml")),
        LockfileKind::Pnpm => ("pnpm-lock.yaml", fixture!("pnpm-lock.yaml")),
        LockfileKind::Npm => ("package-lock.json", fixture!("package-lock.json")),
        LockfileKind::NpmShrinkwrap => ("npm-shrinkwrap.json", fixture!("package-lock.json")),
        LockfileKind::Yarn => ("yarn.lock", fixture!("yarn-classic.lock")),
        LockfileKind::YarnBerry => ("yarn.lock", fixture!("yarn-berry.lock")),
        LockfileKind::Bun => ("bun.lock", fixture!("bun.lock")),
    }
}

/// `react-dom` finds its peer `react` whatever lockfile the project has,
/// under both layouts, after a `prune`, and after a conversion to
/// `pnpm-lock.yaml`. Each format records peers differently (yarn v1 not at
/// all), and a format left out of the peer pass installs cleanly and fails at
/// `require`.
#[test]
fn every_lockfile_kind_links_peers_under_every_layout_and_after_import() {
    use aube_lockfile::LockfileKind;
    let Some(registry) = registry_or_skip() else {
        return;
    };
    let loads_peer = |dir: &Path, what: &str| {
        let out = scratch::command("node")
            .args(["-e", "require('react-dom/server')"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{what}: react-dom must find react: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    for kind in LockfileKind::ALL {
        let (file, lock) = peer_lockfile(kind);
        let lock = lock
            .replace("https://registry.npmjs.org", &registry)
            .replace("https://registry.yarnpkg.com", &registry);
        let project = |tag: &str| {
            let dir = pm_tmpdir(tag);
            std::fs::write(
                dir.join("package.json"),
                r#"{"name":"root","version":"1.0.0","private":true,"dependencies":{"react":"18.3.1","react-dom":"18.3.1"}}"#,
            )
            .unwrap();
            if kind == LockfileKind::YarnBerry {
                std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
            }
            std::fs::write(dir.join(file), &lock).unwrap();
            dir
        };
        let install = ["install", "--ignore-scripts", "--frozen-lockfile"];
        for layout in ["isolated", "hoisted"] {
            let dir = project("peer-layout");
            let args = [&install[..], &["--node-linker", layout]].concat();
            let (_, stderr, code) = run_install(&dir, &args);
            assert_eq!(code, 0, "{kind:?} {layout} install failed: {stderr}");
            loads_peer(&dir, &format!("{kind:?} under {layout}"));
            let (_, stderr, code) = run_install(&dir, &["prune"]);
            assert_eq!(code, 0, "{kind:?} {layout} prune failed: {stderr}");
            loads_peer(&dir, &format!("{kind:?} under {layout} after a prune"));
        }
        if matches!(kind, LockfileKind::Aube | LockfileKind::Pnpm) {
            continue;
        }
        let dir = project("peer-import");
        let (_, stderr, code) = run_install(&dir, &["import"]);
        assert_eq!(code, 0, "{kind:?} import failed: {stderr}");
        std::fs::remove_file(dir.join(file)).unwrap();
        let (_, stderr, code) = run_install(&dir, &install);
        assert_eq!(code, 0, "{kind:?} imported install failed: {stderr}");
        loads_peer(&dir, &format!("{kind:?} imported to pnpm-lock.yaml"));
    }
}

/// A workspace member can be what a dependency's peer resolves to. A yarn
/// lockfile holds no package for the member, only the member's own manifest
/// does, so `react-dom` has to be linked to its directory.
#[test]
fn a_workspace_member_provides_a_peer_from_a_yarn_lockfile() {
    use aube_lockfile::LockfileKind;
    let Some(registry) = registry_or_skip() else {
        return;
    };
    for kind in [LockfileKind::Yarn, LockfileKind::YarnBerry] {
        let (file, lock) = peer_lockfile(kind);
        // The member stands in for the registry's react.
        let lock = lock
            .split("\n\n")
            .filter(|block| {
                !block
                    .trim_start()
                    .trim_start_matches('"')
                    .starts_with("react@")
            })
            .collect::<Vec<_>>()
            .join("\n\n")
            .replace("https://registry.yarnpkg.com", &registry);
        for layout in ["isolated", "hoisted"] {
            let dir = pm_tmpdir("peer-member");
            let write = |path: &str, text: &str| {
                let path = dir.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            };
            write(
                "package.json",
                r#"{"name":"root","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#,
            );
            write(
                "packages/react/package.json",
                r#"{"name":"react","version":"18.3.1","main":"index.js"}"#,
            );
            write("packages/react/index.js", "module.exports = 'member';");
            write(
                "packages/app/package.json",
                r#"{"name":"app","version":"1.0.0","dependencies":{"react":"18.3.1","react-dom":"18.3.1"}}"#,
            );
            write(file, &lock);
            if kind == LockfileKind::YarnBerry {
                write(".yarnrc.yml", "nodeLinker: node-modules\n");
            }
            let (_, stderr, code) = run_install(
                &dir,
                &["install", "--ignore-scripts", "--node-linker", layout],
            );
            assert_eq!(code, 0, "{kind:?} {layout} install failed: {stderr}");
            let out = scratch::command("node")
                .args([
                    "-p",
                    "require(require.resolve('react', { paths: [require.resolve('react-dom')] }))",
                ])
                .current_dir(dir.join("packages/app"))
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "member",
                "{kind:?} {layout}: react-dom must load the member: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

/// An upgrade leaves the lockfile alone, so a tree an older version linked
/// without its peers looks up to date. The next install links it again, once;
/// until then `prune`, which can't match its directories, leaves it alone. A
/// pnpm lockfile records which copy of each peer a package gets, so its tree
/// changed only in the shared store, where optional peers it leaves unresolved
/// are now linked.
#[test]
fn a_tree_linked_by_an_older_version_is_linked_again() {
    use aube_lockfile::LockfileKind;
    let Some(registry) = registry_or_skip() else {
        return;
    };
    for (kind, relinks) in [
        (LockfileKind::Yarn, true),
        (LockfileKind::YarnBerry, true),
        (LockfileKind::Npm, true),
        (LockfileKind::Bun, true),
        (LockfileKind::Pnpm, false),
    ] {
        let (file, lock) = peer_lockfile(kind);
        let dir = pm_tmpdir("peer-upgrade");
        let (data, cache) = (pm_tmpdir("xdg-data"), pm_tmpdir("xdg-cache"));
        let run = |args: &[&str]| run_install_in_store(&dir, &data, &cache, args);
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"root","version":"1.0.0","private":true,"dependencies":{"react":"18.3.1","react-dom":"18.3.1"}}"#,
        )
        .unwrap();
        if kind == LockfileKind::YarnBerry {
            std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        }
        let lock = lock
            .replace("https://registry.npmjs.org", &registry)
            .replace("https://registry.yarnpkg.com", &registry);
        std::fs::write(dir.join(file), lock).unwrap();
        // Not `--ignore-scripts`, which records no build state, so the
        // next install always runs.
        let install = ["install"];
        let (stderr, code) = run(&install);
        assert_eq!(code, 0, "{kind:?} install failed: {stderr}");
        // A package in the shared store gains its unresolved optional peers.
        let shared_store = std::fs::symlink_metadata(dir.join("node_modules/.store/react@18.3.1"))
            .is_ok_and(|meta| meta.file_type().is_symlink());
        let relinks = relinks || shared_store;

        // The state an older version wrote has no revision.
        fn forget(json: &mut serde_json::Value) -> bool {
            match json {
                serde_json::Value::Object(fields) => {
                    let found = fields.remove("links_revision").is_some();
                    fields
                        .values_mut()
                        .fold(found, |found, json| forget(json) || found)
                }
                _ => false,
            }
        }
        // Each state file that records one, with its text without it.
        let revised = || {
            let mut files = Vec::new();
            for entry in std::fs::read_dir(dir.join("node_modules/.store/.nub-state"))
                .unwrap()
                .flatten()
            {
                if let Ok(text) = std::fs::read_to_string(entry.path())
                    && let Ok(mut json) = serde_json::from_str(&text)
                    && forget(&mut json)
                {
                    files.push((entry.path(), json.to_string()));
                }
            }
            files
        };
        let states = revised();
        assert!(
            !states.is_empty(),
            "{kind:?}: the state must record the revision"
        );
        for (path, text) in states {
            std::fs::write(path, text).unwrap();
        }
        assert!(revised().is_empty(), "{kind:?}: the revision must be gone");

        let (stderr, code) = run(&["prune"]);
        assert_eq!(
            code != 0,
            relinks,
            "{kind:?} prune of the older tree: {stderr}"
        );
        assert!(
            dir.join("node_modules/.store/react-dom@18.3.1_react@18.3.1/node_modules/react-dom/package.json")
                .exists(),
            "{kind:?}: prune must not remove react-dom: {stderr}"
        );
        // Only an install that linked writes the state.
        let (stderr, code) = run(&install);
        assert_eq!(
            code, 0,
            "{kind:?} install over the older tree failed: {stderr}"
        );
        let relinked = revised();
        assert_eq!(
            !relinked.is_empty(),
            relinks,
            "{kind:?} install over the older tree: {stderr}"
        );
        // The warm path names what it found changed; a hit says nothing.
        let settled = |after: &str| {
            let mut cmd = scratch::nub();
            cmd.args(install)
                .current_dir(&dir)
                .env("XDG_DATA_HOME", &data)
                .env("XDG_CACHE_HOME", &cache)
                .env("RUST_LOG", "debug");
            apply_test_registry(&mut cmd, &dir);
            let out = cmd.output().expect("failed to spawn nub");
            let stderr = String::from_utf8_lossy(&out.stderr);
            let miss = stderr.lines().find(|line| line.contains("warm path miss"));
            assert!(
                out.status.success() && miss.is_none(),
                "{kind:?}: an install after {after} must have nothing to do: {}",
                miss.unwrap_or(&stderr)
            );
        };
        settled("the relink");
        let (stderr, code) = run(&["prune"]);
        assert_eq!(
            code, 0,
            "{kind:?} prune of the relinked tree failed: {stderr}"
        );
        settled("a prune");
    }
}
