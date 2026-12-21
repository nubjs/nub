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

    fn command(&self, dir: &str, args: &[&str]) -> Command {
        let home: &Path = &self.root.join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_nub"));
        command
            .args(args)
            .current_dir(self.root.join(dir))
            .env_remove("CI")
            .env_remove("NODE_COMPAT")
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("NUB_SELF_SHIM", "0");
        command
    }

    fn nub(&self, dir: &str, args: &[&str]) -> Output {
        self.command(dir, args).output().expect("spawn nub")
    }

    /// Pack `dep` with `index.js` holding `contents`, and return the archive.
    fn pack(&self, contents: &str) -> Vec<u8> {
        self.pack_in("dep", contents)
    }

    /// Pack the package `name` in the directory of that name.
    fn pack_in(&self, name: &str, contents: &str) -> Vec<u8> {
        self.write(&format!("{name}/index.js"), contents);
        self.succeeds(name, &["pack"]);
        let archive = self.root.join(format!("{name}/{name}-1.0.0.tgz"));
        let bytes = std::fs::read(&archive).unwrap();
        std::fs::remove_file(archive).unwrap();
        bytes
    }

    /// Rewrite the archive at `path` in place and put its mtime back; the
    /// write keeps its mode, and the caller keeps its size.
    fn rebuild(&self, path: &str, bytes: &[u8]) {
        let archive = self.root.join(path);
        let mtime = std::fs::metadata(&archive).unwrap().modified().unwrap();
        std::fs::write(&archive, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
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
        self.frozen_refuses_in("app", &[]);
    }

    #[track_caller]
    fn frozen_refuses_in(&self, dir: &str, args: &[&str]) {
        let args = [&["install", "--frozen-lockfile"], args].concat();
        let out = self.nub(dir, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains("ERR_NUB_OUTDATED_LOCKFILE"),
            "nub {args:?} should refuse the lockfile:\n{stderr}"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The formats that record a `file:` tarball's checksum, with the
/// `packageManager` pin that selects each.
const CHECKSUM_LOCKFILES: [(Option<&str>, &str); 4] = [
    (None, "nub.lock"),
    (Some("pnpm@11.28.7"), "pnpm-lock.yaml"),
    (Some("bun@1.2.0"), "bun.lock"),
    (Some("npm@11.0.0"), "package-lock.json"),
];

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
        std::fs::write(fixture.root.join("app/dep.tgz"), fixture.pack(contents)).unwrap();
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
    // Nothing on disk changed since, and the next install still records it.
    fixture.succeeds("app", &["install"]);
    assert_eq!(fixture.read("app/nub.lock"), pinned);

    pack("module.exports = 'second'\n");
    // The lockfile records the archive's checksum, so a frozen install refuses the new one.
    fixture.frozen_refuses();
    fixture.succeeds("app", &["install"]);
    assert!(
        fixture
            .read("app/node_modules/dep/index.js")
            .contains("second")
    );
}

/// A rebuild that keeps the archive's size, mtime and mode is still a change:
/// the next install reinstalls it and records its new checksum, and a frozen
/// install refuses it, under every format that records one. `npm ci` refuses it
/// too, as a checksum failure.
#[test]
fn a_tarball_rebuilt_in_place_is_installed_again() {
    for (manager, lockfile) in CHECKSUM_LOCKFILES {
        let fixture = Fixture::new();
        let pin = manager.map_or(String::new(), |pin| format!(r#""packageManager":"{pin}","#));
        fixture.write(
            "app/package.json",
            &format!(
                r#"{{"name":"app","version":"1.0.0",{pin}"dependencies":{{"dep":"file:./dep.tgz"}}}}"#
            ),
        );
        fixture.write("dep/package.json", &local_package("dep", ""));
        // The same bytes in another order pack to the same size.
        let first = fixture.pack("module.exports = 'QZ'\n");
        let second = fixture.pack("module.exports = 'ZQ'\n");
        assert_eq!(first.len(), second.len(), "the rebuild must keep the size");

        let lockfile_path = format!("app/{lockfile}");
        let rebuild = |bytes: &[u8]| fixture.rebuild("app/dep.tgz", bytes);
        let installed = || fixture.read("app/node_modules/dep/index.js");
        std::fs::write(fixture.root.join("app/dep.tgz"), &first).unwrap();
        fixture.succeeds("app", &["install"]);
        let locked = fixture.read(&lockfile_path);

        // The same command again, so nothing but the archive tells it apart.
        rebuild(&second);
        fixture.succeeds("app", &["install"]);
        assert!(
            installed().contains("ZQ"),
            "{lockfile}: the warm install kept the old archive"
        );
        let relocked = fixture.read(&lockfile_path);
        assert_ne!(
            relocked, locked,
            "{lockfile} must record the rebuilt archive's checksum"
        );

        rebuild(&first);
        fixture.frozen_refuses();
        fixture.succeeds("app", &["install"]);
        assert!(
            installed().contains("QZ"),
            "{lockfile}: the rebuilt archive was not installed"
        );
        assert_ne!(fixture.read(&lockfile_path), relocked);
    }
}

/// A frozen install answers for the archives it links. A rebuilt tarball that
/// `--prod` or `-D` leaves out passes, as it passes `npm ci --omit=dev` and
/// pnpm's and bun's frozen production installs; one the install links is
/// still refused.
#[test]
fn a_frozen_install_checks_only_the_archives_it_links() {
    for (manager, lockfile) in CHECKSUM_LOCKFILES {
        let fixture = Fixture::new();
        let pin = manager.map_or(String::new(), |pin| format!(r#""packageManager":"{pin}","#));
        fixture.write(
            "app/package.json",
            &format!(
                r#"{{"name":"app","version":"1.0.0",{pin}"dependencies":{{"p":"file:./p.tgz"}},"devDependencies":{{"d":"file:./d.tgz"}}}}"#
            ),
        );
        let pack = |name: &str| {
            fixture.write(&format!("{name}/package.json"), &local_package(name, ""));
            let first = fixture.pack_in(name, "module.exports = 'QZ'\n");
            std::fs::write(fixture.root.join(format!("app/{name}.tgz")), &first).unwrap();
            (first, fixture.pack_in(name, "module.exports = 'ZQ'\n"))
        };
        let (p, p_rebuilt) = pack("p");
        let (d, d_rebuilt) = pack("d");
        assert_eq!(p.len(), p_rebuilt.len(), "the rebuild must keep the size");
        fixture.succeeds("app", &["install"]);
        let modules = fixture.root.join("app/node_modules");

        fixture.rebuild("app/d.tgz", &d_rebuilt);
        std::fs::remove_dir_all(&modules).unwrap();
        fixture.succeeds("app", &["install", "--frozen-lockfile", "--prod"]);
        assert!(
            modules.join("p/index.js").is_file() && !modules.join("d").exists(),
            "{lockfile}: the production install linked the wrong packages"
        );
        fixture.frozen_refuses();

        fixture.rebuild("app/d.tgz", &d);
        fixture.rebuild("app/p.tgz", &p_rebuilt);
        fixture.succeeds("app", &["install", "--frozen-lockfile", "-D"]);
        fixture.frozen_refuses_in("app", &["--prod"]);
    }
}

/// `--filter` narrows the check the same way: a rebuilt tarball in a member the
/// install leaves out passes, one in a member it links is refused.
#[test]
fn a_filtered_frozen_install_checks_only_its_members_archives() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#,
    );
    fixture.write(
        "app/packages/a/package.json",
        &local_package("a", r#""dep":"file:./dep.tgz""#),
    );
    fixture.write("app/packages/b/package.json", &local_package("b", ""));
    fixture.write("dep/package.json", &local_package("dep", ""));
    let first = fixture.pack("module.exports = 'QZ'\n");
    let rebuilt = fixture.pack("module.exports = 'ZQ'\n");
    std::fs::write(fixture.root.join("app/packages/a/dep.tgz"), &first).unwrap();
    fixture.succeeds("app", &["install"]);

    fixture.rebuild("app/packages/a/dep.tgz", &rebuilt);
    fixture.succeeds("app", &["install", "--frozen-lockfile", "--filter", "b"]);
    fixture.frozen_refuses_in("app", &["--filter", "a"]);
}

/// Each install reads one hash of a `file:` tarball: a frozen install's two
/// verdicts on it, whether to refuse the lockfile and whether a plain install
/// would still update it, share one, and the warm path hashes it last, so an
/// install that something else sends on does not hash it twice.
#[test]
fn an_install_hashes_each_local_archive_once() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        &local_package("app", r#""dep":"file:./dep.tgz","util":"file:./util""#),
    );
    fixture.write("app/util/package.json", &local_package("util", ""));
    fixture.write("dep/package.json", &local_package("dep", ""));
    let archive = fixture.pack("module.exports = 'dep'\n");
    std::fs::write(fixture.root.join("app/dep.tgz"), archive).unwrap();
    fixture.succeeds("app", &["install"]);
    let diag = fixture.root.join("diag.jsonl");
    let hashes = |args: &[&str]| {
        let _ = std::fs::remove_file(&diag);
        let out = fixture
            .command("app", args)
            .env("NUB_DIAG_FILE", &diag)
            .output()
            .expect("spawn nub");
        assert!(
            out.status.success(),
            "nub {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&diag)
            .unwrap()
            .lines()
            .filter(|line| line.contains(r#""name":"local_archive_hash""#))
            .count()
    };

    // The changed directory sends the warm path on before it reaches the archive.
    fixture.write("app/util/index.js", "module.exports = 'util'\n");
    let after_directory_change = hashes(&["install"]);
    assert_eq!(
        after_directory_change, 1,
        "an install after a file: directory changed hashed dep.tgz {after_directory_change} times"
    );
    // Without a tree the warm path stops before it hashes anything.
    std::fs::remove_dir_all(fixture.root.join("app/node_modules")).unwrap();
    let frozen = hashes(&["install", "--frozen-lockfile"]);
    assert_eq!(
        frozen, 1,
        "the frozen install hashed dep.tgz {frozen} times"
    );
}

/// npm links a `file:` directory and installs its dependencies, dev ones
/// included, when it sits inside the project; one outside gets nothing. The
/// lockfile is npm's own (npm 11.20.0), for `app/dep` with a `file:` child
/// `leaf` among its devDependencies and a sibling `app/util`, and `outside`
/// beyond the project.
#[test]
fn an_npm_file_directory_is_linked_with_its_own_dependencies() {
    let npm_lock = include_str!(
        "../../../vendor/aube/crates/aube-lockfile/tests/fixtures/npm-native-file-links.json"
    )
    .replace("\r\n", "\n");
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        &local_package("app", r#""dep":"file:./dep","outside":"file:../outside""#),
    );
    let dep = |dev: &str| {
        format!(
            r#"{{"name":"dep","version":"1.0.0","dependencies":{{"util":"file:../util"}},"devDependencies":{{{dev}}}}}"#
        )
    };
    fixture.write("app/dep/package.json", &dep(r#""leaf":"file:./leaf""#));
    fixture.write("app/dep/leaf/package.json", &local_package("leaf", ""));
    fixture.write("app/util/package.json", &local_package("util", ""));
    fixture.write(
        "outside/package.json",
        &local_package("outside", r#""util":"file:../app/util""#),
    );
    fixture.write("app/package-lock.json", &npm_lock);

    fixture.succeeds("app", &["install", "--frozen-lockfile"]);
    for installed in ["dep/node_modules/leaf", "dep/node_modules/util"] {
        assert!(
            fixture
                .root
                .join("app")
                .join(installed)
                .join("package.json")
                .exists(),
            "{installed} is missing"
        );
    }
    assert!(!fixture.root.join("outside/node_modules").exists());
    fixture.write("app/dep/index.js", "module.exports = 'linked'\n");
    assert_eq!(
        fixture.read("app/node_modules/dep/index.js"),
        "module.exports = 'linked'\n",
        "a `file:` directory is linked, not copied"
    );

    fixture.succeeds("app", &["install"]);
    assert_eq!(
        fixture.read("app/package-lock.json"),
        npm_lock,
        "an unchanged lockfile npm wrote is kept as it is"
    );

    // An edit inside the directory reaches the lockfile on a plain install,
    // which must not take the warm path, and fails a frozen one.
    fixture.write("app/extra/package.json", &local_package("extra", ""));
    fixture.write(
        "app/dep/package.json",
        &dep(r#""leaf":"file:./leaf","extra":"file:../extra""#),
    );
    fixture.succeeds("app", &["install"]);
    let lock = fixture.read("app/package-lock.json");
    for entry in [
        r#""extra": {"#,
        r#""dep/leaf": {"#,
        r#""extra": "file:../extra""#,
    ] {
        assert!(lock.contains(entry), "missing {entry}:\n{lock}");
    }
    assert!(
        fixture
            .root
            .join("app/dep/node_modules/extra/package.json")
            .exists()
    );
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);

    fixture.write("app/dep/package.json", &dep(r#""leaf":"file:./leaf""#));
    fixture.frozen_refuses();
    fixture.succeeds("app", &["install"]);
    assert_eq!(fixture.read("app/package-lock.json"), npm_lock);
}

/// A project that writes `package-lock.json` from its first install links a
/// `file:` directory, so that install runs the directory's own build, as npm
/// does, rather than leaving it to a later one.
#[test]
fn a_first_npm_install_builds_a_linked_directory() {
    let fx = Fixture::new();
    fx.write("app/.npmrc", "default-lockfile-format=npm\n");
    fx.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"file:./dep"}}"#,
    );
    fx.write(
        "app/dep/package.json",
        r#"{"name":"dep","version":"1.0.0","scripts":{"prepare":"node -e \"require('fs').writeFileSync('built','')\""}}"#,
    );
    fx.succeeds("app", &["install"]);
    assert!(fx.root.join("app/package-lock.json").exists());
    assert!(
        fx.root.join("app/dep/built").exists(),
        "the first install should run the linked directory's prepare script"
    );
}

/// A linked directory is installed through the edge that links it: a
/// production install leaves out one only a devDependency reaches, and a
/// `--filter` install brings along the ones its selection links. The root
/// stays a project when a member links back to it.
#[test]
fn an_install_selection_follows_npm_file_links() {
    let fx = Fixture::new();
    fx.write("app/.npmrc", "default-lockfile-format=npm\n");
    fx.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","private":true,"workspaces":["packages/*"],"dependencies":{"keep":"file:./keep"},"devDependencies":{"tool":"file:./tool"}}"#,
    );
    fx.write(
        "app/keep/package.json",
        &local_package("keep", r#""kept":"file:./kept""#),
    );
    fx.write("app/keep/kept/package.json", &local_package("kept", ""));
    fx.write(
        "app/tool/package.json",
        &local_package("tool", r#""helper":"file:./helper""#),
    );
    fx.write("app/tool/helper/package.json", &local_package("helper", ""));
    fx.write(
        "app/packages/a/package.json",
        r#"{"name":"a","version":"1.0.0","dependencies":{"shared":"file:../../vendor/shared"},"devDependencies":{"app":"file:../.."}}"#,
    );
    fx.write(
        "app/vendor/shared/package.json",
        &local_package("shared", r#""leaf":"file:./leaf""#),
    );
    fx.write(
        "app/vendor/shared/leaf/package.json",
        &local_package("leaf", ""),
    );
    fx.succeeds("app", &["install"]);
    assert!(fx.root.join("app/package-lock.json").exists());
    let installed = |path: &str| fx.root.join("app").join(path).join("package.json").exists();
    let clean = || {
        for dir in [
            "node_modules",
            "keep/node_modules",
            "tool/node_modules",
            "packages/a/node_modules",
            "vendor/shared/node_modules",
        ] {
            let _ = std::fs::remove_dir_all(fx.root.join("app").join(dir));
        }
    };

    clean();
    fx.succeeds("app", &["install", "--prod"]);
    assert!(installed("keep/node_modules/kept"));
    assert!(
        !installed("tool/node_modules/helper"),
        "a production install should leave out what only a devDependency links"
    );

    clean();
    fx.succeeds("app", &["install", "--filter", "a"]);
    assert!(
        installed("vendor/shared/node_modules/leaf"),
        "a filtered install should install the directories its selection links"
    );
}

fn npm_fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendor/aube/crates/aube-lockfile/tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()))
        .replace("\r\n", "\n")
}

/// npm never reads a `dependencies` entry that `optionalDependencies` also
/// names, so its lockfile (npm 11.19.0) records the root's link to member `a`
/// from the other two sections. Every declaration it records is compared, as
/// `npm install` rewrites the entry when any of them changes.
#[test]
fn npm_s_lockfile_records_the_declarations_npm_reads() {
    let npm_lock = npm_fixture("npm-native-member-optional-dedupe.json");
    let fx = Fixture::new();
    let root = |dependency: &str, dev: Option<&str>, optional: &str| {
        let dev = dev.map_or(String::new(), |spec| {
            format!(r#","devDependencies":{{"a":"{spec}"}}"#)
        });
        format!(
            r#"{{"name":"root","version":"1.0.0","workspaces":["packages/*"],"dependencies":{{"a":"{dependency}"}},"optionalDependencies":{{"a":"{optional}"}}{dev}}}"#
        )
    };
    fx.write("app/packages/a/package.json", &local_package("a", ""));
    fx.write(
        "app/other/package.json",
        r#"{"name":"a","version":"2.0.0"}"#,
    );
    fx.write(
        "app/package.json",
        &root("file:./other", Some("*"), "file:./packages/a"),
    );
    fx.write("app/package-lock.json", &npm_lock);

    fx.succeeds("app", &["install", "--frozen-lockfile"]);
    assert!(
        fx.read("app/node_modules/a/package.json")
            .contains(r#""version":"1.0.0""#),
        "the root links the member"
    );
    fx.succeeds("app", &["install"]);
    assert_eq!(fx.read("app/package-lock.json"), npm_lock);
    // The entry npm drops says nothing.
    fx.write(
        "app/package.json",
        &root("file:./packages/a", Some("*"), "file:./packages/a"),
    );
    fx.succeeds("app", &["install", "--frozen-lockfile"]);

    for (dev, optional) in [
        (Some("1.0.0"), "file:./packages/a"),
        (None, "file:./packages/a"),
        (Some("*"), "*"),
    ] {
        fx.write("app/package.json", &root("file:./other", dev, optional));
        fx.frozen_refuses();
    }
}

/// npm installs member `a`'s dev link to member `b` under another name with
/// `a`'s dev dependencies, so `npm ci --omit=dev` leaves it out of the root it
/// hoists it to. A production install leaves it out from npm's lockfile
/// (npm 11.19.0), from a first resolve, and from Nub's own lockfile. A full
/// install links it where `npm ci` does under the hoisted linker, at the
/// root, and with its declarer under the isolated one.
#[test]
fn a_member_s_dev_link_to_another_member_is_left_out_of_a_production_install() {
    for (linker, full_install_at) in [
        ("isolated", "packages/a/node_modules/alias"),
        ("hoisted", "node_modules/alias"),
    ] {
        let fx = Fixture::new();
        fx.write(
            "app/.npmrc",
            &format!("default-lockfile-format=npm\nnode-linker={linker}\n"),
        );
        fx.write(
            "app/package.json",
            r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
        );
        fx.write(
            "app/packages/a/package.json",
            r#"{"name":"a","version":"1.0.0","devDependencies":{"alias":"file:../b"}}"#,
        );
        fx.write("app/packages/b/package.json", &local_package("b", ""));
        let linked = |path: &str| fx.root.join("app").join(path).join("package.json").exists();
        let clean = || {
            for dir in [
                "node_modules",
                "packages/a/node_modules",
                "packages/b/node_modules",
            ] {
                let _ = std::fs::remove_dir_all(fx.root.join("app").join(dir));
            }
        };
        let check = |install: &str, full: bool| {
            for (path, expected) in [
                ("node_modules/a", true),
                ("node_modules/b", true),
                (
                    "node_modules/alias",
                    full && full_install_at == "node_modules/alias",
                ),
                (
                    "packages/a/node_modules/alias",
                    full && full_install_at == "packages/a/node_modules/alias",
                ),
            ] {
                assert_eq!(linked(path), expected, "{linker}, {install}: {path}");
            }
        };
        let from_lockfile = |lockfile: &str| {
            fx.succeeds("app", &["install", "--frozen-lockfile", "--prod"]);
            check(&format!("{lockfile}, --prod"), false);
            fx.succeeds("app", &["install", "--frozen-lockfile"]);
            check(lockfile, true);
            fx.succeeds("app", &["install", "--frozen-lockfile", "--prod"]);
            check(&format!("{lockfile}, --prod after a full install"), false);
        };

        fx.write(
            "app/package-lock.json",
            &npm_fixture("npm-native-member-alias-of-member.json"),
        );
        from_lockfile("npm's lockfile");
        for (args, full) in [
            (&["install", "--prod"][..], false),
            (&["install"][..], true),
        ] {
            clean();
            std::fs::remove_file(fx.root.join("app/package-lock.json")).unwrap();
            fx.succeeds("app", args);
            check(&format!("a first resolve, {args:?}"), full);
            clean();
            from_lockfile("Nub's lockfile");
        }
    }
}

/// npm's tree serves member `a`'s dependency on member `b`, named by range,
/// from the root's link to `b` (npm 11.19.0), so the hoisted linker links
/// nothing under `a`, on a first resolve as from the lockfile it writes.
#[test]
fn a_member_s_dependency_on_a_sibling_is_served_from_the_root_under_hoisted() {
    let fx = Fixture::new();
    fx.write(
        "app/.npmrc",
        "default-lockfile-format=npm\nnode-linker=hoisted\n",
    );
    fx.write(
        "app/package.json",
        r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
    );
    fx.write(
        "app/packages/a/package.json",
        &local_package("a", r#""b":"^1.0.0""#),
    );
    fx.write("app/packages/b/package.json", &local_package("b", ""));
    let app = fx.root.join("app");
    for install in [&["install"][..], &["install", "--frozen-lockfile"]] {
        for dir in ["node_modules", "packages/a/node_modules"] {
            let _ = std::fs::remove_dir_all(app.join(dir));
        }
        fx.succeeds("app", install);
        assert!(
            app.join("node_modules/b/package.json").exists(),
            "{install:?}: the root links b"
        );
        assert!(
            std::fs::symlink_metadata(app.join("packages/a/node_modules/b")).is_err(),
            "{install:?}: nothing links b under a"
        );
    }
}

/// npm's lockfile (npm 11.19.0) records a member's name declared in two
/// sections under both, so an edit to the one `devDependencies` replaces is
/// compared as well.
#[test]
fn a_member_s_replaced_declaration_is_compared_with_npm_s_lockfile() {
    let fx = Fixture::new();
    fx.write(
        "app/package.json",
        r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
    );
    let a = |dependency: &str| {
        format!(
            r#"{{"name":"a","version":"1.0.0","dependencies":{{"tool":"{dependency}"}},"devDependencies":{{"tool":"file:../b"}}}}"#
        )
    };
    fx.write("app/packages/a/package.json", &a("file:../c"));
    fx.write("app/packages/b/package.json", &local_package("b", ""));
    fx.write("app/packages/c/package.json", &local_package("c", ""));
    fx.write(
        "app/package-lock.json",
        &npm_fixture("npm-native-member-two-sections.json"),
    );
    fx.succeeds("app", &["install", "--frozen-lockfile"]);
    fx.write("app/packages/a/package.json", &a("file:../b"));
    fx.frozen_refuses();
}
