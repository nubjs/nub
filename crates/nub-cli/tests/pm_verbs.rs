//! Behavioral coverage for the install family's registry verbs (`nub add`,
//! `rm`, `up`, `dlx`, `import`, `link`/`unlink`, the yarn write gate) through
//! the real binary — real fixtures, real lockfiles, real node_modules. The
//! wiring under test lives in `src/pm_engine/install_family.rs`; `install` /
//! `ci` have their own file (`install_engine.rs`).
//!
//! Registry tests whose packages are seeded in the offline test registry run
//! against it and self-skip when `NUB_TEST_REGISTRY` is unset (`source
//! tests/registry/start.bash`). The other network tests are `#[ignore]` per the
//! provisioning-test convention — run via
//! `cargo test -p nub-cli --test pm_verbs -- --ignored` — and self-skip when
//! the registry is unreachable. Everything else is offline by construction
//! (gate pre-flights, lockfile conversion, symlink plumbing).
//!
//! Brand guard: every test asserts no `aube` token in the combined output.
//! Exception: `link`/`unlink -g` print the engine's global-links registry
//! path (`<XDG_CACHE_HOME>/aube/global-links` — leaf-fixed at the pinned
//! API, documented residual), so the link test scopes its guard to the
//! non-path lines it owns.

use std::path::{Path, PathBuf};
use std::process::Command;

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

/// A unique temp project dir under the system temp root (never under $HOME,
/// so manifest/lockfile walk-ups can't escape into stray ancestors).
fn pm_tmpdir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nub-pmverb-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Output {
    stdout: String,
    stderr: String,
    code: i32,
}

impl Output {
    fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    #[track_caller]
    fn assert_brand_clean(&self) {
        assert!(
            !self.combined().to_lowercase().contains("aube"),
            "no engine branding may reach the output:\nstdout: {}\nstderr: {}",
            self.stdout,
            self.stderr
        );
    }
}

/// Spawn `nub <args>` in `dir` with the engine store *and* cache pinned to
/// the given roots — pass the same pair across spawns that must share engine
/// state (the CAS store rides `XDG_DATA_HOME`; the packument cache and the
/// global-links registry ride `XDG_CACHE_HOME`).
/// The Verdaccio offline test registry URL (set by `tests/registry/start.bash`
/// via `NUB_TEST_REGISTRY`). When set, tests run against the pre-seeded
/// offline registry instead of registry.npmjs.org.
fn test_registry() -> Option<String> {
    std::env::var("NUB_TEST_REGISTRY")
        .ok()
        .filter(|s| !s.is_empty())
}

/// Point a `Command` at the offline Verdaccio registry when
/// `NUB_TEST_REGISTRY` is set: writes a project `.npmrc` + bypasses any
/// inherited HTTP_PROXY for localhost. No-op when the env var is unset.
fn apply_test_registry(cmd: &mut Command, dir: &Path) {
    if let Some(registry) = test_registry() {
        let npmrc = dir.join(".npmrc");
        let existing = std::fs::read_to_string(&npmrc).unwrap_or_default();
        if !existing
            .lines()
            .any(|l| l.trim_start().starts_with("registry="))
        {
            let prefix = if existing.is_empty() || existing.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            std::fs::write(&npmrc, format!("{existing}{prefix}registry={registry}\n")).unwrap();
        }
        cmd.env("NO_PROXY", "localhost,127.0.0.1")
            .env("no_proxy", "localhost,127.0.0.1");
    }
}

fn run_nub_with(dir: &Path, args: &[&str], xdg_data: &Path, xdg_cache: &Path) -> Output {
    let mut cmd = Command::new(nub_binary());
    cmd.args(args)
        .current_dir(dir)
        .env("XDG_DATA_HOME", xdg_data)
        .env("XDG_CACHE_HOME", xdg_cache);
    apply_test_registry(&mut cmd, dir);
    let out = cmd.output().expect("failed to spawn nub");
    Output {
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        code: out.status.code().unwrap_or(-1),
    }
}

/// One-shot spawn against fresh engine roots (never warm-hits, never
/// pollutes the dev box's real store).
fn run_nub(dir: &Path, args: &[&str]) -> Output {
    run_nub_with(dir, args, &pm_tmpdir("xdg-data"), &pm_tmpdir("xdg-cache"))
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

/// In-sync npm v3 lockfile for is-positive@3.1.0 (the integrity is the
/// published registry value — stable forever for a published version).
const IS_POSITIVE_PACKAGE_LOCK: &str = r#"{
  "name": "fixture",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "fixture",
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

/// A minimal npm lockfile where `demo-plugin` declares a peer on `demo-host`,
/// with both as direct deps. An organic pnpm-lock keys the plugin as
/// `demo-plugin@1.0.0(demo-host@1.0.0)`; the #453 bug wrote a bare
/// `demo-plugin@1.0.0`. `import` reads peer data straight from the lockfile —
/// no registry — so synthetic package names exercise the pass fully offline.
/// bun.lock counterpart of [`PEER_DEP_PACKAGE_LOCK`]: ajv@6.12.6 +
/// ajv-keywords@3.5.2 (a real published peer pair, captured from `bun install`).
/// Exercises the same import peer pass through the BUN parser, whose
/// peer-dependency plumbing is separate from the npm one.
const AJV_PEER_BUN_LOCK: &str = r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": {
      "name": "fixture",
      "dependencies": {
        "ajv": "6.12.6",
        "ajv-keywords": "3.5.2",
      },
    },
  },
  "packages": {
    "ajv": ["ajv@6.12.6", "", { "dependencies": { "fast-deep-equal": "^3.1.1", "fast-json-stable-stringify": "^2.0.0", "json-schema-traverse": "^0.4.1", "uri-js": "^4.2.2" } }, "sha512-j3fVLgvTo527anyYyJOGTYJbG+vnnQYvE0m5mmkc1TK+nxAppkCLMIL0aZ4dblVCNoGShhm+kzE4ZUykBoMg4g=="],

    "ajv-keywords": ["ajv-keywords@3.5.2", "", { "peerDependencies": { "ajv": "^6.9.1" } }, "sha512-5p6WTN0DdTGVQk6VjcEju19IgaHudalcfabD7yhDGeA6bcQnmL+CpveLJq/3hvfwd1aof6L386Ougkx6RfyMIQ=="],

    "fast-deep-equal": ["fast-deep-equal@3.1.3", "", {}, "sha512-f3qQ9oQy9j2AhBe/H9VC91wLmKBCCU/gDOnKNAYG5hswO7BLKj09Hc5HYNz9cGI++xlpDCIgDaitVs03ATR84Q=="],

    "fast-json-stable-stringify": ["fast-json-stable-stringify@2.1.0", "", {}, "sha512-lhd/wF+Lk98HZoTCtlVraHtfh5XYijIjalXck7saUtuanSDyLMxnHhSXEDJqHxD7msR8D0uCmqlkwjCV8xvwHw=="],

    "json-schema-traverse": ["json-schema-traverse@0.4.1", "", {}, "sha512-xbbCH5dCYU5T8LcEhhuh7HJ88HXuW3qsI3Y0zOZFKfZEHcpWiHU/Jxzk629Brsab/mMiHQti9wMP+845RPe3Vg=="],

    "punycode": ["punycode@2.3.1", "", {}, "sha512-vYt7UD1U9Wg6138shLtLOvdAu+8DsC/ilFtEVHcH+wydcSpNE20AfSOduf6MkRFahL5FY7X1oU7nKVZFtfq8Fg=="],

    "uri-js": ["uri-js@4.4.1", "", { "dependencies": { "punycode": "^2.1.0" } }, "sha512-7rKUyy33Q1yc98pQ1DAmLtwX109F7TIfWlW1Ydo8Wl1ii1SeHieeh0HHfPeL2fMXK6z0s8ecKs9frCuLJvndBg=="],
  }
}"#;

