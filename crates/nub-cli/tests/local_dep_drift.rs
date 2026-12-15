//! `nub install` after a `file:` package changes. The importer's specifier stays
//! the same, so the lockfile has to be compared with the package's own manifest.
//! Offline by construction: every dependency is a local one.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "nub-local-drift-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join("home")).unwrap();
        Self { root }
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root.join(path)).unwrap()
    }

    fn nub(&self, dir: &str, args: &[&str]) -> Output {
        let home: &Path = &self.root.join("home");
        Command::new(env!("CARGO_BIN_EXE_nub"))
            .args(args)
            .current_dir(self.root.join(dir))
            .env_remove("CI")
            .env_remove("NODE_COMPAT")
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("NUB_SELF_SHIM", "0")
            .output()
            .expect("spawn nub")
    }

    #[track_caller]
    fn succeeds(&self, dir: &str, args: &[&str]) {
        let out = self.nub(dir, args);
        assert!(
            out.status.success(),
            "nub {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[track_caller]
    fn frozen_refuses(&self) {
        let out = self.nub("app", &["install", "--frozen-lockfile"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains("ERR_NUB_OUTDATED_LOCKFILE"),
            "frozen install should refuse the lockfile:\n{stderr}"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn local_package(name: &str, dependencies: &str) -> String {
    format!(r#"{{"name":"{name}","version":"1.0.0","dependencies":{{{dependencies}}}}}"#)
}

#[test]
fn a_change_inside_a_file_dependency_reaches_the_lockfile() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        &local_package("app", r#""dep":"file:./dep""#),
    );
    fixture.write("app/dep/package.json", &local_package("dep", ""));
    fixture.write("app/leaf/package.json", &local_package("leaf", ""));
    fixture.write("app/other/package.json", &local_package("leaf", ""));
    fixture.succeeds("app", &["install"]);
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);

    for (dependencies, recorded) in [
        (r#""leaf":"file:../leaf""#, "leaf@file:leaf"),
        (r#""leaf":"file:../other""#, "leaf@file:other"),
        ("", ""),
    ] {
        fixture.write("app/dep/package.json", &local_package("dep", dependencies));
        fixture.frozen_refuses();
        // The removal goes through `--lockfile-only`, which has its own freshness check.
        let update: &[&str] = if dependencies.is_empty() {
            &["install", "--lockfile-only"]
        } else {
            &["install"]
        };
        fixture.succeeds("app", update);
        let lock = fixture.read("app/nub.lock");
        if recorded.is_empty() {
            assert!(
                !lock.contains("leaf@"),
                "removed dependency stayed:\n{lock}"
            );
        } else {
            assert!(lock.contains(recorded), "missing {recorded}:\n{lock}");
        }
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
    }
}

#[test]
fn frozen_follows_the_pinned_pnpm_version() {
    for (pin, accepts) in [
        ("pnpm@10.0.0", true),
        ("pnpm@11.28.6", true),
        ("pnpm@11.28.7", false),
    ] {
        let fixture = Fixture::new();
        fixture.write(
            "app/package.json",
            &format!(
                r#"{{"name":"app","version":"1.0.0","packageManager":"{pin}","dependencies":{{"dep":"file:./dep"}}}}"#
            ),
        );
        fixture.write("app/dep/package.json", &local_package("dep", ""));
        fixture.write("app/leaf/package.json", &local_package("leaf", ""));
        fixture.succeeds("app", &["install"]);
        fixture.write(
            "app/dep/package.json",
            &local_package("dep", r#""leaf":"file:../leaf""#),
        );

        if accepts {
            fixture.succeeds("app", &["install", "--frozen-lockfile"]);
        } else {
            fixture.frozen_refuses();
        }
        // The plain install updates it, even after a frozen one let it pass.
        fixture.succeeds("app", &["install"]);
        let lock = fixture.read("app/pnpm-lock.yaml");
        assert!(lock.contains("leaf@file:leaf"), "{pin}:\n{lock}");
    }
}

#[test]
fn a_rebuilt_tarball_is_installed_again() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        &local_package("app", r#""dep":"file:./dep.tgz""#),
    );
    fixture.write("dep/package.json", &local_package("dep", ""));
    let pack = |contents: &str| {
        fixture.write("dep/index.js", contents);
        fixture.succeeds("dep", &["pack"]);
        std::fs::rename(
            fixture.root.join("dep/dep-1.0.0.tgz"),
            fixture.root.join("app/dep.tgz"),
        )
        .unwrap();
    };

    pack("module.exports = 'first'\n");
    fixture.succeeds("app", &["install"]);
    assert!(
        fixture
            .read("app/node_modules/dep/index.js")
            .contains("first")
    );

    // A lockfile written without a checksum still installs frozen, and gets one from the
    // next install that may write it.
    let pinned = fixture.read("app/nub.lock");
    let start = pinned.find("integrity: sha512-").expect("tarball checksum");
    let end = start + pinned[start..].find(", ").unwrap() + 2;
    fixture.write("app/nub.lock", &[&pinned[..start], &pinned[end..]].concat());
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);

    pack("module.exports = 'second'\n");
    fixture.succeeds("app", &["install"]);
    assert!(
        fixture
            .read("app/node_modules/dep/index.js")
            .contains("second")
    );
    assert!(fixture.read("app/nub.lock").contains("integrity: sha512-"));

    pack("module.exports = 'third'\n");
    // The lockfile records the archive's checksum, so a frozen install refuses the new one.
    fixture.frozen_refuses();
    fixture.succeeds("app", &["install"]);
    assert!(
        fixture
            .read("app/node_modules/dep/index.js")
            .contains("third")
    );
}
