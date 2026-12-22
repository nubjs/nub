//! Under `--experimental-test-coverage`, nub's report is the host `node`'s: the same
//! files, with the same percentages, however the process came to load nub's runtime.
//!
//! The runtime is preloaded into the process being measured, so V8 counts it. Node lists
//! a script by its V8 URL and reports `file:` ones only, so each runtime file names itself
//! with a `//# sourceURL` that is no URL. A `--test-coverage-exclude` could not do this:
//! any exclude switches Node's default one (test files, 23.5+) off, one in `NODE_OPTIONS`
//! aborts an older Node below nub, and one on argv misses a runner started by another tool.
//!
//! The contract is parity with whatever `node` this host resolved, so these tests diff
//! nub's report against the live node's rather than against a fixed expectation.

use std::path::{Path, PathBuf};
use std::process::Command;

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

fn runtime_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime")
}

/// Whether the host node takes `flag` on argv.
fn host_node_takes(flag: &str) -> bool {
    Command::new("node")
        .args([flag, "-e", ""])
        .output()
        .is_ok_and(|out| out.status.success())
}

const REPORT: &str = "report.tap";

struct Fixture {
    _temp: tempfile::TempDir,
    project: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir_all(project.join("node_modules/tool")).unwrap();
        let write = |path: &str, body: &str| std::fs::write(project.join(path), body).unwrap();
        write(
            "package.json",
            r#"{ "name": "cov", "private": true, "type": "module", "scripts": {
                "cov": "node --test --experimental-test-coverage --test-reporter=tap --test-reporter-destination=report.tap logic.test.js",
                "tool": "node node_modules/tool/run.js"
            } }"#,
        );
        write("logic.js", "export const add = (a, b) => a + b;\n");
        write(
            "logic.test.js",
            "import t from 'node:test';\n\
             import a from 'node:assert';\n\
             import { add } from './logic.js';\n\
             t('add', () => { a.strictEqual(add(1, 2), 3); });\n",
        );
        // A test runner that starts Node by path, so nub never sees that launch.
        write("node_modules/tool/package.json", r#"{ "type": "module" }"#);
        write(
            "node_modules/tool/run.js",
            "import { spawnSync } from 'node:child_process';\n\
             const r = spawnSync(process.execPath, ['--test', '--experimental-test-coverage',\n\
             '--test-reporter=tap', '--test-reporter-destination=report.tap',\n\
             ...process.argv.slice(2), 'logic.test.js'], { stdio: 'inherit' });\n\
             process.exit(r.status ?? 1);\n",
        );
        Self {
            project,
            _temp: temp,
        }
    }

    /// The coverage section of the report that `binary args` writes.
    fn report(&self, binary: &Path, args: &[&str]) -> String {
        let _ = std::fs::remove_file(self.project.join(REPORT));
        let output = Command::new(binary)
            .args(args)
            .current_dir(&self.project)
            .env("XDG_CONFIG_HOME", self._temp.path().join("config"))
            .env("XDG_CACHE_HOME", self._temp.path().join("cache"))
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_V8_COVERAGE")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{binary:?} {args:?}: {stderr}");
        let tap = std::fs::read_to_string(self.project.join(REPORT)).unwrap();
        let (_, section) = tap
            .split_once("# start of coverage report")
            .unwrap_or_else(|| panic!("{binary:?} {args:?}: no coverage report in\n{tap}"));
        section.to_string()
    }
}

const DIRECT: [&str; 5] = [
    "--test",
    "--experimental-test-coverage",
    "--test-reporter=tap",
    "--test-reporter-destination=report.tap",
    "logic.test.js",
];

#[test]
fn the_report_is_nodes_own_however_the_run_was_started() {
    let fixture = Fixture::new();
    let node = fixture.report(Path::new("node"), &DIRECT);
    assert!(node.contains("logic.js"), "control: {node}");
    for args in [
        &DIRECT[..],
        &["run", "cov"],
        &["run", "tool"],
        &["node_modules/tool/run.js"],
    ] {
        assert_eq!(
            fixture.report(&nub_binary(), args),
            node,
            "nub {args:?} (left) and node (right) report different coverage"
        );
    }
}

/// A user's own exclude switches Node's default one off, so it decides alone which files
/// are reported, on nub's argv and on that of a runner nub never sees.
#[test]
fn a_users_own_exclude_decides_alone() {
    // Matches nothing, so a Node with the flag (22.5+) lists the test file as well.
    let exclude = "--test-coverage-exclude=**/no-such-dir/**";
    if !host_node_takes(exclude) {
        eprintln!("skipping: this node has no --test-coverage-exclude");
        return;
    }
    let fixture = Fixture::new();
    let direct = [&[exclude], &DIRECT[..]].concat();
    let node = fixture.report(Path::new("node"), &direct);
    assert!(node.contains("logic.test.js"), "control: {node}");
    for args in [&direct[..], &["node_modules/tool/run.js", exclude]] {
        assert_eq!(
            fixture.report(&nub_binary(), args),
            node,
            "nub {args:?} (left) and node (right) report different coverage"
        );
    }
}

/// A file without its name would be back in the reports of every project that loads it.
/// The other `compile-*` files run only inside a compiled artifact, bundled with the program.
#[test]
fn every_runtime_file_names_itself() {
    let root = runtime_dir();
    let mut dirs = vec![root.clone()];
    let mut unnamed = Vec::new();
    let mut named = 0;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                // Node leaves `node_modules` out of a report by itself.
                if file != "node_modules" {
                    dirs.push(path);
                }
            } else if (file.ends_with(".cjs") || file.ends_with(".mjs"))
                && (!file.starts_with("compile-") || file == "compile-cache-restore.mjs")
            {
                let relative = path.strip_prefix(&root).unwrap().to_string_lossy();
                let name = format!("//# sourceURL=nub-runtime/{}", relative.replace('\\', "/"));
                let body = std::fs::read_to_string(&path).unwrap();
                match body.lines().next_back() == Some(name.as_str()) {
                    true => named += 1,
                    false => unnamed.push(name),
                }
            }
        }
    }
    assert!(named > 0, "no runtime files under {}", root.display());
    assert!(
        unnamed.is_empty(),
        "these runtime files must end with the line shown: {unnamed:#?}"
    );
}