const PEER_DEP_PACKAGE_LOCK: &str = r#"{
  "name": "fixture",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "fixture",
      "version": "1.0.0",
      "dependencies": { "demo-plugin": "1.0.0", "demo-host": "1.0.0" }
    },
    "node_modules/demo-host": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/demo-host/-/demo-host-1.0.0.tgz",
      "integrity": "sha512-8ND1j3y9/HP94TOvGzr69/FgbkX2ruOldhLEsTWwcJVfo4oRjwemJmJxt7RJkKYH8tz7vYBP9JcKQY8CLuJ90Q=="
    },
    "node_modules/demo-plugin": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/demo-plugin/-/demo-plugin-1.0.0.tgz",
      "integrity": "sha512-8ND1j3y9/HP94TOvGzr69/FgbkX2ruOldhLEsTWwcJVfo4oRjwemJmJxt7RJkKYH8tz7vYBP9JcKQY8CLuJ90Q==",
      "peerDependencies": { "demo-host": "^1.0.0" }
    }
  }
}
"#;

/// `nub add` then `nub rm` (alias) round-trip on a truly-fresh project: add
/// persists the dep + writes nub's neutral `nub.lock` + links node_modules;
/// remove strips the dep from the manifest again. Both outputs brand-clean.
#[test]
fn add_then_remove_round_trips_manifest_lockfile_and_node_modules() {
    if test_registry().is_none() {
        eprintln!("skipping: NUB_TEST_REGISTRY not set — run: source tests/registry/start.bash");
        return;
    }
    let dir = pm_tmpdir("addrm");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"addrm","version":"1.0.0"}"#,
    )
    .unwrap();
    let (data, cache) = (pm_tmpdir("addrm-data"), pm_tmpdir("addrm-cache"));

    let add = run_nub_with(&dir, &["add", "is-positive@3.1.0"], &data, &cache);
    assert_eq!(
        add.code, 0,
        "stdout: {}\nstderr: {}",
        add.stdout, add.stderr
    );
    add.assert_brand_clean();
    let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        manifest.contains("\"is-positive\""),
        "add must persist the dependency: {manifest}"
    );
    assert!(
        dir.join("nub.lock").is_file()
            && !dir.join("pnpm-lock.yaml").exists()
            && !dir.join("aube-lock.yaml").exists(),
        "add on a truly-fresh project writes nub's neutral nub.lock"
    );
    assert!(
        dir.join("node_modules/is-positive/package.json").is_file(),
        "add must link the package: stderr: {}",
        add.stderr
    );

    let rm = run_nub_with(&dir, &["rm", "is-positive"], &data, &cache);
    assert_eq!(rm.code, 0, "stdout: {}\nstderr: {}", rm.stdout, rm.stderr);
    rm.assert_brand_clean();
    let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        !manifest.contains("is-positive"),
        "remove must strip the dependency: {manifest}"
    );
}

/// The patch workflow round-trips: `patch` extracts into a nub-named edit
/// dir and prints the rebranded patch-commit hint; `patch-commit` writes
/// the `.patch` file, records the neutral top-level `patchedDependencies`
/// field (nub identity emits no pnpm namespace), and re-links the edited
/// content; `patch-remove` reverts all of it. All outputs brand-clean.
///
/// Run twice: in the default layout, and with the package ejected from the
/// global virtual store. An ejected package is a real `.store/<dep>`
/// directory whose name no patch changes, and `patch-commit` used to record
/// its patch as applied while leaving those files unpatched.
#[test]
fn patch_workflow_round_trips_through_commit_and_remove() {
    if test_registry().is_none() {
        eprintln!("skipping: NUB_TEST_REGISTRY not set — run: source tests/registry/start.bash");
        return;
    }
    let ejected =
        r#"{"install":{"linker":{"strategy":"global-virtual-store","eject":["is-positive"]}}}"#;
    for (layout, nub_jsonc) in [("default", None), ("ejected", Some(ejected))] {
        let dir = pm_tmpdir("patchwf");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"patchwf","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
        )
        .unwrap();
        if let Some(config) = nub_jsonc {
            std::fs::write(dir.join("nub.jsonc"), config).unwrap();
        }
        let (data, cache) = (pm_tmpdir("patchwf-data"), pm_tmpdir("patchwf-cache"));
        let install = run_nub_with(&dir, &["install"], &data, &cache);
        assert_eq!(install.code, 0, "{layout} install: {}", install.stderr);
        let linked = dir.join("node_modules/is-positive/index.js");
        let read_linked = || std::fs::read_to_string(&linked).unwrap();
        let original = read_linked();
        if nub_jsonc.is_some() {
            // The layout under test: a shared-store copy exists, yet the
            // project's entry is its own real directory.
            let shared = std::fs::read_dir(cache.join("nub/pm/store/v1"))
                .unwrap()
                .any(|e| {
                    e.unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("is-positive@")
                });
            assert!(
                shared,
                "{layout}: is-positive must be in the global virtual store"
            );
            let entry = dir.join("node_modules/.store/is-positive@3.1.0");
            assert!(
                entry.is_dir() && std::fs::read_link(&entry).is_err(),
                "{layout}: an ejected package must be a real project-local directory"
            );
        }

        let patch = run_nub_with(&dir, &["patch", "is-positive@3.1.0"], &data, &cache);
        assert_eq!(patch.code, 0, "{layout} stderr: {}", patch.stderr);
        patch.assert_brand_clean();
        assert!(
            patch.stdout.contains("nub patch-commit"),
            "the follow-up hint must be rebranded: {}",
            patch.stdout
        );
        // The edit dir is the nub-named default (printed path = real path).
        let edit_dir = patch
            .stdout
            .lines()
            .find_map(|l| l.strip_prefix("You can now edit the following folder: "))
            .unwrap_or_else(|| panic!("patch must print the edit dir: {}", patch.stdout));
        assert!(
            edit_dir.contains("nub-patch-is-positive"),
            "default edit dir must be nub-named: {edit_dir}"
        );
        let edited = Path::new(edit_dir).join("index.js");
        std::fs::write(&edited, "module.exports = () => 'patched';\n").unwrap();

        let commit = run_nub_with(&dir, &["patch-commit", edit_dir], &data, &cache);
        assert_eq!(commit.code, 0, "{layout} stderr: {}", commit.stderr);
        commit.assert_brand_clean();
        assert!(
            dir.join("patches/is-positive@3.1.0.patch").is_file(),
            "patch-commit must write the patch file: {}",
            commit.stderr
        );
        let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
        assert!(
            manifest.contains("patchedDependencies"),
            "patch-commit must record the neutral top-level patchedDependencies field: {manifest}"
        );
        assert!(
            !manifest.contains("\"pnpm\""),
            "nub identity must not emit a pnpm namespace for patches: {manifest}"
        );
        assert!(
            read_linked().contains("'patched'"),
            "{layout}: the chained install must materialize the patched content"
        );

        let remove = run_nub_with(&dir, &["patch-remove", "is-positive@3.1.0"], &data, &cache);
        assert_eq!(remove.code, 0, "{layout} stderr: {}", remove.stderr);
        remove.assert_brand_clean();
        assert!(
            !dir.join("patches/is-positive@3.1.0.patch").exists(),
            "patch-remove must delete the patch file"
        );
        assert!(
            !std::fs::read_to_string(dir.join("package.json"))
                .unwrap()
                .contains("patchedDependencies"),
            "patch-remove must drop the manifest entry"
        );
        assert_eq!(
            read_linked(),
            original,
            "{layout}: patch-remove must restore the unpatched content"
        );
    }
}

