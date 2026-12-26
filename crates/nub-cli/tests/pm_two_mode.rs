//! The two-mode model, behaviorally, through the binary: `pm use nub`'s
//! offline migration invariants, the role-first lifecycle UA, and the
//! nub-identity config gating (stray-yaml warning). All rows run OFFLINE —
//! `pm use nub` never touches a registry by design, the install rows use
//! empty-dependency manifests, and every project points its registry at a
//! dead port so accidental network fails loudly. The online halves (real
//! pnpm judging the reversed state) live in tests/aube-conformance (the
//! `nub` format leg) and tests/brand-sweep.

mod scratch;

use std::path::{Path, PathBuf};

fn project(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-two-mode-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".npmrc"), "registry=http://127.0.0.1:1/\n").unwrap();
    for (name, body) in files {
        std::fs::write(dir.join(name), body).unwrap();
    }
    dir
}

fn run(dir: &Path, args: &[&str]) -> (String, String, i32) {
    let out = scratch::nub()
        .args(args)
        .current_dir(dir)
        // Fixtures pin a differing `nub@<v>` to exercise nub identity, not the
        // self-shim — opt out so a PM verb doesn't try to provision that nub.
        .env("NUB_SELF_SHIM", "0")
        .output()
        .expect("failed to spawn nub");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

const EMPTY_LOCK: &str = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n";

/// `pm use nub` on a single-package pnpm project carrying a catalog: the
/// whole switch is offline, the yaml dies, the catalog lands as a
/// packages-less `workspaces` object (the Bun shape), settings land in
/// `.npmrc`, and the lockfile is renamed byte-identically. Rerunning is a
/// no-op (idempotence is the contract).
#[test]
fn use_nub_migrates_a_single_package_catalog_project_offline_and_idempotently() {
    let dir = project(
        "use-nub",
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","packageManager":"pnpm@10.0.0"}"#,
            ),
            ("pnpm-lock.yaml", EMPTY_LOCK),
            (
                "pnpm-workspace.yaml",
                "catalog:\n  left-pad: 1.3.0\nminimumReleaseAge: 1440\nproduction: true\n",
            ),
        ],
    );
    let (stdout, stderr, code) = run(&dir, &["pm", "use", "nub"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    // Zero pnpm-named files; nub.lock carries the exact prior bytes.
    assert!(!dir.join("pnpm-workspace.yaml").exists(), "{stdout}");
    assert!(!dir.join("pnpm-lock.yaml").exists(), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(dir.join("nub.lock")).unwrap(),
        EMPTY_LOCK,
        "the rename must be byte-identical"
    );

    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    // Bare `pm use nub` is the non-locking switch: the incumbent pnpm@ pin is
    // cleared and only the devEngines caret range is written — never a hard
    // `packageManager: nub@<v>` pin (that is `pm use nub@<exact>`'s opt-in).
    assert!(
        manifest.get("packageManager").is_none(),
        "bare pm use nub writes no exact packageManager pin: {manifest}"
    );
    assert_eq!(manifest["devEngines"]["packageManager"]["name"], "nub");
    assert_eq!(manifest["devEngines"]["packageManager"]["onFail"], "ignore");
    assert_eq!(
        manifest["devEngines"]["packageManager"]["version"],
        format!("^{}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        manifest["workspaces"]["catalog"]["left-pad"], "1.3.0",
        "single-package catalogs land as a packages-less workspaces object"
    );
    assert!(
        manifest["workspaces"].get("packages").is_none(),
        "no packages key must be invented for a single-package repo"
    );

    let npmrc = std::fs::read_to_string(dir.join(".npmrc")).unwrap();
    assert!(
        npmrc.contains("minimum-release-age=1440"),
        "settings must land in .npmrc: {npmrc}"
    );
    assert!(
        stdout.contains("production"),
        "the warn tail must name the transient key loudly: {stdout}"
    );
    // The corepack line is gated to the exact-pin path; the pnpm-refuses line is
    // the always-present consequence for the bare switch.
    assert!(
        stdout.contains("nub pm use pnpm") && !stdout.contains("corepack"),
        "bare switch carries the consequences block without the corepack (exact-pin) line: {stdout}"
    );

    // Idempotent rerun: same identity, lockfile kept, nothing new to migrate.
    let (stdout2, stderr2, code2) = run(&dir, &["pm", "use", "nub"]);
    assert_eq!(code2, 0, "stdout: {stdout2}\nstderr: {stderr2}");
    assert!(
        stdout2.contains("nub.lock: kept"),
        "rerun must keep, not re-convert: {stdout2}"
    );
}

/// From 10.6 on pnpm reads a setting from the yaml over `.npmrc`, so the yaml's value is
/// the one that moves. Nub took the layout from `.npmrc`.
#[test]
fn use_nub_takes_the_value_that_counted() {
    for (pnpm, age) in [("10.34.4", "1440"), ("10.4.1", "5")] {
        let manifest =
            format!(r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@{pnpm}"}}"#);
        let dir = project(
            "use-nub-both",
            &[
                ("package.json", &manifest),
                ("pnpm-lock.yaml", EMPTY_LOCK),
                (
                    "pnpm-workspace.yaml",
                    "minimumReleaseAge: 1440\nnodeLinker: hoisted\n",
                ),
                (".npmrc", "minimum-release-age=5\nnode-linker=isolated\n"),
            ],
        );
        let (stdout, stderr, code) = run(&dir, &["pm", "use", "nub"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(
            std::fs::read_to_string(dir.join(".npmrc")).unwrap(),
            format!("minimum-release-age={age}\nnode-linker=isolated\n"),
            "pnpm {pnpm}: {stdout}"
        );
    }
}

/// Only Yarn reads catalogs from `.yarnrc.yml`, so the switch moves them. A
/// project that switched before it did has them there still: its install takes
/// what it needs from the file and says so, and the switch run again adds what
/// `package.json` lacks.
#[test]
fn use_nub_moves_the_catalogs_out_of_yarnrc() {
    let yarnrc = "# flat\nnodeLinker: node-modules\ncatalog:\n  left-pad: 1.3.0\n  \
                  is-odd: 3.0.1\ncatalogs:\n  old:\n    left-pad: 1.2.0\n";
    for (manager, workspaces, moved) in [
        (
            "yarn@4.10.0",
            r#"["packages/*"]"#,
            serde_json::json!({
                "packages": ["packages/*"],
                "catalog": { "left-pad": "1.3.0", "is-odd": "3.0.1" },
                "catalogs": { "old": { "left-pad": "1.2.0" } },
            }),
        ),
        (
            "nub@0.1.0",
            r#"{ "catalog": { "is-odd": "2.0.0" } }"#,
            serde_json::json!({
                "catalog": { "is-odd": "2.0.0", "left-pad": "1.3.0" },
                "catalogs": { "old": { "left-pad": "1.2.0" } },
            }),
        ),
    ] {
        let manifest = format!(
            r#"{{"name":"app","version":"1.0.0","packageManager":"{manager}","workspaces":{workspaces},"dependencies":{{"left-pad":"catalog:"}}}}"#
        );
        let files = [("package.json", manifest.as_str()), (".yarnrc.yml", yarnrc)];
        let dir = project("yarn-catalogs", &files);
        let read = |file: &str| std::fs::read_to_string(dir.join(file)).unwrap();
        if manager.starts_with("nub") {
            // The registry is a dead port, so the entry is found and the install
            // still fails.
            let (_, stderr, code) = run(&dir, &["install"]);
            assert_ne!(code, 0, "{stderr}");
            assert!(!stderr.contains("CATALOG_ENTRY"), "{stderr}");
            let warning = ".yarnrc.yml has catalog entries, which only Yarn reads.";
            assert_eq!(stderr.matches(warning).count(), 1, "{stderr}");
        }
        let (stdout, stderr, code) = run(&dir, &["pm", "use", "nub"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains(".yarnrc.yml: catalogs moved"), "{stdout}");
        let manifest: serde_json::Value = serde_json::from_str(&read("package.json")).unwrap();
        assert_eq!(manifest["workspaces"], moved, "{manager}");
        assert_eq!(read(".yarnrc.yml"), "# flat\nnodeLinker: node-modules\n");
    }
}

/// Crash-recovery for the one half-migrated window `use nub` can be killed in:
/// the manifest edit (atomic — devEngines range written, the yaml's catalog
/// already copied into `workspaces`, the `pnpm` namespace dropped) and the
/// lockfile rename both completed, but the process died BEFORE the final
/// `pnpm-workspace.yaml` deletion. The project then declares nub identity yet
/// still carries the stray yaml. The recovery contract is re-run idempotence,
/// not atomicity: a second `use nub` reads the leftover yaml, re-derives the
/// (already-present) migration, deletes the yaml, and lands in clean nub
/// identity with the catalog data intact — never silently dropped. We build
/// the half-state directly rather than racing a real SIGKILL (the command is
/// too fast to interrupt mid-write reliably).
#[test]
fn use_nub_recovers_from_a_crash_before_the_yaml_deletion() {
    let dir = project(
        "use-nub-halfstate",
        &[
            // Manifest as the atomic (bare) edit would have left it: nub identity
            // via the devEngines range (no exact packageManager), catalog migrated
            // into the workspaces object, no pnpm namespace.
            (
                "package.json",
                &format!(
                    r#"{{"name":"app","version":"1.0.0",{}}}"#,
                    r#""devEngines":{"packageManager":{"name":"nub","version":"^0.0.0","onFail":"warn"}},"workspaces":{"catalog":{"left-pad":"1.3.0"}}"#
                ),
            ),
            // The rename already happened: nub.lock present, no pnpm-lock.yaml.
            ("nub.lock", EMPTY_LOCK),
            // The leftover the crash never got to delete — still carrying the
            // catalog that the atomic manifest edit already preserved.
            ("pnpm-workspace.yaml", "catalog:\n  left-pad: 1.3.0\n"),
        ],
    );

    let (stdout, stderr, code) = run(&dir, &["pm", "use", "nub"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    // The leftover yaml is gone; nub.lock is kept (not re-renamed); the
    // project is now in clean, fully-migrated nub identity.
    assert!(
        !dir.join("pnpm-workspace.yaml").exists(),
        "the recovery run must delete the stray yaml: {stdout}"
    );
    assert!(
        dir.join("nub.lock").is_file() && !dir.join("pnpm-lock.yaml").exists(),
        "nub.lock stays the lockfile, untouched: {stdout}"
    );

    // The migrated data survived the half-state — never silently dropped.
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert!(
        manifest.get("packageManager").is_none(),
        "bare use nub leaves no exact packageManager pin after recovery: {manifest}"
    );
    assert_eq!(
        manifest["devEngines"]["packageManager"]["version"],
        format!("^{}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        manifest["workspaces"]["catalog"]["left-pad"], "1.3.0",
        "the catalog must remain in the manifest after recovery"
    );
    assert!(
        manifest.get("pnpm").is_none(),
        "the pnpm namespace stays removed"
    );
}

/// Plain `dependenciesMeta.injected` deps no longer block the switch: the
/// engine materializes the hard-copy peer closure on install under nub
/// identity exactly as it did under pnpm, so migrating does not change install
/// semantics. The migration completes and the dependenciesMeta is preserved
/// byte-for-byte in the manifest.
#[test]
fn use_nub_migrates_with_injected_deps_and_preserves_meta() {
    let dir = project(
        "injected",
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","packageManager":"pnpm@10.0.0","dependenciesMeta":{"sibling":{"injected":true}}}"#,
            ),
            ("pnpm-lock.yaml", EMPTY_LOCK),
            ("pnpm-workspace.yaml", "packages:\n  - \"packages/*\"\n"),
        ],
    );
    let (stdout, stderr, code) = run(&dir, &["pm", "use", "nub"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    // The switch completed: yaml renamed, identity flipped, pnpm namespace gone.
    assert!(
        dir.join("nub.lock").is_file()
            && !dir.join("pnpm-lock.yaml").exists()
            && !dir.join("pnpm-workspace.yaml").exists(),
        "the migration must complete the lockfile rename + yaml deletion: {stdout}"
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert!(
        manifest.get("packageManager").is_none(),
        "bare pm use nub writes no exact packageManager pin: {manifest}"
    );
    assert_eq!(
        manifest["devEngines"]["packageManager"]["version"],
        format!("^{}", env!("CARGO_PKG_VERSION"))
    );
    // The injected dependenciesMeta survives untouched — the install path honors it.
    assert_eq!(
        manifest["dependenciesMeta"]["sibling"]["injected"], true,
        "dependenciesMeta.injected must be preserved through the migration: {manifest}"
    );
}

/// Under nub identity a stray pnpm-workspace.yaml is ignore-with-warning:
/// exactly one warning naming it unread plus the remedies, and the install
/// proceeds against nub.lock.
#[test]
fn stray_workspace_yaml_under_nub_identity_warns_once_and_install_proceeds() {
    let dir = project(
        "stray-yaml",
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","packageManager":"nub@0.0.1"}"#,
            ),
            ("nub.lock", EMPTY_LOCK),
            ("pnpm-workspace.yaml", "nodeLinker: hoisted\n"),
        ],
    );
    let (stdout, stderr, code) = run(&dir, &["install"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stderr
            .matches("pnpm-workspace.yaml is not read under nub identity")
            .count(),
        1,
        "exactly one warning: {stderr}"
    );
    assert!(
        stderr.contains("nub pm use pnpm") && stderr.contains("nub pm use nub"),
        "the warning must carry both remedies: {stderr}"
    );
    assert!(
        dir.join("nub.lock").is_file() && !dir.join("pnpm-lock.yaml").exists(),
        "nub.lock stays the lockfile"
    );
}

/// The role-first lifecycle UA, observed by a real root postinstall: a
/// pnpm-declared project is served pnpm-first at the PINNED version with the
/// nub token second; a nub-identity project is nub-first in the runner
/// dialect. (The fresh + engine-parity cases live in tests/brand-sweep and
/// the pm_engine unit tests.)
#[test]
fn lifecycle_ua_is_pnpm_first_in_compat_and_nub_first_under_nub_identity() {
    let postinstall = r#""scripts":{"postinstall":"node -e \"require('fs').writeFileSync('ua.txt', process.env.npm_config_user_agent||'')\""}"#;

    let dir = project(
        "ua-compat",
        &[(
            "package.json",
            &format!(
                r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@9.9.9",{postinstall}}}"#
            ),
        )],
    );
    let (stdout, stderr, code) = run(&dir, &["install"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let ua = std::fs::read_to_string(dir.join("ua.txt")).expect("postinstall must run");
    assert!(
        ua.starts_with(&format!(
            "pnpm/9.9.9 nub/{} node/v",
            env!("CARGO_PKG_VERSION")
        )),
        "compat UA must be pnpm-first at the pinned version, nub second: {ua}"
    );

    let dir = project(
        "ua-nub",
        &[
            (
                "package.json",
                &format!(
                    r#"{{"name":"app","version":"1.0.0","packageManager":"nub@0.0.1",{postinstall}}}"#
                ),
            ),
            ("nub.lock", EMPTY_LOCK),
        ],
    );
    let (stdout, stderr, code) = run(&dir, &["install"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let ua = std::fs::read_to_string(dir.join("ua.txt")).expect("postinstall must run");
    assert!(
        ua.starts_with(&format!("nub/{} npm/? node/v", env!("CARGO_PKG_VERSION"))),
        "nub-identity UA must be nub-first in the runner dialect: {ua}"
    );
}

/// An empty-dependency, in-sync npm v3 package-lock — converts to nub.lock
/// offline (no graph to fetch), exercising the npm→nub `Convert` path.
const EMPTY_NPM_LOCK: &str = r#"{
  "name": "app",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": { "": { "name": "app", "version": "1.0.0" } }
}
"#;

/// The phantom-dependency layout-change warning (writeup §6): switching a
/// project FROM a hoisting PM (npm/yarn — flat node_modules) to nub's isolated
/// layout can break undeclared imports, so `pm use nub` warns. The warning is
/// gated to npm/yarn only — pnpm/bun are already isolated, and a fresh project
/// has no incumbent layout to change. stderr is a pipe here, so the text is
/// plain (no ANSI), matching a NO_COLOR / non-terminal shell.
#[test]
fn use_nub_warns_about_phantom_deps_only_when_leaving_a_hoisting_pm() {
    let pkg = r#"{"name":"app","version":"1.0.0"}"#;

    // npm incumbent → the layout-change warning fires.
    let npm = project(
        "phantom-npm",
        &[("package.json", pkg), ("package-lock.json", EMPTY_NPM_LOCK)],
    );
    let (stdout, stderr, code) = run(&npm, &["pm", "use", "nub"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("isolated node_modules")
            && stderr.contains("phantom dependencies")
            && stderr.contains("npm and yarn"),
        "npm→nub must warn that the isolated layout can break phantom deps: {stderr}"
    );

    // pnpm incumbent → already isolated, no phantom warning.
    let pnpm = project(
        "phantom-pnpm",
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","packageManager":"pnpm@10.0.0"}"#,
            ),
            ("pnpm-lock.yaml", EMPTY_LOCK),
        ],
    );
    let (stdout, stderr, code) = run(&pnpm, &["pm", "use", "nub"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stderr.contains("phantom dependencies"),
        "pnpm is already non-hoisting — no phantom-deps warning: {stderr}"
    );

    // Fresh project (no lockfile) → no incumbent layout, no warning.
    let fresh = project("phantom-fresh", &[("package.json", pkg)]);
    let (stdout, stderr, code) = run(&fresh, &["pm", "use", "nub"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stderr.contains("phantom dependencies"),
        "a fresh project has no incumbent layout — no phantom-deps warning: {stderr}"
    );
}

/// A `.pnpmfile.cjs` is pnpm-proprietary AND shapes resolution (its
/// hooks rewrite the dep graph), so under a non-pnpm incumbent it's
/// another tool's config and must not be honored. A `preResolution` hook
/// writes a marker file when it runs — the cleanest cross-tool "did the
/// hook fire?" signal. `--no-frozen-lockfile` keeps the rows on the
/// resolve path, which is where every hook runs; `preResolution` alone
/// now also fires on an already-current install, so what these rows
/// isolate is the incumbent gate, not the install path.
///
/// nub identity: the cwd-default `.pnpmfile` is gated off silently. Unlike
/// `pnpm-workspace.yaml`, this stray pnpm-named file intentionally gets no
/// warning under nub identity.
#[test]
fn pnpmfile_ignored_silently_under_nub_identity() {
    let hook = r#"module.exports = { hooks: { preResolution(ctx) { require('fs').writeFileSync('hook-ran.txt', 'yes'); return ctx; } } };"#;
    let dir = project(
        "pnpmfile-nub",
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","packageManager":"nub@0.0.1"}"#,
            ),
            ("nub.lock", EMPTY_LOCK),
            (".pnpmfile.cjs", hook),
        ],
    );
    let (stdout, stderr, code) = run(&dir, &["install", "--no-frozen-lockfile"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !dir.join("hook-ran.txt").exists(),
        "the cwd-default .pnpmfile must NOT run under nub identity: {stderr}"
    );
    assert!(
        !stderr.contains(".pnpmfile") && !stderr.contains("pnpmfile"),
        "nub identity must not warn about the default .pnpmfile: {stderr}"
    );
}

/// npm incumbent: the cwd-default `.pnpmfile` is gated off — the hook
/// never runs and exactly one dim warning names the file + the incumbent.
#[test]
fn pnpmfile_ignored_under_npm_incumbent_with_one_warning() {
    let hook = r#"module.exports = { hooks: { preResolution(ctx) { require('fs').writeFileSync('hook-ran.txt', 'yes'); return ctx; } } };"#;
    let dir = project(
        "pnpmfile-npm",
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","packageManager":"npm@10.0.0"}"#,
            ),
            (
                "package-lock.json",
                r#"{"name":"app","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"app","version":"1.0.0"}}}"#,
            ),
            (".pnpmfile.cjs", hook),
        ],
    );
    let (stdout, stderr, code) = run(&dir, &["install", "--no-frozen-lockfile"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !dir.join("hook-ran.txt").exists(),
        "the cwd-default .pnpmfile must NOT run under an npm incumbent: {stderr}"
    );
    assert_eq!(
        stderr.matches(".pnpmfile.cjs` ignored").count(),
        1,
        "exactly one ignore warning naming the file: {stderr}"
    );
    assert!(
        stderr.contains("this project uses npm")
            && stderr.contains("--pnpmfile")
            && stderr.contains("nub pm use pnpm"),
        "the warning names the incumbent and both escape hatches: {stderr}"
    );
}

/// pnpm incumbent: the cwd-default `.pnpmfile` is honored exactly as
/// upstream — the hook runs and there is no ignore warning. This is the
/// pnpm "special relationship": its proprietary config stays live when
/// pnpm is the incumbent.
#[test]
fn pnpmfile_honored_under_pnpm_incumbent_without_warning() {
    let hook = r#"module.exports = { hooks: { preResolution(ctx) { require('fs').writeFileSync('hook-ran.txt', 'yes'); return ctx; } } };"#;
    let dir = project(
        "pnpmfile-pnpm",
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","packageManager":"pnpm@9.9.9"}"#,
            ),
            ("pnpm-lock.yaml", EMPTY_LOCK),
            (".pnpmfile.cjs", hook),
        ],
    );
    let (stdout, stderr, code) = run(&dir, &["install", "--no-frozen-lockfile"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        dir.join("hook-ran.txt").is_file(),
        "the cwd-default .pnpmfile must run under a pnpm incumbent: {stderr}"
    );
    assert_eq!(
        stderr.matches("ignored").count(),
        0,
        "no ignore warning when pnpm is the incumbent: {stderr}"
    );
}

/// pnpm 10 and 11 name a project's pnpmfiles with the `pnpmfile` setting,
/// which replaces the default, run `globalPnpmfile` first, and run none
/// under `ignorePnpmfile` unless `--ignore-pnpmfile=false` says otherwise.
/// `--ignore-pnpmfile` outranks `--pnpmfile` without refusing the pair.
/// pnpm 10 also reads all three from `.npmrc`; pnpm 11 reads settings from
/// YAML only. A named file that is missing fails the install.
#[test]
fn pnpmfile_settings_name_the_hooks_a_pnpm_project_runs() {
    let hook = |name: &str| {
        format!(
            r#"module.exports = {{ hooks: {{ preResolution(ctx) {{ require('fs').appendFileSync('ran.txt', '{name} '); return ctx; }} }} }};"#
        )
    };
    let manifest = |major: u32| {
        // pnpm takes them from the yaml from 10.6 on.
        let pnpm = if major == 10 { "10.34.9" } else { "11.0.0" };
        format!(r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@{pnpm}"}}"#)
    };
    let (default, a, b, g) = (hook("default"), hook("a"), hook("b"), hook("g"));
    let dir = project(
        "pnpmfile-settings",
        &[
            ("pnpm-lock.yaml", EMPTY_LOCK),
            (".pnpmfile.cjs", &default),
            ("a.cjs", &a),
            ("b.cjs", &b),
            ("g.cjs", &g),
        ],
    );
    let npmrc = std::fs::read_to_string(dir.join(".npmrc")).unwrap();
    let ran_with = |major: u32, yaml: Option<&str>, npmrc_extra: &str, flags: &[&str]| {
        std::fs::write(dir.join("package.json"), manifest(major)).unwrap();
        std::fs::write(dir.join(".npmrc"), format!("{npmrc}{npmrc_extra}")).unwrap();
        let _ = std::fs::remove_file(dir.join("pnpm-workspace.yaml"));
        if let Some(yaml) = yaml {
            std::fs::write(dir.join("pnpm-workspace.yaml"), yaml).unwrap();
        }
        let _ = std::fs::remove_file(dir.join("ran.txt"));
        let args = [&["install", "--no-frozen-lockfile"][..], flags].concat();
        let (stdout, stderr, code) = run(&dir, &args);
        let ran = std::fs::read_to_string(dir.join("ran.txt")).unwrap_or_default();
        (code, ran, format!("{stdout}{stderr}"))
    };
    let ran =
        |major: u32, yaml: Option<&str>, npmrc_extra: &str| ran_with(major, yaml, npmrc_extra, &[]);
    let yaml = "pnpmfile:\n  - a.cjs\n  - b.cjs\nglobalPnpmfile: g.cjs\n";
    for major in [10, 11] {
        let (code, order, out) = ran(major, Some(yaml), "");
        assert_eq!((code, order.as_str()), (0, "g a b "), "pnpm {major}: {out}");
    }
    let npmrc_names = "pnpmfile=b.cjs\nglobal-pnpmfile=g.cjs\n";
    let (code, order, out) = ran(10, None, npmrc_names);
    assert_eq!((code, order.as_str()), (0, "g b "), "pnpm 10 .npmrc: {out}");
    let (code, order, out) = ran(11, None, npmrc_names);
    assert_eq!(
        (code, order.as_str()),
        (0, "default "),
        "pnpm 11 .npmrc: {out}"
    );
    for (major, yaml, npmrc_extra, flags, want) in [
        (10, None, "ignore-pnpmfile=true\n", &[][..], ""),
        (
            10,
            None,
            "ignore-pnpmfile=true\n",
            &["--ignore-pnpmfile=false"][..],
            "default ",
        ),
        (11, None, "ignore-pnpmfile=true\n", &[][..], "default "),
        (11, Some("ignorePnpmfile: true\n"), "", &[][..], ""),
        (
            11,
            Some("ignorePnpmfile: true\n"),
            "",
            &["--ignore-pnpmfile=false"][..],
            "default ",
        ),
        (11, None, "", &["--ignore-pnpmfile"][..], ""),
        (
            10,
            None,
            "ignore-pnpmfile=true\n",
            &["--ignore-pnpmfile=false", "--pnpmfile", "a.cjs"][..],
            "a ",
        ),
        (
            11,
            Some("ignorePnpmfile: true\n"),
            "",
            &[
                "--ignore-pnpmfile=false",
                "--pnpmfile",
                "a.cjs",
                "--global-pnpmfile",
                "g.cjs",
            ][..],
            "g a ",
        ),
        (
            11,
            None,
            "",
            &[
                "--ignore-pnpmfile",
                "--pnpmfile",
                "a.cjs",
                "--global-pnpmfile",
                "g.cjs",
            ][..],
            "",
        ),
    ] {
        let (code, order, out) = ran_with(major, yaml, npmrc_extra, flags);
        assert_eq!(
            (code, order.as_str()),
            (0, want),
            "pnpm {major} {yaml:?} {npmrc_extra:?} {flags:?}: {out}"
        );
    }
    let (code, order, out) = ran(11, Some("pnpmfile: missing.cjs\n"), "");
    assert_ne!(code, 0, "{out}");
    assert_eq!(order, "", "{out}");
    // The diagnostic wraps at the terminal width, so match its parts.
    assert!(
        out.contains("PNPMFILE_NOT_FOUND") && out.contains("missing.cjs"),
        "{out}"
    );
}

/// A pnpm lockfile records the checksum of the pnpmfile hooks it was resolved
/// with. As in pnpm 10 and 11, a frozen install refuses one the hook files no
/// longer match, and a plain or `--lockfile-only` install resolves again and
/// records the new checksum. A file named twice is hashed once.
/// `--ignore-pnpmfile` leaves the recorded checksum standing under pnpm 11;
/// pnpm 10 compares it against none. A global pnpmfile's hooks alone record
/// the hash of no files.
#[test]
fn a_changed_pnpmfile_outdates_a_frozen_lockfile() {
    let hook = |tag: &str| {
        format!(
            "module.exports = {{ hooks: {{ readPackage(pkg) {{ return pkg; }} }} }}; // {tag}\n"
        )
    };
    let manifest = |major: u32| {
        format!(r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@{major}.0.0"}}"#)
    };
    let dir = project(
        "pnpmfile-checksum",
        &[
            ("package.json", &manifest(11)),
            ("pnpm-lock.yaml", EMPTY_LOCK),
            (".pnpmfile.cjs", &hook("v1")),
        ],
    );
    // Each run starts without node_modules, so none rides the warm path.
    let install = |args: &[&str]| {
        let _ = std::fs::remove_dir_all(dir.join("node_modules"));
        let (stdout, stderr, code) = run(&dir, &[&["install"][..], args].concat());
        (code, format!("{stdout}{stderr}"))
    };
    let recorded = || {
        std::fs::read_to_string(dir.join("pnpm-lock.yaml"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("pnpmfileChecksum: "))
            .map(str::to_string)
    };
    let refused = |(code, out): &(i32, String)| {
        *code != 0 && out.contains("OUTDATED_LOCKFILE") && out.contains("pnpmfile")
    };

    let run1 = install(&["--frozen-lockfile"]);
    assert!(
        refused(&run1),
        "a hook added after the lockfile: {}",
        run1.1
    );
    let (code, out) = install(&["--no-frozen-lockfile"]);
    assert_eq!(code, 0, "{out}");
    let first = recorded().expect("a plain install records the checksum");
    let (code, out) = install(&["--frozen-lockfile"]);
    assert_eq!(code, 0, "{out}");

    std::fs::write(dir.join(".pnpmfile.cjs"), hook("v2")).unwrap();
    let edited = install(&["--frozen-lockfile"]);
    assert!(refused(&edited), "an edited hook: {}", edited.1);
    let (code, out) = install(&["--lockfile-only"]);
    assert_eq!(code, 0, "{out}");
    assert_ne!(recorded(), Some(first), "--lockfile-only records the edit");

    std::fs::write(
        dir.join("pnpm-workspace.yaml"),
        "pnpmfile:\n  - .pnpmfile.cjs\n  - .pnpmfile.cjs\n",
    )
    .unwrap();
    let (code, out) = install(&["--frozen-lockfile"]);
    assert_eq!(code, 0, "a file named twice hashes as one: {out}");
    std::fs::remove_file(dir.join("pnpm-workspace.yaml")).unwrap();

    let (code, out) = install(&["--frozen-lockfile", "--ignore-pnpmfile"]);
    assert_eq!(code, 0, "pnpm 11 keeps the recorded checksum: {out}");
    std::fs::write(dir.join("package.json"), manifest(10)).unwrap();
    let ignored = install(&["--frozen-lockfile", "--ignore-pnpmfile"]);
    assert!(
        refused(&ignored),
        "pnpm 10 compares it against none: {}",
        ignored.1
    );

    std::fs::remove_file(dir.join(".pnpmfile.cjs")).unwrap();
    std::fs::write(dir.join("g.cjs"), hook("g")).unwrap();
    let (code, out) = install(&["--lockfile-only", "--global-pnpmfile", "g.cjs"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        recorded().as_deref(),
        Some("sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="),
        "a global pnpmfile's hooks alone record the hash of no files: {out}"
    );
    std::fs::write(dir.join("package.json"), manifest(9)).unwrap();
    let (code, out) = install(&["--lockfile-only", "--global-pnpmfile", "g.cjs"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(recorded(), None, "pnpm 9 records nothing for them: {out}");
}

/// A project pnpmfile that is also the global one: pnpm 10 loads it once, as
/// the global, and leaves it out of `pnpmfileChecksum`; pnpm 9 and 11 hash it.
#[test]
fn a_pnpmfile_named_as_the_global_too_is_hashed_as_each_major_does() {
    let manifest = |major: u32| {
        format!(r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@{major}.0.0"}}"#)
    };
    let dir = project(
        "pnpmfile-global-twice",
        &[
            ("pnpm-lock.yaml", EMPTY_LOCK),
            (
                ".pnpmfile.cjs",
                "module.exports = { hooks: { readPackage(pkg) { return pkg; } } };\n",
            ),
        ],
    );
    let recorded = |major: u32, flags: &[&str]| {
        std::fs::write(dir.join("package.json"), manifest(major)).unwrap();
        let args = [&["install", "--lockfile-only"][..], flags].concat();
        let (stdout, stderr, code) = run(&dir, &args);
        assert_eq!(code, 0, "pnpm {major} {flags:?}: {stdout}{stderr}");
        std::fs::read_to_string(dir.join("pnpm-lock.yaml"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("pnpmfileChecksum: "))
            .map(str::to_string)
    };
    let twice = ["--global-pnpmfile", ".pnpmfile.cjs"];
    let file_hash = recorded(11, &[]);
    assert!(file_hash.is_some());
    assert_eq!(recorded(11, &twice), file_hash, "pnpm 11 hashes the file");
    assert_eq!(
        recorded(10, &twice).as_deref(),
        Some("sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="),
        "pnpm 10 hashes no files"
    );
    let file_hash = recorded(9, &[]);
    assert_eq!(file_hash.as_ref().map(String::len), Some(26));
    assert_eq!(recorded(9, &twice), file_hash, "pnpm 9 hashes the file");
}

/// `nub pm pin` — the lightweight lock. It writes ONLY the two nub identity
/// fields (the exact corepack `packageManager: nub@<v>` pin that arms the
/// self-shim, plus the beside-it devEngines caret) and touches nothing else:
/// no lockfile, no pnpm-workspace.yaml, no settings migration, and — unlike the
/// heavier `pm use nub` switch — NOT a project's `pnpm.*` config. Bare pins the
/// running nub; an explicit exact version pins that and notes the delegation; a
/// range/tag is refused; a missing manifest bails; reruns are idempotent. All
/// offline — the pin never touches the network.
#[test]
fn pm_pin_locks_only_the_nub_identity_fields_offline() {
    let running = env!("CARGO_PKG_VERSION");
    let manifest = |d: &Path| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(d.join("package.json")).unwrap()).unwrap()
    };

    // A project carrying an unrelated pnpm.* config block: pin must NOT strip it
    // (the full `use nub` migration moves then removes it; pin leaves it alone).
    let dir = project(
        "pm-pin",
        &[(
            "package.json",
            r#"{"name":"app","version":"1.0.0","pnpm":{"overrides":{"left-pad":"1.3.0"}}}"#,
        )],
    );

    // (a) bare `nub pm pin` locks the running nub — both fields, nothing else.
    let (stdout, stderr, code) = run(&dir, &["pm", "pin"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let m = manifest(&dir);
    assert_eq!(m["packageManager"], format!("nub@{running}"));
    assert_eq!(m["devEngines"]["packageManager"]["name"], "nub");
    assert_eq!(
        m["devEngines"]["packageManager"]["version"],
        format!("^{running}")
    );
    assert_eq!(m["devEngines"]["packageManager"]["onFail"], "ignore");
    assert_eq!(
        m["pnpm"]["overrides"]["left-pad"], "1.3.0",
        "pin must not touch the pnpm.* config it does not migrate: {m}"
    );
    assert!(
        !stdout.contains("note:"),
        "pinning the running nub emits no delegation note: {stdout}"
    );

    // (e) idempotent rerun — same state, exit 0.
    let (stdout2, stderr2, code2) = run(&dir, &["pm", "pin"]);
    assert_eq!(code2, 0, "stdout: {stdout2}\nstderr: {stderr2}");
    assert_eq!(manifest(&dir)["packageManager"], format!("nub@{running}"));

    // (b) an explicit exact version (≠ running) pins THAT and announces the
    // delegation; the `nub@` prefix is forgiven (pin nub@<v> == pin <v>).
    let (stdout3, stderr3, code3) = run(&dir, &["pm", "pin", "nub@0.0.1"]);
    assert_eq!(code3, 0, "stdout: {stdout3}\nstderr: {stderr3}");
    let m3 = manifest(&dir);
    assert_eq!(m3["packageManager"], "nub@0.0.1");
    assert_eq!(m3["devEngines"]["packageManager"]["version"], "^0.0.1");
    assert!(
        stdout3.contains("note:") && stdout3.contains("0.0.1"),
        "a pin off the running version announces the provision+delegate: {stdout3}"
    );

    // (c) a range or dist-tag is refused — nub is the running binary, not a
    // registry package, so there is nothing to resolve a non-exact spec against.
    for bad in ["^1", "1.x", "next", "latest"] {
        let (o, e, c) = run(&dir, &["pm", "pin", bad]);
        assert_ne!(c, 0, "`pin {bad}` must fail: {o}\n{e}");
        assert!(
            e.contains("needs an exact version") && e.contains("running binary"),
            "`pin {bad}` must name the exact-version rule: {e}"
        );
    }
    // The failed pins wrote nothing — the last good pin still stands.
    assert_eq!(manifest(&dir)["packageManager"], "nub@0.0.1");

    // (d) no package.json → the write has no home, so it bails cleanly.
    let empty = project("pm-pin-nomanifest", &[]);
    let (o, e, c) = run(&empty, &["pm", "pin"]);
    assert_ne!(c, 0, "pin with no manifest must fail: {o}\n{e}");
    assert!(
        e.contains("no package.json found"),
        "the missing-manifest bail must name the cause: {e}"
    );
}
