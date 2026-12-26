//! `nub install` after a `file:` package changes. The importer's specifier stays
//! the same, so the lockfile has to be compared with the package's own manifest.
//! Offline by construction: every dependency is a local one.

mod scratch;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = scratch::dir().join(format!(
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

    /// The entry of `app/package-lock.json` under `path`.
    fn lock_entry(&self, path: &str) -> serde_json::Value {
        let lock: serde_json::Value =
            serde_json::from_str(&self.read("app/package-lock.json")).unwrap();
        lock["packages"][path].clone()
    }

    fn command(&self, dir: &str, args: &[&str]) -> Command {
        let mut command = scratch::nub();
        command
            .args(args)
            .current_dir(self.root.join(dir))
            .envs(scratch::home_env(&self.root.join("home")))
            .env("CI", "false")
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

/// A `nub.lock` with its one archive's checksum taken out.
fn without_checksum(lockfile: &str) -> String {
    let start = lockfile
        .find("integrity: sha512-")
        .expect("tarball checksum");
    let end = start + lockfile[start..].find(", ").unwrap() + 2;
    [&lockfile[..start], &lockfile[end..]].concat()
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
fn an_install_and_the_frozen_check_take_the_override_the_pinned_pnpm_selects() {
    let bare = ("dep", "file:./bare");
    let ranged = ("dep@^1", "file:./ranged");
    // Every pnpm takes the range-keyed override, but for pnpm through 11.28.12
    // when the bare one is declared last.
    let pins = ["pnpm@11.28.12", "pnpm@11.28.13"];
    for (pin, next, bare_last_wins) in [(pins[0], pins[1], true), (pins[1], pins[0], false)] {
        for [first, last] in [[bare, ranged], [ranged, bare]] {
            let fixture = Fixture::new();
            let pinned = |pin: &str| {
                format!(
                    r#"{{"name":"app","version":"1.0.0","packageManager":"{pin}","dependencies":{{"dep":"^1.0.0"}}}}"#
                )
            };
            fixture.write("app/package.json", &pinned(pin));
            let overrides = [first, last]
                .map(|(key, value)| format!("  {key}: {value}\n"))
                .concat();
            fixture.write(
                "app/pnpm-workspace.yaml",
                &format!("packages: []\noverrides:\n{overrides}"),
            );
            fixture.write("app/bare/package.json", &local_package("dep", ""));
            fixture.write("app/ranged/package.json", &local_package("dep", ""));

            fixture.succeeds("app", &["install"]);
            let lock = fixture.read("app/pnpm-lock.yaml");
            let [picked, other] = if bare_last_wins && last == bare {
                [bare, ranged]
            } else {
                [ranged, bare]
            }
            // pnpm records `file:./bare` as `file:bare`.
            .map(|(_, value)| format!("specifier: {}\n", value.replace("./", "")));
            assert!(
                lock.contains(&picked) && lock.contains(&format!("overrides:\n{overrides}")),
                "{pin}, {first:?} then {last:?}:\n{lock}"
            );
            fixture.succeeds("app", &["install", "--frozen-lockfile"]);
            fixture.write("app/pnpm-lock.yaml", &lock.replace(&picked, &other));
            fixture.frozen_refuses();

            // A plain install follows a new pin, though nothing else changed.
            fixture.write("app/pnpm-lock.yaml", &lock);
            fixture.write("app/package.json", &pinned(next));
            fixture.succeeds("app", &["install"]);
            fixture.succeeds("app", &["install", "--frozen-lockfile"]);
        }
    }
}

// npm takes the first override declared, Bun a range-keyed one ahead of a bare one.
#[test]
fn an_install_takes_the_override_the_projects_package_manager_selects() {
    for (pin, picked) in [("npm@11.5.0", "bare"), ("bun@1.5.0", "ranged")] {
        let fixture = Fixture::new();
        fixture.write(
            "app/package.json",
            &format!(
                r#"{{"name":"app","version":"1.0.0","packageManager":"{pin}","workspaces":["packages/*"],"overrides":{{"dep":"file:./bare","dep@^1":"file:./ranged"}}}}"#
            ),
        );
        // npm refuses to override a dependency of the root project itself.
        fixture.write(
            "app/packages/a/package.json",
            &local_package("a", r#""dep":"^1.0.0""#),
        );
        for dir in ["bare", "ranged"] {
            fixture.write(
                &format!("app/{dir}/package.json"),
                &local_package("dep", ""),
            );
            fixture.write(&format!("app/{dir}/which"), dir);
        }

        fixture.succeeds("app", &["install"]);
        let installed = ["app/packages/a", "app"]
            .map(|dir| format!("{dir}/node_modules/dep/which"))
            .into_iter()
            .find(|path| fixture.root.join(path).exists());
        assert_eq!(fixture.read(&installed.expect(pin)), picked, "{pin}");
    }
}

// `^2.0.0`, the range the first override's package would give, meets the second.
#[test]
fn an_update_declares_the_range_it_is_given_and_never_an_overrides() {
    for declared in ["^1.0.0", "catalog:"] {
        let fixture = Fixture::new();
        fixture.write(
            "app/package.json",
            &format!(
                r#"{{"name":"app","version":"1.0.0","workspaces":{{"packages":[],"catalog":{{"dep":"^1.0.0"}}}},"dependencies":{{"dep":"{declared}"}},"overrides":{{"dep@^1":"file:./two","dep@^2":"file:./three"}}}}"#
            ),
        );
        for (dir, version) in [("two", "2.0.0"), ("three", "3.0.0")] {
            fixture.write(
                &format!("app/{dir}/package.json"),
                &local_package("dep", "").replace("1.0.0", version),
            );
        }
        fixture.succeeds("app", &["install"]);
        let manifest = fixture.read("app/package.json");
        let lock = fixture.read("app/nub.lock");
        assert!(lock.contains("specifier: file:two\n"), "{lock}");

        fixture.succeeds("app", &["update", "dep"]);
        assert_eq!(fixture.read("app/package.json"), manifest);
        assert_eq!(fixture.read("app/nub.lock"), lock);

        if declared == "^1.0.0" {
            fixture.succeeds("app", &["update", "dep@2.0.0"]);
            let manifest = fixture.read("app/package.json");
            let compact = manifest.replace([' ', '\n'], "");
            assert!(
                compact.contains(r#""dependencies":{"dep":"^2.0.0"}"#),
                "{manifest}"
            );
            let lock = fixture.read("app/nub.lock");
            assert!(lock.contains("specifier: file:three\n"), "{lock}");
        }
    }
}

// An optional declaration wins over the regular one of the same name.
#[test]
fn an_update_keeps_the_ranges_of_a_name_an_override_decides_in_either_section() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"^1.0.0"},"optionalDependencies":{"dep":"^2.0.0"},"overrides":{"dep@^2":"file:./three"}}"#,
    );
    fixture.write(
        "app/three/package.json",
        &local_package("dep", "").replace("1.0.0", "3.0.0"),
    );
    fixture.succeeds("app", &["install"]);
    let manifest = fixture.read("app/package.json");

    fixture.succeeds("app", &["update", "dep"]);
    assert_eq!(fixture.read("app/package.json"), manifest);
}

#[test]
fn a_frozen_install_accepts_a_lockfile_without_the_dependency_an_override_removes() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"^1.0.0"},"overrides":{"app>dep":"-"}}"#,
    );
    fixture.succeeds("app", &["install"]);
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);
}