/// `nub up --latest` moves a pinned manifest range + lockfile resolution
/// forward (is-positive 3.0.0 → 3.1.0, the package's final release).
#[test]
#[ignore = "network: resolves is-positive's dist-tags from the npm registry"]
fn update_latest_moves_the_manifest_and_lockfile_forward() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("update");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"update","version":"1.0.0","dependencies":{"is-positive":"3.0.0"}}"#,
    )
    .unwrap();

    let up = run_nub(&dir, &["up", "--latest"]);
    assert_eq!(up.code, 0, "stdout: {}\nstderr: {}", up.stdout, up.stderr);
    up.assert_brand_clean();
    let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        manifest.contains("3.1.0"),
        "--latest must rewrite the manifest past the pin: {manifest}"
    );
    // Fresh project with no incumbent lockfile → nub writes its neutral
    // nub.lock; a project already on pnpm-lock.yaml keeps that.
    let lock = std::fs::read_to_string(dir.join("nub.lock"))
        .or_else(|_| std::fs::read_to_string(dir.join("pnpm-lock.yaml")))
        .expect("update must write a lockfile");
    assert!(
        lock.contains("3.1.0") && !lock.contains("is-positive@3.0.0"),
        "the lockfile must resolve the updated version: {lock}"
    );
}

/// `nub up <pkg>@<version>` pins the named dep to that version, preserving
/// the manifest's existing range operator (`^3.0.0` + `is-positive@3.1.0` ->
/// `^3.1.0`) — matching `pnpm update <pkg>@<version>`. The pre-fix engine
/// rejected any non-`latest` spec here.
#[test]
#[ignore = "network: resolves is-positive from the npm registry"]
fn update_pins_named_version_preserving_manifest_operator() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("updatepin");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"updatepin","version":"1.0.0","dependencies":{"is-positive":"^3.0.0"}}"#,
    )
    .unwrap();

    let up = run_nub(&dir, &["up", "is-positive@3.1.0"]);
    assert_eq!(up.code, 0, "stdout: {}\nstderr: {}", up.stdout, up.stderr);
    up.assert_brand_clean();
    let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        manifest.contains("\"is-positive\": \"^3.1.0\""),
        "the caret operator must be preserved on the pinned version: {manifest}"
    );
    // Fresh project with no incumbent lockfile → nub writes its neutral
    // nub.lock; a project already on pnpm-lock.yaml keeps that.
    let lock = std::fs::read_to_string(dir.join("nub.lock"))
        .or_else(|_| std::fs::read_to_string(dir.join("pnpm-lock.yaml")))
        .expect("update must write a lockfile");
    assert!(
        lock.contains("3.1.0") && !lock.contains("is-positive@3.0.0"),
        "the lockfile must resolve the pinned version: {lock}"
    );
}

/// `nub up <pkg>@<version>` on an EXACT pin keeps the pin exact (`3.0.0` +
/// `is-positive@3.1.0` -> `3.1.0`, never `^3.1.0`). This is also the path a
/// range pick on a pinned row of the interactive picker takes: the picker
/// hands the resolver exactly this explicit spec.
#[test]
#[ignore = "network: resolves is-positive from the npm registry"]
fn update_to_a_named_version_keeps_an_exact_pin_exact() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("updateexact");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"updateexact","version":"1.0.0","dependencies":{"is-positive":"3.0.0"}}"#,
    )
    .unwrap();

    let up = run_nub(&dir, &["up", "is-positive@3.1.0"]);
    assert_eq!(up.code, 0, "stdout: {}\nstderr: {}", up.stdout, up.stderr);
    let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        manifest.contains("\"is-positive\": \"3.1.0\""),
        "an exact pin must stay exact on the new version: {manifest}"
    );
}

/// The in-range floor-bump is decided per key: a bare `^` dep updated in the
/// same invocation as an explicit `<pkg>@latest` still gets its manifest
/// range moved to the resolved version (`^3.0.0` -> `^3.0.1`), exactly as it
/// does when updated alone. It used to be skipped whenever any explicit spec
/// rode along, leaving the lockfile ahead of an unchanged manifest floor.
#[test]
#[ignore = "network: resolves is-positive and is-odd from the npm registry"]
fn update_floor_bumps_a_bare_key_beside_an_explicit_latest() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("updatemixed");
    let manifest_with = |is_odd: &str| {
        format!(
            r#"{{"name":"updatemixed","version":"1.0.0","dependencies":{{"is-odd":"{is_odd}","is-positive":"3.0.0"}}}}"#
        )
    };
    // Lock is-odd at 3.0.0 first, then widen its range so the lockfile trails
    // the newest in-range release (3.0.1).
    std::fs::write(dir.join("package.json"), manifest_with("3.0.0")).unwrap();
    let install = run_nub(&dir, &["install", "--ignore-scripts"]);
    assert_eq!(install.code, 0, "stderr: {}", install.stderr);
    std::fs::write(dir.join("package.json"), manifest_with("^3.0.0")).unwrap();

    let up = run_nub(&dir, &["up", "is-positive@latest", "is-odd"]);
    assert_eq!(up.code, 0, "stdout: {}\nstderr: {}", up.stdout, up.stderr);
    let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        manifest.contains("\"is-positive\": \"3.1.0\""),
        "the explicit @latest must move the pin: {manifest}"
    );
    assert!(
        manifest.contains("\"is-odd\": \"^3.0.1\""),
        "the bare key must keep its floor-bump beside an explicit spec: {manifest}"
    );
}

/// `nub up <pkg>@<protocol-spec>` (npm alias, `link:`, `file:`, git, a
/// tarball URL, a non-`latest` dist-tag) is rejected up front with a
/// non-zero exit and the manifest left untouched — pinning one of those
/// into a semver slot would silently corrupt package.json. The rejection
/// is a pre-flight, so this needs no network.
#[test]
fn update_rejects_non_semver_specs_without_touching_the_manifest() {
    let dir = pm_tmpdir("updatereject");
    let manifest_src =
        r#"{"name":"updatereject","version":"1.0.0","dependencies":{"is-odd":"^3.0.0"}}"#;
    for spec in [
        "is-odd@npm:is-even@1.0.0",
        "is-odd@link:../bar",
        "is-odd@file:./bar",
        "is-odd@github:a/b",
        "is-odd@https://example.com/is-odd.tgz",
        "is-odd@next",
    ] {
        std::fs::write(dir.join("package.json"), manifest_src).unwrap();
        let out = run_nub(&dir, &["up", spec]);
        assert_ne!(out.code, 0, "`{spec}` must be rejected: {}", out.combined());
        out.assert_brand_clean();
        let after = std::fs::read_to_string(dir.join("package.json")).unwrap();
        assert_eq!(
            after, manifest_src,
            "a rejected `{spec}` must leave package.json byte-identical"
        );
    }
}

/// `nub add <pkg>@<version> --lockfile-only` resolves and writes the
/// lockfile + manifest but never links `node_modules` — the grammar the
/// pre-fix `add` rejected outright (`unexpected argument '--lockfile-only'`).
#[test]
fn add_lockfile_only_writes_lockfile_without_linking_node_modules() {
    if test_registry().is_none() {
        eprintln!("skipping: NUB_TEST_REGISTRY not set — run: source tests/registry/start.bash");
        return;
    }
    let dir = pm_tmpdir("addlockonly");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"addlockonly","version":"1.0.0"}"#,
    )
    .unwrap();

    let add = run_nub(&dir, &["add", "is-positive@3.1.0", "--lockfile-only"]);
    assert_eq!(
        add.code, 0,
        "stdout: {}\nstderr: {}",
        add.stdout, add.stderr
    );
    add.assert_brand_clean();
    let manifest = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        manifest.contains("is-positive"),
        "add must still persist the dependency to package.json: {manifest}"
    );
    assert!(
        dir.join("nub.lock").exists() || dir.join("pnpm-lock.yaml").exists(),
        "the lockfile must be written"
    );
    assert!(
        !dir.join("node_modules/is-positive").exists(),
        "--lockfile-only must skip linking node_modules"
    );
}

/// `nub dlx` installs into a scratch project and runs the package's bin —
/// the full npx-shaped flow, exit code and stdout from the child.
#[test]
#[ignore = "network: installs uuid into a dlx scratch project"]
fn dlx_installs_and_runs_a_bin_from_a_scratch_project() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("dlx");
    let out = run_nub(&dir, &["dlx", "uuid"]);
    assert_eq!(
        out.code, 0,
        "stdout: {}\nstderr: {}",
        out.stdout, out.stderr
    );
    out.assert_brand_clean();
    let printed = out.stdout.trim();
    assert!(
        printed.len() == 36 && printed.chars().filter(|c| *c == '-').count() == 4,
        "uuid's bin must print one v4 uuid, got: {printed:?}"
    );
}

/// dlx/create children carry the role-aware `npm_config_user_agent` (pnpm
/// parity) — create-* scaffolders sniff it to emit the invoking PM's commands
/// and fall back to npm-mode when it's absent.
#[test]
#[ignore = "network: installs uuid into a dlx scratch project"]
fn dlx_child_sees_nub_user_agent() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("dlxua");
    let out = run_nub(
        &dir,
        &[
            "dlx",
            "--shell-mode",
            "-p",
            "uuid",
            "node -p process.env.npm_config_user_agent",
        ],
    );
    assert_eq!(
        out.code, 0,
        "stdout: {}\nstderr: {}",
        out.stdout, out.stderr
    );
    assert!(
        out.stdout.contains("nub/"),
        "dlx child must see a nub-first user agent, got: {}",
        out.stdout
    );
}

/// The yarn write gate on the mutating daily drivers: a yarn project refuses
/// add/remove/update/dedupe outright (no network — the gate is a pre-flight),
/// yarn.lock stays byte-identical, and `dedupe --check` is still allowed
/// through (it writes nothing). `--global` forms are exempt by design but
/// mutate real user state, so they're not exercised here.
#[test]
fn yarn_gate_refuses_mutating_verbs_and_names_the_remedy() {
    let dir = pm_tmpdir("yarngate");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"yarngate","version":"1.0.0","dependencies":{"left-pad":"^1.3.0"}}"#,
    )
    .unwrap();
    // Satisfiable yarn-classic lockfile — proves the gate fires on the
    // verb's nature (always re-resolves), not on drift.
    let yarn_lock = "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n\
                     # yarn lockfile v1\n\n\n\
                     left-pad@^1.3.0:\n\
                     \x20\x20version \"1.3.0\"\n\
                     \x20\x20resolved \"https://registry.yarnpkg.com/left-pad/-/left-pad-1.3.0.tgz#5b8a3a7765dfe001261dde915589e782f8c94d1e\"\n\
                     \x20\x20integrity sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==\n";
    std::fs::write(dir.join("yarn.lock"), yarn_lock).unwrap();

    for (args, remedy) in [
        (&["add", "is-positive"][..], "yarn add is-positive"),
        (&["rm", "left-pad"][..], "yarn remove left-pad"),
        (&["up", "--latest"][..], "yarn upgrade"),
        (&["dedupe"][..], "yarn dedupe"),
    ] {
        let out = run_nub(&dir, args);
        assert_ne!(
            out.code, 0,
            "nub {args:?} must be refused on a yarn project"
        );
        assert!(
            out.stderr.contains("refusing to modify yarn.lock") && out.stderr.contains(remedy),
            "nub {args:?} must name the gate + remedy `{remedy}`: {}",
            out.stderr
        );
        out.assert_brand_clean();
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("yarn.lock")).unwrap(),
        yarn_lock,
        "yarn.lock must be byte-identical after refused commands"
    );
    assert!(
        !dir.join("node_modules").exists(),
        "nothing may be installed past the gate"
    );

    // `dedupe --check` writes nothing and passes the gate; on this in-sync
    // lockfile it reports no changes (exit 0) without touching the network
    // (resolution is satisfied from the lockfile read).
    let check = run_nub(&dir, &["dedupe", "--check"]);
    assert!(
        !check.stderr.contains("refusing to modify yarn.lock"),
        "dedupe --check must pass the gate: {}",
        check.stderr
    );
}

/// Workspace `link:` deps must not surface in dedupe's diff (#494): the
/// lockfile parser synthesizes `<name>@link+<hash>` package entries that a
/// fresh resolve never produces, so dedupe reported every workspace link as
/// "removed" on each run — while the lockfile stayed byte-identical (the
/// writer never serializes links) and `--check` failed forever. Offline by
/// construction: the fixture's only deps are workspace members.
#[test]
fn dedupe_ignores_workspace_links_and_check_passes() {
    let dir = pm_tmpdir("dedupe-ws");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fixture","private":true,"devDependencies":{"@repro/a":"workspace:*"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\n",
    )
    .unwrap();
    for (rel, manifest) in [
        (
            "packages/a",
            r#"{"name":"@repro/a","version":"1.0.0","dependencies":{"@repro/b":"workspace:*"}}"#,
        ),
        ("packages/b", r#"{"name":"@repro/b","version":"1.0.0"}"#),
    ] {
        let pkg = dir.join(rel);
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.json"), manifest).unwrap();
    }

    let (xdg_data, xdg_cache) = (pm_tmpdir("dedupe-ws-data"), pm_tmpdir("dedupe-ws-cache"));
    let install = run_nub_with(&dir, &["install"], &xdg_data, &xdg_cache);
    assert_eq!(
        install.code, 0,
        "stdout: {}\nstderr: {}",
        install.stdout, install.stderr
    );
    let lock_before = std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();

    let dedupe = run_nub_with(&dir, &["dedupe"], &xdg_data, &xdg_cache);
    assert_eq!(
        dedupe.code, 0,
        "stdout: {}\nstderr: {}",
        dedupe.stdout, dedupe.stderr
    );
    assert!(
        dedupe.combined().contains("already deduped"),
        "workspace links must not be reported as dedupe changes: {}",
        dedupe.combined()
    );
    dedupe.assert_brand_clean();
    assert_eq!(
        std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap(),
        lock_before,
        "dedupe must not change the lockfile"
    );

    let check = run_nub_with(&dir, &["dedupe", "--check"], &xdg_data, &xdg_cache);
    assert_eq!(
        check.code,
        0,
        "dedupe --check must pass on a deduped workspace: {}",
        check.combined()
    );
}