// A plain install puts a refused lockfile right, though every package stays.
#[test]
fn an_override_that_moves_no_package_is_recorded_and_forgotten() {
    let fixture = Fixture::new();
    let plain = local_package("app", r#""dep":"file:./dep""#);
    let overrides = r#"{"overrides":{"absent":"1.0.0"},"#;
    let overriding = plain.replacen('{', overrides, 1);
    fixture.write("app/dep/package.json", &local_package("dep", ""));
    fixture.write("app/package.json", &plain);
    fixture.succeeds("app", &["install"]);
    for manifest in [&overriding, &plain] {
        fixture.write("app/package.json", manifest);
        fixture.frozen_refuses();
        fixture.succeeds("app", &["install"]);
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
    }
}

/// As pnpm writes it, with NODE for a version: the root pins a runtime in
/// `devEngines`, its project `a` in `engines`.
const LOCK_WITH_RUNTIMES: &str = "\
lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      dep:
        specifier: file:dep
        version: file:dep
    devDependencies:
      node:
        specifier: runtime:NODE
        version: runtime:NODE

  packages/a:
    dependencies:
      node:
        specifier: runtime:^NODE
        version: runtime:NODE

packages:

  dep@file:dep:
    resolution: {directory: dep, type: directory}

  node@runtime:NODE:
    resolution:
      type: variations
      variants:
        - resolution:
            archive: tarball
            bin: bin/node
            integrity: sha256-aGVsbG8gd29ybGQgdGhpcyBpcyBub3QgcmVhbA==
            type: binary
            url: https://nodejs.org/download/release/vNODE/node-vNODE-darwin-arm64.tar.gz
          targets:
            - cpu: arm64
              os: darwin
    version: NODE
    hasBin: true

snapshots:

  dep@file:dep: {}

  node@runtime:NODE: {}
";

// Only pnpm looks a runtime up, so a command that resolves afresh finds none, and
// pnpm's frozen install refuses a lockfile that lost one. The version is that of
// the Node running this, so nothing is downloaded.
#[test]
fn a_runtime_pnpm_recorded_stays_until_its_project_changes_it() {
    let mut node = scratch::command("node");
    let node = node.args(["-p", "process.versions.node"]).output().unwrap();
    let node = String::from_utf8(node.stdout).unwrap();
    let with_node = |text: &str| text.replace("NODE", node.trim());
    let fixture = Fixture::new();
    let root = with_node(
        r#"{"name":"app","version":"1.0.0","packageManager":"pnpm@11.29.1","dependencies":{"dep":"file:dep"},"devEngines":{"runtime":{"name":"node","version":"NODE","onFail":"download"}}}"#,
    );
    let project = r#"{"name":"a","version":"1.0.0","engines":{"runtime":{"name":"node","version":"^NODE","onFail":"download"}}}"#;
    let lock = with_node(LOCK_WITH_RUNTIMES);
    fixture.write("app/package.json", &root);
    fixture.write("app/packages/a/package.json", &with_node(project));
    fixture.write("app/pnpm-workspace.yaml", "packages:\n  - packages/*\n");
    fixture.write("app/dep/package.json", &local_package("dep", ""));
    fixture.write("app/other/package.json", &local_package("other", ""));
    fixture.write("app/pnpm-lock.yaml", &lock);

    for unchanged in [
        &["install", "--frozen-lockfile"][..],
        &["install"],
        &["install", "--no-frozen-lockfile"],
        &["install", "--lockfile-only", "--no-frozen-lockfile"],
        &["install", "--filter", "a", "--no-frozen-lockfile"],
        &["update"],
        &["update", "-r"],
        &["dedupe"],
    ] {
        fixture.succeeds("app", unchanged);
        assert_eq!(fixture.read("app/pnpm-lock.yaml"), lock, "{unchanged:?}");
    }

    let recorded = || -> Vec<String> {
        let lock = fixture.read("app/pnpm-lock.yaml");
        let ranges = lock
            .lines()
            .filter_map(|line| line.split_once("specifier: runtime:"));
        ranges.map(|(_, range)| range.to_string()).collect()
    };
    let both = [with_node("NODE"), with_node("^NODE")];
    for changed in [["add", "-w", "./other"], ["remove", "-w", "other"]] {
        fixture.succeeds("app", &changed);
        assert_eq!(recorded(), both, "{changed:?}");
    }

    // The same version under the range the root names now, then none for `a`.
    let range = with_node(">=NODE");
    let version = with_node(r#""version":"NODE""#);
    let next = root.replace(&version, &format!(r#""version":"{range}""#));
    let without = local_package("a", "");
    for (file, manifest, left) in [
        (
            "app/package.json",
            next.clone(),
            vec![range.clone(), with_node("^NODE")],
        ),
        ("app/packages/a/package.json", without, vec![range]),
    ] {
        fixture.write(file, &manifest);
        fixture.frozen_refuses();
        fixture.succeeds("app", &["install"]);
        assert_eq!(recorded(), left, "{file}");
    }
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);

    // pnpm records what it downloads. From pnpm 11 on, `runtimeOnFail` decides that
    // for every entry.
    let silent = next.replace(r#","onFail":"download""#, "");
    let older = next.replace("pnpm@11.29.1", "pnpm@10.34.10");
    let yaml = "packages:\n  - packages/*\n";
    for (manifest, setting, recorded_by_pnpm) in [
        (&next, "runtimeOnFail: ignore\n", false),
        (&older, "runtimeOnFail: ignore\n", true),
        (&silent, "runtimeOnFail: download\n", true),
        (&silent, "", false),
    ] {
        fixture.write("app/package.json", manifest);
        fixture.write("app/pnpm-workspace.yaml", &format!("{yaml}{setting}"));
        if recorded_by_pnpm {
            fixture.succeeds("app", &["install", "--frozen-lockfile"]);
        } else {
            fixture.frozen_refuses();
        }
    }
    fixture.succeeds("app", &["install"]);
    assert!(recorded().is_empty());

    // Nub downloads any Node a project declares, so a `nub.lock` keeps every pin.
    let fixture = Fixture::new();
    let root = root.replace(
        r#""packageManager":"pnpm@11.29.1""#,
        r#""workspaces":["packages/*"]"#,
    );
    for (file, text) in [
        ("package.json", root),
        ("packages/a/package.json", with_node(project)),
        ("dep/package.json", local_package("dep", "")),
        ("nub.lock", lock),
    ] {
        let text = text.replace(r#","onFail":"download""#, "");
        fixture.write(&format!("app/{file}"), &text);
    }
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);
}

// pnpm through 11.28.12 may take another override, and through 11.28.11 leaves the
// catalog reference, so a lockfile from before the project moved to 11.29 can keep
// what it declares.
#[test]
fn a_lockfile_that_keeps_an_overridden_declaration_is_out_of_date() {
    for declared in ["catalog:", "^1.0.0"] {
        let fixture = Fixture::new();
        fixture.write(
            "app/package.json",
            &format!(
                r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@11.29.1","dependencies":{{"dep":"{declared}"}}}}"#
            ),
        );
        fixture.write(
            "app/pnpm-workspace.yaml",
            "packages: []\ncatalog:\n  dep: ^1.0.0\noverrides:\n  dep@^1: file:./ranged\n  dep: ^1.0.0\n",
        );
        fixture.write("app/ranged/package.json", &local_package("dep", ""));

        fixture.succeeds("app", &["install"]);
        let lock = fixture.read("app/pnpm-lock.yaml");
        let overridden = "specifier: file:ranged\n";
        assert!(lock.contains(overridden), "{lock}");
        fixture.write(
            "app/pnpm-lock.yaml",
            &lock.replace(overridden, &format!("specifier: '{declared}'\n")),
        );
        fixture.frozen_refuses();
        fixture.succeeds("app", &["install"]);
        assert_eq!(fixture.read("app/pnpm-lock.yaml"), lock, "{declared}");
    }
}

// pnpm measured the path from each project until 11.28.7, and from the root
// since.
#[test]
fn an_overrides_workspace_path_starts_where_the_projects_pnpm_starts_it() {
    let near = ("near", "../ui");
    let far = ("deep/far", "../../ui");
    for (pnpm, path, projects) in [
        ("11.29.1", "./libs/ui", &[near, far][..]),
        ("11.28.6", "../ui", &[near][..]),
    ] {
        let fixture = Fixture::new();
        fixture.write(
            "app/package.json",
            &format!(r#"{{"name":"root","version":"1.0.0","packageManager":"pnpm@{pnpm}"}}"#),
        );
        fixture.write(
            "app/pnpm-workspace.yaml",
            &format!("packages: ['libs/*', 'libs/deep/*']\noverrides:\n  ui: workspace:{path}\n"),
        );
        fixture.write("app/libs/ui/package.json", &local_package("ui", ""));
        for (project, _) in projects {
            fixture.write(
                &format!("app/libs/{project}/package.json"),
                &local_package(&project.replace('/', "-"), r#""ui":"latest""#),
            );
        }

        fixture.succeeds("app", &["install"]);
        let lock = fixture.read("app/pnpm-lock.yaml");
        for (project, path) in projects {
            fixture.read(&format!("app/libs/{project}/node_modules/ui/package.json"));
            let recorded = format!("specifier: workspace:{path}\n        version: link:{path}\n");
            assert!(lock.contains(&recorded), "pnpm {pnpm}, {project}: {lock}");
        }
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
    }
}

// The file from before the pin moved names the folder beside the project.
#[test]
fn an_overrides_workspace_path_moves_with_the_pinned_pnpm() {
    let fixture = Fixture::new();
    let pin = |pnpm: &str| {
        let manifest = r#"{"name":"root","version":"1.0.0","packageManager":"pnpm@PIN"}"#;
        fixture.write("app/package.json", &manifest.replace("PIN", pnpm));
    };
    fixture.write(
        "app/pnpm-workspace.yaml",
        "packages: [near, near/ui, ui]\noverrides:\n  ui: workspace:./ui\n",
    );
    fixture.write("app/ui/package.json", &local_package("ui", ""));
    fixture.write("app/near/ui/package.json", &local_package("near-ui", ""));
    fixture.write(
        "app/near/package.json",
        &local_package("near", r#""ui":"latest""#),
    );
    for (pnpm, linked) in [("11.28.6", "ui"), ("11.28.7", "../ui")] {
        pin(pnpm);
        fixture.succeeds("app", &["install"]);
        let lock = fixture.read("app/pnpm-lock.yaml");
        assert!(
            lock.contains(&format!("version: link:{linked}\n")),
            "pnpm {pnpm}: {lock}"
        );
    }
    pin("11.28.6");
    fixture.frozen_refuses();
}

// Bun links the member a dependency is named after, whatever the path says.
#[test]
fn an_overrides_workspace_path_is_the_member_of_that_name_in_a_bun_project() {
    for path in ["./libs/ui", "../ui"] {
        let fixture = Fixture::new();
        fixture.write(
            "app/package.json",
            &format!(
                r#"{{"name":"root","version":"1.0.0","packageManager":"bun@1.5.0","workspaces":["libs/*"],"overrides":{{"ui":"workspace:{path}"}}}}"#
            ),
        );
        fixture.write("app/libs/ui/package.json", &local_package("ui", ""));
        fixture.write(
            "app/libs/near/package.json",
            &local_package("near", r#""ui":"latest""#),
        );
        fixture.succeeds("app", &["install"]);
        fixture.read("app/libs/near/node_modules/ui/package.json");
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
    fixture.write("app/nub.lock", &without_checksum(&pinned));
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
/// install refuses it, under every format that records one.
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
        assert_eq!(fixture.read(&lockfile_path), relocked);
        fixture.succeeds("app", &["install"]);
        assert!(
            installed().contains("QZ"),
            "{lockfile}: the rebuilt archive was not installed"
        );
        assert_ne!(fixture.read(&lockfile_path), relocked);
    }
}

/// A frozen install answers for the archives it links. A rebuilt tarball that
/// `--prod` or `-D` leaves out passes, whatever its manifest declares by now, as
/// it passes `npm ci --omit=dev` and pnpm's and bun's frozen production
/// installs; one the install links is still refused.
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
        let pack = |name: &str, added: &str| {
            let manifest = format!("{name}/package.json");
            fixture.write(&manifest, &local_package(name, ""));
            let first = fixture.pack_in(name, "module.exports = 'QZ'\n");
            std::fs::write(fixture.root.join(format!("app/{name}.tgz")), &first).unwrap();
            fixture.write(&manifest, &local_package(name, added));
            (first, fixture.pack_in(name, "module.exports = 'ZQ'\n"))
        };
        let (_, p_rebuilt) = pack("p", "");
        let (d, d_rebuilt) = pack("d", r#""added":"1.0.0""#);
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

/// With no checksum recorded, an archive's manifest is all there is to compare,
/// and a frozen install still answers only for the archives it links.
#[test]
fn a_frozen_install_compares_an_archive_without_a_checksum_only_where_it_links_it() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","devDependencies":{"dep":"file:./dep.tgz"}}"#,
    );
    let pack = |dependencies: &str| {
        fixture.write("dep/package.json", &local_package("dep", dependencies));
        std::fs::write(fixture.root.join("app/dep.tgz"), fixture.pack("")).unwrap();
    };
    pack("");
    fixture.succeeds("app", &["install"]);
    fixture.write(
        "app/nub.lock",
        &without_checksum(&fixture.read("app/nub.lock")),
    );

    pack(r#""added":"1.0.0""#);
    fixture.succeeds("app", &["install", "--frozen-lockfile", "--prod"]);
    fixture.frozen_refuses();
}

/// An optional archive for another platform is not installed here, so a frozen
/// install passes it rebuilt or missing, as `npm ci` does.
#[test]
fn a_frozen_install_leaves_another_platforms_optional_archive_alone() {
    let other = if cfg!(windows) { "linux" } else { "win32" };
    for lockfile in ["nub.lock", "package-lock.json"] {
        let fixture = Fixture::new();
        if lockfile == "package-lock.json" {
            fixture.write("app/.npmrc", "default-lockfile-format=npm\n");
        }
        fixture.write(
            "app/package.json",
            r#"{"name":"app","version":"1.0.0","optionalDependencies":{"dep":"file:./dep.tgz"}}"#,
        );
        fixture.write(
            "dep/package.json",
            &format!(r#"{{"name":"dep","version":"1.0.0","os":["{other}"]}}"#),
        );
        let archive = fixture.root.join("app/dep.tgz");
        std::fs::write(&archive, fixture.pack("module.exports = 'QZ'\n")).unwrap();
        fixture.succeeds("app", &["install"]);
        assert!(
            fixture.read(&format!("app/{lockfile}")).contains(other),
            "{lockfile} locks the archive with its platform"
        );
        assert!(!fixture.root.join("app/node_modules/dep").exists());

        fixture.rebuild("app/dep.tgz", &fixture.pack("module.exports = 'ZQ'\n"));
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
        std::fs::remove_file(&archive).unwrap();
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
    }
}

/// `--filter` narrows the check the same way: a rebuilt tarball in a member the
/// install leaves out passes, one in a member it links is refused. The lockfile
/// is still behind the one it passed, so the next plain install updates it.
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
    fixture.frozen_refuses_in("app", &["--filter", "a"]);
    fixture.succeeds("app", &["install", "--frozen-lockfile", "--filter", "b"]);
    fixture.succeeds("app", &["install", "--filter", "b"]);
    fixture.succeeds("app", &["install", "--frozen-lockfile", "--filter", "a"]);
}

/// An archive for another platform is installed where something requires it. What an
/// install leaves out requires nothing: a project that only has the archive as an
/// optional dependency goes without it, and a frozen install passes it rebuilt.
#[test]
fn an_archive_for_another_platform_that_only_the_left_out_part_requires_is_left_alone() {
    let other = if cfg!(windows) { "linux" } else { "win32" };
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#,
    );
    for (project, section) in [("a", "optionalDependencies"), ("b", "devDependencies")] {
        fixture.write(
            &format!("app/packages/{project}/package.json"),
            &format!(
                r#"{{"name":"{project}","version":"1.0.0","{section}":{{"dep":"file:../../dep.tgz"}}}}"#
            ),
        );
    }
    fixture.write(
        "dep/package.json",
        &format!(r#"{{"name":"dep","version":"1.0.0","os":["{other}"]}}"#),
    );
    let archive = fixture.root.join("app/dep.tgz");
    std::fs::write(&archive, fixture.pack("module.exports = 'QZ'\n")).unwrap();
    fixture.succeeds("app", &["install"]);
    let linked = |project: &str| {
        let dep = format!("app/packages/{project}/node_modules/dep/index.js");
        fixture.root.join(dep).is_file()
    };
    assert!(linked("a") && linked("b"), "`b` requires the archive");

    fixture.rebuild("app/dep.tgz", &fixture.pack("module.exports = 'ZQ'\n"));
    fixture.frozen_refuses();
    for selection in [&["--filter", "a"][..], &["--prod"]] {
        fixture.succeeds(
            "app",
            &[&["install", "--frozen-lockfile"], selection].concat(),
        );
        assert!(!linked("a"), "{selection:?} linked the archive");
    }
}

/// Every install of a Yarn 1 project is a frozen one, since Nub doesn't write
/// `yarn.lock`. Yarn too checks the archive against the lockfile in each install.
#[test]
fn a_yarn_1_project_refuses_a_rebuilt_archive() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","packageManager":"yarn@1.22.22","dependencies":{"dep":"file:./dep.tgz"}}"#,
    );
    fixture.write("dep/package.json", &local_package("dep", ""));
    let locked = fixture.pack("module.exports = 'first'\n");
    let rebuilt = fixture.pack("module.exports = 'second'\n");
    std::fs::write(fixture.root.join("app/dep.tgz"), &locked).unwrap();
    // Yarn itself puts a SHA-1 after a `#` in `resolved`: see the reader's tests.
    let integrity = aube_store::sha512_integrity(&locked);
    fixture.write(
        "app/yarn.lock",
        &format!(
            "# yarn lockfile v1\n\n\n\"dep@file:./dep.tgz\":\n  version \"1.0.0\"\n  \
             resolved \"file:./dep.tgz\"\n  integrity {integrity}\n"
        ),
    );
    fixture.succeeds("app", &["install"]);
    assert!(
        fixture
            .read("app/node_modules/dep/index.js")
            .contains("first")
    );

    fixture.rebuild("app/dep.tgz", &rebuilt);
    for args in [&["install", "--frozen-lockfile"][..], &["install"]] {
        let out = fixture.nub("app", args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains("the archive changed"),
            "nub {args:?} should refuse the archive:\n{stderr}"
        );
    }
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

    // A dependency the directory gains fails a frozen install, and reaches the
    // lockfile on a plain one, which must not take the warm path.
    fixture.write("app/extra/package.json", &local_package("extra", ""));
    fixture.write(
        "app/dep/package.json",
        &dep(r#""leaf":"file:./leaf","extra":"file:../extra""#),
    );
    fixture.frozen_refuses();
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

    // `npm ci` goes ahead without one the directory dropped, and leaves the
    // lockfile to the next plain install.
    fixture.write("app/dep/package.json", &dep(r#""leaf":"file:./leaf""#));
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);
    assert_eq!(fixture.read("app/package-lock.json"), lock);
    assert!(!fixture.root.join("app/dep/node_modules/extra").exists());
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

// pnpm 11 moved every setting to `pnpm-workspace.yaml`. An override that Nub
// still took from `package.json` put a lockfile there that pnpm refuses.
#[test]
fn a_pnpm_11_project_takes_no_overrides_from_package_json() {
    for (pnpm, applies) in [("10.34.10", true), ("11.29.1", false), ("12.30.1", false)] {
        for overrides in [
            r#""resolutions":{"dep":"file:./two"}"#,
            r#""pnpm":{"overrides":{"dep":"file:./two"}}"#,
        ] {
            let fixture = Fixture::new();
            fixture.write(
                "app/package.json",
                &format!(
                    r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@{pnpm}","dependencies":{{"dep":"file:./one"}},{overrides}}}"#
                ),
            );
            for dir in ["one", "two"] {
                fixture.write(
                    &format!("app/{dir}/package.json"),
                    &format!(r#"{{"name":"dep","version":"1.0.0","description":"{dir}"}}"#),
                );
            }

            let out = fixture.nub("app", &["install"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{stderr}");
            let installed = fixture.read("app/node_modules/dep/package.json");
            let from = if applies { "two" } else { "one" };
            assert!(
                installed.contains(from),
                "pnpm {pnpm}, {overrides}: {installed}"
            );
            let lock = fixture.read("app/pnpm-lock.yaml");
            assert_eq!(lock.contains("overrides:"), applies, "{lock}");
            let warned = stderr.contains("pnpm-workspace.yaml");
            assert_eq!(warned, !applies, "pnpm {pnpm}, {overrides}: {stderr}");
        }
    }
}

// vite and nitro keep fixtures in a `node_modules` that is under version
// control. pnpm leaves them alone; npm clears what it did not install.
#[test]
fn an_install_leaves_the_projects_own_files_in_node_modules() {
    for (pin, stays) in [("pnpm@11.29.1", true), ("npm@11.21.3", false)] {
        for linker in ["isolated", "hoisted"] {
            let fixture = Fixture::new();
            let manifest = |dependencies: &str| {
                format!(
                    r#"{{"name":"app","version":"1.0.0","packageManager":"{pin}","dependencies":{{{dependencies}}}}}"#
                )
            };
            fixture.write("app/.npmrc", &format!("node-linker={linker}\n"));
            fixture.write("app/dep/package.json", &local_package("dep", ""));
            fixture.write("app/node_modules/own/index.js", "");
            fixture.write("app/node_modules/@acme/own/index.js", "");
            let own = || {
                ["own", "@acme/own"].map(|name| {
                    let file = format!("app/node_modules/{name}/index.js");
                    fixture.root.join(file).exists()
                })
            };
            let dep = fixture.root.join("app/node_modules/dep");

            fixture.write("app/package.json", &manifest(r#""dep":"file:./dep""#));
            fixture.succeeds("app", &["install"]);
            assert!(dep.exists(), "{pin}, {linker}");
            assert_eq!(own(), [stays; 2], "{pin}, {linker}");

            fixture.write("app/package.json", &manifest(""));
            fixture.succeeds("app", &["install"]);
            assert!(!dep.exists(), "{pin}, {linker}");
            assert_eq!(own(), [stays; 2], "{pin}, {linker}");
        }
    }
}

// pnpm's hoisted linker lists where it put each package, so what the list
// lacks is the project's own. That record outlives Nub's first install.
#[test]
fn a_tree_pnpm_hoisted_keeps_the_projects_own_files() {
    let fixture = Fixture::new();
    let manifest = |dependencies: &str| {
        format!(
            r#"{{"name":"app","version":"1.0.0","packageManager":"pnpm@11.29.1","dependencies":{{{dependencies}}}}}"#
        )
    };
    fixture.write("app/.npmrc", "node-linker=hoisted\n");
    fixture.write("app/dep/package.json", &local_package("dep", ""));
    fixture.write(
        "app/node_modules/.modules.yaml",
        r#"{"nodeLinker":"hoisted","hoistedLocations":{"old@1.0.0":["node_modules/old"],"@acme/old@1.0.0":["node_modules/@acme/old"]}}"#,
    );
    for name in ["old", "@acme/old", "own", "@acme/own"] {
        fixture.write(&format!("app/node_modules/{name}/index.js"), "");
    }
    let there = |name: &str| fixture.root.join("app/node_modules").join(name).exists();

    for (dependencies, dep) in [("", false), (r#""dep":"file:./dep""#, true), ("", false)] {
        fixture.write("app/package.json", &manifest(dependencies));
        fixture.succeeds("app", &["install"]);
        assert_eq!(there("dep"), dep);
        assert!(!there("old") && !there("@acme/old"));
        assert!(there("own") && there("@acme/own"));
    }
}

fn pinned(pin: &str, fields: &str) -> String {
    format!(r#"{{"name":"app","version":"1.0.0","packageManager":"{pin}"{fields}}}"#)
}

// pnpm runs the hook on the projects' own manifests before it compares them.
#[test]
fn a_frozen_install_compares_the_manifest_the_pnpmfile_returns() {
    let fixture = Fixture::new();
    let manifest = |deps: &str| pinned("pnpm@10.34.9", &format!(r#","dependencies":{{{deps}}}"#));
    fixture.write("app/package.json", &manifest(r#""dep":"^1.0.0""#));
    fixture.write(
        "app/.pnpmfile.cjs",
        "module.exports = { hooks: { readPackage(pkg) {
          if (pkg.name === 'app') pkg.dependencies.dep = 'file:./dep'
          return pkg
        } } }\n",
    );
    fixture.write("app/dep/package.json", &local_package("dep", ""));
    fixture.write("app/leaf/package.json", &local_package("leaf", ""));

    fixture.succeeds("app", &["install"]);
    let lock = fixture.read("app/pnpm-lock.yaml");
    assert!(lock.contains("specifier: file:./dep\n"), "{lock}");
    // An install that counts as up to date compares nothing.
    std::fs::remove_dir_all(fixture.root.join("app/node_modules")).unwrap();
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);

    let more = manifest(r#""dep":"^1.0.0","leaf":"file:./leaf""#);
    fixture.write("app/package.json", &more);
    fixture.frozen_refuses();
}

// The lockfile holds none of the links, so they come from what the hook returns. A
// project's own lockfile, which is read apart from the workspace's, does the same.
#[test]
fn a_frozen_install_takes_the_links_a_lockfile_leaves_out_from_the_pnpmfile() {
    for (project, workspace) in [
        ("app", ""),
        (
            "app/member",
            "packages: [member]\nsharedWorkspaceLockfile: false\n",
        ),
    ] {
        let fixture = Fixture::new();
        let at = |path: &str| format!("{project}/{path}");
        let manifest = |more: &str| {
            let links = r#""added":"^1.0.0","moved":"link:./old","dropped":"link:./old""#;
            let declared = local_package("linker", &format!("{links}{more}"));
            fixture.write(&at("package.json"), &declared);
        };
        fixture.write("app/package.json", &pinned("pnpm@11.29.1", ""));
        fixture.write(
            "app/pnpm-workspace.yaml",
            &format!("{workspace}excludeLinksFromLockfile: true\n"),
        );
        fixture.write(
            "app/.pnpmfile.cjs",
            "module.exports = { hooks: { readPackage(pkg) {
              if (pkg.dependencies?.moved) {
                pkg.dependencies.added = 'link:./new'
                pkg.dependencies.moved = 'link:./new'
                delete pkg.dependencies.dropped
              }
              return pkg
            } } }\n",
        );
        manifest("");
        for dir in ["old", "new", "leaf"] {
            fixture.write(&at(&format!("{dir}/package.json")), &local_package(dir, ""));
        }

        fixture.succeeds("app", &["install"]);
        let lock = fixture.read(&at("pnpm-lock.yaml"));
        assert!(!lock.contains("link:"), "{lock}");
        for dir in ["app", project] {
            let _ = std::fs::remove_dir_all(fixture.root.join(dir).join("node_modules"));
        }
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
        for name in ["added", "moved"] {
            let linked = fixture.read(&at(&format!("node_modules/{name}/package.json")));
            assert_eq!(linked, local_package("new", ""), "{project}: {name}");
        }
        let dropped = fixture.root.join(at("node_modules/dropped"));
        assert!(!dropped.exists(), "{project}");
        assert_eq!(fixture.read(&at("pnpm-lock.yaml")), lock);

        manifest(r#","leaf":"file:./leaf""#);
        fixture.frozen_refuses();
    }
}

#[test]
fn a_project_that_declares_nothing_needs_no_lockfile() {
    for (pin, lockfile) in [
        ("pnpm@11.29.1", "pnpm-lock.yaml"),
        ("bun@1.5.0", "bun.lock"),
    ] {
        let fixture = Fixture::new();
        fixture.write("app/package.json", &pinned(pin, ""));
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
        assert!(!fixture.root.join("app").join(lockfile).exists(), "{pin}");

        fixture.write("app/dep/package.json", &local_package("dep", ""));
        let declared = pinned(pin, r#","dependencies":{"dep":"file:./dep"}"#);
        fixture.write("app/package.json", &declared);
        let out = fixture.nub("app", &["install", "--frozen-lockfile"]);
        assert!(!out.status.success(), "{pin} has no lockfile for dep");
        fixture.succeeds("app", &["install"]);
        fixture.succeeds("app", &["install", "--frozen-lockfile"]);
    }
}

#[test]
fn a_bun_project_installs_with_a_patch_that_matches_no_package() {
    let fixture = Fixture::new();
    fixture.write(
        "app/package.json",
        &pinned(
            "bun@1.5.0",
            r#","dependencies":{"dep":"file:./dep"},"patchedDependencies":{"absent@1.0.0":"absent.patch"}"#,
        ),
    );
    fixture.write("app/dep/package.json", &local_package("dep", ""));
    fixture.write(
        "app/absent.patch",
        "diff --git a/index.js b/index.js\n--- a/index.js\n+++ b/index.js\n@@ -1 +1 @@\n-1\n+2\n",
    );

    let out = fixture.nub("app", &["install"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("absent@1.0.0"), "no warning:\n{stderr}");
    let lock = fixture.read("app/bun.lock");
    assert!(
        !lock.contains("absent"),
        "Bun records no such patch:\n{lock}"
    );
    std::fs::remove_dir_all(fixture.root.join("app/node_modules")).unwrap();
    fixture.succeeds("app", &["install", "--frozen-lockfile"]);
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
/// from the other two sections. An install writes a change to either. A frozen
/// one accepts what the member still meets, as `npm ci` does.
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
        fx.succeeds("app", &["install", "--frozen-lockfile"]);
        fx.succeeds("app", &["install"]);
        let entry = &fx.lock_entry("");
        assert_eq!(entry["devDependencies"]["a"].as_str(), dev);
        assert_eq!(entry["optionalDependencies"]["a"], optional);
        fx.succeeds("app", &["install", "--frozen-lockfile"]);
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
/// sections under both. One an older Nub wrote has only the installed
/// declaration, which `npm ci` accepts: a frozen install takes it as well, and
/// a plain one makes it npm's.
#[test]
fn a_lockfile_without_a_member_s_replaced_declaration_is_accepted_and_completed() {
    let fx = Fixture::new();
    fx.write(
        "app/package.json",
        r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
    );
    fx.write(
        "app/packages/a/package.json",
        r#"{"name":"a","version":"1.0.0","dependencies":{"tool":"file:../c"},"devDependencies":{"tool":"file:../b"}}"#,
    );
    fx.write("app/packages/b/package.json", &local_package("b", ""));
    fx.write("app/packages/c/package.json", &local_package("c", ""));
    let npm = npm_fixture("npm-native-member-two-sections.json");
    let declaration = "      \"dependencies\": {\n        \"tool\": \"file:../c\"\n      },\n";
    assert_eq!(npm.matches(declaration).count(), 1);
    for lockfile in [npm.clone(), npm.replace(declaration, "")] {
        fx.write("app/package-lock.json", &lockfile);
        fx.succeeds("app", &["install", "--frozen-lockfile"]);
        assert_eq!(fx.read("app/package-lock.json"), lockfile);
        fx.succeeds("app", &["install"]);
        assert_eq!(fx.read("app/package-lock.json"), npm);
    }
}

/// Nub's own lockfile for the same project records the member's two
/// declarations as npm's does. An edit to the replaced one installs nothing
/// new, so a frozen install accepts it, and a plain install records it.
#[test]
fn an_install_records_an_edit_to_a_member_s_replaced_declaration() {
    let fx = Fixture::new();
    fx.write("app/.npmrc", "default-lockfile-format=npm\n");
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
    fx.succeeds("app", &["install"]);
    fx.succeeds("app", &["install", "--frozen-lockfile"]);
    let entry = |dependency: &str| {
        serde_json::json!({
            "version": "1.0.0",
            "dependencies": {"tool": dependency},
            "devDependencies": {"tool": "file:../b"},
        })
    };
    assert_eq!(fx.lock_entry("packages/a"), entry("file:../c"));
    fx.write("app/packages/a/package.json", &a("file:../b"));
    fx.succeeds("app", &["install", "--frozen-lockfile"]);
    assert_eq!(fx.lock_entry("packages/a"), entry("file:../c"));
    fx.succeeds("app", &["install"]);
    assert_eq!(fx.lock_entry("packages/a"), entry("file:../b"));
}

/// npm installs nothing a linked `file:` directory bundles: the directory
/// ships it. Its lockfile (npm 11.19.0) records the declaration alone, Nub
/// writes the same and leaves the directory's copy where it is, and a frozen
/// install accepts either until the name stops being bundled.
#[test]
fn a_linked_directory_s_bundled_dependency_is_left_to_it() {
    let fx = Fixture::new();
    fx.write("app/.npmrc", "default-lockfile-format=npm\n");
    fx.write(
        "app/package.json",
        &local_package("app", r#""dep":"file:./dep""#),
    );
    let dep = |bundled: &str| {
        format!(r#"{{"name":"dep","version":"1.0.0","dependencies":{{"alpha":"1.0.0"}}{bundled}}}"#)
    };
    fx.write(
        "app/dep/package.json",
        &dep(r#","bundleDependencies":["alpha"]"#),
    );
    fx.write(
        "app/dep/node_modules/alpha/package.json",
        &local_package("alpha", ""),
    );
    let shipped = fx.root.join("app/dep/node_modules/alpha/package.json");
    let npm = npm_fixture("npm-native-filedir-bundle.json");
    fx.succeeds("app", &["install"]);
    assert_eq!(fx.read("app/package-lock.json"), npm);
    assert!(shipped.is_file(), "the directory keeps the copy it ships");
    fx.write("app/package-lock.json", &npm);
    fx.succeeds("app", &["install", "--frozen-lockfile"]);
    assert!(shipped.is_file(), "a frozen install keeps it too");
    fx.write(
        "app/package.json",
        r#"{"name":"app","version":"1.0.0","devDependencies":{"dep":"file:./dep"}}"#,
    );
    fx.succeeds("app", &["install", "--frozen-lockfile"]);
    fx.write("app/dep/package.json", &dep(""));
    fx.frozen_refuses();
}

/// The resolver hands each package to the fetcher, and the fetcher to the linker, which
/// starts only once everything is resolved. More packages than fit in between must not
/// keep the three waiting for each other.
#[test]
fn an_install_ends_with_more_packages_than_wait_for_the_linker() {
    let fixture = Fixture::new();
    fixture.write(
        "dep/package.json",
        r#"{ "name": "dep", "version": "1.0.0" }"#,
    );
    let dependencies = (0..3200).map(|n| format!(r#""dep{n}": "file:./dep""#));
    let dependencies = dependencies.collect::<Vec<_>>().join(",");
    let manifest = format!(r#"{{ "name": "app", "dependencies": {{ {dependencies} }} }}"#);
    fixture.write("package.json", &manifest);
    // How many fit depends on this, and by default on the machine's cores.
    let mut install = fixture.command("", &["install"]);
    let mut install = install.env("NUB_CONCURRENCY", "16").spawn().unwrap();
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = install.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > std::time::Duration::from_secs(300) {
            install.kill().unwrap();
            install.wait().unwrap();
            panic!("nub install stands still");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(status.success());
    assert!(
        fixture
            .root
            .join("node_modules/dep3199/package.json")
            .exists()
    );
}