/// An `npm:` alias must not read as a dedupe change (#578). The pnpm
/// reader synthesizes an alias-keyed package and used to keep the
/// canonical real-name entry too, while a fresh resolve emits only the
/// clone — so `dedupe` reported the target as removed on every run and
/// `--check` failed forever on a byte-identical lockfile. Needs the
/// registry: dedupe's whole job is a fresh resolve.
#[test]
fn dedupe_ignores_npm_alias_targets_and_check_passes() {
    if test_registry().is_none() {
        eprintln!("skipping: NUB_TEST_REGISTRY not set — run: source tests/registry/start.bash");
        return;
    }
    let dir = pm_tmpdir("dedupe-alias");
    // `packageManager` selects pnpm-lock.yaml; the bug is specific to that
    // format, since only its writer re-keys an alias under the real name.
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fixture","private":true,"packageManager":"pnpm@11.17.0","dependencies":{"number-alias":"npm:is-number@7.0.0"}}"#,
    )
    .unwrap();
    let (data, cache) = (
        pm_tmpdir("dedupe-alias-data"),
        pm_tmpdir("dedupe-alias-cache"),
    );

    let install = run_nub_with(&dir, &["install"], &data, &cache);
    assert_eq!(
        install.code, 0,
        "stdout: {}\nstderr: {}",
        install.stdout, install.stderr
    );
    let lock_before = std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();

    let dedupe = run_nub_with(&dir, &["dedupe"], &data, &cache);
    assert_eq!(
        dedupe.code, 0,
        "stdout: {}\nstderr: {}",
        dedupe.stdout, dedupe.stderr
    );
    assert!(
        dedupe.combined().contains("already deduped"),
        "an alias target must not be reported as removed: {}",
        dedupe.combined()
    );
    dedupe.assert_brand_clean();
    assert_eq!(
        std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap(),
        lock_before,
        "dedupe must not change the lockfile"
    );

    let check = run_nub_with(&dir, &["dedupe", "--check"], &data, &cache);
    assert_eq!(
        check.code,
        0,
        "dedupe --check must pass on an aliased project: {}",
        check.combined()
    );
}

/// `nub import` converts a foreign lockfile to pnpm-lock.yaml (nub's
/// canonical format — never aube-lock.yaml), refuses a second run without
/// `--force`, and works fully offline.
#[test]
fn import_converts_package_lock_to_pnpm_lock() {
    let dir = pm_tmpdir("import");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fixture","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("package-lock.json"), IS_POSITIVE_PACKAGE_LOCK).unwrap();

    let out = run_nub(&dir, &["import"]);
    assert_eq!(
        out.code, 0,
        "stdout: {}\nstderr: {}",
        out.stdout, out.stderr
    );
    out.assert_brand_clean();
    assert!(
        out.stderr
            .contains("Imported 1 packages from package-lock.json to pnpm-lock.yaml"),
        "import must report the conversion: {}",
        out.stderr
    );
    let lock = std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();
    assert!(
        lock.contains("is-positive"),
        "converted lockfile must carry the dependency: {lock}"
    );
    assert!(
        !dir.join("aube-lock.yaml").exists() && !dir.join("pnpm-lock.yaml.import-backup").exists(),
        "no foreign lockfile or leftover backup may appear"
    );
    assert!(
        dir.join("package-lock.json").is_file(),
        "the source lockfile is left in place (parity with pnpm import)"
    );

    // Second run: the target exists → refused without --force, allowed with.
    let again = run_nub(&dir, &["import"]);
    assert_ne!(again.code, 0);
    assert!(
        again.stderr.contains("pnpm-lock.yaml already exists") && again.stderr.contains("--force"),
        "re-import must point at --force: {}",
        again.stderr
    );
    let forced = run_nub(&dir, &["import", "--force"]);
    assert_eq!(forced.code, 0, "stderr: {}", forced.stderr);
}

/// Regression for #453: importing a suffix-less source (npm/bun) must run the
/// peer-context pass so the written pnpm-lock carries peer suffixes. The install
/// path skips that pass for pnpm incumbents, assuming a pnpm-lock already has
/// them; a bare `demo-plugin@1.0.0` would leave the store-resident plugin with
/// no peer sibling under the isolated layout and fail at runtime with
/// `Cannot find package 'demo-host'`.
#[test]
fn import_writes_peer_suffixes_for_suffixless_source() {
    let dir = pm_tmpdir("import-peer");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fixture","version":"1.0.0","dependencies":{"demo-plugin":"1.0.0","demo-host":"1.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("package-lock.json"), PEER_DEP_PACKAGE_LOCK).unwrap();

    let out = run_nub(&dir, &["import"]);
    assert_eq!(
        out.code, 0,
        "stdout: {}\nstderr: {}",
        out.stdout, out.stderr
    );
    let lock = std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();
    assert!(
        lock.contains("demo-plugin@1.0.0(demo-host@1.0.0)"),
        "imported pnpm-lock must peer-suffix the plugin key (#453): {lock}"
    );
}

/// Same guarantee through the BUN lockfile parser: a real published peer pair
/// (ajv-keywords peers on ajv) must come out suffixed with the resolved peer
/// mirrored into the snapshot's dependencies — the edge that gives the
/// store-resident copy its sibling link under the isolated layout (#453).
#[test]
fn import_writes_peer_suffixes_for_bun_lock_source() {
    let dir = pm_tmpdir("import-peer-bun");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"fixture","version":"1.0.0","dependencies":{"ajv":"6.12.6","ajv-keywords":"3.5.2"}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("bun.lock"), AJV_PEER_BUN_LOCK).unwrap();

    let out = run_nub(&dir, &["import"]);
    assert_eq!(
        out.code, 0,
        "stdout: {}\nstderr: {}",
        out.stdout, out.stderr
    );
    let lock = std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();
    assert!(
        lock.contains("ajv-keywords@3.5.2(ajv@6.12.6)"),
        "bun-sourced import must carry the peer-context suffix: {lock}"
    );
    // Bound the check to ajv-keywords' OWN snapshot block: split on its
    // suffixed key (unique to the snapshots section — the packages key stays
    // bare), then cut at the blank line that separates snapshot entries. The
    // whole-file remainder would let a peer edge that landed on the wrong
    // snapshot still pass.
    let snapshot = lock
        .split("ajv-keywords@3.5.2(ajv@6.12.6):")
        .nth(1)
        .unwrap_or("")
        .split("\n\n")
        .next()
        .unwrap_or("");
    assert!(
        snapshot.contains("ajv: 6.12.6"),
        "resolved peer must be mirrored into ajv-keywords' snapshot deps: {snapshot}"
    );
}

/// `nub link` (register) → `nub link <name>` (consume) → `nub unlink <name>`
/// — the global-links round trip, fully offline. The unlink-all hint path
/// (`Run \`nub install\` to restore…`) is the fd-captured rewrite in action.
#[test]
#[cfg(unix)] // symlink plumbing; the engine's Windows shims are CI-leg territory
fn link_unlink_round_trip_through_the_global_registry() {
    // The global-links registry lives under the engine cache root, so the
    // three spawns must share XDG_CACHE_HOME (and the data root, for the CAS).
    let (data, cache) = (pm_tmpdir("link-data"), pm_tmpdir("link-cache"));
    let lib = pm_tmpdir("linklib");
    std::fs::write(
        lib.join("package.json"),
        r#"{"name":"my-linked-lib","version":"1.0.0"}"#,
    )
    .unwrap();
    let register = run_nub_with(&lib, &["link"], &data, &cache);
    assert_eq!(register.code, 0, "stderr: {}", register.stderr);
    assert!(
        register.stderr.contains("Linked"),
        "registering must confirm: {}",
        register.stderr
    );

    let app = pm_tmpdir("linkapp");
    std::fs::write(
        app.join("package.json"),
        r#"{"name":"linkapp","version":"1.0.0"}"#,
    )
    .unwrap();
    let consume = run_nub_with(&app, &["link", "my-linked-lib"], &data, &cache);
    assert_eq!(consume.code, 0, "stderr: {}", consume.stderr);
    let entry = app.join("node_modules/my-linked-lib");
    assert!(
        entry.symlink_metadata().unwrap().file_type().is_symlink(),
        "consuming a link must symlink into node_modules"
    );

    // Bare `nub unlink` (unlink-all) exercises the captured-stderr hint
    // line, which must come out rebranded.
    let unlink = run_nub_with(&app, &["unlink"], &data, &cache);
    assert_eq!(unlink.code, 0, "stderr: {}", unlink.stderr);
    assert!(!entry.exists(), "unlink must remove the symlink");
    assert!(
        unlink.stderr.contains("Run `nub install` to restore"),
        "the unlink-all hint must be rebranded through the fd capture: {}",
        unlink.stderr
    );
    assert!(
        !unlink.combined().to_lowercase().contains("aube"),
        "unlink output must be brand-clean: {}",
        unlink.combined()
    );
}

/// Wired verbs own their `--help` at the nub layer: rendered from aube's own
/// args surface, rebranded, exit 0. (`dlx --help` takes a bespoke path — the
/// trailing var-arg swallows the flag — and must land on the same contract.)
#[test]
fn verb_help_is_rebranded_and_exits_zero() {
    let dir = pm_tmpdir("help");
    // `create` exercises the nub-side help intercept (its trailing var-arg
    // swallows --help before clap can settle it, like dlx's bare form).
    for verb in ["add", "dlx", "create"] {
        let out = run_nub(&dir, &[verb, "--help"]);
        assert_eq!(out.code, 0, "{verb} --help: stderr: {}", out.stderr);
        out.assert_brand_clean();
        assert!(
            out.stdout.contains(&format!("nub {verb}")),
            "{verb} help must carry nub usage: {}",
            out.stdout
        );
    }
}

/// `init` is nub's own project scaffolder (src/init.rs), never an engine verb
/// or a PM redirect. In a dir that already has a manifest it refuses with
/// nub's own conflict message — no engine routing, no "pnpm init" spelling.
/// The scaffold contract itself lives in tests/init_cmd.rs.
#[test]
fn init_is_nub_own_and_never_redirects_to_a_pm() {
    let dir = pm_tmpdir("init");
    std::fs::write(dir.join("package.json"), r#"{"name":"init-fixture"}"#).unwrap();
    let out = run_nub(&dir, &["init", "-y", "--no-install"]);
    assert_ne!(out.code, 0, "init must refuse over an existing manifest");
    out.assert_brand_clean();
    assert!(
        out.stderr.contains("refusing to overwrite"),
        "the refusal is nub's own conflict message: {}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("package manager") && !out.stderr.contains("pnpm init"),
        "init must not redirect to a PM: {}",
        out.stderr
    );
}

/// The excluded verbs answer with their honest per-verb status, never the
/// generic "wired in phase Surface" stub text (nothing is left in backlog).
#[test]
fn excluded_verbs_answer_honestly_not_with_stub_text() {
    let dir = pm_tmpdir("excluded");
    for (verb, expect) in [
        ("recursive", "verb's own workspace flags"),
        ("clean", "not supported"),
        ("purge", "not supported"),
        ("deploy", "not yet supported"),
        ("sbom", "not yet supported"),
    ] {
        let out = run_nub(&dir, &[verb]);
        assert_ne!(out.code, 0, "{verb} must error");
        out.assert_brand_clean();
        assert!(
            out.stderr.contains(expect),
            "{verb} must explain its status: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("wired in phase Surface"),
            "{verb} must not use the generic stub text: {}",
            out.stderr
        );
    }
}

/// The PM-suggestion surfaces agree on identity. A fresh / nub-identity
/// project (no lockfile, no foreign pin) gets a `nub`-flavored hint from each
/// redirect; a project with a committed foreign lockfile gets that PM. The
/// blind-`npm` fallback the migrate redirect and engine-verb dispatch used to
/// carry is gone — both now route through the same nub-identity-aware
/// `suggest_package_manager` logic the `nubx`-miss hint already used.
#[test]
fn redirect_surfaces_agree_on_pm_identity() {
    // ── Fresh / nub-identity: every surface speaks nub ──
    let nub_dir = pm_tmpdir("suggest-nub");
    std::fs::write(nub_dir.join("package.json"), r#"{"name":"fresh"}"#).unwrap();

    // Surface 1 — the `migrate` PM-verb redirect. nub has no `migrate` verb;
    // it spells the lockfile migration `import`, so the nub-identity redirect
    // must name a *real* command (`nub import`), never a phantom `nub migrate`.
    let migrate = run_nub(&nub_dir, &["migrate", "yarn.lock"]);
    assert_ne!(migrate.code, 0, "migrate is not a nub command");
    migrate.assert_brand_clean();
    assert!(
        migrate.stderr.contains("nub import yarn.lock"),
        "migrate redirect must suggest the real `nub import`, not npm: {}",
        migrate.stderr
    );
    assert!(
        !migrate.stderr.contains("npm migrate") && !migrate.stderr.contains("nub migrate"),
        "no blind-npm fallback and no phantom `nub migrate`: {}",
        migrate.stderr
    );

    // Surface 3 — the `nubx`-miss hint (exec of an uninstalled bin).
    let exec = run_nub(&nub_dir, &["exec", "definitely-not-installed-xyz"]);
    assert_eq!(exec.code, 127, "missing bin exits 127");
    exec.assert_brand_clean();
    assert!(
        exec.stderr.contains("nub add -D") && exec.stderr.contains("nubx "),
        "nubx hint must speak nub in a fresh project: {}",
        exec.stderr
    );
    assert!(
        !exec.stderr.contains("npm install"),
        "no blind-npm fallback in the nubx hint: {}",
        exec.stderr
    );

    // ── pnpm-pinned: every surface speaks pnpm ──
    let pnpm_dir = pm_tmpdir("suggest-pnpm");
    std::fs::write(pnpm_dir.join("package.json"), r#"{"name":"p"}"#).unwrap();
    std::fs::write(pnpm_dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();

    let migrate_pnpm = run_nub(&pnpm_dir, &["migrate", "yarn.lock"]);
    assert_ne!(migrate_pnpm.code, 0);
    assert!(
        migrate_pnpm.stderr.contains("pnpm migrate yarn.lock"),
        "a pnpm project keeps its own PM in the migrate redirect: {}",
        migrate_pnpm.stderr
    );

    let exec_pnpm = run_nub(&pnpm_dir, &["exec", "definitely-not-installed-xyz"]);
    assert_eq!(exec_pnpm.code, 127);
    assert!(
        exec_pnpm.stderr.contains("pnpm add -D") && exec_pnpm.stderr.contains("pnpm dlx"),
        "a pnpm project keeps its own PM in the nubx hint: {}",
        exec_pnpm.stderr
    );
}

// Surface 2 — the engine-verb dispatch's PM hint (`dispatch_subcommand` →
// `dispatch_verb`) — now routes through the same `suggest_package_manager`
// source function as surfaces 1 and 3, so the nub-vs-foreign behavior verified
// in `redirect_surfaces_agree_on_pm_identity` carries to it identically. The
// hint is consumed only by the unwired-verb stub fallback (`{pm} {verb}`),
// which is unreachable through the binary today (every registered verb is
// wired or explicitly excluded), so there is no spawned-binary path to assert
// against — a ceremonial test of an unreachable arm would be sloppification.

/// `nub create <template>` maps to the create-* package and runs the real
/// scaffolder end-to-end (create-vite, zero-dep, non-interactive with an
/// explicit template).
#[test]
#[ignore = "network: installs create-vite into a dlx scratch project"]
fn create_runs_a_real_scaffolder_via_the_dlx_path() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let dir = pm_tmpdir("create");
    let out = run_nub(
        &dir,
        &["create", "vite", "scaffolded", "--template", "vanilla"],
    );
    assert_eq!(
        out.code, 0,
        "stdout: {}\nstderr: {}",
        out.stdout, out.stderr
    );
    out.assert_brand_clean();
    let manifest = dir.join("scaffolded/package.json");
    assert!(
        manifest.is_file(),
        "create-vite must scaffold the project dir: {}",
        out.stdout
    );
    assert!(
        std::fs::read_to_string(&manifest).unwrap().contains("vite"),
        "the scaffolded manifest is create-vite's vanilla template"
    );
}

/// Fabricate a warm pnpm store entry at `<XDG_CACHE_HOME>/nub/pm/pnpm/<v>/` —
/// the layout `cached_bin` reads (`package/package.json` with a `bin` map plus
/// the named bin file present). Enough to satisfy `provision::pm_version_cached`
/// without a real download, so the offline short-circuit can be exercised.
fn seed_pnpm_store(cache: &Path, version: &str) {
    let pkg = cache.join("nub/pm/pnpm").join(version).join("package");
    std::fs::create_dir_all(pkg.join("bin")).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        format!(r#"{{"name":"pnpm","version":"{version}","bin":{{"pnpm":"bin/pnpm.cjs"}}}}"#),
    )
    .unwrap();
    std::fs::write(pkg.join("bin/pnpm.cjs"), "// fake pnpm bin\n").unwrap();
}

/// The warm exact re-pin short-circuit: when the manifest already pins
/// `pnpm@<exact>+sha512.<hex>` and that version is extracted in the store,
/// `nub pm use pnpm@<exact>` must reuse the on-disk hash and touch zero network —
/// no `Fetching` line, declaration preserved verbatim. A `.npmrc` aimed at a dead
/// port makes any stray fetch fail loudly, so a clean exit IS the zero-download
/// proof. The companion assertion: a RANGE spec (`pnpm@^9`) does NOT short-circuit
/// — it must resolve through the registry and so dies against the dead port.
#[test]
fn warm_exact_re_pin_skips_the_network_while_a_range_still_resolves() {
    let dir = pm_tmpdir("warmpin");
    let (data, cache) = (pm_tmpdir("warmpin-data"), pm_tmpdir("warmpin-cache"));
    let version = "9.1.0";
    // The committed hex is reused verbatim, never re-verified — its value is
    // irrelevant to the short-circuit, only its `+sha512.` shape matters.
    let declared =
        r#"{"name":"warmpin","version":"1.0.0","packageManager":"pnpm@9.1.0+sha512.deadbeef"}"#;
    std::fs::write(dir.join("package.json"), declared).unwrap();
    // Dead registry: any fetch/resolve that reaches the network fails fast.
    std::fs::write(dir.join(".npmrc"), "registry=http://127.0.0.1:1/\n").unwrap();
    seed_pnpm_store(&cache, version);

    let spawn = |args: &[&str]| -> Output {
        let out = Command::new(nub_binary())
            .args(args)
            .current_dir(&dir)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .env_remove("npm_config_registry") // a dev-box override can't reroute the dead port
            .output()
            .expect("failed to spawn nub");
        Output {
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            code: out.status.code().unwrap_or(-1),
        }
    };

    // Warm exact re-pin: zero network, no Fetching line, declaration kept.
    let warm = spawn(&["pm", "use", "pnpm@9.1.0"]);
    assert_eq!(
        warm.code, 0,
        "warm exact re-pin must succeed offline:\nstdout: {}\nstderr: {}",
        warm.stdout, warm.stderr
    );
    assert!(
        !warm.combined().contains("Fetching"),
        "nothing was fetched, so no Fetching line may print:\n{}",
        warm.combined()
    );
    let after = std::fs::read_to_string(dir.join("package.json")).unwrap();
    assert!(
        after.contains("\"pnpm@9.1.0+sha512.deadbeef\""),
        "the existing exact+hash pin must survive the re-pin verbatim:\n{after}"
    );
    warm.assert_brand_clean();

    // A range spec is NOT the same version literal — it must resolve through the
    // registry, which is dead here, so it fails. (Proves the short-circuit is
    // gated to exact specs, never ranges/dist-tags.)
    let range = spawn(&["pm", "use", "pnpm@^9"]);
    assert_ne!(
        range.code, 0,
        "a range spec must resolve via the registry (dead here), not short-circuit:\nstdout: {}\nstderr: {}",
        range.stdout, range.stderr
    );
}

/// A gzipped `@yarnpkg/cli-dist@4.18.1` stand-in: `package/package.json` plus
/// `package/bin/yarn.js` holding [`BERRY_YARN_JS`]. Inline, like `init_cmd.rs`'s
/// fixtures, so the registry needs no test-only archive dependency.
const BERRY_TGZ_B64: &str = "H4sIAAAAAAAC/+3T0UrDMBTG8VzvKWa8UdCmcWkRvfFVahdKXU1Ksw1k7N09q1Ok11IG/n83JzkJyUXy9VW9qRpv+q+avaUY1B/LRencWMW05tYVP+Oxb235UKplrmawS9tqkOvV/3TQoXr3+km/fFRD6DeNqbv2ft2mrb7Tez+kNgZZdZl9zKy0XluZHvRps7RlZk5D+Taydj5h0j8eFwqX6px78+vF1Nz5z4vVNP/OFuR/DtdXZpeG8fl92C9DXPtFHUOKnc+62Nx8J//2mRQDAAAAAAAAAAAAAABcok+kkaIfACgAAA==";
const BERRY_YARN_JS: &str = "#!/usr/bin/env node\nconsole.log(\"4.18.1\");\n";

/// A loopback registry serving that release as npm does: the version manifest
/// (for `4.18.1` and for `latest`) and the tarball, plus the `yarn` package's
/// `berry` tag, which names 2.4.3 as on the public registry. Each connection
/// closes gracefully — `init_cmd.rs`'s `serve_one` explains why an abortive
/// close fails the client on every OS.
fn serve_berry_release() -> String {
    use base64::Engine as _;
    use sha2::{Digest as _, Sha512};
    use std::io::{Read as _, Write as _};
    let b64 = base64::engine::general_purpose::STANDARD;
    let tgz = std::sync::Arc::new(b64.decode(BERRY_TGZ_B64).unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let manifest = std::sync::Arc::new(
        serde_json::json!({
            "name": "@yarnpkg/cli-dist",
            "version": "4.18.1",
            "bin": { "yarn": "bin/yarn.js", "yarnpkg": "bin/yarn.js" },
            "dist": {
                "tarball": format!("{base}/cli-dist-4.18.1.tgz"),
                "integrity": format!("sha512-{}", b64.encode(Sha512::digest(tgz.as_slice()))),
            },
        })
        .to_string()
        .into_bytes(),
    );
    let berry_tag = std::sync::Arc::new(
        serde_json::json!({
            "name": "yarn",
            "version": "2.4.3",
            "bin": { "yarn": "./bin/yarn.js" },
            "dist": {
                "tarball": format!("{base}/yarn-2.4.3.tgz"),
                "integrity": format!("sha512-{}", b64.encode(Sha512::digest(b"unserved"))),
            },
        })
        .to_string()
        .into_bytes(),
    );
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let (tgz, manifest, berry_tag) = (tgz.clone(), manifest.clone(), berry_tag.clone());
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let (mut request, mut buf) = (Vec::new(), [0u8; 4096]);
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&request);
                let (status, body) = match head.split_whitespace().nth(1).unwrap_or_default() {
                    "/@yarnpkg/cli-dist/4.18.1" | "/@yarnpkg/cli-dist/latest" => {
                        ("200 OK", manifest.as_slice())
                    }
                    "/yarn/berry" => ("200 OK", berry_tag.as_slice()),
                    "/cli-dist-4.18.1.tgz" => ("200 OK", tgz.as_slice()),
                    _ => ("404 Not Found", b"{}".as_slice()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
                let _ = stream.shutdown(std::net::Shutdown::Write);
                while stream.read(&mut buf).is_ok_and(|n| n > 0) {}
            });
        }
    });
    base
}

/// `nub pm use yarn@<2+>` and `nub pm update` pin Yarn 2+ from
/// `@yarnpkg/cli-dist` with the hash Corepack writes: over the extracted
/// `yarn.js` (Corepack downloads that single file), not over the tarball, so a
/// Berry pin either tool wrote verifies in the other. A committed `yarnPath`
/// outranks the new pin, so `use` says so. A tag that only turns out to be
/// Berry once resolved (`yarn@berry`) still gets Berry's lockfile refusal.
#[test]
fn berry_use_and_update_pin_cli_dist_with_the_corepack_hash() {
    use sha2::{Digest as _, Sha512};
    let registry = serve_berry_release();
    let (data, cache) = (pm_tmpdir("berry-data"), pm_tmpdir("berry-cache"));
    let spawn = |dir: &Path, args: &[&str]| -> Output {
        let out = Command::new(nub_binary())
            .args(args)
            .current_dir(dir)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .env_remove("npm_config_registry")
            .output()
            .expect("failed to spawn nub");
        Output {
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            code: out.status.code().unwrap_or(-1),
        }
    };
    // A Berry yarn.lock already in place keeps `use` declaration-only.
    let project = |tag: &str, manifest: &str| {
        let dir = pm_tmpdir(tag);
        std::fs::write(dir.join("package.json"), manifest).unwrap();
        std::fs::write(dir.join(".npmrc"), format!("registry={registry}/\n")).unwrap();
        std::fs::write(dir.join("yarn.lock"), "__metadata:\n  version: 8\n").unwrap();
        dir
    };
    let pinned = |dir: &Path| -> String {
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap())
                .unwrap();
        manifest["packageManager"].as_str().unwrap().to_string()
    };
    let corepack_pin = format!(
        "yarn@4.18.1+sha512.{}",
        hex::encode(Sha512::digest(BERRY_YARN_JS))
    );

    let dir = project(
        "berry-use",
        r#"{"name":"app","packageManager":"yarn@1.22.19"}"#,
    );
    std::fs::create_dir_all(dir.join(".yarn/releases")).unwrap();
    std::fs::write(dir.join(".yarn/releases/yarn-4.2.2.cjs"), "// committed\n").unwrap();
    std::fs::write(
        dir.join(".yarnrc.yml"),
        "yarnPath: .yarn/releases/yarn-4.2.2.cjs\n",
    )
    .unwrap();
    let out = spawn(&dir, &["pm", "use", "yarn@4.18.1"]);
    assert_eq!(
        out.code,
        0,
        "use yarn@4.18.1 must pin Berry:\n{}",
        out.combined()
    );
    assert_eq!(pinned(&dir), corepack_pin, "the pin hash covers yarn.js");
    assert!(
        cache
            .join("nub/pm/yarn-berry/4.18.1/package/bin/yarn.js")
            .is_file(),
        "Berry is installed into its own store dir:\n{}",
        out.combined()
    );
    assert!(
        out.stderr.contains("yarnPath still points at"),
        "a committed yarnPath shadowing the new pin must be named:\n{}",
        out.combined()
    );
    out.assert_brand_clean();

    let dir = project(
        "berry-update",
        r#"{"name":"app","packageManager":"yarn@4.17.0"}"#,
    );
    let out = spawn(&dir, &["pm", "update"]);
    assert_eq!(
        out.code,
        0,
        "update must move a Berry pin:\n{}",
        out.combined()
    );
    assert_eq!(
        pinned(&dir),
        corepack_pin,
        "update re-pins to latest with the same hash rule"
    );

    let dir = pm_tmpdir("berry-tag");
    let manifest = r#"{"name":"app","version":"1.0.0"}"#;
    let npm_lock = r#"{"name":"app","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"app","version":"1.0.0"}}}"#;
    std::fs::write(dir.join("package.json"), manifest).unwrap();
    std::fs::write(dir.join("package-lock.json"), npm_lock).unwrap();
    std::fs::write(dir.join(".npmrc"), format!("registry={registry}/\n")).unwrap();
    let out = spawn(&dir, &["pm", "use", "yarn@berry"]);
    assert!(
        out.code != 0 && out.stderr.contains("can't convert package-lock.json"),
        "yarn@berry resolves to Berry, which refuses to convert npm's lockfile:\n{}",
        out.combined()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("package.json")).unwrap(),
        manifest
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("package-lock.json")).unwrap(),
        npm_lock
    );
    assert!(!dir.join("yarn.lock").exists());
}

/// Brand boundary on the not-a-command front door. pnpm 10.15 delegates its
/// own "not implemented" set (`access`/`edit`/`issues`/`profile`/`team`/…) to
/// the npm CLI, so `pnpm access` prints `npm error code EUSAGE`. nub must NOT
/// inherit that leak: a command nub does not implement is refused with a
/// nub-branded message, never an `npm error` (or `aube`) line, on every output
/// stream. This locks the brand contract regardless of how the refusal message
/// is later worded or which exit code it carries.
///
/// `set-script` and `token` are deliberately excluded — nub ships native verbs
/// for both (a superset of pnpm's not-implemented list, v0.1.9), verified
/// clean elsewhere; they are not refused.
#[test]
fn unimplemented_pm_commands_never_leak_npm() {
    let dir = pm_tmpdir("noleak");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"x","version":"1.0.0"}"#,
    )
    .unwrap();

    // pnpm's npm-delegated "not implemented" set, plus a wholly unsupported
    // word. None of these is a nub command; each must be refused brand-clean.
    for cmd in [
        "access",
        "edit",
        "issues",
        "prefix",
        "profile",
        "team",
        "xmas",
        "totallyfakecommand",
    ] {
        let out = run_nub(&dir, &[cmd]);
        assert_ne!(out.code, 0, "`nub {cmd}` is not a command — must fail");
        out.assert_brand_clean();
        let lower = out.combined().to_lowercase();
        assert!(
            !lower.contains("npm error"),
            "`nub {cmd}` must not leak an npm error (pnpm delegates these to npm; nub does not):\nstdout: {}\nstderr: {}",
            out.stdout,
            out.stderr
        );
        assert!(
            out.combined().contains("nub"),
            "the refusal must be nub-branded:\nstdout: {}\nstderr: {}",
            out.stdout,
            out.stderr
        );
    }
}
