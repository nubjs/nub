//! Integration tests: spawn `nub` against fixture projects and assert
//! stdout/stderr/exit-code.

mod scratch;

use std::path::{Path, PathBuf};
use std::process::Command;

fn fixtures_dir() -> PathBuf {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    Path::new(&manifest).join("../../tests/fixtures")
}

fn run_nub(fixture: &str, file: &str) -> (String, String, i32) {
    run_nub_with_env(fixture, file, &[])
}

#[test]
fn gc_startup_preserves_explicit_worker_limits() {
    let (stdout, stderr, code) = run_nub("gc-startup", "main.cjs");
    assert_eq!(code, 0, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["workers"].as_array().unwrap().len(), 4);
    assert_eq!(report["fork"]["workers"].as_array().unwrap().len(), 4);
}

/// A new folder name for a project or a cache of the running test.
fn unique_test_cache() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    scratch::dir().join(N.fetch_add(1, Ordering::Relaxed).to_string())
}

/// A link to a directory, as an isolated install makes one: a symlink whose `target` starts
/// from the link's own folder, or on Windows a junction, which needs no privilege and holds
/// a full path.
#[cfg(feature = "compile")]
fn link_dir(target: &str, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("make a symlink");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let full = |path: &Path| std::path::absolute(path).unwrap().display().to_string();
        let target = full(&link.parent().unwrap().join(target));
        let made = scratch::command("cmd")
            .raw_arg(format!("/c mklink /J \"{}\" \"{target}\"", full(link)))
            .output()
            .expect("spawn cmd");
        assert!(
            made.status.success(),
            "mklink: {}",
            String::from_utf8_lossy(&made.stderr)
        );
    }
}

fn run_nub_with_env(fixture: &str, file: &str, env: &[(&str, &str)]) -> (String, String, i32) {
    let fixture_path = fixtures_dir().join(fixture);
    let mut cmd = scratch::nub();
    cmd.arg(fixture_path.join(file).to_str().unwrap())
        .current_dir(&fixture_path);
    for &(k, v) in env {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("failed to spawn nub");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let code = output.status.code().unwrap_or(-1);
    (stdout, stderr, code)
}

#[cfg(feature = "compile")]
struct CompileTestRuntime {
    launcher: PathBuf,
    node_target: String,
    node_exec_path: String,
}

#[cfg(feature = "compile")]
fn compile_test_runtime() -> CompileTestRuntime {
    let launcher = std::env::var_os("__NUB_LAUNCHER_TEMPLATE")
        .map(PathBuf::from)
        .expect("compile test requires __NUB_LAUNCHER_TEMPLATE to name a nub-launcher binary");
    assert!(
        launcher.is_file(),
        "compile test launcher template is missing: {}",
        launcher.display()
    );
    let node_version = scratch::command("node")
        .arg("--version")
        .output()
        .expect("compile test requires `node` on PATH so the smol artifact can run");
    assert!(
        node_version.status.success(),
        "compile test requires `node --version` to succeed; stderr: {}",
        String::from_utf8_lossy(&node_version.stderr)
    );
    let node_target = String::from_utf8(node_version.stdout)
        .expect("`node --version` must write UTF-8")
        .trim()
        .strip_prefix('v')
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| panic!("`node --version` did not return a v-prefixed version"))
        .to_owned();
    let node_exec_path = scratch::command("node")
        .args(["-p", "process.execPath"])
        .output()
        .expect("compile test requires `node -p process.execPath` to succeed");
    assert!(
        node_exec_path.status.success(),
        "compile test requires Node to report process.execPath; stderr: {}",
        String::from_utf8_lossy(&node_exec_path.stderr)
    );
    let node_exec_path = String::from_utf8(node_exec_path.stdout)
        .expect("Node process.execPath must be UTF-8")
        .trim()
        .to_owned();
    assert!(
        !node_exec_path.is_empty(),
        "Node process.execPath must not be empty"
    );
    CompileTestRuntime {
        launcher,
        node_target,
        node_exec_path,
    }
}

/// A cache folder that has the Node of `runtime` in it, ready to go into a program. To
/// download and compress it takes longer than the rest of a build, so the tests share one.
/// Every file is there before a second test sees the folder, and it goes away with the last
/// test that uses it.
#[cfg(feature = "compile")]
fn cache_with_a_node(runtime: &CompileTestRuntime) -> PathBuf {
    use std::sync::{Arc, Mutex, Weak};
    static SHARED: Mutex<Weak<tempfile::TempDir>> = Mutex::new(Weak::new());
    thread_local! {
        static HELD: std::cell::OnceCell<Arc<tempfile::TempDir>> = const { std::cell::OnceCell::new() };
    }
    HELD.with(|held| {
        let dir = held.get_or_init(|| {
            let mut shared = SHARED.lock().unwrap_or_else(|failed| failed.into_inner());
            if let Some(dir) = shared.upgrade() {
                return dir;
            }
            let temp = scratch::dir().parent().unwrap().to_path_buf();
            let dir = Arc::new(tempfile::tempdir_in(temp).expect("a shared cache"));
            let work = unique_test_cache();
            std::fs::create_dir_all(&work).unwrap();
            std::fs::write(work.join("app.mjs"), "").unwrap();
            std::fs::write(work.join("data.txt"), "").unwrap();
            let compiled = scratch::nub()
                .args(["compile", "--target", &runtime.node_target])
                .args(["--include", "data.txt", "--out", "app", "app.mjs"])
                .current_dir(&work)
                .env("XDG_CACHE_HOME", dir.path())
                .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
                .output()
                .expect("spawn nub compile");
            let said = String::from_utf8_lossy(&compiled.stderr);
            assert!(compiled.status.success(), "{said}");
            *shared = Arc::downgrade(&dir);
            dir
        });
        dir.path().to_path_buf()
    })
}

#[cfg(feature = "compile")]
fn compile_smol_artifact(
    runtime: &CompileTestRuntime,
    work: &Path,
    cache: &Path,
    entry: &Path,
    artifact: &Path,
) -> std::process::Output {
    scratch::nub()
        .args([
            "compile",
            "--smol",
            "--target",
            &runtime.node_target,
            "--out",
        ])
        .arg(artifact)
        .arg(entry)
        .current_dir(work)
        .env("XDG_CACHE_HOME", cache)
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile")
}

#[cfg(feature = "compile")]
fn terminate_compiled_artifact_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        // `Child::kill` terminates only the outer executable. Its Node children
        // inherit stdio, so leaving them alive both leaks processes and used to
        // make `wait_with_output` wait forever for pipe EOF after a timeout.
        let pid = child.id().to_string();
        let killed = scratch::command("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !killed {
            let _ = child.kill();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = child.kill();
    }
}

/// How long a compiled program may run before a test calls it hung.
///
/// Only a program that never ends should meet this. On a busy Windows runner, starts stood
/// still for up to 4 seconds, before their output or after it, and a first start that
/// unpacks Node took 11.
#[cfg(feature = "compile")]
const ENDS_WITHIN: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(feature = "compile")]
fn run_compiled_artifact_command(cmd: Command) -> std::process::Output {
    run_compiled_artifact_command_with_timeout(cmd, ENDS_WITHIN)
}

#[cfg(feature = "compile")]
fn run_compiled_artifact_command_with_timeout(
    mut cmd: Command,
    timeout: std::time::Duration,
) -> std::process::Output {
    // Drain through regular files, not pipes. A child that fills a pipe blocks
    // before it can exit, and a timed-out descendant retaining the pipe handle
    // prevents EOF even after the direct child is killed. Files impose neither
    // dependency: the child can keep writing and the parent can read after the
    // direct child reaches a terminal status.
    let capture = unique_test_cache().with_extension("compiled-stdio");
    std::fs::create_dir_all(&capture).expect("create compiled-artifact capture directory");
    let stdout_path = capture.join("stdout");
    let stderr_path = capture.join("stderr");
    let stdout_file = std::fs::File::create(&stdout_path).expect("create stdout capture");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr capture");
    let mut child = cmd
        .stdout(stdout_file)
        .stderr(stderr_file)
        .spawn()
        .expect("spawn compiled artifact");
    // When it printed last tells a slow start from a program that doesn't end.
    let started = std::time::Instant::now();
    let deadline = started + timeout;
    let written = || {
        let files = [&stdout_path, &stderr_path].into_iter();
        files
            .map(|file| std::fs::metadata(file).map_or(0, |it| it.len()))
            .sum::<u64>()
    };
    let (mut length, mut printed) = (0, None);
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait().expect("poll compiled artifact") {
            break (status, false);
        }
        if written() > length {
            (length, printed) = (written(), Some(started.elapsed()));
        }
        if std::time::Instant::now() > deadline {
            terminate_compiled_artifact_tree(&mut child);
            break (
                child.wait().expect("reap timed-out compiled artifact"),
                true,
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let output = std::process::Output {
        status,
        stdout: std::fs::read(&stdout_path).expect("read compiled-artifact stdout"),
        stderr: std::fs::read(&stderr_path).expect("read compiled-artifact stderr"),
    };
    let _ = std::fs::remove_dir_all(capture);
    if timed_out {
        panic!(
            "compiled artifact did not exit within {timeout:?}, and printed last after \
             {printed:?}; stdout: {}; stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    output
}

#[cfg(feature = "compile")]
fn run_compiled_artifact(artifact: &Path, cwd: &Path) -> std::process::Output {
    let mut cmd = scratch::command(artifact);
    cmd.current_dir(cwd);
    run_compiled_artifact_command(cmd)
}

/// Covers the TEST HARNESS, not a compiled artifact: nothing here is compiled.
/// `run_compiled_artifact_command_with_timeout` is what every artifact e2e runs
/// through, so a deadlock in its stdio drain would hang those tests rather than
/// fail them. Driving it with a plain `node -e` writing 1 MB to each stream is
/// the cheapest way to prove it drains concurrently.
#[cfg(feature = "compile")]
#[test]
fn artifact_runner_drains_large_output_without_deadlock() {
    let runtime = compile_test_runtime();
    let mut command = scratch::command(runtime.node_exec_path);
    command.args([
        "-e",
        "process.stdout.write('o'.repeat(1_000_000)); process.stderr.write('e'.repeat(1_000_000));",
    ]);
    let output = run_compiled_artifact_command(command);
    assert!(output.status.success());
    assert_eq!(output.stdout.len(), 1_000_000);
    assert_eq!(output.stderr.len(), 1_000_000);
}

/// Also the harness, not an artifact. On Windows a grandchild inheriting stdio
/// keeps the pipe open after the child exits, so a naive read-to-end never
/// returns; the timeout has to fire on the CHILD rather than on end-of-stream.
#[cfg(all(feature = "compile", windows))]
#[test]
fn artifact_runner_timeout_survives_a_descendant_holding_stdio() {
    let runtime = compile_test_runtime();
    let mut command = scratch::command(runtime.node_exec_path);
    command.args([
        "-e",
        r#"const { spawn } = require('node:child_process');
spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'inherit' });
setInterval(() => {}, 1000);"#,
    ]);
    let started = std::time::Instant::now();
    let timed_out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_compiled_artifact_command_with_timeout(command, std::time::Duration::from_millis(500))
    }));
    assert!(
        timed_out.is_err(),
        "the deliberately hanging tree must time out"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "a descendant retaining stdio must not defeat the timeout"
    );
}

/// Two contracts for a bundled CommonJS module that `require()`s an ES module,
/// which Node has allowed since it unflagged `require(esm)`.
///
/// The deferred half is not a stylistic variant of the immediate one. Rolldown's
/// scanner decides whether a `require()` result is used by walking to the nearest
/// enclosing `ExpressionStatement` — and oxc represents a CONCISE arrow body as a
/// `FunctionBody` holding exactly that node, so `() => require(esm)` was read as a
/// discarded call and compiled to a bare `init_xxx()`, dropping the
/// `__toCommonJS(namespace)` operand. The call then returned `undefined` with no
/// error. A block body or any surrounding expression escapes the misread, so this
/// fixture must keep the concise form to discriminate.
/// The payload must TELL the launcher it needs `module.registerHooks`, because the
/// launcher's refusal of an incapable Node keys on that manifest field and nothing
/// else. The wiring is one expression in `compile::run`, and until this existed it
/// could be replaced with a literal `false` — deleting the whole fix — with every
/// other test still green.
///
/// Both directions are asserted, and the second is what makes the first mean
/// something: a field hardwired `true` would satisfy the shim case and fail the
/// plain one, so neither constant passes.
///
/// `--external` rather than `--allow-dynamic-import`, so the two compiles differ
/// in exactly one thing. `--external`'s requirement applies unconditionally, while
/// `--allow-dynamic-import` only installs the shim when a computed `import()`
/// actually survives into the bundle — so testing it needs a different ENTRY too,
/// and a two-variable comparison would not isolate the flag.
#[cfg(feature = "compile")]
#[test]
fn a_smol_payload_records_whether_it_needs_the_register_hooks_shim() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let entry = work.join("app.mjs");
    std::fs::create_dir_all(&work).expect("create the work dir");
    std::fs::write(&entry, "console.log('ok');\n").expect("write entry");

    // Read off the artifact rather than a return value: the manifest is what the
    // launcher on a user's machine actually parses, so that is the surface worth
    // pinning. It is stored as uncompressed JSON inside the payload.
    let compile = |extra: &[&str], name: &str| -> String {
        let artifact = work.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        let output = scratch::nub()
            .args([
                "compile",
                "--smol",
                "--target",
                &runtime.node_target,
                "--out",
            ])
            .arg(&artifact)
            .arg(&entry)
            .args(extra)
            .current_dir(&work)
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(
            output.status.success(),
            "compile {extra:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = std::fs::read(&artifact).expect("read the compiled artifact");
        String::from_utf8_lossy(&bytes).into_owned()
    };

    let shimmed = compile(&["--external", "some-pkg"], "shimmed");
    assert!(
        shimmed.contains(r#""requires_augmentation":true"#),
        "--external installs the registerHooks shim, so the manifest must demand it; \
         without that the launcher accepts a Node that cannot run the payload"
    );

    let plain = compile(&[], "plain");
    assert!(
        plain.contains(r#""requires_augmentation":false"#),
        "a smol build with no shim must not demand registerHooks — doing so would refuse \
         every 18.19-22.14 Node the compat tier still supports"
    );
}

/// A program that runs from memory gets the parts of its bundle through module hooks, and
/// from `data:` URLs on a Node that has none. It can't tell which, except by the time.
#[cfg(feature = "compile")]
#[test]
fn a_program_that_runs_from_memory_loads_its_parts_with_and_without_module_hooks() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).expect("create the work dir");
    for (name, source) in [
        ("package.json", "{ \"name\": \"app\" }\n"),
        (
            "app.mjs",
            "import common from './common.cjs';\n\
             const late = await import('./late.mjs');\n\
             const later = await import('./later.mjs');\n\
             console.log(common.sum(2, 3), late.value, later.value, late === (await import('./late.mjs')));\n\
             console.log(import.meta.url, import.meta.filename);\n\
             console.log(typeof common.fs.readFileSync, typeof require);\n\
             throw new RangeError('at the end');\n",
        ),
        (
            "common.cjs",
            "exports.sum = (a, b) => a + b;\nexports.fs = require('node:fs');\n",
        ),
        // The two share a module that the main file doesn't have, so they import a part.
        (
            "late.mjs",
            "import { half } from './shared.mjs';\nexport const value = half(84);\n",
        ),
        (
            "later.mjs",
            "import { half } from './shared.mjs';\nexport const value = half(14);\n",
        ),
        ("shared.mjs", "export const half = (whole) => whole / 2;\n"),
        (
            "without-hooks.cjs",
            "require('node:module').registerHooks = undefined;\n",
        ),
    ] {
        std::fs::write(work.join(name), source).expect("write the program");
    }
    let artifact = work.join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let entry = work.join("app.mjs");
    let compiled = compile_smol_artifact(&runtime, &work, &work.join("cache"), &entry, &artifact);
    let said = String::from_utf8_lossy(&compiled.stderr);
    assert!(compiled.status.success(), "compile failed: {said}");

    let run = |caches: &str, options: &str| {
        let mut cmd = scratch::command(&artifact);
        cmd.current_dir(&work)
            .env("XDG_CACHE_HOME", work.join(caches))
            .env("NODE_OPTIONS", options);
        let output = run_compiled_artifact_command(cmd);
        assert!(
            !work.join(caches).join("nub/compile-app").exists(),
            "the program runs from memory: {said}"
        );
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).contains("RangeError: at the end"),
        )
    };
    let with = run("with", "");
    assert_eq!(with.0, Some(1), "{with:?}");
    assert!(with.1.starts_with("5 42 7 true\nfile:///"), "{with:?}");
    assert!(with.1.ends_with("function undefined\n"), "{with:?}");
    assert!(with.2, "the error is reported as Node reports it");
    let without = run("without", "--require ./without-hooks.cjs");
    assert_eq!(with, without);

    let hooks = scratch::command("node")
        .args(["-p", "typeof require('node:module').registerHooks"])
        .output()
        .expect("ask Node for its hooks");
    let hooks = String::from_utf8_lossy(&hooks.stdout).trim() == "function";
    let kept = |caches: &str| work.join(caches).join("nub/compile-v8").exists();
    assert_eq!(kept("with"), hooks, "the compiled code is kept for later");
    assert!(!kept("without"));
}

/// An `--external` package resolves on the machine that RUNS the artifact, and a
/// missing one stops it with the shim's "Cannot find" error.
///
/// Only running the artifact shows either. The shim's entry and hook evaluate before
/// the bundle, reading the compile bootstrap's record at module evaluation, so a
/// payload that left publishing the record to the bundle's preamble built cleanly,
/// reported the package as shipped, and died on the hook's first line with a
/// TypeError. The absent case therefore pins the shim's OWN message: a non-zero exit
/// alone was satisfied by that crash.
///
/// Both containers that extract, `--smol` and the default embedding one. The package
/// is CommonJS, like most of what gets externalized, and prints a token no other file
/// can, which is what shows the run-time copy answered.
#[cfg(feature = "compile")]
#[test]
fn an_external_package_resolves_where_the_artifact_runs() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let cache = work.join("cache");
    let entry = work.join("app.mjs");
    let present = work.join("present");
    let absent = work.join("absent");
    let package = present.join("node_modules").join("peer");
    std::fs::create_dir_all(&package).expect("create the installed package dir");
    std::fs::create_dir_all(&absent).expect("create the empty run dir");
    std::fs::write(
        &entry,
        "import peer from \"peer\";\nconsole.log(peer(42));\n",
    )
    .expect("write entry");
    std::fs::write(
        package.join("package.json"),
        "{ \"name\": \"peer\", \"version\": \"1.0.0\", \"main\": \"index.js\" }\n",
    )
    .expect("write the package manifest");
    std::fs::write(
        package.join("index.js"),
        "module.exports = (n) => `peer-answered:${n}`;\n",
    )
    .expect("write the package");

    let run = |artifact: &Path, cwd: &Path| {
        let mut cmd = scratch::command(artifact);
        cmd.current_dir(cwd)
            .env("XDG_CACHE_HOME", work.join("artifact-cache"));
        run_compiled_artifact_command(cmd)
    };

    for (shape, flags) in [("smol", &["--smol"][..]), ("embed", &[][..])] {
        let artifact = work.join(format!("{shape}{}", std::env::consts::EXE_SUFFIX));
        let compiled = scratch::nub()
            .args([
                "compile",
                "--target",
                &runtime.node_target,
                "--external",
                "peer",
            ])
            .args(flags)
            .arg("--out")
            .arg(&artifact)
            .arg(&entry)
            .current_dir(&work)
            .env("XDG_CACHE_HOME", &cache)
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(
            compiled.status.success(),
            "{shape}: compile failed: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );

        let found = run(&artifact, &present);
        assert!(
            found.status.success()
                && String::from_utf8_lossy(&found.stdout).trim() == "peer-answered:42",
            "{shape}: an installed external must answer from the run directory; \
             status {:?}, stdout: {}, stderr: {}",
            found.status,
            String::from_utf8_lossy(&found.stdout),
            String::from_utf8_lossy(&found.stderr)
        );

        let missing = run(&artifact, &absent);
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(
            !missing.status.success()
                && stderr.contains("Cannot find peer.")
                && stderr.contains("compiled with --external peer"),
            "{shape}: a missing external must fail with the shim's own error; \
             status {:?}, stderr: {stderr}",
            missing.status
        );
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// Whether a target Node can carry the single-executable container at all.
///
/// The blob's `execArgv` field is what the container needs and it reached release
/// as three backports, so the band is not one floor: 24.7 and later, or the 22.20
/// line, with 23.x excluded because it went end of life before any of them landed.
/// The glibc builds of Node 25 and later link `libatomic`, which only a launcher can bring.
/// Kept here rather than reached for through the compiler so a test asserting what
/// the compiler chose cannot agree with it by construction.
#[cfg(feature = "compile")]
fn sea_container_is_available(target: &str) -> bool {
    let Some((major, minor, patch)) = parse_node_version(target) else {
        return false;
    };
    if cfg!(all(target_os = "linux", target_env = "gnu")) && major >= 25 {
        return false;
    }
    let version = (major, minor, patch);
    version >= (24, 7, 0) || (version >= (22, 20, 0) && major < 23)
}

/// A program that starts child processes is one file that unpacks nothing. Node ignores the
/// script a single executable is started with, so without the loader's part in it each child
/// would be the program again.
#[cfg(feature = "compile")]
#[test]
fn a_single_executable_starts_child_processes() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let artifact = work.join(format!("children{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(&work).expect("create the work dir");
    let entry = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compile-augmentation/fixtures/a-child-process.mjs");

    let compiled = scratch::nub()
        .args(["compile", "--target", &runtime.node_target, "--out"])
        .arg(&artifact)
        .arg(&entry)
        .current_dir(&work)
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    let summary = format!(
        "{}{}",
        String::from_utf8_lossy(&compiled.stdout),
        String::from_utf8_lossy(&compiled.stderr)
    );
    assert!(compiled.status.success(), "compile failed: {summary}");
    // Below a certain Node no program is a single executable.
    assert_eq!(
        summary.contains("a single-executable application"),
        sea_container_is_available(&runtime.node_target),
        "{summary}"
    );

    let mut command = scratch::command(&artifact);
    command.current_dir(&work);
    // As a shell starts what it finds on `PATH`. This name finds nothing here.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::arg0(&mut command, "children");
    let ran = run_compiled_artifact_command(command);
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout).trim(),
        "script=script(a b) function true, 42, script(last) undefined false:0 \
         | program=program(c d):0 | worker=worker():0 | source=function | named=7",
        "stderr: {}",
        String::from_utf8_lossy(&ran.stderr)
    );

    // The mark that a script run as Node hands on. By its own name the program is itself.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let artifact = artifact.canonicalize().expect("resolve the artifact");
        let mut command = scratch::command(&artifact);
        command
            .arg0("children")
            .arg("build.js")
            .env("MARK", "1")
            .env("__NUB_COMPILED_NODE", "1")
            .env("__NUB_COMPILED_EXEC_PATH", &artifact);
        let ran = run_compiled_artifact_command(command);
        assert_eq!(
            String::from_utf8_lossy(&ran.stdout).trim(),
            "program(build.js)",
            "stderr: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
    }
}

/// Node checks the `--import` of a single executable's `NODE_OPTIONS` and imports nothing, which
/// leaves it to the loader: for the program, for its workers, and for a child that runs a source.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_imports_what_node_options_names() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let started_in = work.join("started in");
    let artifact = work.join(format!("imports{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(&started_in).expect("create the work dir");
    for (name, source) in [
        (
            "app.mjs",
            r#"import { spawnSync } from "node:child_process";
import { Worker } from "node:worker_threads";
console.log("program", seen.join());
new Worker(new URL("./worker.mjs", import.meta.url)).on("exit", () => {
  const args = ["--import", "./third.mjs", "-e", "console.log('child', seen.join())"];
  spawnSync(process.execPath, args, { stdio: "inherit" });
});
"#,
        ),
        ("worker.mjs", "console.log('worker', seen.join());\n"),
        (
            "started in/required.cjs",
            "globalThis.seen = ['required'];\n",
        ),
        (
            "started in/first.mjs",
            "await new Promise(setImmediate);\nseen.push('first');\n",
        ),
        ("started in/the second.mjs", "seen.push('second');\n"),
        ("started in/third.mjs", "seen.push('third');\n"),
        ("started in/fails.mjs", "throw new Error('on purpose');\n"),
    ] {
        std::fs::write(work.join(name), source).expect("write a file");
    }
    let compiled = scratch::nub()
        .args(["compile", "--target", &runtime.node_target, "--out"])
        .arg(&artifact)
        .arg("app.mjs")
        .current_dir(&work)
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let run = |node_options: &str| {
        let mut command = scratch::command(&artifact);
        command
            .current_dir(&started_in)
            .env("NODE_OPTIONS", node_options);
        let ran = run_compiled_artifact_command(command);
        (
            ran.status.code(),
            String::from_utf8_lossy(&ran.stdout).replace('\r', ""),
            String::from_utf8_lossy(&ran.stderr).into_owned(),
        )
    };
    let (code, out, err) =
        run(r#"--import ./first.mjs --import="./the second.mjs" --require ./required.cjs"#);
    assert_eq!(
        out,
        "program required,first,second\nworker required,first,second\n\
         child required,first,second,third\n",
        "{err}"
    );
    assert_eq!(code, Some(0));
    let (code, out, err) = run("--import=./fails.mjs");
    assert_eq!((code, &*out), (Some(1), ""), "{err}");
    assert!(err.contains("Error: on purpose"), "{err}");
}

/// Node writes its code cache when a program ends by itself, and a server is stopped by a
/// signal. Two files are expected: the entry's, which holds the functions the start ran, and
/// the one Node keeps for the module beside it.
#[cfg(feature = "compile")]
#[test]
fn a_program_that_never_ends_by_itself_saves_its_code_cache() {
    fn files(directory: &Path) -> Vec<String> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                found.extend(files(&entry.path()));
            } else {
                found.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        found
    }

    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let cache = work.join("cache");
    let artifact = work.join(format!("server{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(&cache).expect("create the work dir");
    // Only a large entry gets a cache of its own.
    let page = "a page ".repeat(50_000);
    let source = format!(
        "const page = {page:?};\nsetInterval(() => console.log(page), 1e8);\n\
         globalThis.setTimeout = () => 1;\n"
    );
    std::fs::write(work.join("server.mjs"), source).expect("write the program");
    let compiled = scratch::nub()
        .args(["compile", "--target", &runtime.node_target, "--out"])
        .arg(&artifact)
        .arg("server.mjs")
        .current_dir(&work)
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut server = scratch::command(&artifact)
        .env("XDG_CACHE_HOME", &cache)
        .spawn()
        .expect("start the program");
    let since = std::time::Instant::now();
    let is_done = |name: &str| !name.contains('.');
    let (mut own, mut nodes) = (false, false);
    while !(own && nodes) && since.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let found = files(&cache);
        own = found
            .iter()
            .any(|name| name.starts_with("nub-") && is_done(name));
        nodes = found
            .iter()
            .any(|name| !name.starts_with("nub-") && is_done(name));
    }
    // A program that fails writes them too, on its way out.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let running = server.try_wait().expect("ask for the program").is_none();
    let _ = server.kill();
    let _ = server.wait();
    assert!(running, "the program ended by itself");
    assert!(own && nodes, "found only {:?}", files(&cache));
}

/// Left to itself, Node would pick a folder under the temporary directory.
#[cfg(feature = "compile")]
#[test]
fn a_program_started_without_a_home_keeps_no_code_cache() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let temporary = work.join("tmp");
    let artifact = work.join(format!("homeless{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(&temporary).expect("create the work dir");
    let source = "const { getCompileCacheDir } = process.getBuiltinModule('node:module');\n\
                  console.log('cache:', getCompileCacheDir());\n";
    std::fs::write(work.join("app.mjs"), source).expect("write the program");
    let compiled = scratch::nub()
        .args(["compile", "--target", &runtime.node_target, "--out"])
        .arg(&artifact)
        .arg("app.mjs")
        .current_dir(&work)
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    if !sea_container_is_available(&runtime.node_target) {
        return;
    }

    let run = |cache: Option<&Path>| {
        let mut command = scratch::command(&artifact);
        for home in [
            "HOME",
            "USERPROFILE",
            "XDG_CACHE_HOME",
            "NODE_COMPILE_CACHE",
        ] {
            command.env_remove(home);
        }
        for name in ["TMPDIR", "TEMP", "TMP"] {
            command.env(name, &temporary);
        }
        command.envs(cache.map(|cache| ("XDG_CACHE_HOME", cache)));
        let ran = run_compiled_artifact_command(command);
        String::from_utf8_lossy(&ran.stdout).trim().to_string()
    };
    assert_eq!(run(None), "cache: undefined");
    let cache = work.join("cache");
    let used = run(Some(&cache));
    assert!(used.contains(&*cache.to_string_lossy()), "{used}");
}

/// A statically traced `new Worker(...)` runs inside the single-executable
/// container, on both spellings that reach the constructor.
///
/// `Module.registerHooks` is per-thread, so a worker started on a payload URL
/// cannot load it — the loader replaces `Worker` and starts such a worker on a
/// generated bootstrap that reinstalls the hooks first. Two routes arrive there
/// with different arguments and only one of them is the obvious one:
/// `node:worker_threads` hands over the `ROOT` URL the chunk built, while the
/// runtime's WHATWG `globalThis.Worker` converts that URL to a PATH before it
/// delegates. A fix for one is not a fix for the other, so both are asserted.
///
/// The `a-worker` fixture in `tests/compile-augmentation` covers the augmentation
/// half — that the worker's TypeScript was transpiled and its globals installed —
/// across every platform CI builds. What it does not pin is the SHAPE, which is
/// what makes this a separate case: the payload has to still be a
/// single-executable for any of that to have exercised this container.
#[cfg(feature = "compile")]
#[test]
fn a_single_executable_runs_a_worker_through_both_constructors() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let entry = work.join("app.mjs");
    let artifact = work.join(format!("worker-host{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(&work).expect("create the work dir");
    std::fs::write(
        work.join("package.json"),
        "{ \"name\": \"worker-host\", \"version\": \"1.0.0\", \"private\": true, \
         \"type\": \"module\" }\n",
    )
    .expect("write the manifest");
    // Answers with a value derived from `workerData`, so a worker that started but
    // ran the WRONG module cannot satisfy the assertion by existing.
    std::fs::write(
        work.join("worker.mjs"),
        r#"import { parentPort, workerData } from "node:worker_threads";
parentPort.postMessage(`answer=${workerData + 22}`);
"#,
    )
    .expect("write the worker");
    std::fs::write(
        &entry,
        // The `new URL(...)` is written out at each constructor rather than hoisted
        // into a variable: the compiler traces a worker root by the literal shape,
        // and a hoisted target ships `worker.mjs` as a DATA asset instead — which
        // leaves the graph unsealed and takes the whole payload back to the
        // launcher, exactly as the premise check below then reports.
        r#"import { Worker } from "node:worker_threads";

const named = new Worker(new URL("./worker.mjs", import.meta.url), { workerData: 20 });
named.on("error", (error) => {
  console.log("NAMED-ERROR:", error.message);
  process.exit(2);
});
named.on("message", (message) => {
  console.log("NAMED:", message);
  const global_ = new globalThis.Worker(new URL("./worker.mjs", import.meta.url), {
    workerData: 20,
  });
  global_.onerror = (event) => {
    console.log("GLOBAL-ERROR:", event.message);
    process.exit(3);
  };
  global_.onmessage = (event) => {
    console.log("GLOBAL:", event.data);
    process.exit(0);
  };
});
"#,
    )
    .expect("write entry");

    let compiled = scratch::nub()
        .args(["compile", "--target", &runtime.node_target, "--out"])
        .arg(&artifact)
        .arg(&entry)
        .current_dir(&work)
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let summary = format!(
        "{}{}",
        String::from_utf8_lossy(&compiled.stdout),
        String::from_utf8_lossy(&compiled.stderr)
    );
    if !summary.contains("a single-executable application") {
        // A target Node below the container's bands never gets one, whatever the
        // payload looks like, and that is the host rather than the code. Anything
        // else is the payload declining, which is this test's whole subject —
        // failing there is what stops a silent revert of the decline from reading
        // as a pass.
        assert!(
            !sea_container_is_available(&runtime.node_target),
            "the payload declined the single-executable container, so the worker ran \
             through the extracted tree and this case tested nothing. Compile \
             summary:\n{summary}"
        );
        return;
    }

    let mut command = scratch::command(&artifact);
    command.current_dir(&work);
    let ran = run_compiled_artifact_command(command);
    let stdout = String::from_utf8_lossy(&ran.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&ran.stderr).into_owned();
    assert!(
        ran.status.success(),
        "the artifact exited {:?}\nstdout: {stdout}\nstderr: {stderr}",
        ran.status.code()
    );
    assert!(
        stdout.contains("NAMED: answer=42"),
        "the worker named through node:worker_threads did not answer\nstdout: {stdout}\n\
         stderr: {stderr}"
    );
    assert!(
        stdout.contains("GLOBAL: answer=42"),
        "the worker named through the WHATWG global did not answer, so the path spelling \
         the runtime polyfill produces is not reaching the payload\nstdout: {stdout}\n\
         stderr: {stderr}"
    );
}

/// A worker the compiler did not trace gets the worker scope and the `--external`
/// hook, as a traced one does.
///
/// The target is a shipped file reached through a helper, so it runs as Node's
/// own entry rather than a bundled one: before the artifact preloaded the
/// preamble into such a worker it had no `postMessage`, and since module hooks are
/// per thread its `import("peer")` could not find the external. Each failure
/// surfaces as a different `worker-error:` line, so the assertion names which.
#[cfg(feature = "compile")]
#[test]
fn an_untraced_worker_gets_the_worker_scope_and_reaches_an_external() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let package = work.join("node_modules").join("peer");
    std::fs::create_dir_all(&package).expect("create the installed package dir");
    std::fs::write(
        package.join("package.json"),
        "{ \"name\": \"peer\", \"version\": \"1.0.0\", \"main\": \"index.js\" }\n",
    )
    .expect("write the package manifest");
    std::fs::write(
        package.join("index.js"),
        "module.exports = (n) => `peer-answered:${n}`;\n",
    )
    .expect("write the package");
    std::fs::write(
        work.join("worker.mjs"),
        "import(\"peer\").then((m) => postMessage(`${typeof self}:${m.default(42)}`));\n",
    )
    .expect("write the worker");
    let entry = work.join("app.mjs");
    std::fs::write(
        &entry,
        r#"const start = (url) => new Worker(url);
const worker = start(new URL("./worker.mjs", import.meta.url));
worker.onmessage = (event) => {
  console.log(event.data);
  worker.terminate();
};
worker.onerror = (event) => {
  console.log("worker-error:", event.message);
  worker.terminate();
};
"#,
    )
    .expect("write entry");

    let artifact = work.join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let compiled = scratch::nub()
        .args(["compile", "--smol", "--target", &runtime.node_target])
        .args(["--external", "peer", "--out"])
        .arg(&artifact)
        .arg(&entry)
        .current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("cache"))
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let mut command = scratch::command(&artifact);
    command
        .current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("artifact-cache"));
    let ran = run_compiled_artifact_command(command);
    let stdout = String::from_utf8_lossy(&ran.stdout);
    assert_eq!(
        stdout.trim(),
        "object:peer-answered:42",
        "the untraced worker must see `self` and resolve the external; stderr: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// The `sources` of a compiled program's source map, split into nub's own runtime
/// (`runtime/…`) and everything else, which is sorted.
#[cfg(feature = "compile")]
fn compiled_map_sources(map: &serde_json::Value) -> (Vec<String>, Vec<String>) {
    let (runtime, mut app): (Vec<String>, Vec<String>) =
        compiled_json_string_array(&map["sources"])
            .into_iter()
            .partition(|source| source.starts_with("runtime/"));
    app.sort_unstable();
    (runtime, app)
}

/// An uncaught error in a single-executable program is reported where it was
/// thrown, as `nub <file>` reports it, and the program's source map names nub's
/// own runtime modules without the building machine's paths.
///
/// The header is the part a reader looks at first. The blob's main used to
/// rethrow the entry's rejection with a `throw` of its own, and Node builds the
/// header from the throw site, so every such program printed the loader's
/// `throw error;` as the location of its own bug.
///
/// Unminified, a region comment heads each module, and the blob stores the chunk raw,
/// so those names are read out of the executable without launching it. The names for
/// a target old enough to bundle the runtime's vendored polyfills are checked at the
/// bundler, since this is the one half that needs a Node download.
///
/// The fixture's own `jsbi` shares a name with a package the runtime vendors and must
/// keep its own. It also reaches packages laid out like a global store's, outside the
/// project, two of them versions of one package. They are imported by path so the case
/// needs no symlink, which a Windows runner may refuse, and resolves to the same module
/// id a store's link would.
#[cfg(feature = "compile")]
#[test]
fn a_single_executable_reports_an_uncaught_error_where_it_was_thrown() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let cache = work.join("cache");
    let artifact = work.join(format!("orders{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(work.join("src")).expect("create the work dir");
    std::fs::create_dir_all(work.join("node_modules/jsbi")).expect("create the package dir");
    std::fs::write(
        work.join("package.json"),
        "{ \"name\": \"orders\", \"private\": true, \"type\": \"module\" }\n",
    )
    .expect("write the fixture manifest");
    std::fs::write(
        work.join("node_modules/jsbi/package.json"),
        "{ \"name\": \"jsbi\", \"version\": \"0.0.1\", \"type\": \"module\", \
         \"exports\": \"./index.mjs\" }\n",
    )
    .expect("write the package manifest");
    std::fs::write(
        work.join("node_modules/jsbi/index.mjs"),
        "export const tag = \"own jsbi\";\n",
    )
    .expect("write the package");
    std::fs::write(
        work.join("src/order.ts"),
        "export function loadOrder(id: string): string {\n  if (id !== \"a1\") {\n    \
         throw new Error(\"no such order\");\n  }\n  return id;\n}\n",
    )
    .expect("write the module");
    let store = unique_test_cache();
    let store_name = store
        .file_name()
        .expect("the store has a name")
        .to_string_lossy()
        .into_owned();
    let store_package = |dir: &str, package: &str, version: &str, file: &str, tag: &str| {
        let root = store
            .join("v1")
            .join(dir)
            .join("node_modules")
            .join(package);
        let module = root.join(file);
        std::fs::create_dir_all(module.parent().unwrap()).expect("create the store package");
        std::fs::write(
            root.join("package.json"),
            format!(
                "{{ \"name\": \"{package}\", \"version\": \"{version}\", \"type\": \"module\" }}\n"
            ),
        )
        .expect("write the store package's manifest");
        std::fs::write(&module, format!("export const tag = \"{tag}\";\n"))
            .expect("write the store package");
        format!("../{store_name}/v1/{dir}/node_modules/{package}/{file}")
    };
    let dup_one = store_package("dup@1.0.0-aaaa", "dup", "1.0.0", "index.mjs", "dup one");
    let dup_two = store_package("dup@2.0.0-bbbb", "dup", "2.0.0", "index.mjs", "dup two");
    let solo = store_package(
        "@scope+solo@3.0.0-cccc",
        "@scope/solo",
        "3.0.0",
        "lib/index.mjs",
        "solo",
    );
    std::fs::write(
        work.join("app.ts"),
        format!(
            "import {{ tag }} from \"jsbi\";\nimport {{ loadOrder }} from \"./src/order.ts\";\n\
             import {{ tag as one }} from \"{dup_one}\";\n\
             import {{ tag as two }} from \"{dup_two}\";\n\
             import {{ tag as solo }} from \"{solo}\";\n\n\
             console.log(tag);\nconsole.log(one, two, solo);\nconsole.log(loadOrder(\"zz\"));\n"
        ),
    )
    .expect("write the entry");
    let app_sources = [
        "../app.ts",
        "../node_modules/jsbi/index.mjs",
        "../src/order.ts",
        "node_modules/@scope/solo/lib/index.mjs",
        "node_modules/dup@1.0.0/index.mjs",
        "node_modules/dup@2.0.0/index.mjs",
    ];
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let machine_paths = [scratch::dir(), checkout];
    let assert_no_machine_path = |what: &str, text: &str| {
        for path in &machine_paths {
            for spelling in [
                path.clone(),
                std::fs::canonicalize(path).unwrap_or(path.clone()),
            ] {
                let spelling = spelling.to_string_lossy().into_owned();
                assert!(
                    !text.contains(&spelling),
                    "{what} names {spelling}, a path on the building machine"
                );
            }
        }
    };
    // Node finds a mapped source's text by the first `sources` entry with its name, so
    // two versions sharing one would print each other's lines in a stack trace.
    let assert_each_version_keeps_its_text = |map: &serde_json::Value| {
        let sources = compiled_json_string_array(&map["sources"]);
        let contents = map["sourcesContent"]
            .as_array()
            .expect("the map embeds its sources");
        for (name, tag) in [
            ("node_modules/dup@1.0.0/index.mjs", "dup one"),
            ("node_modules/dup@2.0.0/index.mjs", "dup two"),
        ] {
            let at = sources
                .iter()
                .position(|source| source == name)
                .unwrap_or_else(|| panic!("the map has no {name}: {sources:?}"));
            let text = contents[at].as_str().unwrap_or_default();
            assert!(
                text.contains(tag),
                "{name} should carry its own text, not {text:?}"
            );
        }
    };
    let compile = |args: &[&str], out: &Path| {
        let compiled = scratch::nub()
            .arg("compile")
            .args(args)
            .arg("--out")
            .arg(out)
            .arg("app.ts")
            .current_dir(&work)
            .env("XDG_CACHE_HOME", &cache)
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(
            compiled.status.success(),
            "compile {args:?} failed: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        format!(
            "{}{}",
            String::from_utf8_lossy(&compiled.stdout),
            String::from_utf8_lossy(&compiled.stderr)
        )
    };

    let summary = compile(
        &["--sourcemap", "--target", &runtime.node_target],
        &artifact,
    );
    if !summary.contains("a single-executable application") {
        assert!(
            !sea_container_is_available(&runtime.node_target),
            "the payload declined the single-executable container, so this case tested \
             nothing. Compile summary:\n{summary}"
        );
        return;
    }

    let ran = run_compiled_artifact(&artifact, &work);
    let stdout = String::from_utf8_lossy(&ran.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&ran.stderr).into_owned();
    assert_eq!(
        ran.status.code(),
        Some(1),
        "an uncaught error must exit 1\nstderr: {stderr}"
    );
    assert_eq!(
        stdout, "own jsbi\ndup one dup two solo\n",
        "the application's own jsbi must be the one it imports, and each store package its own"
    );
    let mut lines = stderr.lines().skip_while(|line| line.trim().is_empty());
    let header = lines.next().unwrap_or_default();
    let source_line = lines.next().unwrap_or_default();
    assert!(
        header.ends_with("order.ts:3")
            && source_line.trim() == "throw new Error(\"no such order\");",
        "the header must name the line that threw, not the loader that reported it\n\
         stderr: {stderr}"
    );

    // The inline map rides inside the chunk, so it is read out of the executable.
    let bytes = std::fs::read(&artifact).expect("read the artifact");
    let text = String::from_utf8_lossy(&bytes);
    assert_no_machine_path("the executable", &text);
    assert!(
        !text.contains("//#region "),
        "the bundler names a module by its path"
    );
    let marker = b"sourceMappingURL=data:application/json;charset=utf-8;base64,";
    let start = bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("the artifact carries an inline source map")
        + marker.len();
    let encoded: Vec<u8> = bytes[start..]
        .iter()
        .copied()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        .collect();
    use base64::Engine as _;
    let map: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(&encoded)
            .expect("the inline map is base64"),
    )
    .expect("the inline map is JSON");
    let (runtime_sources, others) = compiled_map_sources(&map);
    assert_eq!(
        others, app_sources,
        "every source outside the application must be named under `runtime/` or by its \
         package, never by where the building machine keeps it: {runtime_sources:?}"
    );
    assert_no_machine_path("the inline source map", &map.to_string());
    assert_each_version_keeps_its_text(&map);
    assert!(
        !runtime_sources.is_empty(),
        "the prelude's runtime modules should still be mapped: {others:?}"
    );
}

#[cfg(feature = "compile")]
#[test]
fn compile_resolves_commonjs_requires_of_esm() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let cache = work.join("cache");
    let immediate_entry = work.join("immediate.mjs");
    let immediate_artifact = work.join(format!("immediate{}", std::env::consts::EXE_SUFFIX));
    let deferred_entry = work.join("deferred.mjs");
    let deferred_artifact = work.join(format!("deferred{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        &immediate_entry,
        "import './immediate.cjs';\nexport const token = 'esm-token';\nconsole.log('IMMEDIATE_MAIN:' + token);\n",
    )
    .unwrap();
    std::fs::write(
        work.join("immediate.cjs"),
        "const namespace = require('./immediate.mjs');\nconsole.log('IMMEDIATE_BACKEDGE:' + typeof namespace);\n",
    )
    .unwrap();

    let immediate_compile = compile_smol_artifact(
        &runtime,
        &work,
        &cache,
        &immediate_entry,
        &immediate_artifact,
    );
    assert!(
        immediate_compile.status.success(),
        "immediate mixed cycle did not compile: {}",
        String::from_utf8_lossy(&immediate_compile.stderr)
    );
    assert!(
        immediate_artifact.is_file(),
        "immediate mixed cycle did not write its artifact"
    );
    let immediate_run = run_compiled_artifact(&immediate_artifact, &work);

    std::fs::write(
        &deferred_entry,
        "import holder from './deferred.cjs';\nconsole.log('DEFERRED_REQUIRE:' + JSON.stringify(holder.load()?.token ?? null));\n",
    )
    .unwrap();
    std::fs::write(
        work.join("deferred.cjs"),
        "module.exports = { load: () => require('./deferred-dep.mjs') };\n",
    )
    .unwrap();
    std::fs::write(
        work.join("deferred-dep.mjs"),
        "export const token = 'deferred-token';\n",
    )
    .unwrap();
    let deferred_compile =
        compile_smol_artifact(&runtime, &work, &cache, &deferred_entry, &deferred_artifact);
    assert!(
        deferred_compile.status.success(),
        "deferred require did not compile: {}",
        String::from_utf8_lossy(&deferred_compile.stderr)
    );
    assert!(
        deferred_artifact.is_file(),
        "deferred require did not write its artifact"
    );
    let deferred_run = run_compiled_artifact(&deferred_artifact, &work);
    let _ = std::fs::remove_dir_all(&work);

    assert!(
        immediate_run.status.success(),
        "immediate mixed-cycle artifact failed: {}",
        String::from_utf8_lossy(&immediate_run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&immediate_run.stdout).contains("IMMEDIATE_BACKEDGE:object")
            && String::from_utf8_lossy(&immediate_run.stdout).contains("IMMEDIATE_MAIN:esm-token"),
        "unexpected immediate mixed-cycle output: {}",
        String::from_utf8_lossy(&immediate_run.stdout)
    );
    assert!(
        deferred_run.status.success(),
        "deferred-require artifact failed: {}",
        String::from_utf8_lossy(&deferred_run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&deferred_run.stdout)
            .contains("DEFERRED_REQUIRE:\"deferred-token\""),
        "a deferred require of an ES module must resolve to its namespace, not undefined: {}",
        String::from_utf8_lossy(&deferred_run.stdout)
    );
}

/// A package that ships unbundled still has its dependencies bundled: each one
/// becomes a chunk inside a stub of that package, and the stub has to answer with
/// what the real package exports. A class exported as `module.exports` shows a
/// wrong answer at once — jsdom's `new SymbolTree()` threw "is not a constructor"
/// when every chunk resolved its specifier to nothing and required its own stub.
///
/// Both layouts, because only one broke: under an isolated install the unbundled
/// package is a symlink into `.store/`, and its dependencies are reachable only
/// from its real directory. A CommonJS host and an ESM host, because each format
/// is a separate bundle.
#[cfg(feature = "compile")]
#[test]
fn an_unbundled_packages_dependencies_are_bundled_with_their_exports_intact() {
    let runtime = compile_test_runtime();
    let packages = [
        (
            "cjs-host",
            r#","dependencies":{"tree":"1.0.0"}"#,
            "const Tree = require(\"tree\");\nmodule.exports = () => new Tree(\"cjs\").name;\n",
        ),
        (
            "tree",
            r#","dependencies":{"leaf":"1.0.0"}"#,
            "module.exports = class Tree { constructor(name) { this.name = name; } };\n",
        ),
        ("leaf", "", "module.exports = 1;\n"),
        (
            "esm-host",
            r#","type":"module","dependencies":{"hooks":"1.0.0"}"#,
            "import { Hooks } from \"hooks\";\nexport const label = () => new Hooks(\"esm\").name;\n",
        ),
        (
            "hooks",
            r#","type":"module""#,
            "export class Hooks { constructor(name) { this.name = name; } }\n",
        ),
    ];
    for isolated in [false, true] {
        let layout = if isolated { "isolated" } else { "hoisted" };
        let work = unique_test_cache();
        let modules = work.join("node_modules");
        for (name, extra, body) in packages {
            let dir = if isolated {
                modules.join(format!(".store/{name}@1.0.0/node_modules/{name}"))
            } else {
                modules.join(name)
            };
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("package.json"),
                format!(r#"{{"name":"{name}","version":"1.0.0","main":"index.js"{extra}}}"#),
            )
            .unwrap();
            std::fs::write(dir.join("index.js"), body).unwrap();
            // A devDependency named in a file nothing loads. Under an isolated install
            // it resolves to nothing from here, which must not cost the closure its
            // stubs because a bundled member happens to share the name.
            if name == "cjs-host" {
                std::fs::write(dir.join("bench.js"), "require(\"leaf\");\n").unwrap();
            }
        }
        if isolated {
            for (host, dep) in [("cjs-host", "tree"), ("esm-host", "hooks")] {
                let store = format!(".store/{host}@1.0.0/node_modules");
                link_dir(&format!("{store}/{host}"), &modules.join(host));
                link_dir(
                    &format!("../../{dep}@1.0.0/node_modules/{dep}"),
                    &modules.join(format!("{store}/{dep}")),
                );
            }
            link_dir(
                "../../leaf@1.0.0/node_modules/leaf",
                &modules.join(".store/tree@1.0.0/node_modules/leaf"),
            );
        }
        let entry = work.join("app.mjs");
        std::fs::write(
            &entry,
            "import label from \"cjs-host\";\nimport { label as esm } from \"esm-host\";\nconsole.log(label(), esm());\n",
        )
        .unwrap();
        let artifact = work.join("app");
        let compiled = scratch::nub()
            .args(["compile", "--smol", "--target", &runtime.node_target])
            .args([
                "--unbundled",
                "cjs-host",
                "--unbundled",
                "esm-host",
                "--out",
            ])
            .arg(&artifact)
            .arg(&entry)
            .current_dir(&work)
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(
            compiled.status.success(),
            "{layout}: compile failed: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        // Hidden, so nothing the artifact loads can come from the source tree.
        std::fs::remove_dir_all(&modules).unwrap();
        let extracted = work.join("run-cache");
        let mut run = scratch::command(&artifact);
        run.current_dir(&work).env("XDG_CACHE_HOME", &extracted);
        let ran = run_compiled_artifact_command(run);
        let mut shipped = Vec::new();
        let mut dirs = vec![extracted.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    shipped.push(path.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&work);
        assert!(
            ran.status.success() && String::from_utf8_lossy(&ran.stdout).trim() == "cjs esm",
            "{layout}: the artifact must print `cjs esm`\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
        // The control that makes the line above mean something: the dependencies
        // really were answered by stubs. A closure that fell back to shipping them
        // as files would pass it without running the code that broke.
        for dep in ["tree", "hooks"] {
            assert!(
                shipped
                    .iter()
                    .any(|p| p.contains(&format!("/{dep}/__nub/")))
                    && !shipped
                        .iter()
                        .any(|p| p.ends_with(&format!("/{dep}/index.js"))),
                "{layout}: {dep} must ship as a stub chunk, not its own files: {shipped:#?}"
            );
        }
    }
}

/// Two unbundled packages that share a dependency each stub it with the subpaths
/// they named. The stub has to answer both: the first closure's manifest used to
/// win, and the second package's require died on `ERR_PACKAGE_PATH_NOT_EXPORTED`.
#[cfg(feature = "compile")]
#[test]
fn two_unbundled_packages_share_a_stub_of_their_dependency() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let modules = work.join("node_modules");
    for (name, deps, body) in [
        (
            "host-a",
            r#""shared":"1.0.0""#,
            "module.exports = () => require(\"shared/one\")();\n",
        ),
        (
            "host-b",
            r#""shared":"1.0.0""#,
            "module.exports = () => require(\"shared/two\")();\n",
        ),
        ("shared", "", "module.exports = \"root\";\n"),
    ] {
        let dir = modules.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(
                r#"{{"name":"{name}","version":"1.0.0","main":"index.js","dependencies":{{{deps}}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(dir.join("index.js"), body).unwrap();
    }
    for subpath in ["one", "two"] {
        std::fs::write(
            modules.join(format!("shared/{subpath}.js")),
            format!("module.exports = () => \"{subpath}\";\n"),
        )
        .unwrap();
    }
    let entry = work.join("app.mjs");
    std::fs::write(
        &entry,
        "import a from \"host-a\";\nimport b from \"host-b\";\nconsole.log(a(), b());\n",
    )
    .unwrap();
    let artifact = work.join("app");
    let compiled = scratch::nub()
        .args(["compile", "--smol", "--target", &runtime.node_target])
        .args(["--unbundled", "host-a", "--unbundled", "host-b", "--out"])
        .arg(&artifact)
        .arg(&entry)
        .current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("cache"))
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    std::fs::remove_dir_all(&modules).unwrap();
    let mut run = scratch::command(&artifact);
    run.current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("run-cache"));
    let ran = run_compiled_artifact_command(run);
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        ran.status.success() && String::from_utf8_lossy(&ran.stdout).trim() == "one two",
        "the artifact must print `one two`\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
}

/// A file name can hold any bytes, so `./app *` hands a program arguments that aren't UTF-8.
#[cfg(all(feature = "compile", unix))]
#[test]
fn a_compiled_program_takes_an_argument_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let entry = work.join("app.mjs");
    std::fs::write(
        &entry,
        "console.log(JSON.stringify(process.argv.slice(2)));\n",
    )
    .unwrap();
    let artifact = work.join("app");
    let compiled = compile_smol_artifact(&runtime, &work, &work.join("cache"), &entry, &artifact);
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let printed = |mut command: Command| {
        command
            .arg(std::ffi::OsStr::from_bytes(b"x\xff"))
            .current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("run-cache"));
        let ran = run_compiled_artifact_command(command);
        assert!(ran.status.success(), "{ran:?}");
        String::from_utf8(ran.stdout).unwrap()
    };
    let mut node = scratch::command("node");
    node.arg(&entry);
    assert_eq!(printed(scratch::command(&artifact)), printed(node));
    let _ = std::fs::remove_dir_all(&work);
}

/// One executable under several names asks `process.argv0` which of them it is.
#[cfg(all(unix, feature = "compile"))]
#[test]
fn a_compiled_program_knows_the_name_it_was_called_by() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let entry = work.join("app.mjs");
    std::fs::write(&entry, "console.log(process.argv0, process.title);\n").unwrap();
    let artifact = work.join("app");
    let compiled = compile_smol_artifact(&runtime, &work, &work.join("cache"), &entry, &artifact);
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    std::os::unix::fs::symlink("app", work.join("other")).unwrap();
    let mut command = scratch::command("./other");
    command
        .current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("run-cache"));
    let ran = run_compiled_artifact_command(command);
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "./other ./other\n",
        "{ran:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// Packagers strip what they ship, and GNU `strip` writes the program headers anew.
#[cfg(all(target_os = "linux", feature = "compile"))]
#[test]
fn a_compiled_program_runs_after_strip() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let entry = work.join("app.mjs");
    std::fs::write(&entry, "console.log('ran');\n").unwrap();
    let artifact = work.join("app");
    let compiled = compile_smol_artifact(&runtime, &work, &work.join("cache"), &entry, &artifact);
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let stripped = scratch::command("strip").arg(&artifact).output().unwrap();
    assert!(stripped.status.success(), "{stripped:?}");
    let mut command = scratch::command(&artifact);
    command.env("XDG_CACHE_HOME", work.join("run-cache"));
    let ran = run_compiled_artifact_command(command);
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "ran\n", "{ran:?}");
    let _ = std::fs::remove_dir_all(&work);
}

/// What `app.mjs` prints under Node, and what it prints compiled with each package in
/// `unbundled` left out of the bundle. The installed tree is gone by the second run.
#[cfg(feature = "compile")]
fn uncompiled_and_compiled(files: &[(&str, &str)], unbundled: &[&str]) -> (String, String) {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    for (name, body) in files {
        let path = work.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let node = scratch::command("node")
        .arg("app.mjs")
        .current_dir(&work)
        .output()
        .expect("spawn node");
    assert!(
        node.status.success(),
        "the fixture must run under Node: {}",
        String::from_utf8_lossy(&node.stderr)
    );
    let artifact = work.join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let compiled = scratch::nub()
        .args(["compile", "--smol", "--target", &runtime.node_target])
        .args(unbundled.iter().flat_map(|name| ["--unbundled", name]))
        .arg("--out")
        .arg(&artifact)
        .arg("app.mjs")
        .current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("cache"))
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    std::fs::remove_dir_all(work.join("node_modules")).unwrap();
    let mut run = scratch::command(&artifact);
    run.current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("run-cache"));
    let ran = run_compiled_artifact_command(run);
    let _ = std::fs::remove_dir_all(&work);
    let printed = |output: &std::process::Output| {
        String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr)
    };
    (printed(&node), printed(&ran))
}

/// An ES module package left out of the bundle imports its CommonJS dependencies from
/// chunks, and finds the names, values and default there that it finds under Node.
///
/// Each name comes from a different place Node looks: an assignment, a re-export of a
/// file, a re-export of another package. `hidden` is one it cannot see. The `exports`
/// map sends `require` to a file an import must not get.
#[cfg(feature = "compile")]
#[test]
fn an_unbundled_es_module_imports_the_names_node_finds_in_commonjs() {
    let (node, compiled) = uncompiled_and_compiled(
        &[
            (
                "app.mjs",
                "import { seen } from \"host\";\nconsole.log(JSON.stringify(await seen()));\n",
            ),
            (
                "node_modules/host/package.json",
                r#"{"name":"host","version":"1.0.0","type":"module","main":"index.js","dependencies":{"common":"*","babel":"*","later":"*"}}"#,
            ),
            (
                "node_modules/host/index.js",
                r#"import whole, { own, near, far } from "common";
import * as all from "common";
import babel from "babel";
export const seen = async () => {
  const later = await import("later");
  return [Object.keys(all), whole === all.default, whole.hidden, own, near, far, babel, Object.keys(later), later.default()];
};
"#,
            ),
            (
                "node_modules/common/package.json",
                r#"{"name":"common","version":"1.0.0","exports":{"import":"./index.js","require":"./other.js"},"dependencies":{"leaf":"*"}}"#,
            ),
            (
                "node_modules/common/index.js",
                r#"const __exportStar = (from, to) => { for (const key in from) to[key] = from[key]; };
exports.own = "own";
exports[["hid", "den"].join("")] = "hidden";
__exportStar(require("./near"), exports);
__exportStar(require("leaf"), exports);
"#,
            ),
            ("node_modules/common/near.js", "exports.near = \"near\";\n"),
            (
                "node_modules/common/other.js",
                "exports.other = \"other\";\n",
            ),
            (
                "node_modules/leaf/package.json",
                r#"{"name":"leaf","version":"1.0.0"}"#,
            ),
            ("node_modules/leaf/index.js", "exports.far = \"far\";\n"),
            (
                "node_modules/babel/package.json",
                r#"{"name":"babel","version":"1.0.0"}"#,
            ),
            (
                "node_modules/babel/index.js",
                "Object.defineProperty(exports, \"__esModule\", { value: true });\nexports.default = \"inner\";\n",
            ),
            (
                "node_modules/later/package.json",
                r#"{"name":"later","version":"1.0.0"}"#,
            ),
            (
                "node_modules/later/index.js",
                "module.exports = () => \"called\";\nmodule.exports.named = 1;\n",
            ),
        ],
        &["host"],
    );
    assert_eq!(compiled, node);
}

/// A script for browsers and Node declares `module` or `exports` for the case that it has
/// none. In Node both are there, so what the file exports arrives, also from the small bundle
/// of a dependency.
#[cfg(feature = "compile")]
#[test]
fn a_commonjs_file_that_declares_its_module_exports_what_it_does_under_node() {
    let (node, compiled) = uncompiled_and_compiled(
        &[
            (
                "app.mjs",
                "import own, { red } from \"./own.cjs\";\nimport both from \"./both.cjs\";\nimport { colors } from \"host\";\nconsole.log(own, red, both(), colors);\n",
            ),
            (
                "own.cjs",
                "if (typeof exports === \"undefined\") { var exports = {}; }\nexports.red = 1;\n",
            ),
            (
                "both.cjs",
                "var name = \"both\", module = module || { exports: {} };\nmodule.exports = () => name;\n",
            ),
            (
                "node_modules/host/package.json",
                r#"{"name":"host","version":"1.0.0","main":"index.js","dependencies":{"colors":"*"}}"#,
            ),
            (
                "node_modules/host/index.js",
                "exports.colors = require(\"colors\");\n",
            ),
            (
                "node_modules/colors/package.json",
                r#"{"name":"colors","version":"1.0.0","main":"index.js"}"#,
            ),
            (
                "node_modules/colors/index.js",
                "if (typeof module === \"undefined\") {\n  var exports = {};\n  var module = {};\n}\nexports.mode = typeof module;\n",
            ),
        ],
        &["host"],
    );
    assert_eq!(compiled, node);
}

/// `module.require` is a second name for a file's `require`, and one that a helper can be
/// given with the `module`. What a file loads by it is in the program, and what isn't
/// installed doesn't stop the build. Also in the small bundle of a dependency.
#[cfg(feature = "compile")]
#[test]
fn a_commonjs_file_loads_through_its_module() {
    let (node, compiled) = uncompiled_and_compiled(
        &[
            (
                "app.mjs",
                "import own from \"./own.cjs\";\nimport { inside } from \"host\";\nconsole.log(...own, inside);\n",
            ),
            (
                "own.cjs",
                "\"use strict\";\nfunction load(mod, name) {\n  return mod.require(name);\n}\nmodule.exports = [load(module, \"path\").sep, typeof module.require === \"function\" ? module.require(\"dep\") : \"none\"];\nmodule.exports.never = () => module.require(\"not-installed\");\n",
            ),
            (
                "node_modules/dep/package.json",
                r#"{"name":"dep","version":"1.0.0","main":"index.js"}"#,
            ),
            ("node_modules/dep/index.js", "module.exports = \"dep\";\n"),
            (
                "node_modules/host/package.json",
                r#"{"name":"host","version":"1.0.0","main":"index.js","dependencies":{"loads":"*"}}"#,
            ),
            (
                "node_modules/host/index.js",
                "exports.inside = require(\"loads\");\n",
            ),
            (
                "node_modules/loads/package.json",
                r#"{"name":"loads","version":"1.0.0","main":"index.js","dependencies":{"dep":"*"}}"#,
            ),
            (
                "node_modules/loads/index.js",
                "module.exports = module.require(\"path\").sep + module.require(\"dep\");\n",
            ),
        ],
        &["host"],
    );
    assert_eq!(compiled, node);
}

/// The flag that gives a program `sessionStorage` makes Node 22.4 to 24 throw at any look at
/// `localStorage`, `typeof` included. A package left out of the bundle looks before the
/// program's own code runs.
#[cfg(feature = "compile")]
#[test]
fn an_unbundled_package_can_look_for_local_storage() {
    let (node, compiled) = uncompiled_and_compiled(
        &[
            (
                "app.mjs",
                "import { kept } from \"store\";\nconsole.log(kept);\n",
            ),
            (
                "node_modules/store/package.json",
                r#"{"name":"store","version":"1.0.0","type":"module","main":"index.js"}"#,
            ),
            (
                "node_modules/store/index.js",
                "export const kept = `localStorage: ${typeof localStorage}`;\n",
            ),
        ],
        &["store"],
    );
    // Node 25 and newer add a warning, which a compiled program leaves out.
    assert_eq!(compiled.lines().next(), node.lines().next());
}

/// Two dependents each have their own equal copy of `data`, which reads a file beside
/// itself and so ships as files. One copy ships, and the bundled dependent loads it too.
#[cfg(feature = "compile")]
#[test]
fn a_bundled_package_loads_the_shipped_copy_of_its_own_dependency() {
    let manifest = r#"{"name":"data","version":"1.0.0","type":"module","main":"lib/index.js"}"#;
    let code = r#"import { createRequire } from "node:module";
export const { name } = createRequire(import.meta.url)("../patch.json");
"#;
    let (node, compiled) = uncompiled_and_compiled(
        &[
            (
                "app.mjs",
                "import { names } from \"host\";\nconsole.log(names);\n",
            ),
            (
                "node_modules/host/package.json",
                r#"{"name":"host","version":"1.0.0","type":"module","main":"index.js","dependencies":{"data":"*","middle":"*"}}"#,
            ),
            (
                "node_modules/host/index.js",
                "import { name } from \"data\";\nimport { own } from \"middle\";\nexport const names = [name, own];\n",
            ),
            ("node_modules/host/node_modules/data/package.json", manifest),
            ("node_modules/host/node_modules/data/lib/index.js", code),
            (
                "node_modules/host/node_modules/data/patch.json",
                r#"{"name":"patch"}"#,
            ),
            (
                "node_modules/middle/package.json",
                r#"{"name":"middle","version":"1.0.0","type":"module","main":"index.js","dependencies":{"data":"*"}}"#,
            ),
            (
                "node_modules/middle/index.js",
                "import { name } from \"data\";\nexport const own = `middle ${name}`;\n",
            ),
            (
                "node_modules/middle/node_modules/data/package.json",
                manifest,
            ),
            ("node_modules/middle/node_modules/data/lib/index.js", code),
            (
                "node_modules/middle/node_modules/data/patch.json",
                r#"{"name":"patch"}"#,
            ),
        ],
        &["host"],
    );
    assert_eq!(compiled, node);
}

/// `--unbundled p` covers `p/bin/run`: that file runs as itself, where a bundled module
/// has no `module.id`, and a package only it imports ships with it.
#[cfg(feature = "compile")]
#[test]
fn an_unbundled_flag_covers_the_subpaths_of_its_package() {
    let (node, compiled) = uncompiled_and_compiled(
        &[
            (
                "app.mjs",
                "import run from \"p/bin/run\";\nconsole.log(run);\n",
            ),
            (
                "node_modules/p/package.json",
                r#"{"name":"p","version":"1.0.0","dependencies":{"options":"*"}}"#,
            ),
            ("node_modules/p/index.js", ""),
            (
                "node_modules/p/bin/run",
                "#!/usr/bin/env node\nmodule.exports = [module.id === __filename, require(\"options\")];\n",
            ),
            (
                "node_modules/options/package.json",
                r#"{"name":"options","version":"1.0.0"}"#,
            ),
            (
                "node_modules/options/index.js",
                "module.exports = \"options\";\n",
            ),
        ],
        &["p"],
    );
    assert_eq!(compiled, node);
}

/// What a package needs is read from all of its code. `schema` keeps some of it in a folder
/// that mostly holds type declarations, and has a build for browsers that asks for a file
/// `address` doesn't have.
#[cfg(feature = "compile")]
#[test]
fn an_unbundled_package_gets_what_all_of_its_code_needs() {
    let (node, compiled) = uncompiled_and_compiled(
        &[
            (
                "app.mjs",
                "import schema from \"schema\";\nconsole.log(schema);\n",
            ),
            (
                "node_modules/schema/package.json",
                r#"{"name":"schema","version":"1.0.0","main":"lib/index.js","dependencies":{"address":"*"}}"#,
            ),
            (
                "node_modules/schema/lib/index.js",
                "module.exports = require(\"./types/text\");\n",
            ),
            (
                "node_modules/schema/lib/types/text.js",
                "module.exports = require(\"address\");\n",
            ),
            (
                "node_modules/schema/dist/browser.js",
                "require(\"address/gone.js\");\n",
            ),
            (
                "node_modules/address/package.json",
                r#"{"name":"address","version":"1.0.0"}"#,
            ),
            (
                "node_modules/address/index.js",
                "module.exports = \"address\";\n",
            ),
        ],
        &["schema"],
    );
    assert_eq!(compiled, node);
}

/// The files of one installed package. A dependency spelled `peer:<name>` goes in
/// `peerDependencies`, and an empty body returns the package's name and version.
#[cfg(feature = "compile")]
type FixtureTree = Vec<(String, String)>;

#[cfg(feature = "compile")]
fn fixture_package(at: &str, version: &str, deps: &[&str], body: &str) -> FixtureTree {
    let name = at.rsplit_once("node_modules/").map_or(at, |(_, name)| name);
    let field = |peer: bool| {
        let names: Vec<String> = deps
            .iter()
            .filter(|dep| dep.starts_with("peer:") == peer)
            .map(|dep| format!(r#""{}":"*""#, dep.trim_start_matches("peer:")))
            .collect();
        names.join(",")
    };
    let body = if body.is_empty() {
        format!("module.exports = () => \"{name} {version}\";\n")
    } else {
        body.to_string()
    };
    vec![
        (
            format!("{at}/package.json"),
            format!(
                r#"{{"name":"{name}","version":"{version}","main":"index.js","dependencies":{{{}}},"peerDependencies":{{{}}}}}"#,
                field(false),
                field(true)
            ),
        ),
        (format!("{at}/index.js"), body),
    ]
}
#[cfg(feature = "compile")]
fn fixture_store(version: &str, name: &str) -> String {
    format!("node_modules/.store/{name}@{version}/node_modules/{name}")
}

/// `--external` holds wherever the importing module ships. The artifact runs from a
/// deployment tree with the source tree gone, and each plugin says which copy it is.
/// A copy installed at build time must not travel: it is the one the program would
/// silently run instead of the deployment's.
#[cfg(feature = "compile")]
#[test]
fn an_external_answers_from_the_launch_tree_wherever_its_importer_ships() {
    let pkg = fixture_package;
    let plugin = |at: &str, whose: &str| {
        let mut tree = pkg(
            at,
            "1.0.0",
            &[],
            &format!("module.exports = () => \"plugin from {whose}\";\n"),
        );
        tree.push((
            format!("{at}/sub.js"),
            format!("module.exports = () => \"plugin/sub from {whose}\";\n"),
        ));
        tree
    };
    let deployed = || plugin("node_modules/plugin", "deployment");
    let built = || plugin("node_modules/plugin", "build time");
    let calls_plugin = "module.exports = () => require(\"plugin\")();\n";
    let moved =
        "module.exports = () => require(\"pino-pretty\")() + \" \" + require(\"plugin\")();\n";
    let imports_foo = "import foo from \"foo\";\nconsole.log(foo());\n";
    let imports_a =
        "import a from \"a\";\nimport top from \"pino-pretty\";\nconsole.log(a(), top());\n";
    let guarded = "module.exports = () => {\n  try { return require(\"plugin\")(); }\n  \
                   catch (e) { if (e.code !== \"MODULE_NOT_FOUND\") throw e; return \"no plugin\"; }\n};\n";
    // Compile directory, and the entry's path from it.
    const ROOT: [&str; 2] = ["", "app.mjs"];
    let unbundled_foo: &[&str] = &["--unbundled", "foo", "--external", "plugin"];
    let external_only: &[&str] = &["--external", "plugin"];
    // A package with its own install of pino-pretty, so it moves out of the bundle.
    let competing = |extra: &[&str]| {
        let mut deps = vec!["pino-pretty"];
        deps.extend(extra);
        [
            pkg("node_modules/a", "1.0.0", &deps, moved),
            pkg("node_modules/a/node_modules/pino-pretty", "2.0.0", &[], ""),
            pkg("node_modules/pino-pretty", "1.0.0", &[], ""),
        ]
        .concat()
    };
    // Name, source tree, its symlinks, deployment tree, where the entry is and what it
    // says, flags, and either the
    // artifact's stdout or what its failure has to say.
    type Case<'a> = (
        &'a str,
        FixtureTree,
        Vec<(&'a str, &'a str)>,
        FixtureTree,
        ([&'a str; 2], &'a str),
        &'a [&'a str],
        Result<&'a str, &'a str>,
    );
    let cases: Vec<Case> = vec![
        (
            "an unbundled importer, plugin absent at build time",
            pkg("node_modules/foo", "1.0.0", &[], calls_plugin),
            vec![],
            deployed(),
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("plugin from deployment"),
        ),
        (
            "an unbundled importer, plugin installed at build time",
            [
                pkg("node_modules/foo", "1.0.0", &["plugin"], calls_plugin),
                built(),
            ]
            .concat(),
            vec![],
            deployed(),
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("plugin from deployment"),
        ),
        (
            "a moved importer, plugin absent at build time",
            competing(&[]),
            vec![],
            deployed(),
            (ROOT, imports_a),
            external_only,
            Ok("pino-pretty 2.0.0 plugin from deployment pino-pretty 1.0.0"),
        ),
        (
            "a moved importer, plugin installed at build time",
            [competing(&["plugin"]), built()].concat(),
            vec![],
            deployed(),
            (ROOT, imports_a),
            external_only,
            Ok("pino-pretty 2.0.0 plugin from deployment pino-pretty 1.0.0"),
        ),
        // Inlined into a chunk, which only the closure bundle's own externals can stop.
        (
            "a closure member, plugin installed at build time",
            [
                pkg(
                    "node_modules/foo",
                    "1.0.0",
                    &["dep"],
                    "module.exports = () => require(\"dep\")();\n",
                ),
                pkg("node_modules/dep", "1.0.0", &["plugin"], calls_plugin),
                built(),
            ]
            .concat(),
            vec![],
            deployed(),
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("plugin from deployment"),
        ),
        (
            "an ESM importer of a subpath",
            vec![
                (
                    "node_modules/foo/package.json".to_string(),
                    r#"{"name":"foo","version":"1.0.0","type":"module","exports":"./index.js"}"#
                        .to_string(),
                ),
                (
                    "node_modules/foo/index.js".to_string(),
                    "import sub from \"plugin/sub.js\";\nexport default () => sub();\n".to_string(),
                ),
            ],
            vec![],
            deployed(),
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("plugin/sub from deployment"),
        ),
        // Only the source path reaches this one, the way a bundled importer's would:
        // from the payload's `node_modules/foo` the store directory is out of the walk.
        (
            "an importer whose source path differs from its payload path",
            pkg(&fixture_store("1.0.0", "foo"), "1.0.0", &[], calls_plugin),
            vec![("node_modules/foo", ".store/foo@1.0.0/node_modules/foo")],
            plugin(
                "node_modules/.store/foo@1.0.0/node_modules/plugin",
                "the store",
            ),
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("plugin from the store"),
        ),
        // What the deployed plugin imports is its own business, resolved from where it
        // is: the nested copy, which a lookup from the launch directory would miss.
        (
            "an external named by the deployed package",
            pkg("node_modules/foo", "1.0.0", &[], calls_plugin),
            vec![],
            [
                pkg(
                    "node_modules/plugin",
                    "1.0.0",
                    &[],
                    "module.exports = () => require(\"other\")();\n",
                ),
                pkg("node_modules/plugin/node_modules/other", "2.0.0", &[], ""),
                pkg("node_modules/other", "1.0.0", &[], ""),
            ]
            .concat(),
            (ROOT, imports_foo),
            &[
                "--unbundled",
                "foo",
                "--external",
                "plugin",
                "--external",
                "other",
            ],
            Ok("other 2.0.0"),
        ),
        // The payload puts everything under `src/` here, and the source mapping has to
        // follow, or the lookup starts at `src/node_modules/foo` and finds the competitor.
        (
            "an importer under an entry prefix",
            [
                pkg(&fixture_store("1.0.0", "foo"), "1.0.0", &[], calls_plugin),
                vec![("asset.txt".to_string(), "data\n".to_string())],
            ]
            .concat(),
            vec![("node_modules/foo", ".store/foo@1.0.0/node_modules/foo")],
            [
                plugin(
                    "node_modules/.store/foo@1.0.0/node_modules/plugin",
                    "the store",
                ),
                deployed(),
            ]
            .concat(),
            (["", "src/app.mjs"], imports_foo),
            &[
                "--unbundled",
                "foo",
                "--external",
                "plugin",
                "--include",
                "asset.txt",
            ],
            Ok("plugin from the store"),
        ),
        // A store outside the project, as nub's global one is. Its path is this machine's
        // and leads nowhere on another, so the importer counts as installed here.
        (
            "a bundled package in a store outside the project",
            pkg(
                "../store/v1/foo@1.0.0-abc/node_modules/foo",
                "1.0.0",
                &[],
                calls_plugin,
            ),
            vec![(
                "node_modules/foo",
                "../../store/v1/foo@1.0.0-abc/node_modules/foo",
            )],
            deployed(),
            (ROOT, imports_foo),
            external_only,
            Ok("plugin from deployment"),
        ),
        // The tree a sibling's dependency hangs off looks like a store from the launch
        // directory, but it is real layout that a deployment reproduces.
        (
            "a sibling workspace member and its own dependency",
            [
                pkg(
                    "packages/lib",
                    "1.0.0",
                    &["x"],
                    "module.exports = () => require(\"x\")() + \" \" + require(\"plugin\")();\n",
                ),
                pkg("packages/lib/node_modules/x", "1.0.0", &[], calls_plugin),
            ]
            .concat(),
            vec![("packages/app/node_modules/@w/lib", "../../../lib")],
            [
                plugin("packages/lib/node_modules/plugin", "the member"),
                plugin("packages/app/node_modules/plugin", "the launch directory"),
            ]
            .concat(),
            (
                ["packages/app", "app.mjs"],
                "import lib from \"@w/lib\";\nconsole.log(lib());\n",
            ),
            external_only,
            Ok("plugin from the member plugin from the member"),
        ),
        // A chunk holds modules from several packages, so the lookup has to start at the
        // module that made the import, not at the chunk.
        (
            "a module inlined into a closure chunk, with competing deployed copies",
            [
                pkg(
                    "node_modules/foo",
                    "1.0.0",
                    &["dep"],
                    "module.exports = () => require(\"dep\")();\n",
                ),
                pkg(
                    "node_modules/dep",
                    "1.0.0",
                    &["inner"],
                    "module.exports = () => require(\"inner\")();\n",
                ),
                pkg(
                    "node_modules/dep/node_modules/inner",
                    "1.0.0",
                    &[],
                    calls_plugin,
                ),
            ]
            .concat(),
            vec![],
            [
                plugin(
                    "node_modules/dep/node_modules/inner/node_modules/plugin",
                    "inner's copy",
                ),
                deployed(),
            ]
            .concat(),
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("plugin from inner's copy"),
        ),
        (
            "a module in a shared closure chunk, with competing deployed copies",
            [
                pkg(
                    "node_modules/foo",
                    "1.0.0",
                    &["dep-a", "dep-b"],
                    "module.exports = () => require(\"dep-a\")() + \" \" + require(\"dep-b\")();\n",
                ),
                pkg(
                    "node_modules/dep-a",
                    "1.0.0",
                    &["inner"],
                    "module.exports = () => require(\"inner\")();\n",
                ),
                pkg(
                    "node_modules/dep-b",
                    "1.0.0",
                    &["inner"],
                    "module.exports = () => require(\"inner\")();\n",
                ),
                pkg("node_modules/inner", "1.0.0", &[], calls_plugin),
            ]
            .concat(),
            vec![],
            [
                plugin("node_modules/inner/node_modules/plugin", "inner's copy"),
                deployed(),
            ]
            .concat(),
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("plugin from inner's copy plugin from inner's copy"),
        ),
        // An optional plugin stays optional wherever the import ends up: Node's code, not
        // one its guard never heard of.
        (
            "a guarded optional require in the bundle",
            pkg("node_modules/foo", "1.0.0", &[], guarded),
            vec![],
            vec![],
            (ROOT, imports_foo),
            external_only,
            Ok("no plugin"),
        ),
        (
            "a guarded optional require in a closure chunk",
            [
                pkg(
                    "node_modules/foo",
                    "1.0.0",
                    &["dep"],
                    "module.exports = () => require(\"dep\")();\n",
                ),
                pkg("node_modules/dep", "1.0.0", &[], guarded),
            ]
            .concat(),
            vec![],
            vec![],
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("no plugin"),
        ),
        (
            "a guarded optional require",
            pkg("node_modules/foo", "1.0.0", &[], guarded),
            vec![],
            vec![],
            (ROOT, imports_foo),
            unbundled_foo,
            Ok("no plugin"),
        ),
        (
            "a plugin the deployment does not have",
            pkg("node_modules/foo", "1.0.0", &[], calls_plugin),
            vec![],
            vec![],
            (ROOT, imports_foo),
            unbundled_foo,
            Err("compiled with --external plugin"),
        ),
    ];

    let runtime = compile_test_runtime();
    for (case, files, links, deployment, ([cwd, entry_at], entry), flags, expected) in cases {
        let work = unique_test_cache();
        let (source, deploy) = (work.join("source"), work.join("deploy"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&deploy).unwrap();
        for (root, tree) in [(&source, files), (&deploy, deployment)] {
            for (path, text) in tree {
                let path = root.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
        }
        for (path, target) in links {
            let path = source.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            link_dir(target, &path);
        }
        let entry_path = source.join(cwd).join(entry_at);
        std::fs::create_dir_all(entry_path.parent().unwrap()).unwrap();
        std::fs::write(entry_path, entry).unwrap();
        let artifact = work.join("app");
        let compiled = scratch::nub()
            .args(["compile", "--smol", "--target", &runtime.node_target])
            .args(flags)
            .arg("--out")
            .arg(&artifact)
            .arg(entry_at)
            .current_dir(source.join(cwd))
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(
            compiled.status.success(),
            "{case}: compile failed: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        std::fs::remove_dir_all(&source).unwrap();
        let _ = std::fs::remove_dir_all(work.join("store"));
        let extracted = work.join("run-cache");
        std::fs::create_dir_all(deploy.join(cwd)).unwrap();
        let mut run = scratch::command(&artifact);
        run.current_dir(deploy.join(cwd))
            .env("XDG_CACHE_HOME", &extracted);
        let ran = run_compiled_artifact_command(run);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr),
        );
        match expected {
            Ok(line) => assert_eq!(stdout.trim(), line, "{case}\nstderr: {stderr}"),
            Err(message) => assert!(
                !ran.status.success() && stderr.contains(message),
                "{case}: the failure must say `{message}`\nstderr: {stderr}"
            ),
        }
        // No build-time copy under any path, and none inlined into a chunk.
        let mut dirs = vec![extracted];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let text = std::fs::read(&path).unwrap_or_default();
                let text = String::from_utf8_lossy(&text);
                assert!(
                    !path.iter().any(|part| part == "plugin")
                        && !text.contains("plugin from build time"),
                    "{case}: a copy of the plugin shipped at {}",
                    path.display()
                );
                // The hook is written at build time, so it is where this machine's own
                // paths would reach the artifact, as in a chunk's `//#region` lines.
                if path
                    .file_name()
                    .is_some_and(|name| name == "__nub_external.mjs")
                {
                    // By the name of its last folder, which no spelling of the path changes.
                    let machine = scratch::dir();
                    let machine = machine.file_name().unwrap().to_string_lossy();
                    assert!(
                        !text.contains(&*machine),
                        "{case}: the hook names {machine}, a path on the building machine"
                    );
                    assert!(
                        !text.replace(r"\\", "/").contains("store/v1"),
                        "{case}: the hook names a store outside the project"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&work);
    }

    // The hook is what serves this, so a target without it is refused even when no
    // bundled module names the plugin.
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    for (path, text) in pkg("node_modules/foo", "1.0.0", &[], calls_plugin) {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    std::fs::write(work.join("app.mjs"), imports_foo).unwrap();
    let refused = scratch::nub()
        .args(["compile", "--smol", "--target", "22.14.0"])
        .args(unbundled_foo)
        .args(["--out", "app", "app.mjs"])
        .current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("cache"))
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        !refused.status.success() && stderr.contains("needs module.registerHooks"),
        "a target without the hook must be refused: {stderr}"
    );
}

/// A compiled package finds its dependencies by Node walking up from where it landed,
/// so the layout has to answer each lookup with the install that answers it uncompiled.
/// Each package prints its own version, so every case says WHICH copy loaded, and plain
/// Node confirms the expected line before the compiler gets a say. The refusals are
/// layouts that cannot serve both callers, where the alternative is a binary that loads
/// the wrong one without a word.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_closure_loads_the_installs_its_packages_resolve() {
    let (pkg, store) = (fixture_package, fixture_store);
    type Tree = FixtureTree;
    // `pino` stands in for the real one: left unbundled by name, it resolves a target
    // from its caller. `pino-pretty` is unbundled by name, so it is a verbatim package
    // that needs no flag.
    let pino = |at: &str| {
        pkg(
            at,
            "1.0.0",
            &[],
            "const { createRequire } = require(\"node:module\");\n\
             module.exports = (opts, caller) =>\n\
             \x20 require(createRequire(caller).resolve(opts.transport.target))();\n",
        )
    };
    let uses_foo_transport = "const pino = require(\"pino\");\n\
         module.exports = () => pino({ transport: { target: \"foo\" } }, __filename);\n";
    let one_object = "module.exports = {};\n";
    let gives_shared = "module.exports = () => require(\"shared\");\n";
    let calls_foo = "module.exports = () => require(\"foo\")();\n";
    let calls_peer = "module.exports = () => require(\"peer\")();\n";
    let calls_mid = "module.exports = () => require(\"mid\")();\n";
    let calls_m = "module.exports = () => require(\"m\")();\n";
    let calls_pretty = "module.exports = () => require(\"pino-pretty\")();\n";
    let reads_a_table = "const { readFileSync } = require(\"node:fs\");\n\
         const table = require.resolve(\"data/table.dat\");\n\
         module.exports = () => require(\"data\")() + readFileSync(table, \"utf8\");\n";
    let table = |at: &str| vec![(format!("{at}/table.dat"), " from the table".to_string())];
    let imports_a_and_pretty =
        "import a from \"a\";\nimport top from \"pino-pretty\";\nconsole.log(a(), top());\n";
    let main_two_imports =
        "import r from \"r\";\nimport top from \"pino-pretty\";\nconsole.log(r(), top());\n";
    let wrapper_and_holder = "import logger from \"logger\";\nimport holder from \"holder\";\nconsole.log(logger(), holder());\n";
    let foo_v = "const foo = require(\"foo\");\nconst v = require(\"v\");\n\
         module.exports = () => foo() + \" \" + v();\n";

    // Name, files, symlinks, entry, flags, and the artifact's stdout or the build's refusal.
    type Case<'a> = (
        &'a str,
        Tree,
        Vec<(String, String)>,
        &'a str,
        &'a [&'a str],
        Result<&'a str, &'a str>,
    );
    let cases: Vec<Case> = vec![
        // Chunk numbers: entries filtered as duplicates must not free a number.
        (
            "three closures over one stub",
            [
                pkg(
                    "node_modules/host-a",
                    "1.0.0",
                    &["shared"],
                    "module.exports = () => require(\"shared/a\")();\n",
                ),
                pkg(
                    "node_modules/host-b",
                    "1.0.0",
                    &["shared"],
                    "module.exports = () => require(\"shared/a\")() + require(\"shared/b\")();\n",
                ),
                pkg(
                    "node_modules/host-c",
                    "1.0.0",
                    &["shared"],
                    "module.exports = () => require(\"shared/c\")();\n",
                ),
                pkg("node_modules/shared", "1.0.0", &[], "module.exports = 0;\n"),
                ["a", "b", "c"]
                    .map(|sub| {
                        (
                            format!("node_modules/shared/{sub}.js"),
                            format!("module.exports = () => \"{sub}\";\n"),
                        )
                    })
                    .to_vec(),
            ]
            .concat(),
            vec![],
            "import a from \"host-a\";\nimport b from \"host-b\";\nimport c from \"host-c\";\n\
             console.log(a(), b(), c());\n",
            &[
                "--unbundled",
                "host-a",
                "--unbundled",
                "host-b",
                "--unbundled",
                "host-c",
            ],
            Ok("a ab c"),
        ),
        // `shared` has no `exports`, so `host` can name a file its `main` never loads.
        // That one reads the package's own directory, where a chunk would not be.
        (
            "a deep import that reads its own package",
            [
                pkg(
                    "node_modules/host",
                    "1.0.0",
                    &["shared"],
                    "module.exports = () => require(\"shared/extras/reader\")();\n",
                ),
                pkg("node_modules/shared", "1.0.0", &[], "module.exports = 0;\n"),
                vec![
                    (
                        "node_modules/shared/extras/reader.js".to_string(),
                        "const { join } = require(\"node:path\");\n\
                         module.exports = () =>\n\
                         \x20 require(\"node:fs\").readFileSync(join(__dirname, \"table.dat\"), \"utf8\");\n"
                            .to_string(),
                    ),
                    (
                        "node_modules/shared/extras/table.dat".to_string(),
                        "from the table".to_string(),
                    ),
                ],
            ]
            .concat(),
            vec![],
            "import host from \"host\";\nconsole.log(host());\n",
            &["--unbundled", "host"],
            Ok("from the table"),
        ),
        // Same versions, different peers, under an isolated install: a bundled caller's
        // transport lands on the directory an unbundled `foo` already holds. Every name
        // and version matches down to the peer, so only following them can tell.
        (
            "one version with two peers, isolated",
            [
                pkg(
                    &store("1.0.0_peer@1", "foo"),
                    "1.0.0",
                    &["peer:mid"],
                    calls_mid,
                ),
                pkg(
                    &store("1.0.0_peer@2", "foo"),
                    "1.0.0",
                    &["peer:mid"],
                    calls_mid,
                ),
                pkg(
                    &store("1.0.0_peer@1", "mid"),
                    "1.0.0",
                    &["peer:peer"],
                    calls_peer,
                ),
                pkg(
                    &store("1.0.0_peer@2", "mid"),
                    "1.0.0",
                    &["peer:peer"],
                    calls_peer,
                ),
                pkg(&store("1.0.0", "peer"), "1.0.0", &[], ""),
                pkg(&store("2.0.0", "peer"), "2.0.0", &[], ""),
                pkg(
                    &store("1.0.0", "holder"),
                    "1.0.0",
                    &["foo", "pino"],
                    uses_foo_transport,
                ),
                pino(&store("1.0.0", "pino")),
            ]
            .concat(),
            [
                (
                    "node_modules/foo",
                    ".store/foo@1.0.0_peer@1/node_modules/foo",
                ),
                (
                    "node_modules/holder",
                    ".store/holder@1.0.0/node_modules/holder",
                ),
                (
                    "node_modules/.store/foo@1.0.0_peer@1/node_modules/mid",
                    "../../mid@1.0.0_peer@1/node_modules/mid",
                ),
                (
                    "node_modules/.store/foo@1.0.0_peer@2/node_modules/mid",
                    "../../mid@1.0.0_peer@2/node_modules/mid",
                ),
                (
                    "node_modules/.store/mid@1.0.0_peer@1/node_modules/peer",
                    "../../peer@1.0.0/node_modules/peer",
                ),
                (
                    "node_modules/.store/mid@1.0.0_peer@2/node_modules/peer",
                    "../../peer@2.0.0/node_modules/peer",
                ),
                (
                    "node_modules/.store/holder@1.0.0/node_modules/foo",
                    "../../foo@1.0.0_peer@2/node_modules/foo",
                ),
                (
                    "node_modules/.store/holder@1.0.0/node_modules/pino",
                    "../../pino@1.0.0/node_modules/pino",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            "import foo from \"foo\";\nimport holder from \"holder\";\nconsole.log(foo(), holder());\n",
            &["--unbundled", "foo"],
            Err("two different packages would occupy node_modules/foo"),
        ),
        // A transport's own files replacing a stub would move the wrapper to peer 2.
        (
            "a stub replaced by one version with another peer",
            [
                pkg("node_modules/logger", "1.0.0", &["foo"], calls_foo),
                pkg("node_modules/foo", "1.0.0", &["peer:peer"], calls_peer),
                pkg("node_modules/peer", "1.0.0", &[], ""),
                pkg(
                    "node_modules/holder",
                    "1.0.0",
                    &["foo", "pino"],
                    uses_foo_transport,
                ),
                pkg(
                    "node_modules/holder/node_modules/foo",
                    "1.0.0",
                    &["peer:peer"],
                    calls_peer,
                ),
                pkg("node_modules/holder/node_modules/peer", "2.0.0", &[], ""),
                pino("node_modules/pino"),
            ]
            .concat(),
            vec![],
            wrapper_and_holder,
            &["--unbundled", "logger"],
            Err("two different packages would occupy node_modules/foo"),
        ),
        // The same, with only the files to tell the two installs apart.
        (
            "a stub replaced by one version with other code",
            [
                pkg("node_modules/logger", "1.0.0", &["foo"], calls_foo),
                pkg("node_modules/foo", "1.0.0", &[], ""),
                pkg(
                    "node_modules/holder",
                    "1.0.0",
                    &["foo", "pino"],
                    uses_foo_transport,
                ),
                pkg(
                    "node_modules/holder/node_modules/foo",
                    "1.0.0",
                    &[],
                    "module.exports = () => \"other code\";\n",
                ),
                pino("node_modules/pino"),
            ]
            .concat(),
            vec![],
            wrapper_and_holder,
            &["--unbundled", "logger"],
            Err("two different packages would occupy node_modules/foo"),
        ),
        // The control for the three above: copies whose dependencies are also only copies
        // are one package, and share the directory.
        (
            "byte-identical hoisted copies",
            [
                pkg("node_modules/logger", "1.0.0", &["foo"], calls_foo),
                pkg("node_modules/foo", "1.0.0", &["peer:peer"], calls_peer),
                pkg("node_modules/peer", "1.0.0", &[], ""),
                pkg(
                    "node_modules/holder",
                    "1.0.0",
                    &["foo", "pino"],
                    uses_foo_transport,
                ),
                pkg(
                    "node_modules/holder/node_modules/foo",
                    "1.0.0",
                    &["peer:peer"],
                    calls_peer,
                ),
                pkg("node_modules/holder/node_modules/peer", "1.0.0", &[], ""),
                pino("node_modules/pino"),
            ]
            .concat(),
            vec![],
            wrapper_and_holder,
            &["--unbundled", "logger"],
            Ok("peer 1.0.0 peer 1.0.0"),
        ),
        // The other control: two peers that never meet in one directory both ship.
        (
            "two hosts with one version under two peers",
            [
                pkg(&store("1.0.0", "host-a"), "1.0.0", &["foo"], calls_foo),
                pkg(&store("1.0.0", "host-b"), "1.0.0", &["foo"], calls_foo),
                pkg(
                    &store("1.0.0_peer@1", "foo"),
                    "1.0.0",
                    &["peer:peer"],
                    calls_peer,
                ),
                pkg(
                    &store("1.0.0_peer@2", "foo"),
                    "1.0.0",
                    &["peer:peer"],
                    calls_peer,
                ),
                pkg(&store("1.0.0", "peer"), "1.0.0", &[], ""),
                pkg(&store("2.0.0", "peer"), "2.0.0", &[], ""),
            ]
            .concat(),
            [
                (
                    "node_modules/host-a",
                    ".store/host-a@1.0.0/node_modules/host-a",
                ),
                (
                    "node_modules/host-b",
                    ".store/host-b@1.0.0/node_modules/host-b",
                ),
                (
                    "node_modules/.store/host-a@1.0.0/node_modules/foo",
                    "../../foo@1.0.0_peer@1/node_modules/foo",
                ),
                (
                    "node_modules/.store/host-b@1.0.0/node_modules/foo",
                    "../../foo@1.0.0_peer@2/node_modules/foo",
                ),
                (
                    "node_modules/.store/foo@1.0.0_peer@1/node_modules/peer",
                    "../../peer@1.0.0/node_modules/peer",
                ),
                (
                    "node_modules/.store/foo@1.0.0_peer@2/node_modules/peer",
                    "../../peer@2.0.0/node_modules/peer",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            "import a from \"host-a\";\nimport b from \"host-b\";\nconsole.log(a(), b());\n",
            &["--unbundled", "host-a", "--unbundled", "host-b"],
            Ok("peer 1.0.0 peer 2.0.0"),
        ),
        // Two verbatim packages naming one package, each with its own install: the walk
        // meets the shallower first, and the name alone would answer both with it.
        (
            "two verbatim importers with their own installs, hoisted",
            [
                pkg("node_modules/r", "1.0.0", &["foo", "v"], foo_v),
                pkg("node_modules/v", "1.0.0", &["foo"], calls_foo),
                pkg("node_modules/foo", "1.0.0", &[], ""),
                pkg("node_modules/v/node_modules/foo", "2.0.0", &[], ""),
            ]
            .concat(),
            vec![],
            "import r from \"r\";\nconsole.log(r());\n",
            &["--unbundled", "r", "--unbundled", "v"],
            Ok("foo 1.0.0 foo 2.0.0"),
        ),
        (
            "two verbatim importers with their own installs, isolated",
            [
                pkg(&store("1.0.0", "r"), "1.0.0", &["foo", "v"], foo_v),
                pkg(&store("1.0.0", "v"), "1.0.0", &["foo"], calls_foo),
                pkg(&store("1.0.0", "foo"), "1.0.0", &[], ""),
                pkg(&store("2.0.0", "foo"), "2.0.0", &[], ""),
            ]
            .concat(),
            [
                ("node_modules/r", ".store/r@1.0.0/node_modules/r"),
                ("node_modules/v", ".store/v@1.0.0/node_modules/v"),
                (
                    "node_modules/.store/r@1.0.0/node_modules/foo",
                    "../../foo@1.0.0/node_modules/foo",
                ),
                (
                    "node_modules/.store/r@1.0.0/node_modules/v",
                    "../../v@1.0.0/node_modules/v",
                ),
                (
                    "node_modules/.store/v@1.0.0/node_modules/foo",
                    "../../foo@2.0.0/node_modules/foo",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            "import r from \"r\";\nconsole.log(r());\n",
            &["--unbundled", "r", "--unbundled", "v"],
            Ok("foo 1.0.0 foo 2.0.0"),
        ),
        // A computed require sends the whole closure out as files, so `b` no longer
        // finds its dependency where it would have as bundled code.
        (
            "a closure refused for a computed require",
            [
                pkg(
                    &store("1.0.0", "r"),
                    "1.0.0",
                    &["b", "foo"],
                    "const foo = require([\"f\", \"oo\"].join(\"\"));\nconst b = require(\"b\");\n\
                     module.exports = () => foo() + \" \" + b();\n",
                ),
                pkg(&store("1.0.0", "b"), "1.0.0", &["foo"], calls_foo),
                pkg(&store("1.0.0", "foo"), "1.0.0", &[], ""),
                pkg(&store("3.0.0", "foo"), "3.0.0", &[], ""),
            ]
            .concat(),
            [
                ("node_modules/r", ".store/r@1.0.0/node_modules/r"),
                (
                    "node_modules/.store/r@1.0.0/node_modules/b",
                    "../../b@1.0.0/node_modules/b",
                ),
                (
                    "node_modules/.store/r@1.0.0/node_modules/foo",
                    "../../foo@1.0.0/node_modules/foo",
                ),
                (
                    "node_modules/.store/b@1.0.0/node_modules/foo",
                    "../../foo@3.0.0/node_modules/foo",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            "import r from \"r\";\nconsole.log(r());\n",
            &["--unbundled", "r"],
            Ok("foo 1.0.0 foo 3.0.0"),
        ),
        // A module two entries share lands at the app root, where its nested verbatim
        // dependency is out of reach and a top-level copy is not.
        (
            "a shared chunk that imports a nested verbatim package",
            [
                pkg(
                    &store("1.0.0", "r"),
                    "1.0.0",
                    &["a", "b"],
                    "const a = require(\"a\");\nconst b = require(\"b\");\n\
                     module.exports = () => a() + \" \" + b();\n",
                ),
                pkg(&store("1.0.0", "a"), "1.0.0", &["m"], calls_m),
                pkg(&store("1.0.0", "b"), "1.0.0", &["m"], calls_m),
                pkg(
                    &store("1.0.0", "m"),
                    "1.0.0",
                    &["pino-pretty"],
                    calls_pretty,
                ),
                pkg(&store("9.0.0", "pino-pretty"), "9.0.0", &[], ""),
                pkg(&store("1.0.0", "pino-pretty"), "1.0.0", &[], ""),
            ]
            .concat(),
            [
                ("node_modules/r", ".store/r@1.0.0/node_modules/r"),
                (
                    "node_modules/pino-pretty",
                    ".store/pino-pretty@1.0.0/node_modules/pino-pretty",
                ),
                (
                    "node_modules/.store/r@1.0.0/node_modules/a",
                    "../../a@1.0.0/node_modules/a",
                ),
                (
                    "node_modules/.store/r@1.0.0/node_modules/b",
                    "../../b@1.0.0/node_modules/b",
                ),
                (
                    "node_modules/.store/a@1.0.0/node_modules/m",
                    "../../m@1.0.0/node_modules/m",
                ),
                (
                    "node_modules/.store/b@1.0.0/node_modules/m",
                    "../../m@1.0.0/node_modules/m",
                ),
                (
                    "node_modules/.store/m@1.0.0/node_modules/pino-pretty",
                    "../../pino-pretty@9.0.0/node_modules/pino-pretty",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            main_two_imports,
            &["--unbundled", "r"],
            Ok("pino-pretty 9.0.0 pino-pretty 9.0.0 pino-pretty 1.0.0"),
        ),
        // An entry chunk landing at a hoisted stub, out of reach of where its verbatim
        // dependency was nested, with a top-level copy to find instead.
        (
            "an entry chunk that imports a nested verbatim package",
            [
                pkg("node_modules/r", "1.0.0", &["foo"], calls_foo),
                pkg("node_modules/foo", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg(
                    "node_modules/foo/node_modules/pino-pretty",
                    "2.0.0",
                    &[],
                    "",
                ),
                pkg("node_modules/pino-pretty", "1.0.0", &[], ""),
            ]
            .concat(),
            vec![],
            main_two_imports,
            &["--unbundled", "r"],
            Ok("pino-pretty 2.0.0 pino-pretty 1.0.0"),
        ),
        // `foo` has to move, so planning runs twice. Each pass has to add what the first
        // added: a root nothing imports, and a transport relocated from a nested install.
        (
            "an unimported --unbundled package and a transport across a replan",
            [
                pkg("node_modules/r", "1.0.0", &["foo"], calls_foo),
                pkg("node_modules/foo", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg("node_modules/foo/node_modules/pino-pretty", "2.0.0", &[], ""),
                pkg("node_modules/pino-pretty", "1.0.0", &[], ""),
                pkg("node_modules/extra", "1.0.0", &[], ""),
                pkg(
                    "node_modules/holder",
                    "1.0.0",
                    &["fake-transport", "pino"],
                    "const pino = require(\"pino\");\n\
                     module.exports = () => pino({ transport: { target: \"fake-transport\" } }, __filename);\n",
                ),
                pkg("node_modules/holder/node_modules/fake-transport", "2.0.0", &[], ""),
                pino("node_modules/pino"),
            ]
            .concat(),
            vec![],
            "import pino from \"pino\";\nimport r from \"r\";\nimport top from \"pino-pretty\";\n\
             import holder from \"holder\";\n\
             const target = [\"ex\", \"tra\"].join(\"\");\n\
             console.log(r(), top(), pino({ transport: { target } }, import.meta.url), holder());\n",
            &["--unbundled", "r", "--unbundled", "extra"],
            Ok("pino-pretty 2.0.0 pino-pretty 1.0.0 extra 1.0.0 fake-transport 2.0.0"),
        ),
        // A bundled package whose own install of an unbundled one is not what a bare
        // name finds from the app root, where its code would run. The nested copy looks
        // itself up by name, which only works from a directory that keeps its name.
        (
            "a bundled package's own install beside a top-level one, hoisted",
            [
                pkg("node_modules/a", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg(
                    "node_modules/a/node_modules/pino-pretty",
                    "2.0.0",
                    &[],
                    "module.exports = () => \"pino-pretty \" + require(\"pino-pretty/package.json\").version;\n",
                ),
                pkg("node_modules/pino-pretty", "1.0.0", &[], ""),
            ]
            .concat(),
            vec![],
            imports_a_and_pretty,
            &[],
            Ok("pino-pretty 2.0.0 pino-pretty 1.0.0"),
        ),
        (
            "a bundled package's own install beside a top-level one, isolated",
            [
                pkg(&store("1.0.0", "a"), "1.0.0", &["pino-pretty"], calls_pretty),
                pkg(&store("1.0.0", "pino-pretty"), "1.0.0", &[], ""),
                pkg(&store("2.0.0", "pino-pretty"), "2.0.0", &[], ""),
            ]
            .concat(),
            [
                ("node_modules/a", ".store/a@1.0.0/node_modules/a"),
                (
                    "node_modules/pino-pretty",
                    ".store/pino-pretty@1.0.0/node_modules/pino-pretty",
                ),
                (
                    "node_modules/.store/a@1.0.0/node_modules/pino-pretty",
                    "../../pino-pretty@2.0.0/node_modules/pino-pretty",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            imports_a_and_pretty,
            &[],
            Ok("pino-pretty 2.0.0 pino-pretty 1.0.0"),
        ),
        (
            "a bundled package's own install with nothing at the top level",
            [
                pkg("node_modules/a", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg("node_modules/a/node_modules/pino-pretty", "2.0.0", &[], ""),
            ]
            .concat(),
            vec![],
            "import a from \"a\";\nconsole.log(a());\n",
            &[],
            Ok("pino-pretty 2.0.0"),
        ),
        (
            "two bundled packages with their own versions and nothing at the top level",
            [
                pkg("node_modules/a", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg("node_modules/a/node_modules/pino-pretty", "2.0.0", &[], ""),
                pkg("node_modules/b", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg("node_modules/b/node_modules/pino-pretty", "3.0.0", &[], ""),
            ]
            .concat(),
            vec![],
            "import a from \"a\";\nimport b from \"b\";\nconsole.log(a(), b());\n",
            &[],
            Ok("pino-pretty 2.0.0 pino-pretty 3.0.0"),
        ),
        // Three bundles: the nested `a` leaves first, and that makes `b` the bundled
        // package with an install the root cannot serve.
        (
            "a package that moves makes its own dependent move",
            [
                pkg("node_modules/b", "1.0.0", &["a"], "module.exports = () => require(\"a\")();\n"),
                pkg("node_modules/b/node_modules/a", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg(
                    "node_modules/b/node_modules/a/node_modules/pino-pretty",
                    "2.0.0",
                    &[],
                    "",
                ),
                pkg("node_modules/a", "9.0.0", &[], ""),
                pkg("node_modules/pino-pretty", "1.0.0", &[], ""),
            ]
            .concat(),
            vec![],
            "import b from \"b\";\nimport a from \"a\";\nimport top from \"pino-pretty\";\n\
             console.log(b(), a(), top());\n",
            &[],
            Ok("pino-pretty 2.0.0 a 9.0.0 pino-pretty 1.0.0"),
        ),
        // One instance per file, as in Node: the object `shared` exports is the same one
        // wherever it is loaded from.
        (
            "a package the program and an unbundled one both use, hoisted",
            [
                pkg("node_modules/r", "1.0.0", &["shared"], gives_shared),
                pkg("node_modules/shared", "1.0.0", &[], one_object),
            ]
            .concat(),
            vec![],
            "import r from \"r\";\nimport shared from \"shared\";\nconsole.log(r() === shared);\n",
            &["--unbundled", "r"],
            Ok("true"),
        ),
        (
            "a package the program and two unbundled ones use, isolated",
            [
                pkg(&store("1.0.0", "r"), "1.0.0", &["shared"], gives_shared),
                pkg(&store("1.0.0", "s"), "1.0.0", &["shared"], gives_shared),
                pkg(&store("1.0.0", "shared"), "1.0.0", &[], one_object),
            ]
            .concat(),
            [
                ("node_modules/r", ".store/r@1.0.0/node_modules/r"),
                ("node_modules/s", ".store/s@1.0.0/node_modules/s"),
                (
                    "node_modules/shared",
                    ".store/shared@1.0.0/node_modules/shared",
                ),
                (
                    "node_modules/.store/r@1.0.0/node_modules/shared",
                    "../../shared@1.0.0/node_modules/shared",
                ),
                (
                    "node_modules/.store/s@1.0.0/node_modules/shared",
                    "../../shared@1.0.0/node_modules/shared",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            "import r from \"r\";\nimport s from \"s\";\nimport shared from \"shared\";\n\
             console.log(r() === shared, s() === shared);\n",
            &["--unbundled", "r", "--unbundled", "s"],
            Ok("true true"),
        ),
        (
            "a package two unbundled ones use, by require and by import",
            [
                pkg("node_modules/r", "1.0.0", &["shared"], gives_shared),
                vec![
                    (
                        "node_modules/m/package.json".to_string(),
                        r#"{"name":"m","type":"module","main":"index.js","dependencies":{"shared":"*"}}"#
                            .to_string(),
                    ),
                    (
                        "node_modules/m/index.js".to_string(),
                        "import shared from \"shared\";\nexport default () => shared;\n".to_string(),
                    ),
                ],
                pkg("node_modules/shared", "1.0.0", &[], one_object),
            ]
            .concat(),
            vec![],
            "import r from \"r\";\nimport m from \"m\";\nconsole.log(r() === m());\n",
            &["--unbundled", "r", "--unbundled", "m"],
            Ok("true"),
        ),
        // Unbundled by a rule, which goes by the package's name alone: the subpath is
        // bundled at first, and brings the package's main file with it.
        (
            "a subpath of a package that a rule unbundles",
            [
                pkg("node_modules/pino-pretty", "1.0.0", &[], one_object),
                vec![(
                    "node_modules/pino-pretty/sub.js".to_string(),
                    "module.exports = () => require(\"./index.js\");\n".to_string(),
                )],
            ]
            .concat(),
            vec![],
            "import whole from \"pino-pretty\";\nimport sub from \"pino-pretty/sub.js\";\n\
             console.log(sub() === whole);\n",
            &[],
            Ok("true"),
        ),
        // In an isolated install, only the real folder of `host` has `data` beside it.
        (
            "a package that asks where a file of its dependency is, isolated",
            [
                pkg(&store("1.0.0", "host"), "1.0.0", &["data"], reads_a_table),
                pkg(&store("1.0.0", "data"), "1.0.0", &[], ""),
                table(&store("1.0.0", "data")),
            ]
            .concat(),
            [
                ("node_modules/host", ".store/host@1.0.0/node_modules/host"),
                (
                    "node_modules/.store/host@1.0.0/node_modules/data",
                    "../../data@1.0.0/node_modules/data",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            "import host from \"host\";\nconsole.log(host());\n",
            &[],
            Ok("data 1.0.0 from the table"),
        ),
        (
            "an unbundled package's dependency that asks for one, isolated",
            [
                pkg(
                    &store("1.0.0", "outer"),
                    "1.0.0",
                    &["host"],
                    "module.exports = () => require(\"host\")();\n",
                ),
                pkg(&store("1.0.0", "host"), "1.0.0", &["data"], reads_a_table),
                pkg(&store("1.0.0", "data"), "1.0.0", &[], ""),
                table(&store("1.0.0", "data")),
            ]
            .concat(),
            [
                ("node_modules/outer", ".store/outer@1.0.0/node_modules/outer"),
                (
                    "node_modules/.store/outer@1.0.0/node_modules/host",
                    "../../host@1.0.0/node_modules/host",
                ),
                (
                    "node_modules/.store/host@1.0.0/node_modules/data",
                    "../../data@1.0.0/node_modules/data",
                ),
            ]
            .map(|(at, to)| (at.to_string(), to.to_string()))
            .to_vec(),
            "import outer from \"outer\";\nconsole.log(outer());\n",
            &["--unbundled", "outer"],
            Ok("data 1.0.0 from the table"),
        ),
        // The author said to keep it bundled, so nothing can serve both.
        (
            "a package kept bundled by --bundled",
            [
                pkg("node_modules/a", "1.0.0", &["pino-pretty"], calls_pretty),
                pkg("node_modules/a/node_modules/pino-pretty", "2.0.0", &[], ""),
                pkg("node_modules/pino-pretty", "1.0.0", &[], ""),
            ]
            .concat(),
            vec![],
            imports_a_and_pretty,
            &["--bundled", "a"],
            Err("two different packages would occupy node_modules/pino-pretty"),
        ),
        // A bundled package's stub under `v` sits on `v`'s own lookup path, ahead of the
        // top-level install `v` resolves.
        (
            "a stub that shadows its dependent's own install",
            [
                pkg(
                    "node_modules/v",
                    "1.0.0",
                    &["b", "foo"],
                    "const foo = require(\"foo\");\nconst b = require(\"b\");\n\
                     module.exports = () => foo() + \" \" + b();\n",
                ),
                pkg("node_modules/foo", "1.0.0", &[], ""),
                pkg(
                    "node_modules/v/node_modules/b",
                    "1.0.0",
                    &["foo", "pino-pretty"],
                    calls_pretty,
                ),
                pkg(
                    "node_modules/v/node_modules/b/node_modules/foo",
                    "3.0.0",
                    &[],
                    "",
                ),
                pkg(
                    "node_modules/v/node_modules/b/node_modules/pino-pretty",
                    "1.0.0",
                    &["foo"],
                    calls_foo,
                ),
            ]
            .concat(),
            vec![],
            "import v from \"v\";\nconsole.log(v());\n",
            &["--unbundled", "v"],
            Err("it would load"),
        ),
    ];

    let runtime = compile_test_runtime();
    for (case, files, links, entry, flags, expected) in cases {
        let work = unique_test_cache();
        for (path, text) in files {
            let path = work.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        for (path, target) in links {
            let path = work.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            link_dir(&target, &path);
        }
        let source = work.join("app.mjs");
        std::fs::write(&source, entry).unwrap();
        if let Ok(line) = expected {
            let node = scratch::command("node")
                .arg(&source)
                .current_dir(&work)
                .output()
                .expect("spawn node");
            assert_eq!(
                String::from_utf8_lossy(&node.stdout).trim(),
                line,
                "{case}: plain Node disagrees, so the fixture is wrong: {}",
                String::from_utf8_lossy(&node.stderr)
            );
        }
        let artifact = work.join("app");
        let compiled = scratch::nub()
            .args(["compile", "--smol", "--target", &runtime.node_target])
            .args(flags)
            .arg("--out")
            .arg(&artifact)
            .arg(&source)
            .current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        let stderr = String::from_utf8_lossy(&compiled.stderr);
        match expected {
            Err(refusal) => {
                // Where the message wraps depends on the length of the temp path.
                let unwrapped: Vec<_> = stderr.split_whitespace().collect();
                assert!(
                    !compiled.status.success() && unwrapped.join(" ").contains(refusal),
                    "{case}: the build must refuse with `{refusal}`\nstderr: {stderr}"
                );
            }
            Ok(line) => {
                assert!(
                    compiled.status.success(),
                    "{case}: compile failed: {stderr}"
                );
                std::fs::remove_dir_all(work.join("node_modules")).unwrap();
                let mut run = scratch::command(&artifact);
                run.current_dir(&work)
                    .env("XDG_CACHE_HOME", work.join("run-cache"));
                let ran = run_compiled_artifact_command(run);
                assert_eq!(
                    String::from_utf8_lossy(&ran.stdout).trim(),
                    line,
                    "{case}: the artifact loaded another install\nstderr: {}",
                    String::from_utf8_lossy(&ran.stderr)
                );
            }
        }
        let _ = std::fs::remove_dir_all(&work);
    }
}

/// Compile the project `files` and assert that the binary prints what plain Node prints
/// for the same entry, or Nub for one in TypeScript, which is `expected`. The installed
/// packages are gone when it runs.
#[cfg(feature = "compile")]
fn assert_compiled_prints_what_node_prints(
    case: &str,
    files: &[(&str, &str)],
    entry: &str,
    flags: &[&str],
    expected: &str,
) -> String {
    let flags = [&["--smol"][..], flags].concat();
    assert_compiled_in(&unique_test_cache(), case, files, entry, &flags, expected)
}

/// [`assert_compiled_prints_what_node_prints`], in a folder of the caller's.
#[cfg(feature = "compile")]
fn assert_compiled_in(
    work: &Path,
    case: &str,
    files: &[(&str, &str)],
    entry: &str,
    flags: &[&str],
    expected: &str,
) -> String {
    let runtime = compile_test_runtime();
    for (path, text) in files {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut plain = match entry.ends_with(".ts") {
        true => scratch::nub(),
        false => scratch::command("node"),
    };
    let plain = plain
        .arg(entry)
        .current_dir(work)
        .output()
        .expect("spawn the entry");
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout).trim(),
        expected,
        "{case}: it prints something else uncompiled, so the fixture is wrong: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let artifact = work.join(format!("artifact{}", std::env::consts::EXE_SUFFIX));
    let compiled = scratch::nub()
        .args(["compile", "--target", &runtime.node_target])
        .args(flags)
        .arg("--out")
        .arg(&artifact)
        .arg(entry)
        .current_dir(work)
        .env("XDG_CACHE_HOME", cache_with_a_node(&runtime))
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    assert!(
        compiled.status.success(),
        "{case}: compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let _ = std::fs::remove_dir_all(work.join("node_modules"));
    let mut run = scratch::command(&artifact);
    run.current_dir(work)
        .env("XDG_CACHE_HOME", work.join("run-cache"));
    let ran = run_compiled_artifact_command(run);
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout).trim(),
        expected,
        "{case}\nstderr: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let _ = std::fs::remove_dir_all(work);
    String::from_utf8_lossy(&compiled.stderr).into_owned()
}

/// A shell can stand in a folder by another spelling than the folder's own, and an install
/// made there puts that spelling into its links. `state` is reached both through the link
/// to `lib` and beside it, and must be one module, as it is for Node.
#[cfg(all(windows, feature = "compile"))]
#[test]
fn a_project_is_one_program_however_its_folder_is_spelled() {
    let work = PathBuf::from(unique_test_cache().to_str().unwrap().to_lowercase());
    std::fs::create_dir_all(work.join("node_modules")).unwrap();
    link_dir("../packages/lib", &work.join("node_modules/lib"));
    assert_compiled_in(
        &work,
        "a workspace entered in lower case",
        &[
            (
                "node_modules/state/package.json",
                r#"{"name":"state","version":"1.0.0","main":"index.js"}"#,
            ),
            ("node_modules/state/index.js", "module.exports = {};\n"),
            (
                "packages/lib/package.json",
                r#"{"name":"lib","version":"1.0.0","type":"module","exports":{".":"./index.js","./setup":"./setup.js"},"sideEffects":["./setup.js"]}"#,
            ),
            (
                "packages/lib/index.js",
                "import state from \"state\";\nexport default state;\n",
            ),
            ("packages/lib/setup.js", "globalThis.ready = true;\n"),
            (
                "app.mjs",
                "import \"lib/setup\";\nimport lib from \"lib\";\nimport state from \"state\";\n\
                 console.log(lib === state, globalThis.ready);\n",
            ),
        ],
        "app.mjs",
        &["--smol"],
        "true true",
    );
}

/// `both` exports a function from `main` and an object holding it from `module`, so the
/// type says which file was loaded. `umd` and `quiet` are the shape whose `main` a bundle
/// can't hold: they answer from `module`, and a build that took `main` is refused. The
/// folder of that file has a `"type"` of its own, which gives `mark` Node's meaning, and
/// `sideEffects` is still the package's.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_loads_the_file_main_names() {
    let files = [
        (
            "node_modules/both/package.json",
            r#"{"name":"both","version":"1.0.0","main":"main.js","module":"module.js"}"#,
        ),
        ("node_modules/both/main.js", "module.exports = () => 1;\n"),
        (
            "node_modules/both/module.js",
            "export const both = () => 1;\n",
        ),
        (
            "node_modules/both/sub/main.js",
            "module.exports = 'main';\n",
        ),
        (
            "node_modules/both/sub/module.js",
            "export default 'module';\n",
        ),
        (
            "node_modules/both/sub/package.json",
            r#"{"main":"main.js","module":"module.js"}"#,
        ),
        (
            "node_modules/umd/package.json",
            r#"{"name":"umd","version":"1.0.0","main":"umd/main.js","module":"esm/main.js"}"#,
        ),
        (
            "node_modules/umd/umd/main.js",
            "(function (factory) {\n  factory(require, exports);\n})(function (require, exports) {\n  \
             const part = require('./part');\n  exports.format = (text) => part.wrap(text);\n});\n",
        ),
        (
            "node_modules/umd/umd/part.js",
            "exports.wrap = (text) => require('mark').default(text);\n",
        ),
        ("node_modules/umd/esm/package.json", r#"{"type":"module"}"#),
        (
            "node_modules/umd/esm/main.js",
            "import mark from 'mark';\nimport { again } from './again.jsx';\n\
             export const format = (text) => [mark.default(text), again(text)].sort()[0];\n",
        ),
        (
            "node_modules/umd/esm/again.jsx",
            "import mark from 'mark';\nexport const again = (text) => mark.default(text);\n",
        ),
        ("node_modules/mark/package.json", r#"{"name":"mark"}"#),
        (
            "node_modules/mark/index.js",
            "Object.defineProperty(exports, '__esModule', { value: true });\n\
             exports.default = (text) => `<${text}>`;\n",
        ),
        (
            "node_modules/quiet/package.json",
            r#"{"name":"quiet","main":"main.js","module":"esm/main.js","sideEffects":false}"#,
        ),
        (
            "node_modules/quiet/main.js",
            "(function (factory) {\n  factory(require);\n})(function (require) {\n  \
             require('./part');\n});\n",
        ),
        ("node_modules/quiet/part.js", ""),
        (
            "node_modules/quiet/esm/package.json",
            r#"{"type":"module"}"#,
        ),
        ("node_modules/quiet/esm/main.js", "console.log('kept');\n"),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","main":"index.js","dependencies":{"both":"*","umd":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "module.exports = () =>\n  [typeof require('both'), require('both/sub'), require('umd').format('b')].join(' ');\n",
        ),
        (
            "app.mjs",
            "import both from 'both';\nimport umd, { format } from 'umd';\nimport 'quiet';\nimport host from 'host';\n\
             const later = await import('umd');\n\
             console.log(typeof both, format('a'), host(), umd.format('c'), later.default === umd);\n",
        ),
    ];
    for (case, flags) in [
        ("every package bundled", &[][..]),
        ("one package as files", &["--unbundled", "host"]),
    ] {
        assert_compiled_prints_what_node_prints(
            case,
            &files,
            "app.mjs",
            flags,
            "function <a> function main <b> <c> true",
        );
    }
}

/// `umd` is loaded from its `module` file, and `near` imports a file of it by its path long
/// before `far` gets to the package. `other` is only installed inside it, and keeps Node's
/// answer.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_loads_a_package_by_one_rule_whatever_is_imported_first() {
    let files = [
        (
            "node_modules/umd/package.json",
            r#"{"name":"umd","main":"main.js","module":"esm/main.js"}"#,
        ),
        (
            "node_modules/umd/main.js",
            "(function (factory) {\n  factory(require, exports);\n})(function (require, exports) {\n  \
             exports.part = require('./part').part;\n});\n",
        ),
        (
            "node_modules/umd/part.js",
            "exports.part = require('dep').default;\n",
        ),
        (
            "node_modules/umd/esm/main.js",
            "export { part } from './part.js';\n",
        ),
        (
            "node_modules/umd/esm/part.js",
            "import dep from 'dep';\nexport const part = dep;\n",
        ),
        (
            "node_modules/umd/node_modules/other/package.json",
            r#"{"name":"other"}"#,
        ),
        (
            "node_modules/umd/node_modules/other/index.js",
            "import dep from 'dep';\nexport const whole = dep;\n",
        ),
        ("node_modules/dep/package.json", r#"{"name":"dep"}"#),
        (
            "node_modules/dep/index.js",
            "exports.__esModule = true;\nexports.default = 'the default';\n",
        ),
        (
            "node_modules/near/package.json",
            r#"{"name":"near","type":"module"}"#,
        ),
        ("node_modules/near/index.js", "import 'umd/esm/part.js';\n"),
        (
            "node_modules/far/package.json",
            r#"{"name":"far","type":"module"}"#,
        ),
        (
            "node_modules/far/index.js",
            "export { part, whole } from './1.js';\n",
        ),
        (
            "node_modules/far/1.js",
            "export { part, whole } from './2.js';\n",
        ),
        (
            "node_modules/far/2.js",
            "export { part, whole } from './3.js';\n",
        ),
        (
            "node_modules/far/3.js",
            "export { part } from 'umd';\nexport { whole } from '../umd/node_modules/other/index.js';\n",
        ),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","type":"module","dependencies":{"far":"*","near":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "import 'near';\nexport { part, whole } from 'far';\n",
        ),
        (
            "app.mjs",
            "import { part, whole } from 'host';\nconsole.log(part, typeof whole);\n",
        ),
    ];
    for (case, flags) in [
        ("every package bundled", &[][..]),
        ("one package as files", &["--unbundled", "host"]),
    ] {
        assert_compiled_prints_what_node_prints(
            case,
            &files,
            "app.mjs",
            flags,
            "the default object",
        );
    }
}

/// `dep` is in the program's own bundle, and then in that of the files `host` ships with.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_gets_from_a_required_es_module_what_node_gives() {
    let files = [
        (
            "node_modules/dep/named.mjs",
            "export const name = 'named';\n",
        ),
        (
            "node_modules/dep/standard.mjs",
            "export default 'standard';\nexport const name = 'named';\n",
        ),
        (
            "node_modules/dep/marked.mjs",
            "export default 'standard';\nexport const __esModule = 'its own';\n",
        ),
        (
            "node_modules/dep/whole.mjs",
            "const whole = 'whole';\nexport { whole as 'module.exports' };\n",
        ),
        (
            "node_modules/dep/index.js",
            "const named = require('./named.mjs');\nconst standard = require('./standard.mjs');\n\
             module.exports = [\n  named.name, named.__esModule,\n  \
             standard.name, standard.__esModule, standard === require('./standard.mjs'),\n  \
             require('./marked.mjs').__esModule, require('./whole.mjs'),\n  \
             Object.keys(standard).sort().join('+'),\n];\n",
        ),
        ("node_modules/dep/package.json", r#"{"name":"dep"}"#),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","dependencies":{"dep":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "module.exports = require('dep');\n",
        ),
        (
            "app.cjs",
            "console.log(require('host').map(String).join());\n",
        ),
    ];
    for (case, flags) in [
        ("every package bundled", &[][..]),
        ("one package as files", &["--unbundled", "host"]),
    ] {
        assert_compiled_prints_what_node_prints(
            case,
            &files,
            "app.cjs",
            flags,
            "named,undefined,named,true,true,its own,whole,__esModule+default+name",
        );
    }
}

/// `flaky` fails the first time it runs, after it has set some of its exports.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_runs_a_file_that_failed_again() {
    let files = [
        (
            "node_modules/dep/flaky.js",
            "const runs = (globalThis.runs = (globalThis.runs || 0) + 1);\nexports.runs = runs;\n\
             exports.beside = require('./beside.js').seen();\n\
             if (runs === 1) throw new Error('not yet');\nexports.done = true;\n",
        ),
        (
            "node_modules/dep/beside.js",
            "let asked = 0;\n\
             exports.seen = () => ++asked + Object.keys(require('./flaky.js')).join();\n",
        ),
        (
            "node_modules/dep/index.js",
            "const load = () => {\n  try { return require('./flaky.js'); }\n  \
             catch (error) { return error.message; }\n};\n\
             module.exports = [load(), JSON.stringify(load()), load() === load(), globalThis.runs];\n",
        ),
        ("node_modules/dep/package.json", r#"{"name":"dep"}"#),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","dependencies":{"dep":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "module.exports = require('dep');\n",
        ),
        ("app.cjs", "console.log(...require('host'));\n"),
    ];
    for (case, flags) in [
        ("every package bundled", &[][..]),
        ("one package as files", &["--unbundled", "host"]),
    ] {
        assert_compiled_prints_what_node_prints(
            case,
            &files,
            "app.cjs",
            flags,
            r#"not yet {"runs":2,"beside":"2runs","done":true} true 2"#,
        );
    }
}

/// The `import()` of JSON is in the program's own bundle, and then in that of the files `host`
/// ships with.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_loads_json_with_an_import_call() {
    let files = [
        (
            "package.json",
            r##"{"type":"module","imports":{"#limits":"./limits.json"}}"##,
        ),
        ("limits.json", r#"{"files":3}"#),
        (
            "node_modules/codes/package.json",
            r#"{"name":"codes","version":"1.0.0","main":"codes.json"}"#,
        ),
        ("node_modules/codes/codes.json", r#"["nl","us"]"#),
        (
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"2.0.0","type":"module"}"#,
        ),
        (
            "node_modules/dep/index.js",
            "export default async () => {\n  \
             const own = await import('./package.json', { with: { type: 'json' } });\n  \
             return own.default.version;\n};\n",
        ),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","type":"module","dependencies":{"dep":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "export { default as version } from 'dep';\n",
        ),
        (
            "app.js",
            "import { version } from 'host';\n\
             import limits from './limits.json' with { type: 'json' };\n\
             const found = await import('./limits.json', { with: { type: 'json' } });\n\
             const { default: dep } = await import('dep/package.json', { \"with\": { \"type\": \"json\" } });\n\
             console.log(Object.keys(found).join(), found.default.files, found.default === limits);\n\
             console.log(dep.name, await version());\n\
             const named = await import('#limits', { with: { type: 'json' } });\n\
             const { default: codes } = await import('codes', { with: { type: 'json' } });\n\
             console.log(named.default === limits, codes.length);\n",
        ),
    ];
    for (case, flags) in [
        ("every package bundled", &[][..]),
        ("one package as files", &["--unbundled", "host"]),
    ] {
        assert_compiled_prints_what_node_prints(
            case,
            &files,
            "app.js",
            flags,
            "default 3 true\ndep 2.0.0\ntrue 2",
        );
    }
}

/// `inject` reads the names of a function's parameters out of its source text, and passes what
/// it holds under those names. The function is the program's own, or one of `inner`, which
/// is bundled for `host`, a package that ships as files.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_can_read_the_names_of_parameters() {
    let files = [
        (
            "node_modules/inject/package.json",
            r#"{"name":"inject","version":"1.0.0"}"#,
        ),
        (
            "node_modules/inject/index.js",
            "module.exports = (held, target) => {\n  \
               const names = String(target).match(/\\(([^)]*)\\)/)[1].split(',');\n  \
               return target(...names.map((name) => held[name.trim()]));\n\
             };\n",
        ),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","dependencies":{"inner":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "module.exports = () => require('inner')();\n",
        ),
        (
            "node_modules/inner/package.json",
            r#"{"name":"inner","version":"1.0.0","dependencies":{"inject":"*"}}"#,
        ),
        (
            "node_modules/inner/index.js",
            "const inject = require('inject');\n\
             const open = (reader, writer) => `${reader} ${writer}`;\n\
             module.exports = () => inject({ writer: 'w', reader: 'r' }, open);\n",
        ),
        ("table.txt", "table\n"),
        (
            "own.mjs",
            "import inject from \"inject\";\n\
             function connect(database, logger) {\n  return `${database} ${logger}`;\n}\n\
             console.log(inject({ logger: \"log\", database: \"db\" }, connect));\n",
        ),
        (
            "package.mjs",
            "import host from \"host\";\nconsole.log(host());\n",
        ),
    ];
    for (entry, flags, expected) in [
        ("own.mjs", &[][..], "db log"),
        ("own.mjs", &["--smol"], "db log"),
        ("own.mjs", &["--include", "table.txt"], "db log"),
        ("package.mjs", &["--unbundled", "host"], "r w"),
        ("package.mjs", &["--unbundled", "host", "--smol"], "r w"),
    ] {
        let case = format!("{entry} {flags:?}");
        assert_compiled_in(&unique_test_cache(), &case, &files, entry, flags, expected);
    }
}

/// Node shows the line that threw, and Node 26 also takes the text of a failed `assert` from
/// it: from the column of the call it reads on until the call is complete. In code on one long
/// line, the first is the whole program and the second reads past the end of the call.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_shows_the_line_that_failed() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let source = "import assert from \"node:assert\";\n\
        const orders = process.argv.slice(2);\n\
        try {\n  assert(orders.length > 0 && orders[0] !== \"none\");\n} catch (error) {\n  \
        console.log(error.message);\n}\n\
        function load(id) {\n  if (id !== \"a1\") throw new RangeError(\"no such order\");\n  \
        return id;\n}\n\
        console.log(load(orders[0]), /\\u{1f600}|\\x41/u);\n";
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("app.mjs"), source).unwrap();
    let artifact = work.join(format!("artifact{}", std::env::consts::EXE_SUFFIX));
    let run = |mut command: Command, path: &std::ffi::OsStr| {
        command
            .env("PATH", path)
            .env("XDG_CACHE_HOME", work.join("run-cache"))
            .current_dir(&work);
        let ran = run_compiled_artifact_command(command);
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
        (text(&ran.stdout), text(&ran.stderr))
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut nodes = vec![(runtime.node_target.clone(), path.clone())];
    if let Some(dir) = std::env::var_os("TEST_NODE_BIN_26_5_0") {
        let dirs = std::iter::once(PathBuf::from(dir)).chain(std::env::split_paths(&path));
        nodes.push(("26.5.0".to_string(), std::env::join_paths(dirs).unwrap()));
    }
    for (version, path) in &nodes {
        let mut node = scratch::command("node");
        node.arg("app.mjs");
        let (message, _) = run(node, path);
        assert!(message.contains("assert(orders.length > 0"), "{message}");
        for (flags, whole_lines) in [(&[][..], true), (&["--minify"], false)] {
            let compiled = scratch::nub()
                .args(["compile", "--smol", "--target", version, "--out"])
                .arg(&artifact)
                .args(flags)
                .arg("app.mjs")
                .current_dir(&work)
                .env("PATH", path)
                .env("XDG_CACHE_HOME", work.join("cache"))
                .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
                .output()
                .expect("spawn nub compile");
            assert!(
                compiled.status.success(),
                "{version} {flags:?}: {}",
                String::from_utf8_lossy(&compiled.stderr)
            );
            let (said, errors) = run(scratch::command(&artifact), path);
            let shown = errors.lines().find(|line| line.contains("no such order"));
            assert_eq!(
                shown.map(str::trim)
                    == Some("if (id !== \"a1\") throw new RangeError(\"no such order\");"),
                whole_lines,
                "{version} {flags:?}: {errors}"
            );
            // Before Node 26, `--enable-source-maps` takes the code out of the message of a
            // failed `assert`, and Nub sets it.
            let major: u32 = version.split('.').next().unwrap().parse().unwrap();
            if major >= 26 {
                assert_eq!(said == message, whole_lines, "{version} {flags:?}: {said}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// `--no-keep-names` shortens every name, in the program and in a package that is bundled for
/// one that ships as files.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_has_short_names_when_asked() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let source = "class Registry {}\nconst open = (reader) => [reader];\n";
    for (path, text) in [
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","dependencies":{"inner":"*"}}"#.to_string(),
        ),
        (
            "node_modules/host/index.js",
            "module.exports = () => require('inner');\n".to_string(),
        ),
        (
            "node_modules/inner/package.json",
            r#"{"name":"inner","version":"1.0.0"}"#.to_string(),
        ),
        (
            "node_modules/inner/index.js",
            format!("{source}module.exports = [Registry.name, open].join();\n"),
        ),
        (
            "app.mjs",
            format!(
                "import host from \"host\";\n{source}console.log([Registry.name, open, host()].join());\n"
            ),
        ),
    ] {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let artifact = work.join(format!("artifact{}", std::env::consts::EXE_SUFFIX));
    for (flags, kept) in [(&[][..], 2), (&["--no-keep-names"], 0)] {
        let compiled = scratch::nub()
            .args(["compile", "--smol", "--target", &runtime.node_target])
            .args(["--unbundled", "host", "--out"])
            .arg(&artifact)
            .args(flags)
            .arg("app.mjs")
            .current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(
            compiled.status.success(),
            "{flags:?}: compile failed: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let ran = run_compiled_artifact(&artifact, &work);
        let said = String::from_utf8_lossy(&ran.stdout);
        for (name, wanted) in [("Registry", kept), ("reader", kept * 2)] {
            let found = said.matches(name).count();
            assert_eq!(found, wanted, "{flags:?}, {name}: {said}");
        }
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// A script that a program starts by a path gets the files it names and the modules it only
/// loads under a condition: when it is bundled, and when it runs as the file it is. `reads`
/// and `loose` do because they import nothing, and `asks` because it asks whether it is the
/// program.
#[cfg(feature = "compile")]
#[test]
fn a_script_a_compiled_program_starts_by_path_gets_what_it_needs() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "jobs/fixed.js",
            "const { readFileSync } = require('node:fs');\nconst { join } = require('node:path');\n\
             require('./say')(readFileSync(join(__dirname, '../text/fixed.txt'), 'utf8'));\n",
        ),
        (
            "jobs/reads.js",
            "const { readFileSync } = require('node:fs');\nconst { join } = require('node:path');\n\
             const text = readFileSync(join(__dirname, '../text/reads.txt'), 'utf8');\n\
             process.send ? process.send(text) : require('node:worker_threads').parentPort.postMessage(text);\n",
        ),
        ("jobs/loads.js", "if (process) require('./say')('loads');\n"),
        (
            "jobs/asks.js",
            "if (require.main === module || !process.send) {\n  const { text } = require('./lib/part');\n  \
             require('./say')(text());\n}\n",
        ),
        (
            "jobs/lib/part.js",
            "const { readFileSync } = require('node:fs');\nconst { join } = require('node:path');\n\
             exports.text = () => readFileSync(join(__dirname, 'part.txt'), 'utf8');\n",
        ),
        (
            "jobs/loose.js",
            "said = 'loose';\n\
             process.send ? process.send(said) : require('node:worker_threads').parentPort.postMessage(said);\n",
        ),
        (
            "jobs/say.js",
            "module.exports = (text) =>\n  \
             process.send ? process.send(text) : require('node:worker_threads').parentPort.postMessage(text);\n",
        ),
        ("jobs/lib/part.txt", "asks"),
        ("text/fixed.txt", "fixed"),
        ("text/reads.txt", "reads"),
        (
            "main.js",
            "const { fork } = require('node:child_process');\nconst { join } = require('node:path');\n\
             const { Worker } = require('node:worker_threads');\n\
             const told = (started) =>\n  new Promise((done, fail) => started.once('message', done).once('error', fail)\n    \
             .once('exit', (code) => setTimeout(fail, 5000, code).unref()));\n\
             Promise.all([\n  \
             fork(join(__dirname, 'jobs/fixed.js')), new Worker(join(__dirname, 'jobs/fixed.js')),\n  \
             fork(join(__dirname, 'jobs/reads.js')), new Worker(join(__dirname, 'jobs/reads')),\n  \
             fork(join(__dirname, 'jobs/loads.js')), new Worker(join(__dirname, 'jobs/loads')),\n  \
             fork(join(__dirname, 'jobs/asks.js')), new Worker(join(__dirname, 'jobs/asks.js')),\n  \
             fork(join(__dirname, 'jobs/loose.js')), new Worker(join(__dirname, 'jobs/loose')),\n\
             ].map(told)).then((all) => console.log(all.join(' ')), (why) => console.log('failed', why));\n",
        ),
    ];
    for flags in [&["--smol"][..], &[]] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("started scripts {flags:?}"),
            &files,
            "main.js",
            flags,
            "fixed fixed reads reads loads loads asks asks loose loose",
        );
    }
}

/// A script that asks where a file beside it is, or that only runs in sloppy mode, starts from
/// its own file: with `--include`, which ships it as it is on disk, and without. `load` gets
/// such a file from a `require` with a value in it.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_starts_a_script_that_has_to_be_a_file() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "lib/say.js",
            "module.exports = (text) =>\n  \
             process.send ? process.send(text) : require('node:worker_threads').parentPort.postMessage(text);\n",
        ),
        ("lib/x.js", "exports.text = 'x';\n"),
        ("lib/data.json", r#"{"text":"data"}"#),
        (
            "lib/module.js",
            "const say = require('./say');\nconst at = require.resolve('./x');\nsay(require(at).text);\n",
        ),
        (
            "lib/data.js",
            "const { readFileSync } = require('node:fs');\n\
             require('./say')(JSON.parse(readFileSync(require.resolve('./data.json'), 'utf8')).text);\n",
        ),
        (
            "lib/again.js",
            "const first = require('./x');\ndelete require.cache[require.resolve('./x')];\n\
             require('./say')(first === require('./x') ? 'same' : 'again');\n",
        ),
        (
            "lib/loose.js",
            "for (count = 0; count < 2; count++);\nrequire('./say')(`loose${count}`);\n",
        ),
        (
            "lib/url.mjs",
            "import { readFileSync } from 'node:fs';\nimport say from './say.js';\n\
             say(JSON.parse(readFileSync(new URL(import.meta.resolve('./data.json')), 'utf8')).text);\n",
        ),
        (
            "lib/plugin.js",
            "total = 1;\nmodule.exports = `plugin${total}`;\n",
        ),
        (
            "main.js",
            "const { fork } = require('node:child_process');\nconst { join } = require('node:path');\n\
             const { Worker } = require('node:worker_threads');\n\
             const told = (started) =>\n  new Promise((done, fail) => started.once('message', done).once('error', fail)\n    \
             .once('exit', (code) => setTimeout(fail, 5000, code).unref()));\n\
             Promise.all([\n  \
             fork(join(__dirname, 'lib/module.js')), new Worker(join(__dirname, 'lib/module.js')),\n  \
             fork(join(__dirname, 'lib/data.js')), new Worker(join(__dirname, 'lib/data.js')),\n  \
             fork(join(__dirname, 'lib/again.js')), new Worker(join(__dirname, 'lib/again.js')),\n  \
             fork(join(__dirname, 'lib/loose.js')), new Worker(join(__dirname, 'lib/loose.js')),\n  \
             fork(join(__dirname, 'lib/url.mjs')), new Worker(join(__dirname, 'lib/url.mjs')),\n\
             ].map(told)).then((all) => console.log(all.join(' ')), (why) => console.log('failed', why));\n",
        ),
        (
            "load.js",
            "const name = process.env.NO_SUCH_NAME || 'plugin';\nconsole.log(require(`./lib/${name}.js`));\n",
        ),
    ];
    let include = ["--include", "lib"];
    for flags in [
        &[][..],
        &["--smol"],
        &include,
        &["--smol", "--include", "lib"],
    ] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("scripts that are files {flags:?}"),
            &files,
            "main.js",
            flags,
            "x x data data again again loose2 loose2 data data",
        );
    }
    assert_compiled_prints_what_node_prints("load", &files, "load.js", &include, "plugin1");
}

/// A script that a program runs as a Node of its own, or gives to `cluster`, runs as one that
/// it forks: bundled, or from its own file with the files that it needs. One that it gives to
/// something else, like a pool of workers, runs from its own file.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_runs_scripts_that_it_started_in_other_ways() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/dep/index.js", "module.exports = 'dep';\n"),
        ("lib/part.js", "exports.name = 'part';\n"),
        ("lib/text.txt", "text"),
        (
            "lib/run.js",
            "console.log(require('./part').name, require('dep'), process.argv.slice(2).join());\n",
        ),
        (
            "lib/itself.js",
            "const { name } = require('./part');\nconst { execFileSync } = require('node:child_process');\n\
             if (process.argv[2]) console.log('itself', name);\n\
             else process.stdout.write(execFileSync(process.execPath, [__filename, 'child']));\n",
        ),
        (
            "lib/server.js",
            "process.send(`${require('./part').name} ${require('dep')}`);\nprocess.disconnect();\n",
        ),
        (
            "lib/pooled.js",
            "const { readFileSync } = require('node:fs');\n\
             const text = readFileSync(`${__dirname}/text.txt`, 'utf8');\n\
             require('node:worker_threads').parentPort.postMessage(`${require('./part').name} ${text}`);\n",
        ),
        (
            "main.js",
            "const { execFileSync } = require('node:child_process');\nconst cluster = require('node:cluster');\n\
             const { join } = require('node:path');\nconst { Worker } = require('node:worker_threads');\n\
             class Pool {\n  constructor(options) { this.options = options; }\n  \
             start() { return new Worker(this.options.filename); }\n}\n\
             const all = [\n  \
             execFileSync(process.execPath, ['--no-warnings', join(__dirname, 'lib/run.js'), 'a', 'b'], { encoding: 'utf8' }).trim(),\n  \
             execFileSync(process.execPath, [join(__dirname, 'lib', 'itself')], { encoding: 'utf8' }).trim(),\n];\n\
             cluster.setupPrimary({ exec: join(__dirname, 'lib/server.js') });\n\
             cluster.fork().once('message', (served) => {\n  \
             const pool = new Pool({ filename: join(__dirname, 'lib/pooled.js') });\n  \
             pool.start().once('message', (pooled) => console.log([...all, served, pooled].join(' | ')));\n});\n",
        ),
    ];
    for flags in [&[][..], &["--smol"]] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("other scripts {flags:?}"),
            &files,
            "main.js",
            flags,
            "part dep a,b | itself part | part dep | part text",
        );
    }
}

/// A script that a URL names runs with what is around it, whoever starts it. One that is only
/// read ships alone.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_runs_a_script_where_a_url_names_it() {
    let files = [
        ("package.json", r#"{"name":"app","type":"module"}"#),
        (
            "src/main.js",
            "import { readFileSync } from 'node:fs';\nimport { fileURLToPath } from 'node:url';\n\
             import { Worker } from 'node:worker_threads';\n\
             class Pool {\n  constructor(options) { this.options = options; }\n  \
             run() {\n    const { filename } = this.options;\n    \
             const file = String(filename).startsWith('file:') ? new URL(filename) : filename;\n    \
             return new Promise((ok, no) => new Worker(file).once('message', ok).once('error', no));\n  }\n}\n\
             const pools = [\n  \
             new Pool({ filename: new URL('./lib/pooled.js', import.meta.url) }),\n  \
             new Pool({ filename: new URL('./lib/pooled.js', import.meta.url).href }),\n  \
             new Pool({ filename: fileURLToPath(new URL('./lib/pooled.js', import.meta.url)) }),\n];\n\
             const all = await Promise.all(pools.map((pool) => pool.run()));\n\
             const page = readFileSync(new URL('./page.js', import.meta.url), 'utf8');\n\
             console.log(...all, page.trim());\n",
        ),
        (
            "src/lib/pooled.js",
            "import { readFileSync } from 'node:fs';\nimport { join } from 'node:path';\n\
             import { parentPort } from 'node:worker_threads';\nimport { say } from '../say.js';\n\
             parentPort.postMessage(say(readFileSync(join(import.meta.dirname, 'name.txt'), 'utf8')));\n",
        ),
        ("src/lib/name.txt", "pooled"),
        ("src/say.js", "export const say = (it) => it + '!';\n"),
        ("src/page.js", "import './view.js';\n"),
        ("src/view.js", "document.title = 'app';\n"),
    ];
    let said = assert_compiled_in(
        &unique_test_cache(),
        "a pool given a URL",
        &files,
        "src/main.js",
        &[],
        "pooled! pooled! pooled! import './view.js';",
    );
    for (file, ships) in [
        ("src/lib/pooled.js", true),
        ("src/say.js", true),
        ("src/view.js", false),
    ] {
        assert_eq!(said.contains(file), ships, "{file}: {said}");
    }
}

/// A script starts from its own file only when Node can load all of it. What the build makes a
/// module of, or compiles, comes with the script in a bundle, whatever else it asks for.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_bundles_a_script_that_node_cannot_load_as_it_is() {
    let main = |script: &str| {
        format!(
            "import {{ fork }} from 'node:child_process';\nimport {{ join }} from 'node:path';\n\
             import {{ Worker }} from 'node:worker_threads';\n\
             const script = join(import.meta.dirname, 'lib', '{script}');\n\
             new Worker(script).once('message', (first) => {{\n  \
             fork(script).once('message', (second) => console.log(first, second));\n}});\n"
        )
    };
    let say = "import { parentPort } from 'node:worker_threads';\n\
               const say = (it) => parentPort ? parentPort.postMessage(it) : process.send(it);\n";
    for (name, script, text) in [
        (
            "data",
            "data.mjs",
            "import settings from './settings.yaml';\nimport { size } from './size.mjs';\n\
             say(settings.name + size);\n",
        ),
        (
            "compiled",
            "compiled.mts",
            "enum Kind { A = 'yaml7' }\n\
             const near: string = import.meta.resolve('./size.mjs');\n\
             say(near.endsWith('/size.mjs') ? Kind.A : near);\n",
        ),
    ] {
        let (main, script_text) = (main(script), format!("{say}{text}"));
        let script = format!("lib/{script}");
        let files = [
            ("package.json", r#"{"name":"app"}"#),
            ("lib/settings.yaml", "name: yaml\n"),
            ("lib/config.json", r#"{"size":7}"#),
            (
                "lib/size.mjs",
                "import config from './config.json' with { type: 'json' };\nexport const size = config.size;\n",
            ),
            (script.as_str(), script_text.as_str()),
            ("main.ts", main.as_str()),
        ];
        for flags in [
            &[][..],
            &["--include", "lib"],
            &["--include", "lib", "--smol"],
        ] {
            assert_compiled_in(
                &unique_test_cache(),
                &format!("{name} {flags:?}"),
                &files,
                "main.ts",
                flags,
                "yaml7 yaml7",
            );
        }
    }
    // Node takes WebAssembly for what it exports, and a bundle for the path of a file.
    if node_at_least((24, 5, 0)) {
        let main = main("add.mjs");
        let files = [
            ("package.json", r#"{"name":"app"}"#),
            (
                "lib/add.wasm",
                "\0asm\x01\0\0\0\x01\x07\x01\x60\x02\x7f\x7f\x01\x7f\x03\x02\x01\0\x07\x07\x01\x03add\0\0\
                 \x0a\x09\x01\x07\0\x20\0\x20\x01\x6a\x0b",
            ),
            (
                "lib/add.mjs",
                "import { parentPort } from 'node:worker_threads';\nimport { add } from './add.wasm';\n\
                 const sum = add(2, 3) + (await import('./add.wasm')).add(4, 5);\n\
                 parentPort ? parentPort.postMessage(sum) : process.send(sum);\n",
            ),
            ("main.ts", main.as_str()),
        ];
        let (cache, flags) = (unique_test_cache(), ["--include", "lib"]);
        assert_compiled_in(&cache, "wasm", &files, "main.ts", &flags, "14 14");
    }
    // One that a `require` loads by its path, and that would rather be a file.
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "lib/a.cts",
            "enum Kind { A = 'compiled' }\nlet near = '';\n\
             try { near = require.resolve('./missing.js'); } catch {}\nexports.kind = Kind.A;\n",
        ),
        (
            "main.ts",
            "const { join } = require('node:path');\n\
             console.log(require(join(__dirname, 'lib', 'a.cts')).kind);\n",
        ),
    ];
    let cache = unique_test_cache();
    assert_compiled_in(&cache, "required", &files, "main.ts", &[], "compiled");
}

/// A program can start its own file by any name it has for it, and so can a script that it
/// starts. The child gets the arguments that it gets under Node.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_starts_its_own_file_by_each_of_its_names() {
    // Shells differ in what they do with a quoted path.
    let starts = r#"
const args = process.argv.slice(2);
if (args[0] === "child") {
  const said = JSON.stringify([args, Error.stackTraceLimit]);
  if (process.send) process.send(said, () => process.disconnect());
  else console.log(said);
} else {
  const { execPath } = process;
  const message = (child) => new Promise((resolve) => {
    child.on("message", resolve).on("exit", (code) => setTimeout(resolve, 500, `exit ${code}`));
  });
  const flag = "--stack-trace-limit=7";
  const options = { encoding: "utf8" };
  const output = (...given) => {
    const { stdout, stderr } = spawnSync(...given);
    return stdout.trim() || stderr;
  };
  const run = async () => {
    const wrong = [];
    for (const [name, file] of Object.entries(names)) {
      const all = {
        spawn: [10, output(execPath, [file, "child", "b c"], options)],
        flags: [7, output(execPath, [flag, file, "child", "b c"], options)],
        fork: [10, await message(fork(file, ["child", "b c"]))],
        forkFlags: [7, await message(fork(file, ["child", "b c"], { execArgv: [flag] }))],
      };
      if (process.platform !== "win32") {
        const line = [`"${file}"`, "child", "'b c'"];
        all.shell = [10, output(execPath, line, { ...options, shell: true })];
      }
      for (const [how, [limit, said]] of Object.entries(all)) {
        if (said !== JSON.stringify([["child", "b c"], limit])) wrong.push([name, how, said]);
      }
    }
    console.log(wrong.length === 0 ? "all right" : JSON.stringify(wrong));
  };
  run();
}
"#;
    let module = |names: &str| {
        format!(
            "import {{ fork, spawnSync }} from 'node:child_process';\n\
             import {{ fileURLToPath }} from 'node:url';\n\
             const names = {{ url: fileURLToPath(import.meta.url){names} }};\n{starts}"
        )
    };
    let commonjs = format!(
        "const {{ fork, spawnSync }} = require('node:child_process');\n\
         const names = {{ filename: __filename, main: require.main.filename, argv: process.argv[1] }};\n\
         {starts}"
    );
    let script = format!("import 'dep';\n{}", module(""));
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        ("data.txt", "data"),
        (
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/dep/index.js", "module.exports = 'dep';\n"),
        ("module.mjs", &module(", argv: process.argv[1]")),
        ("commonjs.cjs", &commonjs),
        ("lib/script.mjs", &script),
        (
            "starter.cjs",
            "require('node:child_process').fork(require('node:path').join(__dirname, 'lib/script.mjs'));\n",
        ),
        (
            "worker.mjs",
            "import { pathToFileURL } from 'node:url';\n\
             import { Worker, isMainThread, parentPort } from 'node:worker_threads';\n\
             if (isMainThread) {\n  const own = process.argv[1];\n  \
             new Worker(own).on('message', () => {\n    \
             new Worker(pathToFileURL(own)).on('message', (it) => console.log(it));\n  });\n\
             } else parentPort.postMessage('all right');\n",
        ),
    ];
    for entry in ["module.mjs", "commonjs.cjs", "starter.cjs", "worker.mjs"] {
        for flags in [&[][..], &["--include", "data.txt"], &["--smol"]] {
            assert_compiled_in(
                &unique_test_cache(),
                &format!("{entry} {flags:?}"),
                &files,
                entry,
                flags,
                "all right",
            );
        }
    }
}

/// A path after `node -e <code>` is a word for the code, and leads to the file as it is.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_hands_a_path_to_the_code_it_runs() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "main.js",
            "const { spawnSync } = require('node:child_process');\nconst { join } = require('node:path');\n\
             const code = \"console.log(require('fs').readFileSync(process.argv[1], 'utf8').trim())\";\n\
             const { stdout } = spawnSync(process.execPath, ['-e', code, join(__dirname, 'lib/input.js')]);\n\
             console.log(String(stdout).trim());\n",
        ),
        ("lib/input.js", "require('./other');\n"),
        ("lib/other.js", ""),
    ];
    for flags in [&[][..], &["--smol"]] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("{flags:?}"),
            &files,
            "main.js",
            flags,
            "require('./other');",
        );
    }
}

/// `node --check` and `node --test` run Node, and never the program again. One that holds its
/// Node can check a file, and says that it can't run the tests in one.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_that_checks_or_tests_a_file_does_not_start_again() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        ("data.txt", "data"),
        (
            "main.js",
            r##"const { spawnSync } = require("node:child_process");
const { mkdtempSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { basename, join } = require("node:path");
if (process.env.STARTED) {
  console.log("again");
  process.exit(3);
}
const node = (...args) => {
  const env = { ...process.env, STARTED: "1" };
  return spawnSync(process.execPath, args, { encoding: "utf8", env });
};
const folder = mkdtempSync(join(tmpdir(), "nub-check-"));
const wrong = [];
for (const [name, text, status] of [
  ["right.cjs", "#!/usr/bin/env node\nreturn console.log('ran');\n", 0],
  ["right.mjs", "import './gone.mjs';\nawait console.log('ran');\n", 0],
  ["either.js", "export const ran = console.log('ran');\n", 0],
  ["wrong.cjs", "import 'node:fs';\n", 1],
  ["wrong.mjs", "const = 1;\n", 1],
]) {
  const file = join(folder, name);
  writeFileSync(file, text);
  const checked = node("--check", file);
  if (checked.status !== status || checked.stdout !== "") wrong.push([name, checked]);
}
const missing = join(folder, "missing.js");
for (const [option, says] of [["--check", /Cannot find module '.*missing\.js'/], ["--test", /missing\.js/]]) {
  const ended = node(option, missing);
  if (ended.status !== 1 || !says.test(ended.stdout + ended.stderr)) wrong.push([option, ended]);
}
const own = node("-c", missing);
const isNode = /^node/.test(basename(process.execPath));
if (/^again/.test(own.stdout) === isNode) wrong.push(own);
for (const line of [["-c", process.argv[1]], ["--test", join(folder, "right.cjs")]]) {
  const ended = node(...line);
  if (ended.status === null || /again/.test(ended.stdout)) wrong.push([line, ended]);
}
rmSync(folder, { recursive: true });
console.log(wrong.length === 0 ? "all right" : JSON.stringify(wrong));
"##,
        ),
    ];
    for flags in [&[][..], &["--smol"], &["--include", "data.txt"]] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("{flags:?}"),
            &files,
            "main.js",
            flags,
            "all right",
        );
    }
}

/// A tool that ships as installed and starts its own file again starts the program again, with
/// what the build put into it.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_tool_that_starts_its_own_file_starts_the_program() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "node_modules/tool/package.json",
            r#"{"name":"tool","version":"1.0.0"}"#,
        ),
        (
            "node_modules/tool/bin/cli.js",
            "const { fork, spawnSync } = require('node:child_process');\n\
             const { argv, execPath } = process;\nconst limit = String(Error.stackTraceLimit);\n\
             if (argv[2] === 'child') {\n  if (process.send) process.send(limit);\n  else console.log(limit);\n\
             } else {\n  const { stdout } = spawnSync(execPath, [argv[1], 'child'], { encoding: 'utf8' });\n  \
             fork(__filename, ['child']).on('message', (forked) => {\n    \
             console.log(stdout.trim() === limit, forked === limit);\n  });\n}\n",
        ),
    ];
    for shape in [&[][..], &["--smol"]] {
        let own = [
            "--unbundled",
            "tool",
            "--node-options=--stack-trace-limit=7",
        ];
        assert_compiled_in(
            &unique_test_cache(),
            &format!("{shape:?}"),
            &files,
            "node_modules/tool/bin/cli.js",
            &[&own, shape].concat(),
            "true true",
        );
    }
}

/// A word that a program gives its own executable is an argument of the program, also when the
/// program's file has that name and is in the folder that the child starts in.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_gets_an_argument_that_is_the_name_of_its_file() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        ("data.txt", "data"),
        (
            "main.js",
            r#"const { spawnSync } = require("node:child_process");
const { basename } = require("node:path");
const { execPath, env, argv } = process;
if (env.CHILD) {
  console.log(argv.slice(2).join());
} else {
  const isCompiled = basename(execPath).startsWith("artifact");
  const name = isCompiled ? basename(execPath) : "artifact";
  const wrong = [];
  for (const word of [name, `./${name}`]) {
    // Shells differ in what they do with a path.
    for (const shell of process.platform === "win32" ? [false] : [false, true]) {
      const args = [...(isCompiled ? [] : [argv[1]]), word, "x"];
      const options = { encoding: "utf8", shell, env: { ...env, CHILD: "1" } };
      const { stdout, stderr } = spawnSync(execPath, args, options);
      if (stdout.trim() !== `${word},x`) wrong.push([word, shell, stdout, stderr]);
    }
  }
  console.log(wrong.length === 0 ? "all right" : JSON.stringify(wrong));
}
"#,
        ),
    ];
    for flags in [&[][..], &["--include", "data.txt"], &["--smol"]] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("its name {flags:?}"),
            &files,
            "main.js",
            flags,
            "all right",
        );
    }
}

/// A package that imports whatever it is told to finds what it finds under Node: a dependency
/// of its own, a file of its own, one of the user's. A package that happens to be installed
/// above the binary's cache folder is not among them. `tidy` has such an import too, in a file
/// that the program doesn't use.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_package_imports_by_a_name_it_works_out() {
    let files = [
        (
            "node_modules/loader/package.json",
            r#"{"name":"loader","version":"1.0.0","main":"index.js","dependencies":{"part":"*"}}"#,
        ),
        (
            "node_modules/loader/index.js",
            "const { join } = require('node:path');\nconst { pathToFileURL } = require('node:url');\n\
             exports.load = (name) => import(name);\n\
             exports.own = (name) => import(pathToFileURL(join(__dirname, name)).href);\n\
             exports.needs = async (name) => require(name);\n",
        ),
        ("node_modules/loader/own.mjs", "export default 'own';\n"),
        (
            "node_modules/part/package.json",
            r#"{"name":"part","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/part/index.js", "module.exports = 'part';\n"),
        (
            "node_modules/tidy/package.json",
            r#"{"name":"tidy","version":"1.0.0","exports":"./index.mjs","sideEffects":false}"#,
        ),
        (
            "node_modules/tidy/index.mjs",
            "export { tidy } from './tidy.mjs';\nexport { load } from './load.mjs';\n",
        ),
        (
            "node_modules/tidy/tidy.mjs",
            "export const tidy = 'tidy';\n",
        ),
        (
            "node_modules/tidy/load.mjs",
            "export const load = (name) => import(name);\n",
        ),
        (
            "run-cache/node_modules/stray/package.json",
            r#"{"name":"stray","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "run-cache/node_modules/stray/index.js",
            "module.exports = 'stray';\n",
        ),
        ("config.mjs", "export default 'config';\n"),
        (
            "app.mjs",
            "import { resolve } from 'node:path';\nimport { pathToFileURL } from 'node:url';\n\
             import { load, needs, own } from 'loader';\nimport { tidy } from 'tidy';\n\
             const told = await Promise.allSettled([\n  \
             load('part'), own('own.mjs'), load(pathToFileURL(resolve('config.mjs')).href),\n  \
             load('stray'), needs('part'), needs('stray'),\n]);\n\
             console.log(tidy, ...told.map(({ value, reason }) => reason?.code ?? value.default ?? value));\n",
        ),
    ];
    for flags in [&["--smol"][..], &[]] {
        let said = assert_compiled_in(
            &unique_test_cache(),
            &format!("a name worked out {flags:?}"),
            &files,
            "app.mjs",
            flags,
            "tidy part own config ERR_MODULE_NOT_FOUND part MODULE_NOT_FOUND",
        );
        assert!(said.contains("  loader/index.js:3 import(name)"), "{said}");
        assert!(!said.contains("tidy"), "{said}");
    }
}

/// `nub <file>` runs a program under the project's `nub.jsonc`, and the binary is that
/// program: it resolves by the same conditions and paths, compiles JSX and decorators the
/// same way, imports the same files, and its Node has the same options.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_has_the_settings_of_nub_jsonc() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    for (path, text) in [
        ("package.json", r#"{"type":"module"}"#),
        (
            "nub.jsonc",
            r#"{
  "conditions": ["custom"],
  "tsconfig": "./tsconfig.run.json",
  "jsx": "react",
  "jsxFactory": "h",
  "jsxFragmentFactory": "all",
  "decorators": "legacy",
  "emitDecoratorMetadata": true,
  "loader": { ".rules": "yaml", ".json": "text", ".tpl.js": "text" }, // not a package's files
  "nodeOptions": ["--no-deprecation"],
  "v8Flags": ["--expose-gc"],
}"#,
        ),
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"jsx":"react-jsx"}}"#,
        ),
        (
            "tsconfig.run.json",
            r#"{"compilerOptions":{"paths":{"~/*":["./src/*"]}}}"#,
        ),
        (
            "node_modules/told/package.json",
            r#"{"name":"told","version":"1.0.0","type":"module","exports":{"custom":"./custom.js","default":"./index.js"}}"#,
        ),
        (
            "node_modules/told/custom.js",
            "import it from './it.json' with { type: 'json' };\nimport { name } from './name.tpl.js';\nexport const told = it[name];\n",
        ),
        ("node_modules/told/it.json", r#"{"told":"custom"}"#),
        (
            "node_modules/told/name.tpl.js",
            "export const name = 'told';\n",
        ),
        (
            "node_modules/told/index.js",
            "export const told = 'default';\n",
        ),
        ("src/greet.ts", "export const greet: string = 'hello';\n"),
        ("list.rules", "colors:\n  - red\n"),
        ("list.json", "[1]"),
        (
            "app.tsx",
            "import { told } from 'told';\nimport { greet } from '~/greet';\n\
             import rules from './list.rules';\nimport list from './list.json';\n\
             const h = (type: string, _: unknown, ...inner: string[]) => `${type}(${inner})`;\n\
             const all = 'all';\nconst seen: string[] = [];\n\
             Object.assign(Reflect, {\n  \
             metadata: (key: string, type: Function) => () => void seen.push(key, type.name),\n});\n\
             const field = (target: object, key: string) => void seen.push(typeof target, key);\n\
             class Item {\n  @field name: string = 'item';\n}\n\
             console.log(told, greet, rules.colors[0], <><b>x</b></>, new Item().name, ...seen);\n\
             console.log(typeof list, typeof (globalThis as any).gc, (process as any).noDeprecation);\n",
        ),
    ] {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let expected =
        "custom hello red all(b(x)) item design:type String object name\nstring function true";
    let nub = |args: &[&str]| {
        let mut nub = scratch::nub();
        nub.args(args).current_dir(&work);
        nub.env("XDG_CACHE_HOME", work.join("cache"))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher);
        nub.output().expect("spawn nub")
    };
    let said = |output: &std::process::Output| {
        let out = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
        (
            out.trim().to_string(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let (out, err) = said(&nub(&["app.tsx"]));
    assert_eq!(out, expected, "nub app.tsx\nstderr: {err}");
    for (name, flags) in [("embed", &[][..]), ("smol", &["--smol"])] {
        let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let args = ["compile", "app.tsx", "--target", &runtime.node_target];
        let compiled = nub(&[&args[..], &["--out", &name], flags].concat());
        let (_, err) = said(&compiled);
        assert!(compiled.status.success(), "{name}: compile failed: {err}");
        let mut run = scratch::command(work.join(&name));
        run.current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("run-cache"));
        let (out, err) = said(&run_compiled_artifact_command(run));
        assert_eq!(out, expected, "{name}\nstderr: {err}");
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// A file of a NestJS project imports the types of its decorated parameters by name, beside
/// the classes of the same module. TypeScript compiled to CommonJS finds nothing for a type,
/// and runs. As an ES module the same file doesn't run, and the build says what it needs.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_runs_without_the_types_it_imports_by_name() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let tsconfig = r#"{"compilerOptions":{"module":"commonjs","experimentalDecorators":true,"emitDecoratorMetadata":true}}"#;
    for (path, text) in [
        ("package.json", r#"{"name":"app"}"#),
        ("tsconfig.json", tsconfig),
        ("es/package.json", r#"{"name":"es","type":"module"}"#),
        (
            "seen.ts",
            "export const seen: string[] = [];\n\
             Object.assign(Reflect, {\n  metadata: (key: string, types: any) => () => {\n    \
             if (key === 'design:paramtypes') seen.push(types.map((it: any) => it.name).join());\n  },\n});\n\
             export const read = (..._: any[]) => {};\n",
        ),
        (
            "orders.service.ts",
            "import { seen } from './seen.ts';\n\
             export interface Order {\n  id: string;\n}\n\
             export type Id = string;\n\
             export class Orders {\n  all(): Order[] {\n    return [];\n  }\n}\n\
             export default interface Page {}\n\
             seen.push('service');\n",
        ),
        (
            "types.ts",
            "import { seen } from './seen.ts';\nexport interface Only {}\nexport const other = 1;\nseen.push('types');\n",
        ),
        (
            "list.ts",
            "export { Orders, Order, } from './orders.service.ts';\n",
        ),
        // Nothing else loads the module here.
        (
            "edge.ts",
            "export { Kinds, Order, Pages } from './all.ts';\n",
        ),
        (
            "all.ts",
            "export * from './orders.service.ts';\nexport type * as Kinds from './types.ts';\n\
             export type * from './pages.ts';\n",
        ),
        ("pages.ts", "export class Pages {}\n"),
        (
            "edge-app.ts",
            "import * as edge from './edge.ts';\nimport { seen } from './seen.ts';\nconsole.log(seen.join(), typeof edge);\n",
        ),
        (
            "misspelled.ts",
            "export { Ordre } from './orders.service.ts';\nexport const one = 1;\n",
        ),
        (
            "misspelled-app.ts",
            "import * as all from './misspelled.ts';\nconsole.log(all);\n",
        ),
        (
            "app.ts",
            "import { Only } from './types.ts';\n\
             import Page, {\n  Id as OrderId,\n  Orders,\n} from './orders.service.ts';\n\
             import { Order } from './list.ts';\n\
             import { read, seen } from './seen.ts';\n\
             class Controller {\n  constructor(@read private orders: Orders) {}\n  \
             @read make(@read order: Order | null, @read id: OrderId, @read page: Page, @read only: Only) {\n    \
             return this.orders.all().length;\n  }\n}\n\
             console.log(seen.join(' '), new Controller(new Orders()).make(null, '', {}, {}));\n",
        ),
        (
            "mistake.ts",
            "import { Order, Orders } from './orders.service.ts';\nconsole.log(new Orders(), Order);\n",
        ),
        (
            "es/app.ts",
            "import { Order } from './orders.ts';\n\
             const read = (..._: any[]) => {};\n\
             class Controller {\n  @read make(@read order: Order) {}\n}\n\
             console.log(typeof Controller);\n",
        ),
        (
            "es/orders.ts",
            "export interface Order {}\nexport class Orders {}\n",
        ),
        (
            "es/fixed.ts",
            "import type { Order } from './orders.ts';\n\
             import * as orders from './orders.ts';\n\
             const read = (..._: any[]) => {};\n\
             class Controller {\n  @read make(@read a: Order, @read b: orders.Order) {}\n}\n\
             console.log(typeof Controller);\n",
        ),
    ] {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let nub = |args: &[&str]| {
        let mut nub = scratch::nub();
        nub.args(args).current_dir(&work);
        nub.env("XDG_CACHE_HOME", cache_with_a_node(&runtime))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher);
        let output = nub.output().expect("spawn nub");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
        let (out, err) = (text(&output.stdout), text(&output.stderr));
        (output.status.success(), out.trim().to_string(), err)
    };
    let artifact = format!("artifact{}", std::env::consts::EXE_SUFFIX);
    let compile = |entry: &str| {
        let (built, _, said) = nub(&[
            "compile",
            entry,
            "--smol",
            "--target",
            &runtime.node_target,
            "--out",
            &artifact,
        ]);
        (built, said)
    };
    for (entry, expected) in [
        (
            "app.ts",
            "types service Object,Object,Object,Object Orders 0",
        ),
        ("edge-app.ts", "service object"),
        ("es/fixed.ts", "function"),
    ] {
        let (_, out, err) = nub(&[entry]);
        assert_eq!(out, expected, "nub {entry}\nstderr: {err}");
        let (built, said) = compile(entry);
        assert!(built, "{entry}: compile failed: {said}");
        let mut run = scratch::command(work.join(&artifact));
        run.current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("run-cache"));
        let ran = run_compiled_artifact_command(run);
        let out = String::from_utf8_lossy(&ran.stdout);
        assert_eq!(out.trim(), expected, "{entry}: {ran:?}");
    }
    let advice = "`Order` is only used as a type here. Import it with `import type`, or through a namespace import.";
    for (entry, name, advised) in [
        ("es/app.ts", "Order", true),
        ("mistake.ts", "Order", false),
        ("misspelled-app.ts", "Ordre", false),
    ] {
        let (built, said) = compile(entry);
        let refused = !built && said.contains(&format!("\"{name}\" is not exported by"));
        assert!(refused, "{entry}: {said}");
        assert_eq!(said.contains(advice), advised, "{entry}: {said}");
    }
    assert!(!nub(&["es/app.ts"]).0, "the fixture runs under nub");
    let _ = std::fs::remove_dir_all(&work);
}

/// A worker that ships as a file has no `package.json` that calls it an ES module, as its
/// project has. Node says so, and nobody who runs the program can do anything about it.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_says_nothing_of_a_script_without_a_module_type() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    for (path, text) in [
        ("package.json", r#"{"name":"app","type":"module"}"#),
        (
            "app.js",
            "import { fork } from 'node:child_process';\nimport { join } from 'node:path';\n\
             import { Worker } from 'node:worker_threads';\n\
             const start = (by, file) => new Promise((done) => by(file).once('exit', done));\n\
             await start((file) => new Worker(file), join(import.meta.dirname, 'jobs/worker.js'));\n\
             await start((file) => fork(file), join(import.meta.dirname, 'jobs/child.js'));\n",
        ),
        (
            "jobs/worker.js",
            "import { say } from './say.js';\nsay('worker');\n",
        ),
        (
            "jobs/child.js",
            "import { say } from './say.js';\nsay('child');\n",
        ),
        (
            "jobs/say.js",
            "export const say = (it) => console.log(it);\n",
        ),
    ] {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let artifact = work.join(format!("artifact{}", std::env::consts::EXE_SUFFIX));
    let compiled = scratch::nub()
        .args(["compile", "app.js", "--smol", "--target"])
        .arg(&runtime.node_target)
        .arg("--out")
        .arg(&artifact)
        .current_dir(&work)
        .env("XDG_CACHE_HOME", cache_with_a_node(&runtime))
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    let said = String::from_utf8_lossy(&compiled.stderr);
    assert!(compiled.status.success(), "{said}");
    assert!(
        said.contains("jobs/worker.js"),
        "it ships as a file: {said}"
    );
    let mut run = scratch::command(&artifact);
    run.current_dir(&work)
        .env("XDG_CACHE_HOME", work.join("run-cache"));
    let ran = run_compiled_artifact_command(run);
    let out = String::from_utf8_lossy(&ran.stdout);
    let words: Vec<&str> = out.split_whitespace().collect();
    assert_eq!(words, ["worker", "child"]);
    assert_eq!(String::from_utf8_lossy(&ran.stderr), "");
    let _ = std::fs::remove_dir_all(work);
}

/// Node warns of `Buffer()` where the program calls it, and not where a package does.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_warns_of_its_own_deprecations_only() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let old = "node_modules/old";
    let worker = "import { Worker } from 'node:worker_threads';\nnew Worker(new URL('./old.js', import.meta.url));\n";
    for (path, text) in [
        ("package.json", r#"{"name":"app"}"#),
        (
            &format!("{old}/package.json"),
            r#"{"name":"old","version":"1.0.0","main":"i.js"}"#,
        ),
        (
            &format!("{old}/i.js"),
            "module.exports = () => new Buffer(1).length;\n",
        ),
        ("old.js", "console.log(require('old')());\n"),
        ("worker.mjs", worker),
        (
            "own.js",
            "console.log(require('old')(), new Buffer(2).length);\n",
        ),
    ] {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let artifact = work.join(format!("artifact{}", std::env::consts::EXE_SUFFIX));
    for (entry, expected, warns) in [
        ("old.js", "1", false),
        ("worker.mjs", "1", false),
        ("own.js", "1 2", true),
    ] {
        let node = scratch::command("node")
            .arg(entry)
            .current_dir(&work)
            .output()
            .expect("spawn node");
        let compiled = scratch::nub()
            .args(["compile", entry, "--smol", "--target"])
            .arg(&runtime.node_target)
            .arg("--out")
            .arg(&artifact)
            .current_dir(&work)
            .env("XDG_CACHE_HOME", cache_with_a_node(&runtime))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(compiled.status.success(), "{entry}: {compiled:?}");
        let mut run = scratch::command(&artifact);
        run.current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("run-cache"));
        let ran = run_compiled_artifact_command(run);
        for (of, output) in [("node", &node), ("compiled", &ran)] {
            let out = String::from_utf8_lossy(&output.stdout);
            let err = String::from_utf8_lossy(&output.stderr);
            assert_eq!(out.trim(), expected, "{of} {entry}: {err}");
            assert_eq!(err.contains("DEP0005"), warns, "{of} {entry}: {err}");
        }
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// Everyone who compiles a project gets the same program: only the project's `nub.jsonc`
/// counts. The global file doesn't, and neither does what an outer `nub run` made of both in
/// the folder it was started in.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_has_the_settings_of_its_project_alone() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let built = format!("built{}", std::env::consts::EXE_SUFFIX);
    let target = &runtime.node_target;
    let compile = format!("nub compile main.mjs --smol --target {target} --out {built}");
    let scripts = serde_json::json!({ "scripts": { "build": format!("cd app && {compile}") } });
    let global = r#"{ "conditions": ["global"], "v8Flags": ["--expose-gc"] }"#;
    for (path, text) in [
        ("package.json", scripts.to_string().as_str()),
        ("nub.jsonc", r#"{ "conditions": ["outer"] }"#),
        ("app/nub.jsonc", r#"{ "conditions": ["project"] }"#),
        (
            "app/main.mjs",
            "import told from 'told';\nconsole.log(told, typeof globalThis.gc);\n",
        ),
        ("config/nub/nub.jsonc", global),
        (
            "node_modules/told/package.json",
            r#"{"name":"told","exports":{"global":"./global.js","outer":"./outer.js","project":"./project.js"}}"#,
        ),
        (
            "node_modules/told/global.js",
            "module.exports = 'global';\n",
        ),
        ("node_modules/told/outer.js", "module.exports = 'outer';\n"),
        (
            "node_modules/told/project.js",
            "module.exports = 'project';\n",
        ),
    ] {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let app = work.join("app");
    let nub = scratch::nub_binary();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = [nub.parent().unwrap().to_path_buf()].into_iter();
    let path = std::env::join_paths(dirs.chain(std::env::split_paths(&path))).unwrap();
    let said = |mut command: Command, folder: &Path| {
        command.current_dir(folder);
        command
            .env("PATH", &path)
            .env("XDG_CONFIG_HOME", work.join("config"))
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher);
        let ran = run_compiled_artifact_command(command);
        let err = String::from_utf8_lossy(&ran.stderr);
        assert!(ran.status.success(), "stderr: {err}");
        String::from_utf8_lossy(&ran.stdout).trim().to_string()
    };
    let nub = |args: &str, folder: &Path| {
        let mut nub = scratch::nub();
        nub.args(args.split(' '));
        said(nub, folder)
    };
    assert_eq!(nub("main.mjs", &app), "project function", "nub <file>");
    for (args, folder) in [(&compile["nub ".len()..], &app), ("run build", &work)] {
        let _ = std::fs::remove_file(app.join(&built));
        nub(args, folder);
        let ran = said(scratch::command(app.join(&built)), &app);
        assert_eq!(ran, "project undefined", "nub {args}");
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// A tool compiled from `node_modules` ships as installed when it needs files that a bundle
/// doesn't have, and then runs as it does under Node: as the main module, from its own file.
/// Each of these needs one in another way. `plain` needs none and stays a bundle.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_tool_from_node_modules_finds_what_it_ships() {
    const SHOW: &str = "const { basename } = require('node:path');\n\
        exports.show = (main, file, ...more) => console.log(main, basename(process.argv[1]) === basename(file), ...more);\n";
    let manifest =
        |name: &str, more: &str| format!(r#"{{"name":"{name}","version":"3.2.1"{more}}}"#);
    let deps = r#","dependencies":{"show":"*"}"#;
    let tool = |bin: &'static str, body: &'static str, more: Vec<(&'static str, &'static str)>| {
        (bin, body, more)
    };
    let cases = [
        (
            tool(
                "plain/bin/cli.js",
                "#!/usr/bin/env node\nrequire('show').show(require.main === module, process.argv[1]);\n",
                vec![],
            ),
            deps,
            "true true",
            false,
        ),
        (
            tool(
                "config/bin/cli.js",
                "#!/usr/bin/env node\nimport(require('node:url').pathToFileURL(process.cwd() + '/config.mjs').href).then((config) =>\n  \
                 require('show').show(require.main === module, __filename, config.default, require('../package.json').version));\n",
                vec![],
            ),
            deps,
            "true true config 3.2.1",
            true,
        ),
        (
            tool(
                "module/bin/cli.mjs",
                "import { readFileSync } from 'node:fs';\nimport { show } from 'show';\n\
                 const { version } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));\n\
                 const text = readFileSync(new URL('../text/' + version + '.txt', import.meta.url), 'utf8');\n\
                 show(import.meta.main, import.meta.filename, text);\n",
                vec![("module/text/3.2.1.txt", "text")],
            ),
            deps,
            "true true text",
            true,
        ),
        (
            tool(
                "hidden/bin/cli.cjs",
                "const load = new Function('name', 'return import(name)');\n\
                 load('../lib/late.mjs').then(({ late }) => require('show').show(require.main === module, __filename, late));\n",
                vec![("hidden/lib/late.mjs", "export const late = 'late';\n")],
            ),
            deps,
            "true true late",
            true,
        ),
        (
            tool(
                "table/bin/cli.js",
                "require('../lib/main.js');\n",
                vec![
                    (
                        "table/lib/main.js",
                        "const { readFileSync } = require('node:fs');\nconst { dirname, join } = require('node:path');\n\
                         const own = () => __filename;\nconst libs = new Map([['es5', 'lib.es5.txt']]);\n\
                         const text = readFileSync(join(dirname(own()), libs.get('es5')), 'utf8');\n\
                         require('show').show(require.main.children.length > 0, 'cli.js', text);\n",
                    ),
                    ("table/lib/lib.es5.txt", "es5"),
                ],
            ),
            deps,
            "true true es5",
            true,
        ),
        (
            tool(
                "guard/bin/cli.js",
                "require('late').start('../lib/main.js');\n",
                vec![
                    (
                        "guard/lib/main.js",
                        "exports.run = (main) => require('show').show(main, 'cli.js', require('../package.json').name);\n",
                    ),
                    ("late/package.json", r#"{"name":"late","version":"1.0.0"}"#),
                    (
                        "late/index.js",
                        "const { dirname, join } = require('node:path');\n\
                         exports.start = (file) => {\n  const at = join(dirname(require.main.filename), file);\n  \
                         import(require('node:url').pathToFileURL(at).href).then(({ default: main }) => main.run(true));\n};\n",
                    ),
                ],
            ),
            r#","dependencies":{"show":"*","late":"*"}"#,
            "true true guard",
            true,
        ),
        (
            tool(
                "native/bin/cli.js",
                "const { existsSync } = require('node:fs');\n\
                 require('show').show(require.main === module, __filename, existsSync(require('node:path').join(__dirname, 'cli.js')));\n",
                vec![],
            ),
            r#","gypfile":true,"dependencies":{"show":"*"}"#,
            "true true true",
            true,
        ),
    ];
    for ((bin, body, more), fields, expected, ships) in cases {
        let name = bin.split('/').next().unwrap();
        let at = |path: &str| format!("node_modules/{path}");
        let mut files = vec![
            (at(&format!("{name}/package.json")), manifest(name, fields)),
            (at(bin), body.to_string()),
            (at("show/package.json"), manifest("show", "")),
            (at("show/index.js"), SHOW.to_string()),
            (
                "config.mjs".to_string(),
                "export default 'config';\n".to_string(),
            ),
        ];
        files.extend(
            more.into_iter()
                .map(|(path, text)| (at(path), text.to_string())),
        );
        let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (&**a, &**b)).collect();
        // One that stays a bundle and one that ships, with a Node in them.
        let embeds = ["plain", "config"].contains(&name);
        for flags in [&["--smol"][..], &[]]
            .into_iter()
            .take(1 + usize::from(embeds))
        {
            let said = assert_compiled_in(
                &unique_test_cache(),
                &format!("{name} {flags:?}"),
                &files,
                &at(bin),
                flags,
                expected,
            );
            assert_eq!(said.contains(&format!("  {name} — ")), ships, "{said}");
        }
    }
}

/// The program is `bin/tool.js` of a package that ships as installed. The package has a
/// `tool.mjs` too, which is what the bundle that starts the program is called.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_tool_from_node_modules_can_be_included_too() {
    let files = [
        (
            "node_modules/tool/package.json",
            r#"{"name":"tool","version":"3.2.1"}"#,
        ),
        (
            "node_modules/tool/bin/tool.js",
            "const files = require('node:fs').readdirSync(`${__dirname}/..`).sort().join();\n\
             import('../tool.mjs').then(({ name }) => console.log(name, require('../package.json').version, files));\n",
        ),
        (
            "node_modules/tool/tool.mjs",
            "export const name = 'tool';\n",
        ),
    ];
    for shape in [&["--smol"][..], &[]] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("an included tool {shape:?}"),
            &files,
            "node_modules/tool/bin/tool.js",
            &[shape, &["--unbundled=tool", "--include=node_modules/tool"]].concat(),
            "tool 3.2.1 bin,package.json,tool.mjs",
        );
    }
}

/// The program is in `bin`, and the command it loads in `commands` imports the package that
/// loads it. The package has to be where both look, whether or not `--include` ships it too.
#[cfg(feature = "compile")]
#[test]
fn a_file_that_a_compiled_program_loads_finds_the_packages_it_has() {
    let files = [
        (
            "bin/run.mjs",
            "import core from 'core';\nimport { join } from 'node:path';\n\
             const file = join(import.meta.dirname, '..', 'commands', `${process.argv[2] ?? 'hello'}.mjs`);\n\
             console.log(await core.load(file), core.loaded);\n",
        ),
        (
            "commands/hello.mjs",
            "import core from 'core';\ncore.loaded = 'once';\nexport default 'hello';\n",
        ),
        (
            "node_modules/core/package.json",
            r#"{"name":"core","version":"1.0.0"}"#,
        ),
        (
            "node_modules/core/index.js",
            "const { pathToFileURL } = require('node:url');\n\
             exports.load = async (file) => (await import(pathToFileURL(file).href)).default;\n",
        ),
    ];
    for flags in [
        &["--smol", "--include", "commands"][..],
        &["--include", "commands", "--include", "node_modules/core"],
    ] {
        assert_compiled_in(
            &unique_test_cache(),
            &format!("a command beside the program {flags:?}"),
            &files,
            "bin/run.mjs",
            flags,
            "hello once",
        );
    }
}

/// `orm` loads the driver it is told to. One isn't installed, and the other has no such file.
/// The program runs until it asks for one of them, and then gets the error that Node throws.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_runs_without_what_a_dependency_may_never_load() {
    let files = [
        (
            "app.mjs",
            "import open from 'orm';\nconst tried = [open('memory')];\n\
             for (const driver of ['first', 'second']) {\n  try { open(driver); } catch (error) { tried.push(error.code); }\n}\n\
             tried.push(await open('third').catch((error) => error.code));\nconsole.log(tried.join(' '));\n",
        ),
        (
            "node_modules/orm/package.json",
            r#"{"name":"orm","version":"1.0.0"}"#,
        ),
        (
            "node_modules/orm/index.js",
            "module.exports = (driver) => {\n  switch (driver) {\n    case 'first': return require('driver-a');\n\
             \x20   case 'second': return require('driver-b/lib/pool');\n    case 'third': return import('driver-a');\n\
             \x20   default: return 'open';\n  }\n};\n",
        ),
        (
            "node_modules/driver-b/package.json",
            r#"{"name":"driver-b","version":"1.0.0"}"#,
        ),
        ("node_modules/driver-b/index.js", ""),
    ];
    for flags in [&["--smol"][..], &[]] {
        let said = assert_compiled_in(
            &unique_test_cache(),
            &format!("absent drivers {flags:?}"),
            &files,
            "app.mjs",
            flags,
            "open MODULE_NOT_FOUND MODULE_NOT_FOUND ERR_MODULE_NOT_FOUND",
        );
        let left_out = "  driver-a, driver-b/lib/pool (imported by orm)";
        assert!(said.contains(left_out), "{said}");
    }
}

/// What comes back from `require.resolve("plugin")` is where a package is, so it has to be
/// somewhere. `preset` asks at once, in a file that webpack made of several, and ships with
/// what it asks for. `lazy` asks in a function nobody calls, and `optional` only whether
/// `plugin-c` is there: both stay in the bundle. The program asks for the path of a file and
/// of a manifest.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_finds_a_package_by_the_path_it_asks_for() {
    let files = [
        (
            "app.mjs",
            "import { readFileSync } from 'node:fs';\nimport { createRequire } from 'node:module';\n\
             import { dirname, join } from 'node:path';\nimport load from 'preset';\n\
             import optional from 'optional';\nimport lazy from 'lazy';\n\
             const font = readFileSync(new URL(import.meta.resolve('font/files/a.txt')), 'utf8');\n\
             const require = createRequire(import.meta.url);\n\
             const table = () => dirname(require.resolve('table/package.json'));\n\
             let spare = 'there';\ntry { spare = typeof require.resolve('spare'); } catch { spare = 'gone'; }\n\
             spare === 'string' || console.error('no spare');\n\
             console.log(font, readFileSync(join(table(), 'rows.txt'), 'utf8'), load(), optional, typeof lazy);\n",
        ),
        (
            "node_modules/font/package.json",
            r#"{"name":"font","version":"1.0.0"}"#,
        ),
        ("node_modules/font/files/a.txt", "font"),
        (
            "node_modules/table/package.json",
            r#"{"name":"table","version":"1.0.0"}"#,
        ),
        ("node_modules/table/rows.txt", "rows"),
        (
            "node_modules/preset/package.json",
            r#"{"name":"preset","version":"1.0.0","dependencies":{"plugin-a":"*","plugin-b":"*"}}"#,
        ),
        (
            "node_modules/preset/index.js",
            "(() => {\n  const more = (name) => require.resolve(`plugin-${name}`);\n\
             \x20 const modules = {\n    './src/plugins.js': (module) => {\n\
             \x20     module.exports = [require.resolve('plugin-a'), more('b')];\n    },\n  };\n\
             \x20 const plugins = {};\n  modules['./src/plugins.js'](plugins);\n\
             \x20 module.exports = () => plugins.exports.map((plugin) => require(plugin)).join();\n})();\n",
        ),
        (
            "node_modules/plugin-a/package.json",
            r#"{"name":"plugin-a","version":"1.0.0"}"#,
        ),
        ("node_modules/plugin-a/index.js", "module.exports = 'a';\n"),
        (
            "node_modules/plugin-b/package.json",
            r#"{"name":"plugin-b","version":"1.0.0"}"#,
        ),
        ("node_modules/plugin-b/index.js", "module.exports = 'b';\n"),
        (
            "node_modules/plugin-c/package.json",
            r#"{"name":"plugin-c","version":"1.0.0"}"#,
        ),
        ("node_modules/plugin-c/index.js", "module.exports = 'c';\n"),
        (
            "node_modules/optional/package.json",
            r#"{"name":"optional","version":"1.0.0"}"#,
        ),
        (
            "node_modules/optional/index.js",
            "let found = 'none';\ntry {\n  require.resolve('plugin-c');\n  found = require('plugin-c');\n} catch {}\n\
             try { require.resolve('spare'); } catch {}\nmodule.exports = found;\n",
        ),
        (
            "node_modules/spare/package.json",
            r#"{"name":"spare","version":"1.0.0"}"#,
        ),
        ("node_modules/spare/index.js", ""),
        (
            "node_modules/lazy/package.json",
            r#"{"name":"lazy","version":"1.0.0"}"#,
        ),
        (
            "node_modules/lazy/index.js",
            "module.exports = () => require.resolve('plugin-c');\n",
        ),
    ];
    for flags in [&["--smol"][..], &[]] {
        let said = assert_compiled_in(
            &unique_test_cache(),
            &format!("a path asked for {flags:?}"),
            &files,
            "app.mjs",
            flags,
            "font rows a,b c function",
        );
        for ships in ["font", "table", "preset"] {
            assert!(said.contains(&format!("  {ships} — ")), "{said}");
        }
        for stays in ["lazy", "optional", "plugin-c", "spare"] {
            assert!(!said.contains(&format!("  {stays} — ")), "{said}");
        }
        for unfound in [
            "  app.mjs:11 require.resolve('spare') (--unbundled spare)",
            "  lazy/index.js:1 require.resolve('plugin-c') (--unbundled lazy)",
            "  optional/index.js:6 require.resolve('spare') (--unbundled optional)",
        ] {
            assert!(said.contains(unfound), "{unfound} in {said}");
        }
        assert_eq!(said.matches("--unbundled ").count(), 3, "{said}");
    }
}

/// `langs` looks its files up by a name it builds, so the bundler can't follow it and the
/// package has to ship as files. `views` builds a name that says nothing about whose file it
/// is, and stays in the bundle. `umd` names its file, to a `require` it is handed, and
/// `kinds` to a function of its own.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_package_loads_its_own_files_by_a_name_it_builds() {
    let langs = "exports.load = (name) => {\n  const file = './lang-' + name;\n  \
         delete require.cache[require.resolve(file)];\n  return require(file);\n};\n";
    let files = [
        (
            "node_modules/langs/package.json",
            r#"{"name":"langs","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/langs/index.js", langs),
        (
            "node_modules/langs/lang-en.js",
            "module.exports = 'hello';\n",
        ),
        (
            "node_modules/views/package.json",
            r#"{"name":"views","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/views/index.js",
            "module.exports = (engine) => engine ? require(engine) : 'no engine';\n",
        ),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","main":"index.js","dependencies":{"langs":"*","umd":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "module.exports = () => require('langs').load('en') + require('umd').part;\n",
        ),
        (
            "node_modules/umd/package.json",
            r#"{"name":"umd","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/umd/index.js",
            "(function (factory) {\n  factory(require, exports);\n})(function (require, exports) {\n  \
             exports.part = require('./part');\n});\n",
        ),
        ("node_modules/umd/part.js", "module.exports = ' part';\n"),
        (
            "node_modules/kinds/package.json",
            r#"{"name":"kinds","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/kinds/index.js",
            "const load = (name) => { try { return require(name); } catch { return undefined; } };\n\
             module.exports = (kind) => load(`./all/${kind}`) || load(kind) || 'none';\n",
        ),
        ("node_modules/kinds/all/big.js", "module.exports = 'big';\n"),
        (
            "bundled.mjs",
            "import langs from 'langs';\nimport views from 'views';\nimport umd from 'umd';\n\
             import kinds from 'kinds';\n\
             console.log(langs.load('en') + umd.part, views(), kinds('big'), kinds('small'));\n",
        ),
        (
            "closure.mjs",
            "import host from 'host';\nconsole.log(host());\n",
        ),
    ];
    for (entry, flags, expected) in [
        ("bundled.mjs", &[][..], "hello part no engine big none"),
        ("closure.mjs", &["--unbundled", "host"], "hello part"),
    ] {
        assert_compiled_prints_what_node_prints(entry, &files, entry, flags, expected);
    }
}

/// A name that starts with a package and one of its folders is computed like one that starts
/// with a folder of the program. Where the package has `exports`, those decide which of its
/// files have a name, and which file a name is for an `import()` and for a `require`.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_loads_files_of_a_package_by_a_name_it_computes() {
    let day =
        |name: &str| format!("module.exports = '{name}';\nrequire('days').known.push('{name}');\n");
    let (fr, de, es) = (day("fr"), day("de"), day("es"));
    let files = [
        (
            "node_modules/days/package.json",
            r#"{"name":"days","version":"1.0.0"}"#,
        ),
        ("node_modules/days/index.js", "exports.known = [];\n"),
        ("node_modules/days/locale/fr.js", &fr),
        ("node_modules/days/locale/de.js", &de),
        ("node_modules/days/locale/es.js", &es),
        ("node_modules/days/locale/es.d.ts", "export {};\n"),
        (
            "node_modules/@acme/kit/package.json",
            r#"{"name":"@acme/kit","version":"1.0.0","exports":{"./parts/*":{"types":"./types/*.d.ts","import":"./dist/*.mjs","require":"./dist/*.cjs"},"./parts/secret":null,"./parts/one":"./only.cjs"}}"#,
        ),
        ("node_modules/@acme/kit/types/a.d.ts", "export {};\n"),
        ("node_modules/@acme/kit/types/gone.d.ts", "export {};\n"),
        (
            "node_modules/@acme/kit/dist/a.mjs",
            "export default 'imported a';\n",
        ),
        (
            "node_modules/@acme/kit/dist/a.cjs",
            "module.exports = 'required a';\n",
        ),
        (
            "node_modules/@acme/kit/dist/deep/b.cjs",
            "module.exports = 'required b';\n",
        ),
        (
            "node_modules/@acme/kit/dist/secret.cjs",
            "module.exports = 'secret';\n",
        ),
        (
            "node_modules/@acme/kit/only.cjs",
            "module.exports = 'only';\n",
        ),
        (
            "ask.cjs",
            "exports.day = (name) => require('days/locale/' + name);\n\
             exports.kit = (name) => require(`@acme/kit/parts/${name}`);\n",
        ),
        (
            "main.mjs",
            "import days from 'days';\nimport ask from './ask.cjs';\n\
             const day = (name) => import(`days/locale/${name}.js`).then((it) => it.default);\n\
             const kit = (name) => import(`@acme/kit/parts/${name}`).then((it) => it.default);\n\
             const said = [];\n\
             for (const [load, name] of [\n  \
             [ask.day, 'fr'], [ask.day, 'de.js'], [day, 'es'], [ask.day, 'xx'], [day, 'xx'],\n  \
             [ask.kit, 'a'], [ask.kit, 'deep/b'], [ask.kit, 'one'], [ask.kit, 'secret'], [ask.kit, 'a.cjs'],\n  \
             [kit, 'a'], [kit, 'one'], [kit, 'deep/b'],\n\
             ]) {\n  try { said.push(await load(name)); } catch { said.push('none'); }\n}\n\
             console.log([...said, ...days.known].join());\n",
        ),
    ];
    for flags in [
        &[][..],
        &["--unbundled", "days", "--unbundled", "@acme/kit"],
    ] {
        assert_compiled_prints_what_node_prints(
            &format!("package names {flags:?}"),
            &files,
            "main.mjs",
            flags,
            "fr,de,es,none,none,required a,required b,only,none,none,imported a,only,none,fr,de,es",
        );
    }
}

/// A CommonJS module can call its `require` by another name: a variable, or what a function
/// returns. `styles` goes on without `sizes` when it can't load it, so a program that lacks it
/// says something else and no error.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_package_loads_what_it_asks_for_through_another_name_for_require() {
    let files = [
        (
            "node_modules/styles/package.json",
            r#"{"name":"styles","version":"1.0.0"}"#,
        ),
        (
            "node_modules/styles/index.js",
            "const load = getRequire();\nfunction getRequire() { return require; }\n\
             const again = () => require;\nconst own = require;\n\
             const asks = [() => load('sizes'), () => again()('sizes'), () => own('sizes'), () => load('./lib/unit')];\n\
             exports.sizes = () => asks.map((ask) => { try { return ask(); } catch { return 'default'; } });\n",
        ),
        (
            "node_modules/styles/lib/unit.js",
            "module.exports = 'px';\n",
        ),
        (
            "node_modules/sizes/package.json",
            r#"{"name":"sizes","version":"1.0.0"}"#,
        ),
        ("node_modules/sizes/index.js", "module.exports = 'big';\n"),
        (
            "main.mjs",
            "import { sizes } from 'styles';\nconsole.log(sizes().join());\n",
        ),
    ];
    assert_compiled_prints_what_node_prints(
        "another name for require",
        &files,
        "main.mjs",
        &[],
        "big,big,big,px",
    );
}

/// One file that can't be bundled, among those a `require` could load, keeps all of them out.
/// In a package that ships as files instead, and the program's own table is not lost over it.
/// In the program itself the build says so, and the flag it names puts them where the call
/// looks.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_is_told_which_files_its_require_will_not_find() {
    let files = [
        (
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"1.0.0"}"#,
        ),
        (
            "node_modules/dep/index.js",
            "module.exports = (name) => require('./parts/' + name);\n",
        ),
        ("node_modules/dep/parts/a.js", "module.exports = 'part';\n"),
        ("node_modules/dep/parts/bad.js", "module.exports = ;\n"),
        (
            "src/routes.cjs",
            "module.exports = (name) => require('./routes/' + name);\n",
        ),
        ("src/routes/home.js", "module.exports = 'home';\n"),
        (
            "src/core/load.cjs",
            "\nmodule.exports = (name) => require('../plugins/' + name);\n",
        ),
        ("src/plugins/ok.js", "module.exports = 'ok';\n"),
        (
            "src/plugins/bad.js",
            "module.exports = require('not-installed');\n",
        ),
        (
            "src/beside.mjs",
            "import dep from 'dep';\nimport route from './routes.cjs';\n\
             console.log(dep('a'), route('home'));\n",
        ),
        (
            "src/unasked.mjs",
            "import load from './core/load.cjs';\nconsole.log(typeof load);\n",
        ),
        (
            "src/asked.mjs",
            "import load from './core/load.cjs';\nconsole.log(load('ok'));\n",
        ),
        (
            "src/part.cjs",
            "module.exports = (name) => require('dep/parts/' + name);\n",
        ),
        (
            "src/part.mjs",
            "import part from './part.cjs';\nconsole.log(process.argv[2] ? part(process.argv[2]) : 'unasked');\n",
        ),
        (
            "src/part-asked.mjs",
            "import part from './part.cjs';\nconsole.log(part('a'));\n",
        ),
        (
            "load.cjs",
            "module.exports = (name) => require('./part-' + name);\n",
        ),
        (
            "part-bad.js",
            "module.exports = require('not-installed');\n",
        ),
        (
            "project.mjs",
            "import load from './load.cjs';\nconsole.log(typeof load);\n",
        ),
    ];
    let folder = [
        "src/core/load.cjs:2 ",
        "not-installed",
        "--include src/plugins",
    ];
    let package = ["src/part.cjs:1 ", "parts/bad.js", "--unbundled dep"];
    let project = [
        " load.cjs:1 loads files from ., ",
        "not-installed",
        "--include .\n",
    ];
    for (entry, flags, expected, warns) in [
        ("src/beside.mjs", &[][..], "part home", None),
        ("src/unasked.mjs", &[], "function", Some(folder)),
        ("project.mjs", &[], "function", Some(project)),
        ("src/asked.mjs", &["--include", "src/plugins"], "ok", None),
        ("src/part.mjs", &[], "unasked", Some(package)),
        ("src/part-asked.mjs", &["--unbundled", "dep"], "part", None),
    ] {
        let said = assert_compiled_prints_what_node_prints(entry, &files, entry, flags, expected);
        for part in folder.iter().chain(&package).chain(&project) {
            let expected = warns.is_some_and(|warning| warning.contains(part));
            assert_eq!(said.contains(part), expected, "{entry}, {part}: {said}");
        }
    }
}

/// A module that a program requires by its path on disk is the one it already has: what the
/// entry puts in `state` is there. A second copy from the file would have a state of its own,
/// and no packages beside it.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_has_one_copy_of_a_module_that_it_requires_by_its_path() {
    let files = [
        (
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"1.0.0"}"#,
        ),
        ("node_modules/dep/index.js", "module.exports = 'dep';\n"),
        (
            "index.js",
            "require('./lib/state').count = 5;\n\
             for (const name of ['guarded', 'forms', 'listed', 'nested', 'passed', 'dotted', 'chosen', 'unset', 'asked', 'resolved', 'again'])\n\
             \x20 console.log(name, require('./lib/' + name));\n",
        ),
        ("lib/state.js", "module.exports = { count: 0 };\n"),
        (
            "lib/guarded.js",
            "const path = require('path');\nlet state;\n\
             try { state = require(path.join(__dirname, 'state')); }\n\
             catch { state = require('./state'); }\n\
             module.exports = state.count;\n",
        ),
        (
            "lib/forms.js",
            "const path = require('path');\nconst lib = path.join(__dirname, '..', 'lib');\n\
             module.exports = [\n\
             \x20 require(__dirname + '/state.js'),\n\
             \x20 require(`${__dirname}/state`),\n\
             \x20 require(path.resolve(__dirname, '../lib/state')),\n\
             \x20 require(path.join(lib, 'state')),\n\
             ].map((state) => state.count).join('');\n",
        ),
        (
            "lib/listed.js",
            "const fs = require('fs');\nconst path = require('path');\n\
             const routes = path.join(__dirname, '..', 'routes');\n\
             const load = (file) => require(path.join(routes, file));\n\
             module.exports = fs.readdirSync(routes).sort().map(load).join();\n",
        ),
        (
            "lib/nested.js",
            "const path = require('path');\n\
             const load = (name) => require(path.join(__dirname, '..', 'routes', name));\n\
             module.exports = ['admin', 'admin/users', path.join('admin', 'users.js')].map(load).join();\n",
        ),
        // One name is written in a call, and the others aren't.
        (
            "lib/passed.js",
            "const path = require('path');\n\
             const routes = path.join(__dirname, '..', 'routes');\n\
             const load = (name) => require(path.join(routes, name));\n\
             const nested = (name) => require(path.join(routes, name));\n\
             module.exports = [\n\
             \x20 load('home'), ...['admin', 'user.js'].map(load),\n\
             \x20 nested('admin/users'), ...['admin', 'home'].map(nested),\n\
             ].join();\n",
        ),
        // Not every dot in a name starts its extension.
        (
            "lib/dotted.js",
            "const path = require('path');\n\
             const load = (name) => require(path.join(__dirname, '../models', name));\n\
             const one = (name) => require(`../models/${name}.model`);\n\
             module.exports = [load('pet.model'), load(`${'shop'}.model`), one('pet')].join();\n",
        ),
        (
            "models/pet.model.js",
            "module.exports = 'pet ' + require('../lib/state').count;\n",
        ),
        (
            "models/shop.model/index.js",
            "module.exports = 'shop ' + require('../../lib/state').count;\n",
        ),
        (
            "routes/admin/index.js",
            "module.exports = 'admin ' + require('../../lib/state').count;\n",
        ),
        (
            "routes/admin/users.js",
            "module.exports = 'users ' + require('../../lib/state').count;\n",
        ),
        (
            "routes/home.js",
            "module.exports = 'home ' + require('../lib/state').count;\n",
        ),
        (
            "routes/user.js",
            "module.exports = require('dep') + ' ' + require('../lib/state').count;\n",
        ),
        (
            "lib/chosen.js",
            "const path = require('path');\n\
             const name = process.env.NUB_TEST_NO_SUCH_VARIABLE || 'main';\n\
             const load = (folder, name) => require(path.join(folder, name));\n\
             module.exports = [\n\
             \x20 require(path.join(__dirname, '..', 'config', `${name}.js`)),\n\
             \x20 load(path.join(__dirname, '../routes'), 'home'),\n\
             ].join();\n",
        ),
        (
            "config/main.js",
            "module.exports = 'main ' + require('../lib/state').count;\n",
        ),
        // Nothing is asked for here, so nothing is loaded.
        (
            "lib/unset.js",
            "const path = require('path');\nlet found = 'nothing';\n\
             const file = process.env.NUB_TEST_NO_SUCH_VARIABLE && path.join(__dirname, 'state');\n\
             try { found = require(file); } catch {}\n\
             try { found = require(process.env.NUB_TEST_NO_SUCH_VARIABLE && `${__dirname}/state`); } catch {}\n\
             const other = require(process.env.NUB_TEST_NO_SUCH_VARIABLE && file || path.join(__dirname, 'state'));\n\
             module.exports = `${found} ${other.count}`;\n",
        ),
        (
            "lib/asked.js",
            "const { existsSync } = require('fs');\nconst path = require('path');\n\
             const file = path.join(__dirname, '..', 'extra', 'more.js');\n\
             module.exports = existsSync(file) ? require(file) : 'nothing';\n",
        ),
        (
            "extra/more.js",
            "module.exports = 'more ' + require('../lib/state').count;\n",
        ),
        // `require.resolve` looks for the file, whatever becomes of the path.
        (
            "lib/resolved.js",
            "const path = require('path');\nconst root = path.join(__dirname, '..');\n\
             const own = require('module').createRequire(__filename);\n\
             const fixed = path.join(root, 'fixed');\n\
             const load = (name) => require(require.resolve(path.join(fixed, name)));\n\
             const one = require.resolve(path.join(root, 'one', 'x'));\nlet extra = 'none';\n\
             try { extra = path.basename(require.resolve(path.join(root, 'extras', 'y'))); } catch {}\n\
             try { extra += require.resolve(path.join(root, 'extras', 'z')); } catch {}\n\
             const name = process.env.NUB_TEST_NO_SUCH_VARIABLE || 'x';\n\
             module.exports = [\n\
             \x20 require(require.resolve(path.join(__dirname, '..', 'line', 'x'))),\n\
             \x20 path.basename(one), require(one),\n\
             \x20 load('x'), load('deep'),\n\
             \x20 require(require.resolve(path.join(root, 'folder'))),\n\
             \x20 require(require.resolve(path.join(root, 'computed', name))),\n\
             \x20 require(own.resolve(path.join(root, 'made', 'x'))), extra,\n\
             ].join();\n",
        ),
        (
            "line/x.js",
            "module.exports = 'line ' + require('../lib/state').count;\n",
        ),
        (
            "one/x.js",
            "module.exports = 'one ' + require('../lib/state').count;\n",
        ),
        (
            "fixed/x.js",
            "module.exports = 'fixed ' + require('../lib/state').count;\n",
        ),
        (
            "fixed/deep/index.js",
            "module.exports = 'deep ' + require('../../lib/state').count;\n",
        ),
        (
            "folder/index.js",
            "module.exports = 'folder ' + require('../lib/state').count;\n",
        ),
        (
            "computed/x.js",
            "module.exports = 'computed ' + require('../lib/state').count;\n",
        ),
        (
            "made/x.js",
            "module.exports = 'made ' + require('../lib/state').count;\n",
        ),
        ("extras/y.js", "module.exports = {};\n"),
        (
            "es/resolved.mjs",
            "import { createRequire } from 'node:module';\n\
             import { basename, dirname, join } from 'node:path';\n\
             import { fileURLToPath } from 'node:url';\nimport state from '../lib/state.js';\n\
             state.count = 5;\nconst here = dirname(fileURLToPath(import.meta.url));\n\
             const file = createRequire(import.meta.url).resolve(join(here, 'only/x'));\n\
             console.log(basename(file), createRequire(import.meta.url)(file));\n",
        ),
        (
            "es/only/x.js",
            "module.exports = 'es ' + require('../../lib/state').count;\n",
        ),
        // What is taken out of the cache is read again.
        (
            "lib/again.js",
            "const file = require('path').join(__dirname, '../fresh/one.js');\n\
             const first = require(file);\ndelete require.cache[require.resolve(file)];\n\
             module.exports = first === require(file);\n",
        ),
        ("fresh/one.js", "module.exports = {};\n"),
        (
            "es/index.mjs",
            "import state from '../lib/state.js';\nimport load from './load.mjs';\n\
             state.count = 5;\nconsole.log(load('home'), load('user.js'));\n",
        ),
        (
            "es/load.mjs",
            "import { createRequire } from 'node:module';\n\
             import { dirname, join } from 'node:path';\n\
             import { fileURLToPath } from 'node:url';\n\
             const require = createRequire(import.meta.url);\n\
             const here = dirname(fileURLToPath(import.meta.url));\n\
             export default (name) =>\n\
             \x20 `${require(join(here, '../lib/state')).count} ${require(join(here, '../routes', name))}`;\n",
        ),
    ];
    let expected = "guarded 5\nforms 5555\nlisted admin 5,home 5,dep 5\n\
                    nested admin 5,users 5,users 5\n\
                    passed home 5,admin 5,dep 5,users 5,admin 5,home 5\n\
                    dotted pet 5,shop 5,pet 5\n\
                    chosen main 5,home 5\nunset nothing 5\nasked more 5\n\
                    resolved line 5,x.js,one 5,fixed 5,deep 5,folder 5,computed 5,made 5,y.js\nagain false";
    for (entry, flags, expected) in [
        ("index.js", &["--smol"][..], expected),
        ("es/index.mjs", &[], "5 home 5 5 dep 5"),
        ("es/resolved.mjs", &[], "x.js es 5"),
    ] {
        let said = assert_compiled_in(&unique_test_cache(), entry, &files, entry, flags, expected);
        for part in ["load twice", "don't find", "not run them", "state.js"] {
            assert!(!said.contains(part), "{entry}, {part}: {said}");
        }
    }
}

/// `require(path.join(__dirname, name))` can lead to anything there, so `--include` tells
/// what it does lead to. That has one copy as well.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_has_one_copy_of_what_is_included_beside_its_loader() {
    let files = [
        (
            "index.js",
            "require('./state').count = 5;\nconsole.log(require('./models').join());\n",
        ),
        ("state.js", "module.exports = { count: 0 };\n"),
        (
            "models/index.js",
            "const fs = require('fs');\nconst path = require('path');\n\
             const names = fs.readdirSync(__dirname).filter((name) => name !== 'index.js').sort();\n\
             module.exports = names.map((name) => require(path.join(__dirname, name)));\n\
             for (const name of ['pet', 'shop'])\n\
             \x20 module.exports.push(require(path.join(__dirname, name, 'routes.js')));\n",
        ),
        (
            "models/user.js",
            "module.exports = 'user ' + require('../state').count;\n",
        ),
        ("models/pet/package.json", r#"{"main":"lib/pet.js"}"#),
        (
            "models/pet/lib/pet.js",
            "module.exports = 'pet ' + require('../../../state').count;\n",
        ),
        (
            "models/pet/routes.js",
            "module.exports = 'pets ' + require('../../state').count;\n",
        ),
        (
            "models/shop/index.js",
            "module.exports = 'shop ' + require('../../state').count;\n",
        ),
        (
            "models/shop/routes.js",
            "module.exports = 'shops ' + require('../../state').count;\n",
        ),
    ];
    let expected = "pet 5,shop 5,user 5,pets 5,shops 5";
    let flags = ["--smol", "--include", "models"];
    assert_compiled_in(
        &unique_test_cache(),
        "included",
        &files,
        "index.js",
        &flags,
        expected,
    );
}

/// The files a program requires by their place run from there when one of them can't be
/// bundled, and the build tells which of its modules that loads again.
#[cfg(feature = "compile")]
#[test]
fn a_compile_tells_which_modules_load_twice() {
    let files = [
        (
            "index.js",
            "require('./lib/state').count = 5;\nconsole.log(require('./lib/load')('ok'));\n",
        ),
        ("lib/state.js", "module.exports = { count: 0 };\n"),
        (
            "lib/load.js",
            "const path = require('path');\n\n\
             module.exports = (name) => require(path.join(__dirname, '../routes', name));\n\
             module.exports.first = (name) => require(`${__dirname}/../routes/${name}`);\n",
        ),
        (
            "routes/ok.js",
            "module.exports = typeof require('../lib/state');\n",
        ),
        (
            "routes/bad.js",
            "module.exports = require('not-installed');\n",
        ),
    ];
    let said = assert_compiled_prints_what_node_prints("twice", &files, "index.js", &[], "object");
    for part in [
        "note: lib/load.js:3 and 1 more load files by their path. They run as the files they are",
        "Could not resolve 'not-installed' in routes/bad.js",
        "load twice",
        "lib/state.js (by routes/ok.js)",
    ] {
        assert_eq!(said.matches(part).count(), 1, "{part}: {said}");
    }
}

/// A password can sit in any file of a folder that a name is computed in, so the build tells
/// what it takes. It has told of `plugins`, which ships as well, and the rest was asked for by
/// name or is a package's.
#[cfg(feature = "compile")]
#[test]
fn a_compile_lists_the_files_that_a_computed_name_brings_in() {
    let files = [
        (
            "src/index.js",
            "const fs = require('fs');\nconst path = require('path');\n\
             const env = process.env.STAGE_OF_TEST || 'dev';\n\
             const fixed = (name) => require(path.join(__dirname, 'fixed', name));\n\
             const plugins = path.join(__dirname, '../plugins');\n\
             const { job, lang } = require(path.join(__dirname, '../config', env));\n\
             const said = [require('./jobs/' + job), fixed('one'), fixed('two.js')];\n\
             for (const file of fs.readdirSync(plugins)) said.push(require(path.join(plugins, file)));\n\
             said.push(require('words/langs/' + lang));\n\
             import(`./langs/${lang}.json`, { with: { type: 'json' } })\n  \
             .then((it) => import(`./stages/${env}.js`).then((stage) =>\n    \
             console.log(said.join(), it.default.hi, stage.default)));\n",
        ),
        (
            "config/dev.js",
            "module.exports = { job: 'pad/left', lang: 'de' };\n",
        ),
        ("config/local.js", "exports.password = 'hunter2';\n"),
        ("src/jobs/pad/left.js", "module.exports = 'left';\n"),
        ("src/jobs/pad/index.js", "module.exports = 'pad';\n"),
        ("src/jobs/trim/package.json", r#"{"main":"lib/trim"}"#),
        ("src/jobs/trim/lib/trim.js", "module.exports = 'trim';\n"),
        ("src/langs/de.json", r#"{"hi":"hallo"}"#),
        ("src/langs/en.json", r#"{"hi":"hello"}"#),
        // The first has the name that the second is imported by where it's alone.
        ("src/stages/dev.js", "module.exports = 'js';\n"),
        ("src/stages/dev.ts", "module.exports = 'not this one';\n"),
        ("src/stages/live.ts", "module.exports = 'live';\n"),
        ("src/fixed/one.js", "module.exports = 1;\n"),
        ("src/fixed/two.js", "module.exports = 2;\n"),
        ("plugins/p.js", "module.exports = 'p';\n"),
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        (
            "node_modules/words/package.json",
            r#"{"name":"words","version":"1.0.0"}"#,
        ),
        (
            "node_modules/words/langs/de.js",
            "module.exports = 'Wort';\n",
        ),
    ];
    let said = assert_compiled_prints_what_node_prints(
        "listed",
        &files,
        "src/index.js",
        &[],
        "left,1,2,p,Wort hallo js",
    );
    let size = |folder: &str| -> usize {
        let within = files.iter().filter(|(name, _)| name.starts_with(folder));
        within.map(|(_, text)| text.len()).sum()
    };
    // Besides the scripts, `./jobs/` + name leads to the `package.json` in there.
    let (config, jobs, langs) = (size("config/"), size("src/jobs/"), size("src/langs/"));
    let stages = size("src/stages/dev.js") + size("src/stages/live.ts");
    let list = format!(
        "note: bundling 10 files that a computed name can load, {} B:\n  \
         config/*  2 files, {config} B\n  src/jobs/*  4 files, {jobs} B\n  \
         src/langs/*.json  2 files, {langs} B\n  src/stages/*.js  2 files, {stages} B\n",
        config + jobs + langs + stages
    );
    assert!(said.contains(&list), "{list}\n{said}");
    assert_eq!(said.matches("plugins/").count(), 1, "{said}");
    for part in ["fixed", "words"] {
        assert!(!said.contains(part), "{part}: {said}");
    }
}

/// `words` reads a file it ships, and which kind of file that is makes no difference.
/// `site` tells where it is, for the program to serve its files from. `rules` also imports
/// what it is told to, which a bundle can't hold, and a package that ships as files can.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_package_finds_the_files_it_ships() {
    let files = [
        (
            "node_modules/words/package.json",
            r#"{"name":"words","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/words/index.js",
            "const { readFileSync } = require('fs');\nconst { join } = require('path');\n\
             module.exports = () => JSON.parse(readFileSync(join(__dirname, 'words.json')))[0];\n",
        ),
        ("node_modules/words/words.json", r#"["hello"]"#),
        (
            "node_modules/site/package.json",
            r#"{"name":"site","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/site/index.js", "module.exports = 'site';\n"),
        (
            "node_modules/site/location.js",
            "module.exports = require('path').resolve(__dirname);\n",
        ),
        ("node_modules/site/style.css", "p {}\n"),
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","main":"index.js","dependencies":{"words":"*"}}"#,
        ),
        (
            "node_modules/host/index.js",
            "module.exports = () => require('words')();\n",
        ),
        (
            "node_modules/rules/package.json",
            r#"{"name":"rules","version":"1.0.0"}"#,
        ),
        (
            "node_modules/rules/index.js",
            "const { join } = require('path');\nexports.load = (name) =>\n  \
             import(name.replace('own:', 'data:text/javascript,'));\n\
             exports.all = () => require('fs').readdirSync(join(__dirname, 'all')).join();\n",
        ),
        ("node_modules/rules/all/semi.js", "module.exports = 1;\n"),
        (
            "imports.mjs",
            "import rules from 'rules';\nconst own = await rules.load('own:export default 1');\n\
             console.log(rules.all(), own.default);\n",
        ),
        (
            "reads.mjs",
            "import words from 'words';\nconsole.log(words());\n",
        ),
        (
            "tells.mjs",
            "import { readFileSync } from 'node:fs';\nimport site from 'site/location.js';\n\
             console.log(readFileSync(`${site}/style.css`, 'utf8').trim());\n",
        ),
        (
            "closure.mjs",
            "import host from 'host';\nconsole.log(host());\n",
        ),
    ];
    for (entry, flags, expected) in [
        ("reads.mjs", &[][..], "hello"),
        ("tells.mjs", &[], "p {}"),
        ("imports.mjs", &[], "semi.js 1"),
        ("closure.mjs", &["--unbundled", "host"], "hello"),
    ] {
        assert_compiled_prints_what_node_prints(entry, &files, entry, flags, expected);
    }
}

/// The entry is in a folder beside `lib`, so a package the bundle can't hold is laid out where
/// only the entry's folder leads to, and a file in `lib` only where its own folder does.
#[cfg(feature = "compile")]
#[test]
fn a_module_beside_the_entrys_folder_finds_its_files_and_its_packages() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "node_modules/words/package.json",
            r#"{"name":"words","version":"1.0.0"}"#,
        ),
        (
            "node_modules/words/index.js",
            "const { join } = require('path');\nmodule.exports = (name) =>\n  \
             require('fs').readFileSync(join(__dirname, 'lists', name), 'utf8').trim();\n",
        ),
        ("node_modules/words/lists/en.txt", "hello\n"),
        ("lib/text/a.txt", "text\n"),
        (
            "lib/find.mjs",
            "import { readFileSync } from 'node:fs';\nimport { createRequire } from 'node:module';\n\
             const load = createRequire(import.meta.url);\n\
             const text = readFileSync(new URL(`./text/${process.argv[2] ?? 'a'}.txt`, import.meta.url), 'utf8');\n\
             export default [load('words')('en.txt'), text.trim()].join(' ');\n",
        ),
        (
            "src/app.mjs",
            "import found from '../lib/find.mjs';\nconsole.log(found);\n",
        ),
    ];
    assert_compiled_prints_what_node_prints("beside", &files, "src/app.mjs", &[], "hello text");
}

/// A package climbs from the program's folder to its `package.json`. The program carries one
/// when it unpacks files, and says how to add it when it unpacks none.
#[cfg(feature = "compile")]
#[test]
fn a_program_unpacks_for_a_package_that_looks_for_its_package_json() {
    let reason = "a package looks for its package.json";
    let note = "looks for the program's package.json when it runs.";
    let program = (
        "package.json",
        r#"{"name":"tool","version":"4.5.6","private":true}"#,
    );
    let said = assert_compiled_prints_what_node_prints(
        "climbs",
        &[
            program,
            (
                "src/app.cjs",
                "const { name, version } = require('closest')(__dirname);\n\
                 console.log(name, version);\n",
            ),
            (
                "node_modules/closest/package.json",
                r#"{"name":"closest","version":"1.0.0"}"#,
            ),
            (
                "node_modules/closest/index.js",
                "const { dirname, join } = require('path');\n\
                 module.exports = (dir) => {\n  \
                   const file = join(dir, 'package.json');\n  \
                   const found = require('fs').existsSync(file);\n  \
                   return found ? JSON.parse(require('fs').readFileSync(file)) : module.exports(dirname(dir));\n\
                 };\n",
            ),
        ],
        "src/app.cjs",
        &[],
        "tool 4.5.6",
    );
    assert!(said.contains(reason) && !said.contains(note), "{said}");

    // One that looks into `node_modules` mostly wants the file of another package.
    let said = assert_compiled_prints_what_node_prints(
        "looks into node_modules",
        &[
            program,
            (
                "src/app.cjs",
                "console.log(require('has')('left-pad') ? 'there' : 'missing');\n",
            ),
            (
                "node_modules/has/package.json",
                r#"{"name":"has","version":"1.0.0"}"#,
            ),
            (
                "node_modules/has/index.js",
                "const { join } = require('path');\n\
                 module.exports = (name) =>\n  \
                   require('fs').existsSync(join(process.cwd(), 'node_modules', name, 'package.json'));\n",
            ),
        ],
        "src/app.cjs",
        &[],
        "missing",
    );
    assert!(
        !said.contains(reason)
            && said.contains(&format!("note: has {note}"))
            && said.contains("To add it: --include package.json\n"),
        "{said}"
    );
}

/// `parts` and `src/load.cjs` each lead to a file that can't be bundled, so the bundle is made
/// three times, and a failure after the last is no reason to speak. `words` looks for a file of
/// its own too, but ships with it.
#[cfg(feature = "compile")]
#[test]
fn a_compile_names_the_programs_own_search_once_and_only_when_it_builds() {
    let files = [
        (
            "node_modules/parts/package.json",
            r#"{"name":"parts","version":"1.0.0"}"#,
        ),
        (
            "node_modules/parts/index.js",
            "module.exports = (name) => require('./parts/' + name);\n",
        ),
        (
            "node_modules/parts/parts/a.js",
            "module.exports = 'part';\n",
        ),
        ("node_modules/parts/parts/bad.js", "module.exports = ;\n"),
        (
            "node_modules/words/package.json",
            r#"{"name":"words","version":"1.0.0"}"#,
        ),
        (
            "node_modules/words/index.js",
            "const { join } = require('path');\nmodule.exports = (name) =>\n  \
             require('fs').readFileSync(join(__dirname, 'lists', name), 'utf8').trim();\n",
        ),
        ("node_modules/words/lists/en.txt", "hello\n"),
        (
            "src/load.cjs",
            "module.exports = (name) => require('./plugins/' + name);\n",
        ),
        (
            "src/plugins/bad.js",
            "module.exports = require('not-installed');\n",
        ),
        (
            "src/find.cjs",
            "const { join } = require('path');\nmodule.exports = (name) =>\n  \
             { try { return require('fs').readFileSync(join(__dirname, name)); } catch { return false; } };\n",
        ),
        (
            "src/app.mjs",
            "import parts from 'parts';\nimport words from 'words';\nimport load from './load.cjs';\n\
             import find from './find.cjs';\n\
             console.log(parts('a'), words('en.txt'), typeof load, find('gone'));\n",
        ),
    ];
    let expected = "part hello function false";
    let said =
        assert_compiled_prints_what_node_prints("note", &files, "src/app.mjs", &[], expected);
    let note = "finds a file from its own folder";
    assert_eq!(said.matches(note).count(), 1, "{said}");
    assert!(said.contains(&format!("src/find.cjs:3 {note}")), "{said}");
    assert_eq!(
        said.matches("src/load.cjs:1 loads files").count(),
        1,
        "{said}"
    );

    let work = unique_test_cache();
    for (path, text) in files {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let runtime = compile_test_runtime();
    let refused = scratch::nub()
        .args(["compile", "--smol", "--target", &runtime.node_target])
        .args(["--unbundled", "nowhere", "--out", "app", "src/app.mjs"])
        .current_dir(&work)
        .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
        .output()
        .expect("spawn nub compile");
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains("nowhere"),
        "{said}"
    );
    assert!(
        !said.contains(note) && !said.contains("loads files"),
        "{said}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// `host` ships unbundled. It lists `driver` only as an optional peer, and doesn't list the
/// client that was generated for it at all. `orm` is bundled, in the program or for `host`,
/// and is told which driver to load, so nothing in the source leads to it.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_holds_what_its_packages_load_without_a_dependency_on_it() {
    let files = [
        (
            "node_modules/host/package.json",
            r#"{"name":"host","version":"1.0.0","main":"index.js","dependencies":{"orm":"*"},"peerDependenciesMeta":{"driver":{"optional":true}}}"#,
        ),
        (
            "node_modules/host/index.js",
            "exports.load = () => require('driver');\n\
             exports.client = () => require('.host/client/default');\n\
             exports.orm = () => require('orm')('default');\n",
        ),
        (
            "node_modules/.host/client/package.json",
            r#"{"name":".host/client","main":"default.js"}"#,
        ),
        (
            "node_modules/.host/client/default.js",
            "module.exports = 'generated';\n",
        ),
        (
            "node_modules/orm/package.json",
            r#"{"name":"orm","version":"1.0.0","main":"index.js","peerDependenciesMeta":{"driver":{"optional":true}}}"#,
        ),
        (
            "node_modules/orm/index.js",
            "const drivers = { default: 'driver' };\n\
             module.exports = (name) => require(drivers[name]);\n",
        ),
        (
            "node_modules/driver/package.json",
            r#"{"name":"driver","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/driver/index.js",
            "module.exports = 'driver';\n",
        ),
        (
            "peer.mjs",
            "import host from 'host';\nconsole.log(host.load());\n",
        ),
        (
            "generated.mjs",
            "import host from 'host';\nconsole.log(host.client());\n",
        ),
        (
            "picked.mjs",
            "import orm from 'orm';\nconsole.log(orm('default'));\n",
        ),
        (
            "picked-for-host.mjs",
            "import host from 'host';\nconsole.log(host.orm());\n",
        ),
    ];
    let host = &["--unbundled", "host"][..];
    for (entry, flags, expected) in [
        ("peer.mjs", host, "driver"),
        ("generated.mjs", host, "generated"),
        ("picked.mjs", &[][..], "driver"),
        ("picked-for-host.mjs", host, "driver"),
    ] {
        assert_compiled_prints_what_node_prints(entry, &files, entry, flags, expected);
    }
}

/// `server` is bundled and loads whatever engine it is told to. The program depends on
/// `engine`, imports it nowhere and says its name, once itself and once in a file it
/// bundles, and once in a list it loads itself. `broken` can't ship: its addon is no addon.
/// Its name is there for another reason, so the build may not fail over it. `typescript` is a
/// name that only the modules Nub adds say. What loads the engine can ship as files too:
/// `server` when it is told to, and `importer` because it imports what it is given.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_holds_a_dependency_it_only_names() {
    let files = [
        (
            "package.json",
            r#"{"name":"app","dependencies":{"server":"*","engine":"*","broken":"*","typescript":"*"}}"#,
        ),
        (
            "node_modules/server/package.json",
            r#"{"name":"server","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/server/index.js",
            "exports.render = (engine) => require(engine).render('page');\n",
        ),
        (
            "node_modules/importer/package.json",
            r#"{"name":"importer","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/importer/index.js",
            "exports.load = (name) => import(name);\n",
        ),
        (
            "node_modules/engine/package.json",
            r#"{"name":"engine","version":"1.0.0","main":"index.js","dependencies":{"part":"*"}}"#,
        ),
        (
            "node_modules/engine/index.js",
            "exports.render = (what) => `${what} by ${require('part')}`;\n",
        ),
        (
            "node_modules/part/package.json",
            r#"{"name":"part","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/part/index.js", "module.exports = 'part';\n"),
        (
            "node_modules/broken/package.json",
            r#"{"name":"broken","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/broken/index.js",
            "module.exports = require('./broken.node');\n",
        ),
        ("node_modules/broken/broken.node", "no addon\n"),
        (
            "node_modules/typescript/package.json",
            r#"{"name":"typescript","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/typescript/index.js",
            "module.exports = 'typescript';\n",
        ),
        (
            "named.mjs",
            "import server from 'server';\nconsole.log(server.render('engine'));\n",
        ),
        ("settings.mjs", "export default { view: 'engine' };\n"),
        (
            "set.mjs",
            "import server from 'server';\n\
             import settings from './settings.mjs';\n\
             console.log(server.render(settings.view));\n",
        ),
        (
            "list.cjs",
            "console.log(['engine', 'server'].map((name) => Object.keys(require(name))).join());\n",
        ),
        (
            "word.mjs",
            "import server from 'server';\n\
             const state = Date.now() ? 'fine' : 'broken';\n\
             console.log(typeof server.render, state);\n",
        ),
        (
            "imported.mjs",
            "import importer from 'importer';\n\
             console.log((await importer.load('engine')).render('page'));\n",
        ),
        (
            "part.mjs",
            "import part from 'part';\nconsole.log(part, ['engine'].length);\n",
        ),
    ];
    let named = "engine — your program names it and imports it nowhere";
    let as_files = &["--unbundled", "server"][..];
    for (entry, flags, expected, ships) in [
        ("named.mjs", &[][..], "page by part", true),
        ("named.mjs", as_files, "page by part", true),
        ("imported.mjs", &[], "page by part", true),
        ("set.mjs", &[], "page by part", true),
        ("list.cjs", &[], "render,render", true),
        ("word.mjs", &[], "function fine", false),
        ("word.mjs", as_files, "function fine", false),
        ("part.mjs", &["--unbundled", "part"], "part 1", false),
    ] {
        let said = assert_compiled_prints_what_node_prints(entry, &files, entry, flags, expected);
        assert_eq!(said.contains(named), ships, "{entry}: {said}");
        assert!(!said.contains("typescript"), "{entry}: {said}");
        assert!(!said.contains("broken"), "{entry}: {said}");
    }
}

/// TypeScript that is compiled to CommonJS has a `require` for each `import`, and asks what
/// comes back for a name. An `import` that Node links stops at a name its scan of the package
/// doesn't find, such as those of `loop` and any interface, and takes the whole package for
/// its default. `loop` ships as files because `reader`, which does too, loads it as well.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_requires_what_typescript_makes_a_require_of() {
    let manifest = |name: &str| format!(r#"{{"name":"{name}","version":"1.0.0","main":"i.js"}}"#);
    let [reader_json, loop_json, typed_json] = ["reader", "loop", "typed"].map(manifest);
    let files = [
        (
            "package.json",
            r#"{"name":"app","dependencies":{"es":"1","loop":"1","reader":"1","typed":"1"}}"#,
        ),
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"module":"commonjs","esModuleInterop":true,"experimentalDecorators":true,"emitDecoratorMetadata":true}}"#,
        ),
        ("node_modules/reader/package.json", &reader_json),
        (
            "node_modules/reader/i.js",
            "exports.same = (it) => it === require('loop').get;\n",
        ),
        ("node_modules/loop/package.json", &loop_json),
        (
            "node_modules/loop/i.js",
            "console.log('loop');\nconst all = (module.exports = {});\n\
             for (const name of ['get', 'set']) all[name] = () => name;\n",
        ),
        ("node_modules/typed/package.json", &typed_json),
        (
            "node_modules/typed/i.js",
            "console.log('typed');\nexports.__esModule = true;\n\
             exports.default = class Main {};\nexports.Client = class Client {};\n",
        ),
        (
            "node_modules/es/package.json",
            r#"{"name":"es","version":"1.0.0","type":"module","exports":"./i.js"}"#,
        ),
        (
            "node_modules/es/i.js",
            "console.log('es');\nexport default class Def {}\nexport const es = 1;\n",
        ),
        ("own.ts", "console.log('own');\nexport const own = 1;\n"),
        (
            "barrel.ts",
            "export * from 'loop';\nexport { get as got } from 'loop';\nexport { default as Main } from 'typed';\n",
        ),
        (
            "app.ts",
            "import { own } from './own.ts';\nimport 'typed';\nimport { get } from 'loop';\n\
             import Def, { es } from 'es';\nimport Main, { Client, Options } from 'typed';\n\
             import * as all from 'loop';\nimport {\n  IncomingHttpHeaders as Headers, // no value\n  STATUS_CODES,\n  Server,\n} from 'http';\nimport { same } from 'reader';\n\
             import { got, set, Main as Again } from './barrel.ts';\n\
             let types: string[] = [];\n\
             Object.assign(Reflect, {\n  metadata: (_: string, it: any) => () => { types = it.map((one: any) => one.name); },\n});\n\
             const read = (..._: any[]) => {};\n\
             class App {\n  constructor(@read client: Client, @read options: Options, @read headers: Headers, @read server: Server) {}\n}\n\
             console.log(own, get(), same(get), Def.name, es, Main.name, all.set(), got(), set(), Again === Main, STATUS_CODES[200]);\n\
             console.log(typeof App, ...types);\n\
             import('typed').then((it) => console.log(it.default === Main));\n",
        ),
    ];
    let flags = ["reader", "typed", "es"].map(|name| ["--unbundled", name]);
    let expected = "own\ntyped\nloop\nes\n1 get true Def 1 Main set get set true OK\nfunction Client Object Object Server\ntrue";
    assert_compiled_prints_what_node_prints("types", &files, "app.ts", &flags.concat(), expected);
}

/// A function that is given a module's `require` calls it later, with names it is told. In
/// `utils` it also takes the place of `require`, as in every package made with
/// `lazy-cache`. The names of `other.cjs` are no modules, and a `require` that a function
/// declares is that function's.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_loads_what_a_function_with_its_require_is_told_to() {
    let files = [
        ("package.json", r#"{"name":"app"}"#),
        (
            "node_modules/lazy/package.json",
            r#"{"name":"lazy","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/lazy/index.js",
            "module.exports = (load) => function proxy(name, alias) {\n\
             const get = () => load(name);\n\
             Object.defineProperty(proxy, alias || name, { get, configurable: true });\n\
             return get;\n};\n",
        ),
        (
            "node_modules/one/package.json",
            r#"{"name":"one","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/one/index.js", "module.exports = 'one';\n"),
        (
            "node_modules/two/package.json",
            r#"{"name":"two","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/two/index.js", "module.exports = 'two';\n"),
        (
            "node_modules/utils/package.json",
            r#"{"name":"utils","version":"1.0.0","main":"index.js"}"#,
        ),
        (
            "node_modules/utils/index.js",
            "'use strict';\n\
             var utils = require('lazy')(require);\n\
             var fn = require;\n\
             require = utils;\n\
             require('one', 'first');\n\
             require('./own', 'own');\n\
             require('path');\n\
             require = fn;\n\
             utils.direct = require('two');\n\
             try { require('gone'); } catch (error) { utils.gone = error.code; }\n\
             utils.kept = fn('one');\n\
             module.exports = utils;\n",
        ),
        ("node_modules/utils/own.js", "exports.own = 'own';\n"),
        (
            "node_modules/asker/package.json",
            r#"{"name":"asker","version":"1.0.0","main":"index.js","dependencies":{"lazy":"*","one":"*"}}"#,
        ),
        (
            "node_modules/asker/index.js",
            "const lazy = require('lazy')(require);\nmodule.exports = lazy('one');\n",
        ),
        (
            "asker.mjs",
            "import one from 'asker';\nconsole.log(one());\n",
        ),
        (
            "package.mjs",
            "import utils from 'utils';\n\
             console.log(utils.first, utils.own.own, utils.direct, utils.kept, utils.path.sep.length, utils.gone);\n",
        ),
        (
            "lazy.cjs",
            "const lazy = require('lazy')(require);\n\
             const one = lazy('one');\n\
             console.log(one(), require('lazy')(require)('./two.cjs')());\n",
        ),
        ("two.cjs", "module.exports = require('two');\n"),
        (
            "line.cjs",
            "function start() { require = require('lazy')(require); return require('two', 'it'); }\n\
             console.log(start()(), require.it, typeof require);\n",
        ),
        (
            "other.cjs",
            "const say = ((load) => (word) => word + typeof load)(require);\n\
             const own = (require, name) => { require = (it) => it; return require(name); };\n\
             console.log(say('no module '), own(null, 'three'));\n",
        ),
    ];
    for (entry, expected) in [
        ("package.mjs", "one own two one 1 MODULE_NOT_FOUND"),
        ("lazy.cjs", "one two"),
        ("line.cjs", "two two function"),
        ("other.cjs", "no module function three"),
    ] {
        assert_compiled_prints_what_node_prints(entry, &files, entry, &[], expected);
    }
    let as_files = &["--unbundled", "one"];
    assert_compiled_prints_what_node_prints(
        "beside",
        &files,
        "package.mjs",
        as_files,
        "one own two one 1 MODULE_NOT_FOUND",
    );
    // A package that ships as files finds what it asks for in this way among them.
    let as_files = &["--unbundled", "asker"];
    let asked =
        assert_compiled_prints_what_node_prints("files", &files, "asker.mjs", as_files, "one");
    assert!(asked.contains("asker — "), "{asked}");
}

/// A pino transport is named by a string and resolved by pino at run time, so no
/// import reaches it and the bundle alone ships without it. The stand-in `pino`
/// resolves a target the way the real one does, `createRequire(caller)` from the
/// calling module, and is left unbundled by name, like the real one. Each
/// transport prints its own version, so every case also says WHICH copy loaded.
///
/// The caller's location is the point: pino resolves from where the calling code
/// runs in the binary. Bundled code runs from the root, so a target a bundled
/// dependency resolved to a nested install has to move there; an unbundled
/// package keeps its layout, so a target it names stays on its own lookup path.
#[cfg(feature = "compile")]
#[test]
fn a_transport_named_only_as_a_string_ships_with_the_binary() {
    let runtime = compile_test_runtime();
    let pkg = |name: &str, version: &str, deps: &str, body: &str| {
        (
            format!(
                r#"{{"name":"{name}","version":"{version}","main":"index.js","dependencies":{{{deps}}}}}"#
            ),
            body.to_string(),
        )
    };
    let pino = pkg(
        "pino",
        "1.0.0",
        "",
        "const { createRequire } = require(\"node:module\");\n\
         module.exports = (opts, caller) =>\n\
         \x20 require(createRequire(caller).resolve(opts.transport.target))();\n",
    );
    let transport = |version: &str| {
        pkg(
            "fake-transport",
            version,
            "",
            &format!("module.exports = () => \"transport {version}\";\n"),
        )
    };
    // A dependency that calls pino itself, so its code is bundled or not by the
    // flag alone.
    let caller = |name: &str, deps: &str| {
        pkg(
            name,
            "1.0.0",
            deps,
            "const pino = require(\"pino\");\n\
             module.exports = () => pino({ transport: { target: \"fake-transport\" } }, __filename);\n",
        )
    };
    let literal = "import pino from \"pino\";\n\
                   console.log(pino({ transport: { target: \"fake-transport\" } }, import.meta.url));\n";
    // Name, packages under node_modules, entry source, flags, and either the
    // artifact's stdout or the refusal the build must print.
    type Case = (
        &'static str,
        Vec<(&'static str, (String, String))>,
        String,
        &'static [&'static str],
        Result<&'static str, &'static str>,
    );
    let cases: Vec<Case> = vec![
        (
            "--unbundled",
            vec![
                ("pino", pino.clone()),
                ("fake-transport", transport("1.0.0")),
            ],
            "import pino from \"pino\";\n\
             const target = [\"fake\", \"transport\"].join(\"-\");\n\
             console.log(pino({ transport: { target } }, import.meta.url));\n"
                .to_string(),
            &["--unbundled", "fake-transport"],
            Ok("transport 1.0.0"),
        ),
        (
            "a literal target",
            vec![
                ("pino", pino.clone()),
                ("fake-transport", transport("1.0.0")),
            ],
            literal.to_string(),
            &[],
            Ok("transport 1.0.0"),
        ),
        (
            "a bundled dependency's nested install",
            vec![
                ("pino", pino.clone()),
                (
                    "holder",
                    caller("holder", r#""pino":"*","fake-transport":"2.0.0""#),
                ),
                ("holder/node_modules/fake-transport", transport("2.0.0")),
            ],
            "import holder from \"holder\";\nconsole.log(holder());\n".to_string(),
            &[],
            Ok("transport 2.0.0"),
        ),
        (
            "bundled callers that resolve two installs",
            vec![
                ("pino", pino.clone()),
                ("fake-transport", transport("1.0.0")),
                (
                    "holder",
                    caller("holder", r#""pino":"*","fake-transport":"2.0.0""#),
                ),
                ("holder/node_modules/fake-transport", transport("2.0.0")),
            ],
            format!("import holder from \"holder\";\n{literal}console.log(holder());\n"),
            &[],
            Err("two different installs"),
        ),
        // One version with other code, which only the files can tell apart: a local or
        // tarball install shares a manifest as readily as any other two.
        (
            "bundled callers that resolve one version with other code",
            vec![
                ("pino", pino.clone()),
                ("fake-transport", transport("1.0.0")),
                (
                    "holder",
                    caller("holder", r#""pino":"*","fake-transport":"1.0.0""#),
                ),
                (
                    "holder/node_modules/fake-transport",
                    pkg(
                        "fake-transport",
                        "1.0.0",
                        "",
                        "module.exports = () => \"other code\";\n",
                    ),
                ),
            ],
            format!("import holder from \"holder\";\n{literal}console.log(holder());\n"),
            &[],
            Err("two different installs"),
        ),
        (
            "bundled callers that resolve byte-identical copies",
            vec![
                ("pino", pino.clone()),
                ("fake-transport", transport("1.0.0")),
                (
                    "holder",
                    caller("holder", r#""pino":"*","fake-transport":"1.0.0""#),
                ),
                ("holder/node_modules/fake-transport", transport("1.0.0")),
            ],
            format!("import holder from \"holder\";\n{literal}console.log(holder());\n"),
            &[],
            Ok("transport 1.0.0\ntransport 1.0.0"),
        ),
        (
            "pino shipped inside an unbundled wrapper",
            vec![
                ("pino", pino.clone()),
                ("fake-transport", transport("1.0.0")),
                (
                    "logger",
                    pkg(
                        "logger",
                        "1.0.0",
                        r#""pino":"*""#,
                        "module.exports = require(\"pino\");\n",
                    ),
                ),
            ],
            "import logger from \"logger\";\n\
             console.log(logger({ transport: { target: \"fake-transport\" } }, import.meta.url));\n"
                .to_string(),
            &["--unbundled", "logger"],
            Ok("transport 1.0.0"),
        ),
        (
            "an unbundled package's own target",
            vec![
                ("pino", pino.clone()),
                ("fake-transport", transport("1.0.0")),
                // Handed pino rather than depending on it: pino's computed
                // require would otherwise make this closure ship whole, which
                // carries the transport by accident.
                (
                    "logger",
                    pkg(
                        "logger",
                        "1.0.0",
                        r#""fake-transport":"3.0.0""#,
                        "module.exports = (pino) =>\n\
                         \x20 pino({ transport: { target: \"fake-transport\" } }, __filename);\n",
                    ),
                ),
                ("logger/node_modules/fake-transport", transport("3.0.0")),
            ],
            "import pino from \"pino\";\nimport logger from \"logger\";\nconsole.log(logger(pino));\n"
                .to_string(),
            &["--unbundled", "logger"],
            Ok("transport 3.0.0"),
        ),
        (
            "a closure stub of the transport",
            vec![
                ("pino", pino.clone()),
                // The logger requires a subpath, so its closure stubs the
                // transport with that subpath alone — not the root pino loads.
                (
                    "logger",
                    pkg(
                        "logger",
                        "1.0.0",
                        r#""fake-transport":"4.0.0""#,
                        "const helper = require(\"fake-transport/helper\");\n\
                         module.exports = (pino) =>\n\
                         \x20 helper() + \" \" + pino({ transport: { target: \"fake-transport\" } }, __filename);\n",
                    ),
                ),
                ("fake-transport", transport("4.0.0")),
                (
                    "fake-transport/helper.js",
                    (String::new(), "module.exports = () => \"helper\";\n".to_string()),
                ),
            ],
            "import pino from \"pino\";\nimport logger from \"logger\";\nconsole.log(logger(pino));\n"
                .to_string(),
            &["--unbundled", "logger"],
            Ok("helper transport 4.0.0"),
        ),
        (
            "two transports whose closures collide",
            vec![
                ("pino", pino.clone()),
                // pino-pretty is unbundled by name, so a-transport's closure
                // ships its top-level copy as files — at the very path the
                // holder's nested copy needs.
                (
                    "a-transport",
                    pkg(
                        "a-transport",
                        "1.0.0",
                        r#""pino-pretty":"1.0.0""#,
                        "module.exports = () => \"a-transport\";\n",
                    ),
                ),
                (
                    "pino-pretty",
                    pkg("pino-pretty", "1.0.0", "", "module.exports = () => \"pretty 1.0.0\";\n"),
                ),
                (
                    "holder",
                    pkg(
                        "holder",
                        "1.0.0",
                        r#""pino":"*","pino-pretty":"2.0.0""#,
                        "const pino = require(\"pino\");\n\
                         module.exports = () => pino({ transport: { target: \"pino-pretty\" } }, __filename);\n",
                    ),
                ),
                (
                    "holder/node_modules/pino-pretty",
                    pkg("pino-pretty", "2.0.0", "", "module.exports = () => \"pretty 2.0.0\";\n"),
                ),
            ],
            "import pino from \"pino\";\nimport holder from \"holder\";\n\
             console.log(pino({ transport: { target: \"a-transport\" } }, import.meta.url), holder());\n"
                .to_string(),
            &[],
            Err("two different packages would occupy node_modules/pino-pretty"),
        ),
    ];
    for (case, packages, entry_source, flags, expected) in cases {
        let work = unique_test_cache();
        let modules = work.join("node_modules");
        for (at, (manifest, body)) in packages {
            // No manifest: a lone file inside a package written above.
            if manifest.is_empty() {
                std::fs::write(modules.join(at), body).unwrap();
                continue;
            }
            let dir = modules.join(at);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), manifest).unwrap();
            std::fs::write(dir.join("index.js"), body).unwrap();
        }
        let entry = work.join("app.mjs");
        std::fs::write(&entry, entry_source).unwrap();
        let artifact = work.join("app");
        let compiled = scratch::nub()
            .args(["compile", "--smol", "--target", &runtime.node_target])
            .args(flags)
            .arg("--out")
            .arg(&artifact)
            .arg(&entry)
            .current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        let compile_stderr = String::from_utf8_lossy(&compiled.stderr).into_owned();
        let expected_stdout = match expected {
            Err(refusal) => {
                let _ = std::fs::remove_dir_all(&work);
                assert!(
                    !compiled.status.success() && compile_stderr.contains(refusal),
                    "{case}: the build must be refused with {refusal:?}: {compile_stderr}"
                );
                continue;
            }
            Ok(stdout) => stdout,
        };
        assert!(
            compiled.status.success(),
            "{case}: compile failed: {compile_stderr}"
        );
        // Hidden, so nothing the artifact loads can come from the source tree.
        std::fs::remove_dir_all(&modules).unwrap();
        let mut run = scratch::command(&artifact);
        run.current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("run-cache"));
        let ran = run_compiled_artifact_command(run);
        let _ = std::fs::remove_dir_all(&work);
        assert!(
            ran.status.success() && String::from_utf8_lossy(&ran.stdout).trim() == expected_stdout,
            "{case}: the artifact must print {expected_stdout:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
    }
}

#[cfg(feature = "compile")]
fn compiled_json_string_array(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .expect("compiled topology result field must be an array")
        .iter()
        .map(|item| {
            item.as_str()
                .expect("compiled topology argv item must be a string")
                .to_owned()
        })
        .collect()
}

#[cfg(feature = "compile")]
fn assert_compiled_bootstrap_first_once(args: &[String], bootstrap: &str, context: &str) {
    assert_eq!(
        args.first().map(String::as_str),
        Some(bootstrap),
        "{context} must expose the fixed-root bootstrap first: {args:?}"
    );
    assert_eq!(
        args.iter().filter(|arg| arg.as_str() == bootstrap).count(),
        1,
        "{context} must expose the fixed-root bootstrap exactly once: {args:?}"
    );
}

#[cfg(feature = "compile")]
fn assert_called_by_name(value: &str, artifact: &str, context: &str) {
    // Windows has no channel for a name, so the value is the path of the Node.
    if cfg!(windows) {
        let name = value.rsplit(['/', '\\']).next().unwrap_or(value);
        assert!(name.eq_ignore_ascii_case("node.exe"), "{context}: {value}");
    } else {
        assert_compile_path_eq(value, artifact, context);
    }
}

#[cfg(feature = "compile")]
fn assert_compile_path_eq(actual: &str, expected: &str, context: &str) {
    // Windows serves the same file under several spellings at once: the verbatim
    // `\\?\` prefix, either separator, either case, and — the one that bit here —
    // an 8.3 short name, so a runner reports `C:\Users\RUNNER~1\...` where the test
    // built `...\runneradmin\...`. Canonicalizing the deepest ancestor that still
    // exists resolves short names and verbatim together; the artifact itself is
    // already deleted by this point, so canonicalizing the full path cannot work.
    #[cfg(windows)]
    let normalize = |value: &str| {
        let raw = std::path::Path::new(value);
        let mut tail = Vec::new();
        let mut probe = raw;
        let resolved = loop {
            if let Ok(real) = std::fs::canonicalize(probe) {
                break Some(real);
            }
            match (probe.parent(), probe.file_name()) {
                (Some(parent), Some(name)) => {
                    tail.push(name.to_os_string());
                    probe = parent;
                }
                _ => break None,
            }
        };
        let joined = match resolved {
            Some(mut real) => {
                for name in tail.iter().rev() {
                    real.push(name);
                }
                real.to_string_lossy().into_owned()
            }
            None => value.to_owned(),
        };
        joined
            .strip_prefix(r"\\?\")
            .unwrap_or(&joined)
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    #[cfg(not(windows))]
    let normalize = str::to_owned;
    assert_eq!(
        normalize(actual),
        normalize(expected),
        "{context}: actual={actual:?} expected={expected:?}"
    );
}

/// A second spelling of the host Node at a path of its own, so a fork told to use
/// it can be told apart from one that fell back to the default.
///
/// A hard link or a copy, never a symlink: Node reports its resolved path as
/// `process.execPath`, so through a symlink the explicit case would report the
/// original and assert nothing. A Node linked against a shared `libnode` (Homebrew
/// builds one) loads it from `@loader_path/../lib`, or `$ORIGIN/../lib` on Linux,
/// which a copy anywhere else loses. A hard link fails the same way on most runs:
/// dyld takes `@loader_path` from whichever of the file's names the kernel hands
/// back, which is rarely the original. So the alias gets a `bin/` of its
/// own beside a `lib` link to the original's, and loads from either name.
#[cfg(feature = "compile")]
fn make_compile_test_node_alias(source: &Path, work: &Path) -> PathBuf {
    let root = work.join("explicit-node");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("create the explicit fork Node's bin dir");
    #[cfg(unix)]
    {
        let lib = source
            .parent()
            .and_then(Path::parent)
            .map(|prefix| prefix.join("lib"));
        if let Some(lib) = lib.filter(|lib| lib.is_dir()) {
            std::os::unix::fs::symlink(&lib, root.join("lib"))
                .expect("link the explicit fork Node's lib dir");
        }
    }
    let destination = bin.join(format!("explicit-node{}", std::env::consts::EXE_SUFFIX));
    if std::fs::hard_link(source, &destination).is_ok() {
        return destination;
    }
    nub_core::test_support::copy_executable(source, &destination);
    destination
}

/// Every compiled program removes from the cache what no program has started from for
/// 30 days. One that has been running for longer still needs its files.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_program_keeps_its_files_while_it_runs() {
    use nub_core::unpacked;
    use std::io::Write;

    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let cache = work.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    // The launcher passes over a cache that others can write to, which a permissive
    // umask makes this one.
    #[cfg(unix)]
    for dir in [&work, &cache] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let started = work.join("started");
    for (name, source) in [
        ("table.txt", "the table"),
        ("late.ts", "export const late = \"late module\";"),
        ("worker.ts", "postMessage(\"worker ran\");"),
        (
            "server.ts",
            r#"import { once } from "node:events";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

writeFileSync(process.argv[2], "");
await once(process.stdin, "data");
console.log(readFileSync(join(import.meta.dirname, "table.txt"), "utf8"));
console.log((await import("./late.ts")).late);
const worker = new Worker(new URL("./worker.ts", import.meta.url));
worker.onmessage = ({ data }) => {
  console.log(data);
  process.exit(0);
};
"#,
        ),
        ("other.ts", "console.log(\"other\");"),
    ] {
        std::fs::write(work.join(name), source).unwrap();
    }
    let compile = |name: &str| {
        let artifact = work.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        let output = scratch::nub()
            .args(["compile", "--smol", "--target", &runtime.node_target])
            // A file on disk is what makes a program unpack anything.
            .args(["--include", "table.txt", "--out"])
            .arg(&artifact)
            .arg(work.join(format!("{name}.ts")))
            .current_dir(&work)
            .env("XDG_CACHE_HOME", work.join("compile-cache"))
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .output()
            .expect("spawn nub compile");
        assert!(
            output.status.success(),
            "compiling {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        artifact
    };
    let (server, other) = (compile("server"), compile("other"));
    let run_other = || {
        let mut command = scratch::command(&other);
        command.current_dir(&work).env("XDG_CACHE_HOME", &cache);
        let output = run_compiled_artifact_command(command);
        assert!(output.status.success(), "{output:?}");
    };
    let unpacked_apps = || -> Vec<PathBuf> {
        std::fs::read_dir(cache.join("nub").join(unpacked::COMPILED_APPS))
            .expect("the program unpacked into the test's cache")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect()
    };

    let mut running = scratch::command(&server)
        .arg(&started)
        .current_dir(&work)
        .env("XDG_CACHE_HOME", &cache)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the compiled server");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !started.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let server_files = unpacked_apps();
    assert_eq!(server_files.len(), 1, "{server_files:?}");
    unpacked::set_age(&server_files[0], unpacked::UNUSED_AGE * 2);

    run_other();
    running.stdin.take().unwrap().write_all(b"go").unwrap();
    let output = running.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "the table\nlate module\nworker ran\n",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The same directory goes once the program has ended, so it was the running
    // program that kept it.
    assert!(server_files[0].is_dir());
    run_other();
    assert!(!server_files[0].exists());
    let _ = std::fs::remove_dir_all(&work);
}

#[cfg(feature = "compile")]
#[test]
fn compile_artifact_process_bootstrap_topology() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let cache = work.join("compile-cache");
    let artifact_cache = work.join("artifact-cache");
    let entry = work.join("topology-main.mjs");
    let artifact = work.join(format!("topology-app{}", std::env::consts::EXE_SUFFIX));
    let fork_child = work.join("fork-child.mjs");
    std::fs::create_dir_all(&work).unwrap();
    let explicit_node = make_compile_test_node_alias(Path::new(&runtime.node_exec_path), &work);

    // An ordinary Node child: fork() must select the captured real Node rather
    // than the public outer executable, retain IPC, and normalize only its Node
    // argv. This source intentionally needs no compile preamble of its own.
    std::fs::write(
        &fork_child,
        r#"const record = process[Symbol.for("nub.compile.bootstrap")];
const bootstrap = record?.requireArg ?? null;
const result = {
  tag: process.argv[2] ?? process.env.FORK_TAG ?? "no-args",
  execPath: process.execPath,
  execArgv: process.execArgv,
  bootstrap,
  bootstrapCount: bootstrap === null ? 0 : process.execArgv.filter((arg) => arg === bootstrap).length,
  customValue: process.env.CUSTOM_VALUE ?? null,
  nestedFork: process.env.NESTED_FORK ?? null,
  compiledEnv: process.env.__NUB_COMPILED_EXEC_PATH ?? null,
};
process.send(result, () => process.disconnect());
"#,
    )
    .unwrap();

    // Both files execute from NODE_OPTIONS. The first proves the launcher's
    // absolute CJS bootstrap ran before inherited user ESM imports, then installs
    // a hook which would break any later loader-visible node:module dependency in
    // Nub's generated runtime.
    std::fs::write(
        work.join("loader-preload.mjs"),
        r#"import { register } from "node:module";
const record = process[Symbol.for("nub.compile.bootstrap")];
process.env.COMPILE_LOADER_SAW_BOOTSTRAP = String(
  typeof record?.createRequire === "function" &&
  typeof record?.getBuiltin === "function" &&
  typeof record?.requireArg === "string" &&
  Object.isFrozen(record)
);
register(new URL("./hostile-loader-hooks.mjs", import.meta.url));
"#,
    )
    .unwrap();
    std::fs::write(
        work.join("hostile-loader-hooks.mjs"),
        r#"export async function resolve(specifier, context, nextResolve) {
  if (specifier === "node:module") {
    return {
      shortCircuit: true,
      url: "data:text/javascript,export%20const%20redirected%20%3D%20true%3B",
    };
  }
  return nextResolve(specifier, context);
}
"#,
    )
    .unwrap();

    std::fs::write(
        work.join("nested-worker.mjs"),
        r#"import { parentPort } from "node:worker_threads";
const record = process[Symbol.for("nub.compile.bootstrap")];
parentPort.postMessage({
  execPath: process.execPath,
  execArgv: process.execArgv,
  bootstrap: record?.requireArg ?? null,
  customValue: process.env.NESTED_CUSTOM ?? null,
});
"#,
    )
    .unwrap();
    std::fs::write(
        work.join("native-worker.mjs"),
        r#"import { fork } from "node:child_process";
import { Worker, parentPort, workerData } from "node:worker_threads";

const record = process[Symbol.for("nub.compile.bootstrap")];
const own = {
  execPath: process.execPath,
  execArgv: process.execArgv,
  bootstrap: record?.requireArg ?? null,
  customValue: process.env.NATIVE_CUSTOM ?? null,
};

function nestedWorker() {
  return new Promise((resolve, reject) => {
    const worker = new Worker(new URL("./nested-worker.mjs", import.meta.url), {
      execArgv: [],
      env: { NESTED_CUSTOM: "nested-env-kept" },
    });
    const timer = setTimeout(() => {
      worker.terminate();
      reject(new Error("nested native Worker timed out"));
    }, 5000);
    worker.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    worker.once("message", (message) => {
      clearTimeout(timer);
      Promise.resolve(worker.terminate()).then(() => resolve(message), reject);
    });
  });
}

function nestedFork() {
  return new Promise((resolve, reject) => {
    const child = fork(workerData.forkChildPath, ["worker-nested"], {
      execArgv: [],
      env: { NESTED_FORK: "nested-fork-kept" },
    });
    let message;
    const timer = setTimeout(() => {
      child.kill();
      reject(new Error("nested fork timed out"));
    }, 5000);
    child.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.once("message", (value) => { message = value; });
    child.once("exit", (code, signal) => {
      clearTimeout(timer);
      if (code !== 0 || message === undefined) {
        reject(new Error(`nested fork failed: code=${code} signal=${signal}`));
      } else {
        resolve(message);
      }
    });
  });
}

if (workerData?.nested === true) {
  own.nestedWorker = await nestedWorker();
  own.nestedFork = await nestedFork();
}
parentPort.postMessage(own);
"#,
    )
    .unwrap();
    std::fs::write(
        work.join("browser-worker.mjs"),
        r#"const record = process[Symbol.for("nub.compile.bootstrap")];
self.postMessage({
  execPath: process.execPath,
  execArgv: process.execArgv,
  bootstrap: record?.requireArg ?? null,
});
"#,
    )
    .unwrap();

    std::fs::write(
        &entry,
        r#"import cluster from "node:cluster";
import { fork, spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { Worker as NativeWorker } from "node:worker_threads";

const record = process[Symbol.for("nub.compile.bootstrap")];
const bootstrap = record.requireArg;
const forkChildPath = process.env.COMPILE_FORK_CHILD_PATH;
const explicitNodeExecPath = process.env.COMPILE_EXPLICIT_NODE_EXEC_PATH;

function identity() {
  return {
    execPath: process.execPath,
    argv: process.argv,
    argv0: process.argv[0],
    argv1: process.argv[1],
    argv1Absolute: /^([A-Za-z]:[\\/]|[/\\]{2}|\/)/.test(process.argv[1]),
    argv1Exists: existsSync(process.argv[1]),
    argvOriginal: process.argv0,
    title: process.title,
    execArgv: process.execArgv,
    bootstrap,
    bootstrapCount: process.execArgv.filter((arg) => arg === bootstrap).length,
    gc: typeof globalThis.gc,
  };
}

function forkProbe(start, label) {
  return new Promise((resolve, reject) => {
    const child = start();
    let message;
    const timer = setTimeout(() => {
      child.kill();
      reject(new Error(`${label} fork timed out`));
    }, 5000);
    child.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.once("message", (value) => { message = value; });
    child.once("exit", (code, signal) => {
      clearTimeout(timer);
      if (code !== 0 || message === undefined) {
        reject(new Error(`${label} fork failed: code=${code} signal=${signal}`));
      } else {
        resolve(message);
      }
    });
  });
}

function nativeWorkerProbe(options, label) {
  return new Promise((resolve, reject) => {
    const worker = new NativeWorker(new URL("./native-worker.mjs", import.meta.url), options);
    const timer = setTimeout(() => {
      worker.terminate();
      reject(new Error(`${label} native Worker timed out`));
    }, 5000);
    worker.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    worker.once("message", (message) => {
      clearTimeout(timer);
      Promise.resolve(worker.terminate()).then(() => resolve(message), reject);
    });
  });
}

function browserWorkerProbe(options) {
  return new Promise((resolve, reject) => {
    const worker = new Worker(new URL("./browser-worker.mjs", import.meta.url), options);
    const timer = setTimeout(() => {
      worker.terminate();
      reject(new Error("global Worker timed out"));
    }, 5000);
    worker.addEventListener("error", (event) => {
      clearTimeout(timer);
      reject(event.error ?? new Error(event.message));
    }, { once: true });
    worker.addEventListener("message", (event) => {
      clearTimeout(timer);
      Promise.resolve(worker.terminate()).then(() => resolve(event.data), reject);
    }, { once: true });
  });
}

function clusterProbe(label, execArgv) {
  return new Promise((resolve, reject) => {
    const settings = { exec: process.argv[1] };
    if (execArgv !== undefined) settings.execArgv = execArgv;
    cluster.setupPrimary(settings);
    const worker = cluster.fork({ ...process.env, COMPILE_CLUSTER_CHILD: label });
    let message;
    const timer = setTimeout(() => {
      worker.kill();
      reject(new Error(`${label} cluster worker timed out`));
    }, 5000);
    worker.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    worker.once("message", (value) => { message = value; });
    worker.once("exit", (code, signal) => {
      clearTimeout(timer);
      if (code !== 0 || message === undefined) {
        reject(new Error(`${label} cluster worker failed: code=${code} signal=${signal}`));
      } else {
        resolve(message);
      }
    });
  });
}

async function main() {
  const root = identity();
  const redirectedModule = await import("node:module");
  const self = spawnSync(process.execPath, [], {
    cwd: process.cwd(),
    env: { ...process.env, COMPILE_SELF_CHILD: "1" },
    encoding: "utf8",
    timeout: 10000,
  });
  if (self.status !== 0) {
    throw new Error(`self-spawn failed: status=${self.status} stderr=${self.stderr}`);
  }
  const selfLine = self.stdout.split(/\r?\n/).find((line) => line.startsWith("SELF:"));
  if (selfLine === undefined) throw new Error(`self-spawn emitted no identity: ${self.stdout}`);

  // Arguments that may be the program's own start the program, `-p` and all; its own path
  // after Node flags starts it with them.
  const again = (...args) => {
    const child = spawnSync(process.execPath, args, {
      env: { ...process.env, COMPILE_SELF_CHILD: "1" },
      encoding: "utf8",
      timeout: 10000,
    });
    const line = child.stdout.split(/\r?\n/).find((text) => text.startsWith("SELF:"));
    if (line === undefined) throw new Error(`${args}: status=${child.status} ${child.stderr}`);
    const { execPath, argv, gc } = JSON.parse(line.slice("SELF:".length));
    return { execPath, args: argv.slice(2), gc };
  };
  const selfPort = again("-p", "3000");
  const selfFlags = again("--expose-gc", process.argv[1], "-p", "3000");

  const noArgs = await forkProbe(() => fork(forkChildPath), "no-args");
  const argsInput = ["args-shape"];
  const argsSnapshot = JSON.stringify(argsInput);
  const args = await forkProbe(() => fork(forkChildPath, argsInput), "args");

  const falsyOptions = {
    execPath: "",
    execArgv: "",
    env: { FORK_TAG: "options-shape", CUSTOM_VALUE: "custom-env-kept" },
  };
  const falsySnapshot = JSON.stringify(falsyOptions);
  const options = await forkProbe(() => fork(forkChildPath, falsyOptions), "options");

  const emptyArgs = ["explicit-empty"];
  const emptyExecArgv = [];
  const emptyOptions = { execArgv: emptyExecArgv };
  const emptySnapshot = JSON.stringify({ emptyArgs, emptyExecArgv, emptyOptions });
  const explicitEmpty = await forkProbe(
    () => fork(forkChildPath, emptyArgs, emptyOptions),
    "explicit-empty",
  );

  const flagArgs = ["explicit-flags"];
  const authoredFlags = ["--trace-deprecation", bootstrap, "--no-warnings", bootstrap];
  const authoredEnv = { FORK_TAG: "explicit-flags", CUSTOM_VALUE: "explicit-env-kept" };
  const flagOptions = {
    execPath: explicitNodeExecPath,
    execArgv: authoredFlags,
    env: authoredEnv,
  };
  const flagsSnapshot = JSON.stringify({ flagArgs, authoredFlags, authoredEnv, flagOptions });
  const explicitFlags = await forkProbe(
    () => fork(forkChildPath, flagArgs, flagOptions),
    "explicit-flags",
  );

  const nativeDefault = await nativeWorkerProbe(undefined, "default");
  const nativeCustom = await nativeWorkerProbe({
    execArgv: [],
    env: { NATIVE_CUSTOM: "native-env-kept" },
    workerData: { nested: true, forkChildPath },
  }, "custom-env");
  const globalAuthored = ["--trace-deprecation", bootstrap, "--no-warnings"];
  const browser = await browserWorkerProbe({ execArgv: globalAuthored });

  const clusterDefault = await clusterProbe("default", undefined);
  const clusterExplicit = await clusterProbe("explicit-empty", []);

  console.log("RESULT:" + JSON.stringify({
    root,
    loader: {
      sawBootstrap: process.env.COMPILE_LOADER_SAW_BOOTSTRAP,
      nodeOptions: process.env.NODE_OPTIONS,
      redirectedBuiltin: redirectedModule.redirected === true,
    },
    self: JSON.parse(selfLine.slice("SELF:".length)),
    selfPort,
    selfFlags,
    forks: {
      noArgs,
      args,
      options,
      explicitEmpty,
      explicitFlags,
      immutable: {
        args: JSON.stringify(argsInput) === argsSnapshot,
        falsyOptions: JSON.stringify(falsyOptions) === falsySnapshot,
        empty: JSON.stringify({ emptyArgs, emptyExecArgv, emptyOptions }) === emptySnapshot,
        flags: JSON.stringify({ flagArgs, authoredFlags, authoredEnv, flagOptions }) === flagsSnapshot,
      },
    },
    workers: { nativeDefault, nativeCustom, browser, globalAuthored },
    clusters: { default: clusterDefault, explicit: clusterExplicit },
  }));
}

if (process.env.COMPILE_SELF_CHILD === "1") {
  console.log("SELF:" + JSON.stringify(identity()));
} else if (!cluster.isPrimary && process.env.COMPILE_CLUSTER_CHILD !== undefined) {
  process.send({ ...identity(), clusterLabel: process.env.COMPILE_CLUSTER_CHILD }, () => {
    process.disconnect();
  });
} else {
  await main();
}
"#,
    )
    .unwrap();

    let compile = compile_smol_artifact(&runtime, &work, &cache, &entry, &artifact);
    assert!(
        compile.status.success(),
        "topology artifact did not compile: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    assert!(
        artifact.is_file(),
        "topology compile did not write its artifact"
    );
    let expected_artifact_path = std::fs::canonicalize(&artifact)
        .expect("canonicalize topology artifact")
        .to_string_lossy()
        .into_owned();
    let expected_explicit_node_path = std::fs::canonicalize(&explicit_node)
        .expect("canonicalize explicit fork Node")
        .to_string_lossy()
        .into_owned();

    let fork_child_env = fork_child.to_string_lossy().into_owned();
    let explicit_node_env = explicit_node.to_string_lossy().into_owned();
    let artifact_cache_env = artifact_cache.to_string_lossy().into_owned();
    let mut command = scratch::command(&artifact);
    command
        .current_dir(&work)
        .env("__NUB_COMPILE_CACHE_DIR", &artifact_cache_env)
        .env("COMPILE_FORK_CHILD_PATH", &fork_child_env)
        .env("COMPILE_EXPLICIT_NODE_EXEC_PATH", &explicit_node_env)
        // Relative to the explicit cwd, so a space in the host temp path never
        // enters NODE_OPTIONS tokenization.
        .env(
            "NODE_OPTIONS",
            "--import=./loader-preload.mjs --no-warnings",
        );
    let run = run_compiled_artifact_command(command);
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    let result_line = stdout
        .lines()
        .find_map(|line| line.strip_prefix("RESULT:"))
        .map(str::to_owned);
    let _ = std::fs::remove_dir_all(&work);

    assert!(
        run.status.success(),
        "topology artifact failed: status={} stdout={stdout} stderr={stderr}",
        run.status
    );
    let result: serde_json::Value = serde_json::from_str(
        result_line
            .as_deref()
            .unwrap_or_else(|| panic!("topology artifact emitted no RESULT record: {stdout}")),
    )
    .unwrap_or_else(|error| panic!("topology RESULT was not JSON: {error}; stdout={stdout}"));

    let bootstrap = result["root"]["bootstrap"]
        .as_str()
        .expect("root bootstrap must be a string");
    assert!(
        bootstrap.starts_with("--require=") && bootstrap.ends_with("__nub_compile_bootstrap.cjs"),
        "root bootstrap must be the canonical fixed-root require: {bootstrap:?}"
    );
    let root_args = compiled_json_string_array(&result["root"]["execArgv"]);
    assert_compiled_bootstrap_first_once(&root_args, bootstrap, "compiled root");
    assert!(
        !root_args
            .iter()
            .any(|arg| arg.starts_with("--import") || arg == "--no-warnings"),
        "inherited NODE_OPTIONS flags must remain outside process.execArgv: {root_args:?}"
    );
    assert_eq!(
        result["loader"]["sawBootstrap"].as_str(),
        Some("true"),
        "the fixed CJS bootstrap must run before the inherited ESM loader"
    );
    assert!(
        result["loader"]["nodeOptions"]
            .as_str()
            .is_some_and(|value| value.contains("loader-preload.mjs")),
        "the hostile loader must remain present through NODE_OPTIONS"
    );
    assert_eq!(
        result["loader"]["redirectedBuiltin"].as_bool(),
        Some(true),
        "the NODE_OPTIONS loader hook must be active for authored builtin imports"
    );

    for (context, identity) in [
        ("compiled root", &result["root"]),
        ("self-spawn", &result["self"]),
    ] {
        assert_compile_path_eq(
            identity["execPath"]
                .as_str()
                .expect("compiled process.execPath must be a string"),
            &expected_artifact_path,
            &format!("{context} process.execPath must be the outer artifact"),
        );
        assert_compile_path_eq(
            identity["argv0"]
                .as_str()
                .expect("compiled process.argv[0] must be a string"),
            &expected_artifact_path,
            &format!("{context} process.argv[0] must be the outer artifact"),
        );
        assert_eq!(identity["argv1Absolute"].as_bool(), Some(true));
        assert_eq!(identity["argv1Exists"].as_bool(), Some(true));
        assert_ne!(
            identity["argv1"].as_str(),
            Some(expected_artifact_path.as_str())
        );
        for (key, name) in [
            ("argvOriginal", "process.argv0"),
            ("title", "process.title"),
        ] {
            assert_called_by_name(
                identity[key].as_str().expect("a string"),
                &expected_artifact_path,
                &format!("{context} {name}"),
            );
        }
        let args = compiled_json_string_array(&identity["execArgv"]);
        assert_eq!(args, root_args, "{context} must retain honest Node flags");
    }

    for (name, gc) in [("selfPort", "undefined"), ("selfFlags", "function")] {
        let child = &result[name];
        assert_compile_path_eq(
            child["execPath"].as_str().unwrap_or_default(),
            &expected_artifact_path,
            &format!("{name} must be the program"),
        );
        assert_eq!(child["args"], serde_json::json!(["-p", "3000"]), "{name}");
        assert_eq!(child["gc"], gc, "{name}");
    }

    let forks = &result["forks"];
    for name in [
        "noArgs",
        "args",
        "options",
        "explicitEmpty",
        "explicitFlags",
    ] {
        let expected_exec_path = if name == "explicitFlags" {
            expected_explicit_node_path.as_str()
        } else {
            runtime.node_exec_path.as_str()
        };
        assert_compile_path_eq(
            forks[name]["execPath"]
                .as_str()
                .expect("fork process.execPath must be a string"),
            expected_exec_path,
            &format!("{name} fork must use the selected Node executable"),
        );
        assert_compile_path_eq(
            forks[name]["compiledEnv"]
                .as_str()
                .expect("fork compiled identity must be a string"),
            &expected_artifact_path,
            &format!("{name} fork must retain compiled identity for nested runtime work"),
        );
        let args = compiled_json_string_array(&forks[name]["execArgv"]);
        assert_compiled_bootstrap_first_once(&args, bootstrap, &format!("{name} fork"));
    }
    assert_eq!(forks["noArgs"]["tag"].as_str(), Some("no-args"));
    assert_eq!(forks["args"]["tag"].as_str(), Some("args-shape"));
    assert_eq!(forks["options"]["tag"].as_str(), Some("options-shape"));
    assert_eq!(
        forks["options"]["customValue"].as_str(),
        Some("custom-env-kept")
    );
    assert_eq!(
        compiled_json_string_array(&forks["noArgs"]["execArgv"]),
        root_args
    );
    assert_eq!(
        compiled_json_string_array(&forks["args"]["execArgv"]),
        root_args
    );
    assert_eq!(
        compiled_json_string_array(&forks["options"]["execArgv"]),
        root_args,
        "falsy fork execArgv must normalize from the parent flags"
    );
    assert_eq!(
        compiled_json_string_array(&forks["explicitEmpty"]["execArgv"]),
        vec![bootstrap.to_owned()],
        "explicit empty fork execArgv must receive only the bootstrap"
    );
    assert_eq!(
        compiled_json_string_array(&forks["explicitFlags"]["execArgv"]),
        vec![
            bootstrap.to_owned(),
            "--trace-deprecation".to_owned(),
            "--no-warnings".to_owned(),
        ],
        "explicit fork flags must retain authored order after bootstrap normalization"
    );
    assert_eq!(
        forks["explicitFlags"]["customValue"].as_str(),
        Some("explicit-env-kept")
    );
    for field in ["args", "falsyOptions", "empty", "flags"] {
        assert_eq!(
            forks["immutable"][field].as_bool(),
            Some(true),
            "fork wrapper must not mutate the caller's {field} value"
        );
    }

    let workers = &result["workers"];
    let native_default_args = compiled_json_string_array(&workers["nativeDefault"]["execArgv"]);
    assert_eq!(
        native_default_args, root_args,
        "native Worker without execArgv must inherit honest Node flags"
    );
    assert_eq!(
        workers["nativeDefault"]["bootstrap"].as_str(),
        Some(bootstrap)
    );
    assert_compile_path_eq(
        workers["nativeDefault"]["execPath"]
            .as_str()
            .expect("default native Worker execPath must be a string"),
        &expected_artifact_path,
        "default native Worker must retain compiled identity",
    );
    assert_compile_path_eq(
        workers["nativeCustom"]["execPath"]
            .as_str()
            .expect("custom native Worker execPath must be a string"),
        &expected_artifact_path,
        "custom-env native Worker must recover compiled identity through environment data",
    );
    assert!(
        compiled_json_string_array(&workers["nativeCustom"]["execArgv"]).is_empty(),
        "native Worker explicit execArgv=[] must remain publicly empty"
    );
    assert_eq!(
        workers["nativeCustom"]["bootstrap"].as_str(),
        Some(bootstrap),
        "the generated worker wrapper must establish bootstrap with explicit execArgv=[]"
    );
    assert_eq!(
        workers["nativeCustom"]["customValue"].as_str(),
        Some("native-env-kept")
    );
    let nested_worker = &workers["nativeCustom"]["nestedWorker"];
    assert_compile_path_eq(
        nested_worker["execPath"]
            .as_str()
            .expect("nested Worker execPath must be a string"),
        &expected_artifact_path,
        "nested Worker must retain compiled identity",
    );
    assert!(compiled_json_string_array(&nested_worker["execArgv"]).is_empty());
    assert_eq!(nested_worker["bootstrap"].as_str(), Some(bootstrap));
    assert_eq!(
        nested_worker["customValue"].as_str(),
        Some("nested-env-kept")
    );
    let nested_fork = &workers["nativeCustom"]["nestedFork"];
    assert_compile_path_eq(
        nested_fork["execPath"]
            .as_str()
            .expect("nested fork execPath must be a string"),
        &runtime.node_exec_path,
        "nested fork must use the captured real Node",
    );
    assert_eq!(
        compiled_json_string_array(&nested_fork["execArgv"]),
        vec![bootstrap.to_owned()]
    );
    assert_eq!(nested_fork["bootstrap"].as_str(), Some(bootstrap));
    assert_eq!(nested_fork["nestedFork"].as_str(), Some("nested-fork-kept"));
    assert_compile_path_eq(
        nested_fork["compiledEnv"]
            .as_str()
            .expect("nested fork compiled identity must be a string"),
        &expected_artifact_path,
        "nested fork must retain compiled identity",
    );

    let mut expected_browser_args = root_args.clone();
    expected_browser_args.extend(["--trace-deprecation".to_owned(), "--no-warnings".to_owned()]);
    let browser_args = compiled_json_string_array(&workers["browser"]["execArgv"]);
    assert_eq!(
        browser_args, expected_browser_args,
        "global Worker must merge inherited then authored flags while deduplicating bootstrap"
    );
    assert_compiled_bootstrap_first_once(&browser_args, bootstrap, "global Worker");
    assert_eq!(workers["browser"]["bootstrap"].as_str(), Some(bootstrap));
    assert_compile_path_eq(
        workers["browser"]["execPath"]
            .as_str()
            .expect("global Worker execPath must be a string"),
        &expected_artifact_path,
        "global Worker must retain compiled identity",
    );

    let clusters = &result["clusters"];
    let extracted_entry = result["root"]["argv1"]
        .as_str()
        .expect("root extracted entry must be a string");
    for name in ["default", "explicit"] {
        assert_compile_path_eq(
            clusters[name]["execPath"]
                .as_str()
                .expect("cluster process.execPath must be a string"),
            &expected_artifact_path,
            &format!("{name} cluster worker must retain compiled identity"),
        );
        let argv = compiled_json_string_array(&clusters[name]["argv"]);
        assert_eq!(
            argv.len(),
            2,
            "{name} cluster worker must expose only the outer artifact and extracted entry, without a duplicated executable path: {argv:?}"
        );
        assert_compile_path_eq(
            &argv[0],
            &expected_artifact_path,
            &format!("{name} cluster process.argv[0] must be the outer artifact"),
        );
        assert_compile_path_eq(
            &argv[1],
            extracted_entry,
            &format!("{name} cluster process.argv[1] must be the honest extracted entry"),
        );
        let args = compiled_json_string_array(&clusters[name]["execArgv"]);
        assert_compiled_bootstrap_first_once(&args, bootstrap, &format!("{name} cluster worker"));
    }
    assert_eq!(
        compiled_json_string_array(&clusters["default"]["execArgv"]),
        root_args,
        "default cluster worker must inherit honest Node flags"
    );
    assert_eq!(
        compiled_json_string_array(&clusters["explicit"]["execArgv"]),
        vec![bootstrap.to_owned()],
        "cluster explicit execArgv=[] must receive only the bootstrap"
    );
    assert_eq!(
        clusters["default"]["clusterLabel"].as_str(),
        Some("default")
    );
    assert_eq!(
        clusters["explicit"]["clusterLabel"].as_str(),
        Some("explicit-empty")
    );
}

/// Flagship provisioning, end-to-end through the binary: a project pinned (via
/// `.node-version`) to an EXACT version that is on neither PATH nor in nub's store
/// nor nvm → `nub <file>` downloads + installs it from nodejs.org (uv-style
/// progress on STDERR) and runs the script on it; a second run is cache-silent.
/// `nub run`/`exec` must NOT provision. `#[ignore]` — real network (~25MB),
/// isolated under a temp XDG_CACHE_HOME + an empty NVM_DIR so nothing leaks.
///   cargo test -p nub-cli --test integration provisions_ -- --ignored --nocapture
#[test]
#[ignore = "network: provisions a real Node (~25MB)"]
fn provisions_uncached_pinned_node_and_runs() {
    let work = unique_test_cache(); // a fresh temp dir
    let proj = work.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    // 22.12.0 is a real published version, below the dev box's PATH node, unlikely
    // to be the active PATH/nvm version — so it forces the provision path.
    std::fs::write(proj.join(".node-version"), "22.12.0\n").unwrap();
    std::fs::write(proj.join("a.ts"), "console.log('pv:' + process.version);\n").unwrap();
    let cache = work.join("cache");
    let empty_nvm = work.join("empty-nvm");
    std::fs::create_dir_all(&empty_nvm).unwrap();

    let run = || {
        let out = scratch::nub()
            .arg(proj.join("a.ts"))
            .current_dir(&proj)
            .env("XDG_CACHE_HOME", &cache)
            .env("NVM_DIR", &empty_nvm)
            .output()
            .expect("spawn nub");
        (
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
            out.status.code().unwrap_or(-1),
        )
    };

    // First run: installs + runs.
    let (stdout, stderr, code) = run();
    assert_eq!(code, 0, "first run must succeed: stderr={stderr}");
    assert!(
        stdout.contains("pv:v22.12.0"),
        "script ran on the provisioned 22.12.0: stdout={stdout:?}"
    );
    assert!(
        stderr.contains("Using Node.js 22.12.0 (resolved from .node-version)"),
        "resolved version + provenance on stderr: stderr={stderr:?}"
    );
    assert!(
        stderr.contains("Installing from nodejs.org"),
        "install announce on stderr: stderr={stderr:?}"
    );
    assert!(
        stderr.contains("Installed in"),
        "install-complete on stderr: stderr={stderr:?}"
    );
    assert!(
        !stdout.contains("Installing"),
        "progress must never touch stdout: stdout={stdout:?}"
    );

    // Second run: cache hit — silent (the load-bearing invariant).
    let (stdout2, stderr2, code2) = run();
    assert_eq!(code2, 0);
    assert!(stdout2.contains("pv:v22.12.0"));
    assert!(
        stderr2.is_empty(),
        "a cached version must produce ZERO stderr: stderr={stderr2:?}"
    );

    let _ = std::fs::remove_dir_all(&work);
}

// ── Version-gated tests ─────────────────────────────────────────────
// A handful of integration tests assert behavior that is Node-VERSION-specific
// (not nub-specific) — e.g. detect-module's handling of a `.js` containing
// `import`. The suite runs across a Node matrix (see ci.yml + `make
// test-node-matrix`), so those tests must branch their assertion by the resolved
// Node version rather than be pinned to the dev box's. These helpers expose that
// version; gate with a logged reason, never a silent skip.

/// Parse a `vMAJOR.MINOR.PATCH[-tag]` string into a tuple.
fn parse_node_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim().trim_start_matches('v');
    let mut it = s.split('.');
    let maj = it.next()?.parse().ok()?;
    let min = it.next()?.parse().ok()?;
    let pat = it.next()?.split(['-', '+']).next()?.parse().ok()?;
    Some((maj, min, pat))
}

/// The exact Node binary `nub` resolves in this environment. Direct-Node probes
/// use the absolute path so an outer Nub invocation's temporary PATH shim cannot
/// silently turn a plain-Node fixture into another augmented Nub run.
fn target_node_path() -> &'static Path {
    use std::sync::OnceLock;
    static NODE: OnceLock<PathBuf> = OnceLock::new();
    NODE.get_or_init(|| {
        // Prefer the exact binary nub would pick (`nub node which`); fall back to
        // PATH `node`. Either resolves the same version the spawned-nub tests use.
        // (`nub node which` prints the path to stdout, the explainer to stderr —
        // capturing stdout gives just the path.) Resolved FROM the fixtures dir so
        // the answer goes through the same pin-free project boundary
        // (tests/fixtures/package.json) the fixture tests run under — from the
        // crate dir the walk-up hits the repo-root engines.node (>=22.15.0) and
        // can report a store/nvm Node instead of the PATH-matrix Node the
        // fixture tests actually spawn.
        scratch::nub()
            .args(["node", "which"])
            .current_dir(fixtures_dir())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("node"))
    })
}

/// The Node version `nub` resolves in this environment (the first `node` on PATH,
/// which is what the suite's PATH-prepend matrix selects). Resolved once.
fn target_node_version() -> (u32, u32, u32) {
    use std::sync::OnceLock;
    static V: OnceLock<(u32, u32, u32)> = OnceLock::new();
    *V.get_or_init(|| {
        let out = scratch::command(target_node_path())
            .arg("--version")
            .output()
            .expect("`node --version` to resolve the target Node version");
        parse_node_version(String::from_utf8_lossy(&out.stdout).trim())
            .expect("parse `node --version` output")
    })
}

/// True when the resolved Node is at least `want`.
fn node_at_least(want: (u32, u32, u32)) -> bool {
    target_node_version() >= want
}

/// True when the target Node supports synchronous `require(esm)` — unflagged in
/// Node 22.12 and backported to 20.19 (18.x never got it; 21.x is EOL and didn't).
/// Below this line the compat tier's async loader-worker `load` hook can't serve a
/// `require()` routed through Node's synchronous ESM-translator special-require —
/// see internal/research/compat-tier-cjs-entry-helpers.md.
fn node_has_require_esm() -> bool {
    let (maj, min, _) = target_node_version();
    maj >= 23 || (maj == 22 && min >= 12) || (maj == 20 && min >= 19)
}

/// True when the target Node's V8 parses the `with { type: "..." }` import-attribute
/// syntax. It rides V8 ≥ ~11.9 — Node 22+, backported to 20.10 and 18.20 — so the
/// 18.19 support floor (V8 10.2) can NOT parse it and throws `SyntaxError: Unexpected
/// token 'with'` at module-parse time, BEFORE any nub hook runs. nub's transpile
/// preserves the attribute verbatim (es2022 target doesn't lower it), so this is a
/// hard parser floor, not a nub gap — Import Text is unavailable on 18.19.x. Boundary
/// verified empirically via `node --check` (parses 18.20/20.10/22+, fails 18.18/18.19).
fn node_supports_import_attributes() -> bool {
    let (maj, min, _) = target_node_version();
    maj >= 22 || (maj == 20 && min >= 10) || (maj == 18 && min >= 20)
}

#[test]
fn vanilla_ts_executes() {
    let (stdout, stderr, code) = run_nub("vanilla-ts", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("status=active"));
    assert!(stdout.contains("url=http://localhost:3000"));
    assert!(stdout.contains("OK"));
}

#[test]
fn type_only_import_erased() {
    let (stdout, stderr, code) = run_nub("vanilla-ts", "type-only-import.ts");
    assert_eq!(code, 0, "type-only import should run: {stderr}");
    assert!(
        stdout.contains("type-only:square is red"),
        "type used as value: {stdout}"
    );
    assert!(
        !stdout.contains("SIDE_EFFECT"),
        "type-only module must not be loaded at runtime: {stdout}"
    );
}

#[test]
fn using_and_await_using() {
    let (stdout, stderr, code) = run_nub("vanilla-ts", "using-syntax.ts");
    assert_eq!(code, 0, "using syntax should work: {stderr}");
    assert!(
        stdout.contains("sync:a.txt,b.txt"),
        "sync using block: {stdout}"
    );
    assert!(
        stdout.contains("close:b.txt\nclose:a.txt"),
        "dispose in reverse order: {stdout}"
    );
    assert!(stdout.contains("async:db"), "await using block: {stdout}");
    assert!(stdout.contains("disconnect:db"), "async dispose: {stdout}");
    assert!(stdout.contains("using:done"), "completed: {stdout}");
}

#[test]
fn stage3_decorators_error_clearly() {
    // KNOWN GAP: TC39 Stage 3 decorators (the default when experimentalDecorators
    // is not set — matching tsc) are not lowered by oxc, which passes the syntax
    // through verbatim with no error. Nub detects this and rejects with the
    // documented Option-A diagnostic (oxc#9170) instead of letting V8 throw a
    // bare `SyntaxError: Invalid or unexpected token` — and the file must NOT be
    // miscompiled as a legacy decorator.
    let (_stdout, stderr, code) = run_nub("vanilla-ts", "stage3-decorators.ts");
    assert_ne!(
        code, 0,
        "Stage 3 decorators (no experimentalDecorators) should fail"
    );
    assert!(
        stderr.contains("Stage 3 decorators are not supported"),
        "should be the Nub-branded Option-A diagnostic, not a raw V8 SyntaxError: {stderr}"
    );
    assert!(
        stderr.contains("experimentalDecorators"),
        "diagnostic must name the legacy-decorators workaround: {stderr}"
    );
}

#[test]
fn legacy_decorators_require_experimental_flag() {
    // Legacy decorators are opt-in via `experimentalDecorators: true` in tsconfig
    // (matching tsc). With the flag set, a method decorator runs with legacy
    // semantics. (Without it, decorators are Stage 3 → error, above.)
    //
    // KNOWN LIMITATION on the compat tier WITHOUT require(esm) (Node <20.19 / 22.0–
    // 22.11): this fixture is a CommonJS-format entry whose transpiled output
    // `require()`s an external @oxc-project/runtime helper, and the async
    // loader-worker `load` hook can't serve the synchronous ESM-translator
    // special-require that path takes below require(esm). Real but narrow (a CJS
    // *entry* using helpers, on old patch versions); the named ship gate (22.15+24)
    // is unaffected. Full analysis + the v0.x fix options:
    // internal/research/compat-tier-cjs-entry-helpers.md. Assert the feature where it's
    // supported; skip-with-reason (NOT silently) where it isn't.
    if !node_has_require_esm() {
        eprintln!(
            "SKIP legacy_decorators_require_experimental_flag on Node {:?}: CJS-entry helper \
             require is unsupported below require(esm) (documented v0.x limitation — see \
             internal/research/compat-tier-cjs-entry-helpers.md)",
            target_node_version()
        );
        return;
    }
    let (stdout, stderr, code) = run_nub("decorators-legacy", "main.ts");
    assert_eq!(
        code, 0,
        "legacy decorators with experimentalDecorators:true should run: {stderr}"
    );
    assert!(
        stdout.contains("legacy-decorator:HI WORLD"),
        "decorator must run with legacy semantics: {stdout}"
    );
}

#[test]
fn an_unreadable_tsconfig_stops_the_run() {
    // #731 reported that an `extends` target nub could not resolve was dropped in
    // silence, taking `paths`, decorator flags and `customConditions` with it. The
    // first fix reported it and carried on; that still ran the program under options
    // its author never wrote, so it is fatal now — `tsc` (TS5083) likewise exits
    // rather than guessing at the missing half.
    //
    // Asserts the DIAGNOSTIC, not just the exit code: a non-zero exit is what the
    // old behavior produced too, by failing to resolve the alias further downstream
    // with an error that never mentioned the config.
    let (_stdout, stderr, code) = run_nub("tsconfig-broken-extends", "main.ts");
    assert_ne!(code, 0, "a tsconfig that will not parse must stop the run");
    assert!(
        stderr.contains("does-not-exist.json"),
        "the failure must name the file it could not read: {stderr}"
    );
    assert!(
        stderr.contains("--node"),
        "the failure must name the way past it: {stderr}"
    );
}

/// #1032: the entry's tsconfig check reads the config the run will use. A
/// dependency's own published tsconfig is not the project's and never stops a run;
/// a workspace member reached through its `node_modules` link runs from its real
/// directory, so its relative `extends` resolves from there.
#[test]
fn the_entry_tsconfig_check_follows_the_real_path_and_skips_dependencies() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    let write = |rel: &str, body: &str| {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    };
    let run_with = |args: &[&str], env: &[(&str, &str)]| {
        let out = scratch::nub()
            .args(args)
            .envs(env.iter().copied())
            .current_dir(&dir)
            .output()
            .expect("failed to spawn nub");
        (
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
            out.status.code(),
        )
    };
    let run = |entry: &str| run_with(&[entry], &[]);
    write(
        "package.json",
        r#"{"name":"root","workspaces":["packages/*"]}"#,
    );
    write("node_modules/dep/package.json", r#"{"name":"dep"}"#);
    write(
        "node_modules/dep/tsconfig.json",
        r#"{"extends":"../../unpublished.json"}"#,
    );
    write("node_modules/dep/bin.cjs", "console.log('dependency-ok')");

    let (stdout, stderr, code) = run("node_modules/dep/bin.cjs");
    assert_eq!(
        code,
        Some(0),
        "a dependency's own tsconfig must not stop the run: {stderr}"
    );
    assert!(stdout.contains("dependency-ok"), "{stdout}");

    #[cfg(unix)]
    {
        write(
            "tsconfig.base.json",
            r#"{"compilerOptions":{"strict":true}}"#,
        );
        write(
            "packages/cli/tsconfig.json",
            r#"{"extends":"../../tsconfig.base.json"}"#,
        );
        write("packages/cli/bin.cjs", "console.log('linked-ok')");
        write(
            "packages/broken/tsconfig.json",
            r#"{"extends":"./missing.json"}"#,
        );
        write("packages/broken/bin.cjs", "console.log('broken-ran')");
        std::fs::create_dir_all(dir.join("node_modules/@repro")).unwrap();
        for member in ["cli", "broken"] {
            std::os::unix::fs::symlink(
                format!("../../packages/{member}"),
                dir.join("node_modules/@repro").join(member),
            )
            .unwrap();
        }

        let (stdout, stderr, code) = run("node_modules/@repro/cli/bin.cjs");
        assert_eq!(
            code,
            Some(0),
            "a linked workspace member must run: {stderr}"
        );
        assert!(stdout.contains("linked-ok"), "{stdout}");

        // The link is followed, not exempted: a workspace member whose real config
        // is broken still refuses, exactly as when run by its real path.
        let (_stdout, stderr, code) = run("node_modules/@repro/broken/bin.cjs");
        assert_ne!(
            code,
            Some(0),
            "a broken workspace config must still stop the run"
        );
        assert!(stderr.contains("missing.json"), "{stderr}");

        // `--preserve-symlinks-main` keeps Node on the link path, so the check reads
        // the link directory's config, whose `extends` does not resolve from there.
        // Node accepts `_` for `-` in option names, from argv and NODE_OPTIONS alike,
        // and takes `=<anything>` on a boolean as the flag itself.
        let entry = "node_modules/@repro/cli/bin.cjs";
        for (args, env) in [
            (vec!["--preserve-symlinks-main", entry], vec![]),
            (vec!["--preserve_symlinks_main", entry], vec![]),
            (vec!["--preserve-symlinks-main=1", entry], vec![]),
            (
                vec![entry],
                vec![("NODE_OPTIONS", "--preserve_symlinks_main")],
            ),
        ] {
            let (_stdout, stderr, code) = run_with(&args, &env);
            assert_ne!(
                code,
                Some(0),
                "{args:?} {env:?} must check the link's config"
            );
            assert!(
                stderr.contains("@repro/cli/tsconfig.json"),
                "{args:?} {env:?}: {stderr}"
            );
        }

        // The last spelling decides, NODE_OPTIONS before argv: here the flag ends
        // off, so Node runs the entry from its real path and its config is fine.
        for (args, env) in [
            (
                vec![
                    "--preserve-symlinks-main",
                    "--no-preserve-symlinks-main",
                    entry,
                ],
                vec![],
            ),
            (
                vec!["--no-preserve-symlinks-main", entry],
                vec![("NODE_OPTIONS", "--preserve-symlinks-main")],
            ),
        ] {
            let (stdout, stderr, code) = run_with(&args, &env);
            assert_eq!(code, Some(0), "{args:?} {env:?}: {stderr}");
            assert!(stdout.contains("linked-ok"), "{args:?} {env:?}: {stdout}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Project-source plain JS (.js/.mjs/.cjs) transpile ───────────────
// nub transpiles PROJECT plain JS through the same pipeline as `.ts`, so
// transformable syntax (`using`/`await using`, `v`-flag RegExp, decorators) lowers
// uniformly — identical source must not behave differently by extension. A native
// `transformableSyntax` verdict (riding the existing detect parse) gates a verbatim
// skip-return for no-op JS so byte-parity is preserved; node_modules is excluded at
// every dispatch site. See `typescript` (no such document) + the transpile-project-js
// design thread.

#[test]
fn js_transpilation_smoke_guard() {
    // PERMANENT REGRESSION GUARD — DO NOT DELETE. Guards JS-file transpilation
    // against being silently disabled (e.g. `.js`/`.mjs`/`.cjs` dropped from
    // TRANSPILE_EXTS, the skip-gate inverted, or a dispatch site regressed). This is
    // a BLACK-BOX test: it runs the real `nub` binary on project `.js`/`.mjs`/`.cjs`
    // files that contain FLOOR-BREAKING syntax and asserts each one transpiles +
    // executes on EVERY supported Node — including the 18.19 compat-tier floor.
    //
    // Why each fixture proves transpilation fired on its extension, even on 18.19:
    //   * guard.mjs — a `using` declaration (ES2026), a hard SyntaxError on every
    //     supported Node's V8. An ESM entry resolves the disposal helper on every
    //     tier (the CJS-entry helper limitation does not apply to ESM), so it both
    //     lowers AND executes on the 18.19 floor. Prints SMOKE-MJS:body,b,a.
    //   * guard.js / guard.cjs — a `v`-flag (ES2024 unicode-sets) RegExp literal,
    //     a hard PARSE error on 18.19's V8 that kills the whole module raw. oxc
    //     lowers `/…/v` to a `new RegExp(…)` constructor, so a transpiled module
    //     PARSES and the marker prints; the literal sits in an uncalled function so
    //     the constructor never runs on 18.19 (where V8 rejects the `v` flag). The
    //     marker only appears if nub transpiled the `.js`/`.cjs`.
    // If any extension stops being transpiled, its marker vanishes (raw SyntaxError /
    // parse error) and this test fails on the floor leg — the canary the maintainer
    // asked for. Runs on the ambient CI matrix Node (18.19 through the host line).
    for (file, marker) in [
        ("guard.mjs", "SMOKE-MJS:body,b,a"),
        ("guard.js", "SMOKE-JS:ok"),
        ("guard.cjs", "SMOKE-CJS:ok"),
    ] {
        let (stdout, stderr, code) = run_nub("transpile-js-smoke", file);
        assert_eq!(
            code,
            0,
            "{file} must transpile + run on Node {:?} (transpilation disabled?): {stderr}",
            target_node_version()
        );
        assert!(
            stdout.contains(marker),
            "{file} marker missing — nub did not transpile this extension on Node {:?}: \
             stdout={stdout} stderr={stderr}",
            target_node_version()
        );
    }
}

#[test]
fn esm_source_reuse_preserves_loaded_bytes_and_module_identity() {
    let (stdout, stderr, code) = run_nub("loader-source-reuse", "main.mjs");
    assert_eq!(code, 0, "source reuse contract failed: {stdout}\n{stderr}");
    assert!(stdout.contains("source-reuse:ok"), "{stdout}\n{stderr}");
}

#[test]
fn user_hooks_layered_above_nubs_keep_ownership_of_their_files() {
    // tsx under `nub run` is the case in the wild. The fixture's hooks model it
    // on whichever tier this Node runs: an outer load hook keys on the
    // `responseURL` nub's transpiled result carries; an outer resolve hook that
    // assigns a `.ts` file a bare `commonjs` format gets the raw source back to
    // transform itself; and a `require.extensions` handler installed before nub's
    // compat-tier preload stays in charge of its extension.
    let (stdout, stderr, code) = run_nub("loader-outer-hook", "main.mjs");
    assert_eq!(code, 0, "outer-hook contract failed: {stdout}\n{stderr}");
    assert!(stdout.contains("outer-hook:ok"), "{stdout}\n{stderr}");
}

#[test]
fn project_js_using_down_levels() {
    // `using` is a SyntaxError on every supported Node's V8; this project `.js`
    // must be down-leveled (the transformableSyntax verdict flags it) and run, just
    // as the `.ts` equivalent does. On the compat tier below require(esm) the
    // transpiled output's helper require can't be served (the SAME documented
    // limitation as legacy_decorators_require_experimental_flag) — skip-with-reason
    // there, assert the behavior where it's supported.
    if !node_has_require_esm() {
        eprintln!(
            "SKIP project_js_using_down_levels on Node {:?}: CJS-entry helper require \
             is unsupported below require(esm) (documented v0.x limitation)",
            target_node_version()
        );
        return;
    }
    let (stdout, stderr, code) = run_nub("project-js", "using.js");
    assert_eq!(
        code, 0,
        "project .js using should down-level + run: {stderr}"
    );
    assert!(stdout.contains("open:a,b"), "using block ran: {stdout}");
    assert!(stdout.contains("using:done"), "completed: {stdout}");
}

#[test]
fn project_js_v_flag_regexp_lowers() {
    // The trigger the design's original verdict MISSED: a `v`-flag (unicode-sets,
    // ES2024) RegExp literal. Raw `/…/v` is a PARSE error on the compat-tier floor
    // (Node 18.19), killing the whole module; oxc lowers it to `new RegExp(…)` at
    // es2022 so the module parses everywhere. The `v` flag itself is honored by V8
    // on Node 20+, so the regex evaluates there; on 18.x V8 rejects the `v` flag
    // even via the constructor (an inherent V8 floor limitation oxc can't polyfill),
    // but the module still PARSES — which is the load-bearing win this trigger buys.
    let (stdout, stderr, code) = run_nub("project-js", "vflag-regexp.js");
    if node_at_least((20, 0, 0)) {
        assert_eq!(
            code, 0,
            "v-flag regexp should lower + run on Node 20+: {stderr}"
        );
        assert!(
            stdout.contains("vflag:true"),
            "v-flag regex matched: {stdout}"
        );
    } else {
        // Below 20: the lowering still makes the file PARSE (the win vs the raw
        // literal's parse error), but V8 rejects the `v` flag at RegExp construction.
        assert_ne!(
            code, 0,
            "v flag is unsupported in V8 below Node 20: {stderr}"
        );
        assert!(
            stderr.contains("Invalid flags") || stderr.contains("RegExp"),
            "should be a runtime RegExp error (parsed, not a parse error): {stderr}"
        );
    }
}

#[test]
fn project_js_transpile_failure_falls_back_to_original() {
    // #225: pnpm 11.x's bundled `pnpm.mjs` pairs a transformable construct (a `v`-flag
    // RegExp here) with `set choices(choices = [])` — spec-invalid but V8-accepted. nub
    // routed the file to oxc (transformable verdict) and HARD-CRASHED on the setter
    // ("A 'set' accessor cannot have an initializer"). The graceful fallback runs the
    // ORIGINAL source instead. The oxc rejection must never surface; on Node 20+ (where
    // the `v` flag is native) the whole file executes.
    let (stdout, stderr, code) = run_nub("project-js", "setter-default-fallback.mjs");
    assert!(
        !stderr.contains("set accessor") && !stderr.contains("Transpile error"),
        "the oxc setter-rejection must not surface — fallback should run original source: {stderr}"
    );
    if node_at_least((20, 0, 0)) {
        assert_eq!(
            code, 0,
            "fallback should run the V8-tolerated file: {stderr}"
        );
        assert!(
            stdout.contains("FALLBACK-RAN:true:[]"),
            "file ran via fallback to the original source: {stdout}"
        );
    }
}

#[test]
fn project_js_genuine_syntax_error_still_errors() {
    // The other side of the #225 fallback: a GENUINELY broken plain-JS file must still
    // fail loudly — the fallback to original source surfaces V8's own SyntaxError rather
    // than masking it.
    let (_stdout, stderr, code) = run_nub("project-js", "genuine-syntax-error.mjs");
    assert_ne!(code, 0, "a genuine syntax error must still fail: {stderr}");
    assert!(
        stderr.contains("SyntaxError"),
        "V8's syntax error must surface, not be swallowed: {stderr}"
    );
}

#[test]
fn project_js_noop_is_byte_identical() {
    // The load-bearing byte-parity guard: a project `.js` with NOTHING oxc lowers
    // must be served VERBATIM — no quote/semicolon/whitespace normalization, no
    // sourcemap footer. `f.toString()` exposes the loaded function's source; if nub
    // had run it through codegen, the single quotes would become double and
    // semicolons would be inserted. Asserting the raw form proves the skip-gate.
    let (stdout, stderr, code) = run_nub("project-js", "noop.js");
    assert_eq!(code, 0, "no-op .js should run: {stderr}");
    // The verbatim function body: single quotes, no inserted semicolons, the
    // trailing comma and original 2-space indentation all intact.
    assert!(
        stdout.contains(r#"const x = 'single'"#),
        "single quotes must survive (not normalized to double): {stdout}"
    );
    assert!(
        stdout.contains(r#"const obj = { a: 1, b: 2, }"#),
        "object literal must not be reflowed; trailing comma preserved: {stdout}"
    );
    assert!(
        !stdout.contains(r#"const x = "single";"#),
        "must NOT show oxc's reformatted (double-quoted, semicolon'd) emit: {stdout}"
    );
}

#[test]
fn project_js_mjs_is_module_cjs_is_commonjs() {
    // `.mjs` → module, `.cjs` → commonjs, regardless of package `type` — the format
    // branches added to moduleFormatFor. A wrong format = invalid-ESM/CJS mismatch,
    // so these fail to run if the branches are missing. Both are no-op (verbatim)
    // files, so this also confirms the verbatim path resolves the right format.
    let (out_mjs, err_mjs, code_mjs) = run_nub("project-js", "esm-format.mjs");
    assert_eq!(code_mjs, 0, ".mjs should run as ESM: {err_mjs}");
    assert!(
        out_mjs.contains("MJS:true"),
        "import.meta under module format: {out_mjs}"
    );

    let (out_cjs, err_cjs, code_cjs) = run_nub("project-js", "cjs-format.cjs");
    assert_eq!(code_cjs, 0, ".cjs should run as CommonJS: {err_cjs}");
    assert!(
        out_cjs.contains("CJS:true"),
        "module.exports under commonjs format: {out_cjs}"
    );
}

#[test]
fn node_modules_js_is_never_transpiled() {
    // The make-or-break gate: dependency code must load RAW on every tier — the fast
    // sync hook, the classic require shim, and the compat async-hooks load. Covered:
    // a plain node_modules `.js` dep (which itself `require`s a sibling `.cjs` — Node
    // has no native `_extensions['.cjs']`, so the classic shim's bail must fall back
    // to the `.js` handler or the require crashes on the compat tier), and a pnpm
    // `.pnpm`-virtual-store dep. If nub transpiled them, the reformattable source
    // would be normalized; `using`-as-identifier in the plain dep would survive only
    // because it's never parsed as a declaration. The marks prove the dep bodies ran
    // unchanged. (Yarn PnP deps resolve to an in-zip path that still contains
    // `/node_modules/`, so they gate identically — covered by the tests/pnp matrix.)
    let (stdout, stderr, code) = run_nub("project-js", "main-deps.js");
    assert_eq!(
        code, 0,
        "requiring node_modules deps should work raw: {stderr}"
    );
    assert!(
        stdout.contains("DEPY:depy:identifier-not-keyword:depy-cjs:12"),
        "plain node_modules dep (and its required .cjs helper) loaded raw: {stdout}"
    );
    assert!(
        stdout.contains("DEPZ:depz-store:9"),
        "pnpm .pnpm-store dep loaded raw: {stdout}"
    );
}

#[test]
fn project_js_decorator_routes_to_transform() {
    // A decorator in project `.js` must route to the transform path (NOT the
    // verbatim skip): with no experimentalDecorators it surfaces nub's Stage-3
    // diagnostic, exactly as the `.ts` equivalent does — proving the decorator
    // trigger flags `.js`.
    let (_stdout, stderr, code) = run_nub("project-js", "decorator.js");
    assert_ne!(
        code, 0,
        "Stage-3 decorator in .js should fail clearly: {stderr}"
    );
    assert!(
        stderr.contains("Stage 3 decorators are not supported"),
        "decorator in .js must hit the branded diagnostic (the transform path), \
         not run verbatim: {stderr}"
    );
}

#[test]
fn js_parent_no_extensionless_probe() {
    // Contract: a non-TS (`.js`) parent does NOT get nub's TS-parent extensionless
    // probing, so `import "./nonexistent"` from a `.js` fails. The EXACT failure is
    // module-syntax-detection-specific: when detection is active the `.js` is treated as
    // ESM and the missing specifier surfaces as ERR_MODULE_NOT_FOUND ("Cannot find
    // module"); otherwise the `.js` is CommonJS, so the `import` keyword itself is a
    // SyntaxError before any resolution. Detection is native default-on from Node
    // 20.19 / 22.7, and nub's feature matrix ALSO injects `--experimental-detect-module`
    // on the bands below that (20.10–20.18, 21.1–22.6), so under nub the ESM path applies
    // from Node 20.10 up. The coarse `>=22` split below picks the ESM assertion for the
    // native-default range; the below-22 in-band legs (e.g. host Node 20.11) land in the
    // `else` and match ERR_MODULE_NOT_FOUND via its `|| "Cannot find"` clause. Either way
    // nub didn't probe — assert the contract (it fails) with the version-appropriate error.
    let (_stdout, stderr, code) = run_nub("vanilla-ts", "js-no-probe.js");
    assert_ne!(code, 0, ".js importing extensionless should fail: {stderr}");
    if node_at_least((22, 0, 0)) {
        assert!(
            stderr.contains("ERR_MODULE_NOT_FOUND"),
            "detect-module Node should treat the .js as ESM and fail to resolve ./nonexistent: {stderr}"
        );
    } else {
        assert!(
            stderr.contains("import statement outside a module") || stderr.contains("Cannot find"),
            "pre-detect-module Node treats the .js as CommonJS → `import` is a SyntaxError: {stderr}"
        );
    }
}

#[test]
fn tsconfig_paths_resolve() {
    let (stdout, stderr, code) = run_nub("ts-paths", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Hello, World!"));
    assert!(stdout.contains("OK"));
}

#[test]
fn js_to_ts_extension_swap() {
    let (stdout, stderr, code) = run_nub("ts-paths", "js-to-ts-swap.ts");
    assert_eq!(code, 0, ".js→.ts swap should resolve: {stderr}");
    assert!(
        stdout.contains("swap-add:5"),
        "add(2,3) via .js→.ts: {stdout}"
    );
    assert!(
        stdout.contains("swap-pi:3.14159"),
        "PI via .js→.ts: {stdout}"
    );
}

#[test]
fn directory_index_resolution() {
    let (stdout, stderr, code) = run_nub("ts-paths", "dir-index.ts");
    assert_eq!(code, 0, "directory index via tsconfig paths: {stderr}");
    assert!(
        stdout.contains("dir-index:localhost:5432"),
        "index.ts resolved: {stdout}"
    );
}

#[test]
fn directory_main_field_resolution() {
    // A TS-ESM directory import honors the directory's package.json `main`
    // (bun-parity, A34): `main` wins over a sibling `index`, and a directory
    // with a `main` but no `index` still resolves. nub already resolves
    // directory imports as a convenience — Node rejects them in ESM
    // (ERR_UNSUPPORTED_DIR_IMPORT) — so this completes that path; require()
    // already got `main` for free via Node's native resolver.
    let (stdout, stderr, code) = run_nub("dir-main", "main.ts");
    assert_eq!(code, 0, "package.json#main directory resolution: {stderr}");
    assert!(
        stdout.contains("main-wins:ENTRY"),
        "main must win over index.ts: {stdout}"
    );
    assert!(
        stdout.contains("no-index:LIB"),
        "main resolves a dir with no index: {stdout}"
    );
}

#[test]
fn baseurl_without_paths_resolution() {
    // A35: a tsconfig with `baseUrl` but no `paths` resolves bare specifiers
    // relative to baseUrl (tsc semantics; the whitepaper promises it). nub
    // already honors this — get-tsconfig's createPathsMatcher returns a
    // baseUrl-fallback matcher even without `paths` — so this is the missing
    // regression lock, not a behavior change. (Node builtins still win over
    // baseUrl, which is Node-faithful: `import "os"` is the builtin, never a
    // baseUrl `./os`. That collision is covered by other builtin tests.)
    let (stdout, stderr, code) = run_nub("baseurl-only", "main.ts");
    assert_eq!(code, 0, "baseUrl-relative bare specifiers: {stderr}");
    assert!(
        stdout.contains("baseurl-nested:5432"),
        "lib/config via baseUrl: {stdout}"
    );
    assert!(
        stdout.contains("baseurl-top:hi"),
        "greeting via baseUrl: {stdout}"
    );
}

#[test]
fn cjs_to_cts_extension_swap() {
    // D4: `import "./x.cjs"` resolves x.cts — the CommonJS analog of the
    // .mjs→.mts swap. tsc resolves the emitted .cjs extension to the .cts
    // source (verified via --traceResolution), so TS source using it must
    // resolve at runtime. A real .cjs on disk still wins over a sibling .cts
    // (the existing-file check precedes the swap), so the swap only fires when
    // the .cjs is absent.
    let (stdout, stderr, code) = run_nub("cts-swap", "main.ts");
    assert_eq!(code, 0, ".cjs→.cts swap: {stderr}");
    assert!(
        stdout.contains("cjs-swap:CTS"),
        "import './helper.cjs' resolves helper.cts: {stdout}"
    );
    assert!(
        stdout.contains("cjs-real:CJS"),
        "a real .cjs wins over a sibling .cts: {stdout}"
    );
}

#[test]
fn user_preload_named_preload_mjs_does_not_disable_augmentation() {
    // A26: a user's own `--import` of a file that happens to be named preload.mjs
    // must NOT be mistaken for nub's preload. The old re-entrancy check matched
    // the bare "preload.mjs" substring in NODE_OPTIONS and false-positived,
    // skipping augmentation entirely (TS would then break). nub now matches its
    // full preload path. Proof: a non-erasable `enum` — which only nub's oxc
    // transpiler handles, since Node's native strip-only mode rejects it — still
    // runs when NODE_OPTIONS imports an unrelated user preload.mjs.
    let user_preload = fixtures_dir().join("reentrancy").join("preload.mjs");
    let node_options = format!("--import=file://{}", user_preload.display());
    let (stdout, stderr, code) =
        run_nub_with_env("reentrancy", "main.ts", &[("NODE_OPTIONS", &node_options)]);
    assert_eq!(
        code, 0,
        "augmentation must stay active despite a user preload.mjs: {stderr}"
    );
    assert!(
        stdout.contains("reentrancy-ok:42:1"),
        "enum transpiled and ran: {stdout}"
    );
}

#[test]
fn temporal_namespace_installers() {
    let (stdout, stderr, code) = run_nub_with_env(
        "temporal-lazy",
        "namespace.test.mjs",
        &[("NODE_COMPAT", "1")],
    );
    assert_eq!(
        code, 0,
        "Temporal installer tests failed: {stdout}\n{stderr}"
    );
}

#[test]
fn temporal_lazy_global_and_import() {
    // A37: Temporal is installed as a lazy global — loaded on first access, not
    // eagerly at startup (the polyfill is ~18ms). It must still be fully usable
    // both as the `Temporal` global and via `import "@js-temporal/polyfill"`,
    // and both must resolve to the same object (the import clobber re-exports
    // globalThis.Temporal, which the lazy getter populates).
    let (stdout, stderr, code) = run_nub("temporal-lazy", "main.ts");
    assert_eq!(code, 0, "lazy Temporal must still be usable: {stderr}");
    assert!(
        stdout.contains("temporal-year:2026"),
        "global Temporal works: {stdout}"
    );
    assert!(
        stdout.contains("temporal-same:true"),
        "import resolves to the same global Temporal: {stdout}"
    );
    // The clobber mirrors all three of the polyfill's named exports, so a
    // destructured import of Intl + toTemporalInstant binds (not just Temporal).
    assert!(
        stdout.contains("temporal-intl:true"),
        "Intl re-exported and usable: {stdout}"
    );
    assert!(
        stdout.contains("temporal-instant:1970-01-01T00:00:00Z"),
        "toTemporalInstant re-exported, bound to Date.prototype, and callable: {stdout}"
    );
}

#[test]
fn package_clobber_applies_to_import_only() {
    // The import clobber resolves to a data: URL, which the CommonJS loader reads
    // as a file path (ENOENT). On the fast tier the resolve hook also sees
    // require(), so it must leave that call to Node's resolver.
    let (stdout, stderr, code) = run_nub("clobber-require", "main.cjs");
    assert_eq!(
        code, 0,
        "require of a clobbered package must load it: {stderr}"
    );
    assert!(
        stdout.contains("require-temporal:2026"),
        "the installed package answered the require: {stdout}"
    );

    // A user-added "require" condition rides on imports too, so it must not be
    // what tells a require() from an import.
    let (stdout, stderr, code) = run_nub_with_env(
        "clobber-require",
        "import.mjs",
        &[("NODE_OPTIONS", "--conditions=require")],
    );
    assert_eq!(code, 0, "import under --conditions=require: {stderr}");
    assert!(
        stdout.contains("import-is-global:true"),
        "an import keeps the clobber under --conditions=require: {stdout}"
    );
}

#[test]
fn urlpattern_available() {
    // URLPattern is available under nub. A39 feature-detects before requiring
    // the polyfill: native on Node 24+ (the polyfill is skipped), polyfilled on
    // the 22.15 floor. CI runs on 24+, so this exercises the native branch; the
    // polyfill branch is verified ad-hoc on Node 22.15 (URLPattern absent there).
    let (stdout, stderr, code) = run_nub("urlpattern", "main.ts");
    assert_eq!(code, 0, "URLPattern must work: {stderr}");
    assert!(
        stdout.contains("urlpattern-id:42"),
        "URLPattern.exec named groups: {stdout}"
    );
    assert!(
        stdout.contains("urlpattern-nomatch:true"),
        "URLPattern non-match returns null: {stdout}"
    );
}

#[test]
fn web_locks_spec_behavior() {
    // The fixture asserts shared Web Locks behavior across the hand-rolled polyfill
    // below Node 24.5 and native Web Locks at/above it. For known native Node Web IDL
    // conversion divergences, it requires the spec behavior on the polyfill tier and
    // records the native result separately. On the 18.19–20.x compat legs it also
    // proves the navigator backfill hosts navigator.locks.
    let (stdout, stderr, code) = run_nub("web-locks", "main.mjs");
    assert_eq!(
        code, 0,
        "web-locks spec checks must pass: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("weblocks:ALL-OK"),
        "all web-locks scenarios pass: {stdout}"
    );
}

#[test]
fn navigator_surface_present() {
    // `navigator` is present and well-shaped under nub on every supported Node —
    // native on 21+, backfilled by navigator-shim.mjs on 18.19–20.x — with a
    // `Node.js/<major>` userAgent (never `Nub/…`: brand boundary).
    let (stdout, stderr, code) = run_nub("navigator-shim", "main.mjs");
    assert_eq!(
        code, 0,
        "navigator surface must be well-shaped: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("navshim:ALL-OK"),
        "navigator surface checks pass: {stdout}"
    );
    assert!(
        !stdout.to_lowercase().contains("navshim:ua:nub"),
        "navigator.userAgent must not be nub-branded: {stdout}"
    );
}

#[test]
fn jsonc_import_works() {
    let (stdout, stderr, code) = run_nub("jsonc-import", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("host=localhost"));
    assert!(stdout.contains("port=5432"));
    assert!(stdout.contains("db=test_db"));
    assert!(stdout.contains("OK"));
}

#[test]
fn version_flag_copies_nodes_format_with_resolved_node_on_stderr() {
    let output = scratch::nub()
        .arg("--version")
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // stdout copies `node --version`: exactly `v<semver>`, nothing else — so
    // `$(nub --version)` is drop-in for scripts that parse node's output.
    assert!(
        stdout.trim().starts_with('v')
            && stdout.trim()[1..].split('.').count() == 3
            && !stdout.contains("nub"),
        "stdout must be bare v<semver>: {stdout:?}"
    );
    // The resolved Node is best-effort STDERR, never stdout. It now resolves
    // spawn-free (cache / store-dir-name only), so a COLD discovery cache may
    // legitimately omit it — assert only the shape WHEN present, and that the
    // brand-correct prefix is on stderr, never stdout.
    if stderr.contains("» node v") {
        assert!(
            stderr.contains("from PATH")
                || stderr.contains("resolved from")
                || stderr.contains("nub's cache"),
            "resolved-node line must carry provenance: {stderr:?}"
        );
    }
    assert!(
        !stdout.contains("node v"),
        "resolved node belongs on stderr, never stdout: {stdout:?}"
    );
    assert_eq!(output.status.code(), Some(0));
}

/// REGRESSION (the maintainer, 2026-06-13): `nub --version` hung for SECONDS when the
/// box's `node` startup was slow, because it spawned `node --version` purely to
/// print the courtesy resolved-Node stderr line. A version query must be
/// near-instant and must NEVER spawn Node / network / provision.
///
/// Proof by SENTINEL, not timing (timing is flaky under parallel test load): a
/// fake `node` that writes a marker file on EVERY invocation sits on PATH as the
/// only reachable node, with a pin it satisfies. The discovery cache is
/// PRE-WARMED with that node's version. After `nub --version`, the marker must
/// NOT exist — direct proof the binary was never run — and the cached version
/// must appear on stderr (resolved for free). (Unix only — the shim is `#!/bin/sh`.)
#[cfg(unix)]
#[test]
fn version_flag_never_spawns_node_even_when_node_is_slow() {
    use std::time::UNIX_EPOCH;

    let tmp = unique_test_cache();
    let proj = tmp.join("proj");
    let bin = tmp.join("bin");
    let cache = tmp.join("cache");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(cache.join("nub")).unwrap();

    // A `node` that records every invocation, then sleeps — the slow-startup box,
    // distilled. The marker file is the spawn detector; the sleep makes a stray
    // spawn unmissable in CI wall-time even if the marker check ever regressed.
    let marker = tmp.join("node-was-spawned");
    let fake_node = bin.join("node");
    nub_core::test_support::write_executable(
        &fake_node,
        &format!(
            "#!/bin/sh\ntouch '{}'\nsleep 3\necho v22.16.0\n",
            marker.to_string_lossy()
        ),
    );

    // A pin the fake node satisfies, so discovery would pick it.
    std::fs::write(
        proj.join("package.json"),
        r#"{"engines":{"node":">=22.0.0"}}"#,
    )
    .unwrap();

    // PRE-WARM the discovery cache for the fake node (path + current mtime), so a
    // spawn-free `--version` can report its version without ever running it.
    let mtime = std::fs::metadata(&fake_node)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache_json = format!(
        r#"{{"{}":{{"kind":"binary","version":"22.16.0","mtime":{mtime}}}}}"#,
        fake_node.to_string_lossy()
    );
    std::fs::write(cache.join("nub").join("node-discovery.json"), cache_json).unwrap();

    let output = scratch::nub()
        .arg("--version")
        .current_dir(&proj)
        .env("PATH", &bin) // ONLY the fake node is reachable
        .env("XDG_CACHE_HOME", &cache)
        .output()
        .expect("failed to spawn nub");

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    // The whole point: `node` was NEVER executed for a version query.
    assert!(
        !marker.exists(),
        "`nub --version` must not spawn node, but the node shim ran: {stderr:?}"
    );
    // It still reports the resolved Node — read for free from the warm cache.
    assert!(
        stderr.contains("» node v22.16.0"),
        "warm cache should report node v22.16.0 spawn-free: {stderr:?}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn node_which_prints_path_to_stdout() {
    let output = scratch::nub()
        .args(["node", "which"])
        .output()
        .expect("failed to spawn nub");
    // Path → stdout (capturable); resolution explainer → stderr.
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(
        stdout.contains("node"),
        "expected a node path on stdout, got: {stdout}"
    );
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn bare_node_prints_status_then_help() {
    // Bare `nub node` is a command group: it ALWAYS prints the verb listing, and
    // PREPENDS the resolved-Node status block WHEN a Node resolves. The status
    // block is environment-dependent — on a clean machine whose only Node is
    // below the project's `engines.node` floor (the CI compat-tier legs), nothing
    // resolves and the block says why instead. So this test asserts
    // the stable contract (verb listing always present; exit 0) plus the
    // status-THEN-help ordering invariant only when the status block appears.
    let bare = scratch::nub()
        .arg("node")
        .output()
        .expect("failed to spawn nub node");
    let bare_stdout = String::from_utf8_lossy(&bare.stdout);
    assert_eq!(bare.status.code(), Some(0), "bare `nub node` exits cleanly");
    // The verb listing is the environment-independent part — always present.
    assert!(
        bare_stdout.contains("Commands:") && bare_stdout.contains("which"),
        "bare `nub node` always prints the verb listing: {bare_stdout}"
    );
    // The status block is keyed on the block-specific `  path  ` prefix (the
    // verb listing's `resolved` substring appears in a command description). When
    // present, it must come BEFORE the help — status THEN help.
    if let Some(path_idx) = bare_stdout.find("\n  path  ") {
        let help_idx = bare_stdout.find("Commands:").expect("verb listing present");
        assert!(
            path_idx < help_idx,
            "status block must precede the help text: {bare_stdout}"
        );
    }

    let help = scratch::nub()
        .args(["node", "-h"])
        .output()
        .expect("failed to spawn nub node -h");
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert_eq!(help.status.code(), Some(0), "`nub node -h` exits cleanly");
    assert!(
        help_stdout.contains("Commands:") && help_stdout.contains("which"),
        "`nub node -h` prints the verb listing: {help_stdout}"
    );
    assert!(
        !help_stdout.contains("\n  path  ") && !help_stdout.starts_with("node "),
        "`nub node -h` prints help only, no status block: {help_stdout}"
    );
}

#[test]
fn top_level_short_and_long_help_are_distinct() {
    let short = scratch::nub()
        .arg("-h")
        .output()
        .expect("failed to spawn nub -h");
    let short_stdout = String::from_utf8_lossy(&short.stdout);
    assert_eq!(short.status.code(), Some(0), "nub -h exits cleanly");
    assert!(
        short_stdout.contains("Headline commands:"),
        "short help should lead with Nub's headline surfaces: {short_stdout}"
    );
    assert!(
        short_stdout.contains("Package manager commands:"),
        "short help should include the PM command section: {short_stdout}"
    );
    assert!(
        short_stdout.contains("find-hash"),
        "PM section should enumerate the fuller command surface: {short_stdout}"
    );
    assert!(
        short_stdout.contains("patch-commit"),
        "PM section should enumerate package patching verbs: {short_stdout}"
    );
    assert!(
        short_stdout.contains("nub --help"),
        "short help points at verbose help: {short_stdout}"
    );
    assert!(
        !short_stdout.contains("NODE_OPTIONS"),
        "short help omits env reference: {short_stdout}"
    );

    let long = scratch::nub()
        .arg("--help")
        .output()
        .expect("failed to spawn nub --help");
    let long_stdout = String::from_utf8_lossy(&long.stdout);
    assert_eq!(long.status.code(), Some(0), "nub --help exits cleanly");
    assert!(
        long_stdout.contains("all-in-one Node.js toolkit"),
        "long help should identify nub: {long_stdout}"
    );
    assert!(
        long_stdout.contains("NODE_OPTIONS"),
        "long help should include env reference: {long_stdout}"
    );
    assert_ne!(
        short_stdout, long_stdout,
        "nub -h and nub --help intentionally differ"
    );
}

#[test]
fn node_mode_help_and_version_pass_through_to_node() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();

    for flag in ["-h", "--help"] {
        let output = scratch::nub()
            .args(["--node", flag])
            .current_dir(&dir)
            .output()
            .expect("failed to spawn nub --node help");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(0),
            "nub --node {flag} exits cleanly"
        );
        assert!(
            stdout.contains("Usage: node"),
            "nub --node {flag} should print Node help: {stdout}"
        );
        assert!(
            !stdout.contains("all-in-one Node.js toolkit"),
            "nub --node {flag} must not print nub help: {stdout}"
        );
    }

    let version = scratch::nub()
        .args(["--node", "-v"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub --node -v");
    let stdout = String::from_utf8_lossy(&version.stdout);
    assert_eq!(
        version.status.code(),
        Some(0),
        "nub --node -v exits cleanly"
    );
    assert!(
        stdout.trim_start().starts_with('v'),
        "nub --node -v should print Node's version: {stdout}"
    );
    assert!(
        !stdout.contains("nub"),
        "nub --node -v must not print nub's version banner: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_file_errors() {
    let output = scratch::nub()
        .arg("/nonexistent/file.ts")
        .output()
        .expect("failed to spawn nub");
    assert_ne!(output.status.code(), Some(0));
}

#[test]
fn regexp_escape_polyfill_matches_native() {
    // RegExp.escape is native on Node 24+ and polyfilled (spec-faithful) on the
    // 22.x floor — both must be byte-identical. On the dev box this exercises
    // native; the matrix run on Node 22.13 (ci.yml) is what validates the
    // polyfill. Covers the inputs the old reduced-fidelity version got wrong:
    // a leading letter (→ \x61), whitespace (space → \x20), and "other
    // punctuators" (comma → \x2c, hyphen → \x2d).
    let (stdout, stderr, code) = run_nub("regexp-escape", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains(r#""\\x61\\.b\\*c""#),
        "leading-letter + syntax chars: {stdout}"
    );
    assert!(
        stdout.contains(r#""\\x61\\x20b\\tc""#),
        "whitespace (space→\\x20, tab→\\t): {stdout}"
    );
    assert!(
        stdout.contains(r#""\\x61\\x2cb\\x2dc""#),
        "other punctuators (,→\\x2c, -→\\x2d): {stdout}"
    );
    assert!(
        stdout.contains(r#""😀x""#),
        "astral code points pass through: {stdout}"
    );
}

#[test]
fn node_compile_cache_zero_disables_the_transpile_cache() {
    // NODE_COMPILE_CACHE=0 is Node's compile-cache disable signal; nub honors it
    // as "no caching in this pipeline" (transpile-cache.md) — so its transpile
    // cache is not written/read either. Otherwise the documented escape hatch is
    // a no-op.
    let transpiled = scratch::home().join(".cache/nub/transpile");
    let (stdout, stderr, code) =
        run_nub_with_env("vanilla-ts", "main.ts", &[("NODE_COMPILE_CACHE", "0")]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(!stdout.is_empty(), "script still runs: {stdout}");
    assert!(
        !transpiled.exists(),
        "NODE_COMPILE_CACHE=0 must not create the transpile cache dir"
    );

    // Control: a default run DOES write the transpile cache (proving the test
    // would catch a regression where the env check is dropped).
    let (_o, _e, c) = run_nub("vanilla-ts", "main.ts");
    assert_eq!(c, 0);
    assert!(
        transpiled.exists(),
        "a default run should write the transpile cache"
    );
}

#[test]
fn polyfills_available() {
    // Pure-runtime polyfill availability (no fixture project config involved), so
    // the script lives in its OWN tmpdir — never written into the checked-in
    // fixture tree — with an isolated cache. A panic can't strand a temp file in
    // the repo, and concurrent runs never share the real `~/.cache/nub`.
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let test_file = work.join("_polyfill_check.ts");
    std::fs::write(
        &test_file,
        "console.log(typeof RegExp.escape, typeof Error.isError, typeof Promise.try)\n",
    )
    .unwrap();

    let output = scratch::nub()
        .arg(test_file.to_str().unwrap())
        .current_dir(&work)
        .output()
        .expect("failed to spawn nub");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout, "function function function", "stderr: {stderr}");
}

#[test]
fn base64_and_resource_management_polyfills() {
    // Uint8Array base64/hex (native Node 25+) and DisposableStack /
    // AsyncDisposableStack / SuppressedError (native Node 24+) are polyfilled below
    // their floors. On the dev box this exercises native; the ci.yml Node-matrix
    // floor legs (22.13, 20.x, 18.19) are what validate the polyfill branch. The
    // polyfills are verified byte-for-byte against Node native in the runtime
    // batteries; this asserts the feature is reachable + correct through nub's real
    // preload chain (round-trip, LIFO disposal, SuppressedError aggregation).
    // Pure-runtime polyfill checks — written to an isolated tmpdir (not the
    // checked-in fixture tree) with an isolated cache, for the same hermeticity
    // reasons as `polyfills_available`.
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let test_file = work.join("_erm_check.mjs");
    std::fs::write(
        &test_file,
        r#"
const bytes = new TextEncoder().encode("Hi, Nub! \u{1F389}");
const okB64 = new TextDecoder().decode(Uint8Array.fromBase64(bytes.toBase64())) === "Hi, Nub! \u{1F389}";
const okUrl = bytes.toBase64({ alphabet: "base64url", omitPadding: true }).indexOf("=") === -1;
const okHex = new TextDecoder().decode(Uint8Array.fromHex(bytes.toHex())) === "Hi, Nub! \u{1F389}";
const order = [];
{
  const d = new DisposableStack();
  d.defer(() => order.push("a"));
  d.use({ [Symbol.dispose]() { order.push("b"); } });
  d.dispose();
}
let agg = "";
try {
  const d = new DisposableStack();
  d.defer(() => { throw new Error("first"); });
  d.defer(() => { throw new Error("second"); });
  d.dispose();
} catch (e) {
  agg = e.constructor.name + ":" + e.error.message + "/" + e.suppressed.message;
}
// .error/.suppressed are non-enumerable on native — assert the floor matches.
const aggKeys = Object.keys(new SuppressedError(1, 2)).length;
const a = new AsyncDisposableStack();
let asyncRan = false;
a.defer(() => { asyncRan = true; });
await a.disposeAsync();
console.log(JSON.stringify({ okB64, okUrl, okHex, order: order.join(","), agg, aggKeys, asyncRan }));
"#,
    )
    .unwrap();

    let output = scratch::nub()
        .arg(test_file.to_str().unwrap())
        .current_dir(&work)
        .output()
        .expect("failed to spawn nub");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout,
        r#"{"okB64":true,"okUrl":true,"okHex":true,"order":"b,a","agg":"SuppressedError:first/second","aggKeys":0,"asyncRan":true}"#,
        "stderr: {stderr}"
    );
}

#[test]
fn polyfills_never_clobber_native() {
    // THE no-clobber guard. Installs a recognizable sentinel on every surface any
    // installer in runtime/polyfills.cjs touches, runs installSyncPolyfills, and
    // fails if a single sentinel was replaced. A polyfill that overwrites rather
    // than defers to an existing implementation cannot survive this test.
    //
    // Deliberately driven by PLAIN `node` against the runtime file rather than
    // through the nub binary: the preload necessarily runs before any user code, so
    // sentinels could not be planted first. Running under the host node means the
    // CI Node-matrix legs exercise it across versions for free — on a newer Node
    // most surfaces are genuinely native, which is exactly the case that matters.
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let polyfills = Path::new(&manifest).join("../../runtime/polyfills.cjs");
    assert!(polyfills.is_file(), "missing {}", polyfills.display());

    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let script = work.join("_noclobber.mjs");
    std::fs::write(
        &script,
        r#"
import { createRequire } from "node:module";
const TAP = Object.getPrototypeOf(Int8Array.prototype);
const IP = Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]()));
const AIP = Object.getPrototypeOf(Object.getPrototypeOf(Object.getPrototypeOf((async function* () {})())));
const targets = [
  [Promise, "allKeyed"], [Promise, "allSettledKeyed"], [Promise, "withResolvers"], [Promise, "try"],
  [RegExp, "escape"], [Error, "isError"], [URL, "parse"],
  [String.prototype, "isWellFormed"], [String.prototype, "toWellFormed"],
  [Object, "groupBy"], [Map, "groupBy"],
  [Array.prototype, "toSorted"], [Array.prototype, "toReversed"], [Array.prototype, "toSpliced"], [Array.prototype, "with"],
  [TAP, "toSorted"], [TAP, "toReversed"], [TAP, "with"],
  [ArrayBuffer.prototype, "transfer"], [ArrayBuffer.prototype, "transferToFixedLength"], [Atomics, "pause"],
  [Set.prototype, "union"], [Set.prototype, "intersection"], [Set.prototype, "difference"],
  [Set.prototype, "symmetricDifference"], [Set.prototype, "isSubsetOf"], [Set.prototype, "isSupersetOf"],
  [Set.prototype, "isDisjointFrom"], [Array, "fromAsync"],
  [Map.prototype, "getOrInsert"], [Map.prototype, "getOrInsertComputed"],
  [WeakMap.prototype, "getOrInsert"], [WeakMap.prototype, "getOrInsertComputed"],
  [Math, "sumPrecise"],
  [IP, "map"], [IP, "filter"], [IP, "take"], [IP, "drop"], [IP, "flatMap"], [IP, "reduce"],
  [IP, "toArray"], [IP, "some"], [IP, "every"], [IP, "find"], [IP, "forEach"],
  [IP, "chunks"], [IP, "windows"], [IP, "includes"], [IP, "join"], [IP, Symbol.dispose], [AIP, Symbol.asyncDispose],
  [Uint8Array.prototype, "toBase64"], [Uint8Array.prototype, "toHex"], [Uint8Array, "fromBase64"],
  [globalThis, "DisposableStack"], [globalThis, "AsyncDisposableStack"],
  [globalThis, "SuppressedError"], [globalThis, "reportError"],
];
if (globalThis.Iterator) {
  for (const k of ["from", "concat", "zip", "zipKeyed"]) targets.push([globalThis.Iterator, k]);
}
const planted = [];
for (const [holder, key] of targets) {
  const sentinel = function nubSentinel() {};
  Object.defineProperty(holder, key, { value: sentinel, writable: true, enumerable: false, configurable: true });
  planted.push([holder, key, sentinel]);
}
// JSON.parse exists everywhere, so its detect probes behavior: plant one that
// already honors `{ freeze: true }`, as a native implementation would.
const jsonParse = JSON.parse;
const jsonSentinel = function nubSentinel(text) {
  return Object.freeze(Object.setPrototypeOf(jsonParse(text), null));
};
Object.defineProperty(JSON, "parse", { value: jsonSentinel, writable: true, enumerable: false, configurable: true });
planted.push([JSON, "parse", jsonSentinel]);
// The accessors in the set need their own sentinel shape.
const accessors = [[ArrayBuffer.prototype, "detached"], [Intl.Locale.prototype, "variants"]];
for (const [holder, key] of accessors) {
  Object.defineProperty(holder, key, {
    get: function nubSentinelGetter() { return "SENTINEL"; },
    enumerable: false, configurable: true,
  });
}
const NativeLocale = Intl.Locale;
createRequire(import.meta.url)(process.argv[2]).installSyncPolyfills({});
const clobbered = planted.filter(([h, k, s]) => h[k] !== s).map(([, k]) => String(k));
for (const [holder, key] of accessors) {
  const d = Object.getOwnPropertyDescriptor(holder, key);
  if (!d || d.get?.name !== "nubSentinelGetter") clobbered.push(key);
}
if (Intl.Locale !== NativeLocale) clobbered.push("Intl.Locale");
console.log(JSON.stringify({ checked: planted.length + accessors.length + 1, clobbered }));
"#,
    )
    .unwrap();

    let output = scratch::command(target_node_path())
        .arg(&script)
        .arg(&polyfills)
        .current_dir(&work)
        .output()
        .expect("failed to spawn node");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("bad output {stdout:?} ({e}); stderr: {stderr}"));
    assert_eq!(
        parsed["clobbered"].as_array().map(Vec::len),
        Some(0),
        "polyfills overwrote an existing implementation: {} (stderr: {stderr})",
        parsed["clobbered"]
    );
    // Guard against the target list silently emptying out.
    assert!(
        parsed["checked"].as_u64().unwrap_or(0) >= 50,
        "expected >=50 surfaces checked, got {}",
        parsed["checked"]
    );
}

#[test]
fn iterator_stage4_helpers_and_promise_try_follow_spec() {
    // The final Stage 4 text of iterator chunking/includes/join, plus the generic
    // `this` of Promise.try. Promise.try is deleted first so its fallback runs on 23+
    // too, and includes/join are native from Node 27; each case below
    // is one the pre-Stage-4 polyfill got wrong. Full conformance is checked against
    // test262 (built-ins/Iterator/prototype, built-ins/Promise/try); this pins the
    // observable contract. Plain `node` against the runtime file, as the no-clobber
    // test above, so the CI Node matrix covers both tiers.
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let polyfills = Path::new(&manifest).join("../../runtime/polyfills.cjs");

    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let script = work.join("_iterator_stage4.mjs");
    std::fs::write(
        &script,
        r#"
import { createRequire } from "node:module";
const IP = Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]()));
for (const k of ["chunks", "windows", "includes", "join"]) delete IP[k];
delete Promise.try;
createRequire(import.meta.url)(process.argv[2]).installSyncPolyfills({});

const failures = [];
const check = (name, fn) => {
  try {
    if (fn() !== true) failures.push(name);
  } catch (e) {
    failures.push(`${name}: ${e}`);
  }
};
const throws = (Err, fn) => {
  try {
    fn();
  } catch (e) {
    return e instanceof Err;
  }
  return false;
};
const it = () => [1, 2, 3].values();
// A receiver whose `next` must never be read, counting `return()` calls.
const closable = () => {
  const o = { closed: 0, get next() { throw new Error("next was read"); }, return() { o.closed++; return {}; } };
  return o;
};

check("windows undersized", () =>
  JSON.stringify(it().windows(5, "allow-partial").toArray()) === "[[1,2,3]]" &&
  it().windows(5).toArray().length === 0 &&
  JSON.stringify(it().windows(2, "allow-partial").toArray()) === "[[1,2],[2,3]]" &&
  throws(TypeError, () => it().windows(2, "bogus")));
check("includes skippedElements", () =>
  it().includes(1, 1) === false && it().includes(2, 1) === true && it().includes(3, Infinity) === false &&
  throws(TypeError, () => it().includes(1, 1.5)) && throws(TypeError, () => it().includes(1, "1")) &&
  throws(RangeError, () => it().includes(1, -1)) && throws(RangeError, () => it().includes(1, 2 ** 53)));
check("sizes are not coerced", () =>
  throws(TypeError, () => it().chunks(2.5)) && throws(TypeError, () => it().chunks("2")) &&
  throws(RangeError, () => it().chunks(0)) && throws(RangeError, () => it().windows(2 ** 32)));
check("a bad argument closes the receiver before reading next", () =>
  [["chunks", [0]], ["windows", [1, "x"]], ["includes", [0, -1]], ["join", [Symbol()]]]
    .map(([m, args]) => {
      const o = closable();
      try { IP[m].apply(o, args); } catch {}
      return o.closed;
    })
    .join() === "1,1,1,1");
check("join uses ToString and closes on failure", () => {
  let closed = 0;
  const src = { next: () => ({ done: false, value: Symbol() }), return() { closed++; return {}; } };
  return throws(TypeError, () => it().join(Symbol())) && throws(TypeError, () => IP.join.call(src)) && closed === 1;
});
check("return() before next() closes the source once", () => {
  let closed = 0;
  const src = { next: () => ({ done: false, value: 1 }), return() { closed++; return {}; } };
  const h = IP.chunks.call(src, 2);
  h.return();
  h.return();
  return closed === 1;
});
class Sub extends Promise {}
check("Promise.try constructs from this", () =>
  Sub.try(() => 1) instanceof Sub && throws(TypeError, () => Promise.try.call(1, () => 1)));
console.log(JSON.stringify(failures));
"#,
    )
    .unwrap();

    let output = scratch::command(target_node_path())
        .arg(&script)
        .arg(&polyfills)
        .current_dir(&work)
        .output()
        .expect("failed to spawn node");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout, "[]",
        "spec cases the polyfill failed (stderr: {stderr})"
    );
}

#[test]
fn json_parse_options_follow_spec() {
    // The Stage 2.7 spec text of JSON.parse options (proposal-json-parseimmutable).
    // No engine ships it, so the first check pins that the polyfill, not native, is
    // under test. test262 has no tests for the proposal yet; its existing JSON.parse
    // suite passes identically with the wrapper installed. Plain `node` against the
    // runtime file, as the no-clobber test above, so the CI Node matrix covers both
    // tiers.
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let polyfills = Path::new(&manifest).join("../../runtime/polyfills.cjs");

    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let script = work.join("_json_parse_options.mjs");
    std::fs::write(
        &script,
        r#"
import { createRequire } from "node:module";
// A parser installed by an earlier preload that rejects a non-callable second
// argument: the install-time probe must not abort on it.
const engineParse = JSON.parse;
const nativeParse = function parse(text, reviver) {
  if (reviver !== undefined && typeof reviver !== "function") throw new TypeError("reviver");
  return engineParse(text, reviver);
};
JSON.parse = nativeParse;
createRequire(import.meta.url)(process.argv[2]).installSyncPolyfills({});

const failures = [];
const check = (name, fn) => {
  try {
    if (fn() !== true) failures.push(name);
  } catch (e) {
    failures.push(`${name}: ${e}`);
  }
};
const throws = (Err, fn) => {
  try {
    fn();
  } catch (e) {
    return e instanceof Err;
  }
  return false;
};
const proto = Object.getPrototypeOf;
const deepFrozen = (v) =>
  typeof v !== "object" || v === null || (Object.isFrozen(v) && Object.values(v).every(deepFrozen));
const text = '{"a":[1,{"b":{}}],"__proto__":{"c":1}}';

check("the polyfill is installed with the builtin's shape", () =>
  JSON.parse !== nativeParse && JSON.parse.length === 2 && JSON.parse.name === "parse" &&
  throws(TypeError, () => new JSON.parse("1")));
check("freeze deep-freezes and defaults preferNullPrototype to true", () => {
  const r = JSON.parse(text, { freeze: true });
  return deepFrozen(r) && proto(r) === null && proto(r.a[1].b) === null && proto(r.a) === Array.prototype &&
    Object.hasOwn(r, "__proto__") && r.__proto__.c === 1;
});
check("preferNullPrototype is independent of freeze when given", () => {
  const kept = JSON.parse(text, { freeze: true, preferNullPrototype: false });
  const bare = JSON.parse(text, { preferNullPrototype: true });
  return deepFrozen(kept) && proto(kept.a[1]) === Object.prototype &&
    proto(bare.a[1]) === null && !Object.isFrozen(bare) && !Object.isFrozen(bare.a);
});
check("options are never coerced", () =>
  [1, "true", null, new Boolean(true)].every((v) =>
    throws(TypeError, () => JSON.parse("{}", { freeze: v })) &&
    throws(TypeError, () => JSON.parse("{}", { preferNullPrototype: v }))));
check("ToString(text), then freeze, then preferNullPrototype, then the parse", () => {
  const order = [];
  const src = { toString() { order.push("text"); return "{"; } };
  const opts = {
    get freeze() { order.push("freeze"); return true; },
    get preferNullPrototype() { order.push("preferNullPrototype"); return true; },
  };
  return throws(SyntaxError, () => JSON.parse(src, opts)) &&
    order.join() === "text,freeze,preferNullPrototype";
});
check("a callable is a reviver and its option-named properties are ignored", () => {
  const keys = [];
  const reviver = (k, v) => (keys.push(k), typeof v === "number" ? v * 2 : v);
  reviver.freeze = "ignored";
  const r = JSON.parse('{"a":1,"b":[2]}', reviver);
  return keys.join() === "a,0,b," && r.a === 2 && r.b[0] === 4 && !Object.isFrozen(r) &&
    proto(r) === Object.prototype;
});
check("the walk ignores Array.prototype changes made after the preload", () => {
  const AP = Array.prototype;
  const saved = { push: AP.push, pop: AP.pop };
  AP.push = function () { return 0; };
  AP.pop = function () { return undefined; };
  Object.defineProperty(AP, "1", { set() {}, configurable: true });
  try {
    return deepFrozen(JSON.parse('{"x":{"y":[{}]}}', { freeze: true }));
  } finally {
    Object.assign(AP, saved);
    delete AP[1];
  }
});
check("deep nesting is walked without recursion", () => {
  const depth = 100000;
  let node = JSON.parse("[".repeat(depth) + "]".repeat(depth), { freeze: true });
  while (node.length > 0 && Object.isFrozen(node)) node = node[0];
  return node.length === 0 && Object.isFrozen(node);
});
console.log(JSON.stringify(failures));
"#,
    )
    .unwrap();

    let output = scratch::command(target_node_path())
        .arg(&script)
        .arg(&polyfills)
        .current_dir(&work)
        .output()
        .expect("failed to spawn node");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout, "[]",
        "spec cases the polyfill failed (stderr: {stderr})"
    );
}

#[test]
fn esnext_library_polyfills() {
    // The Stage 3+ library families: new Set methods, Array.fromAsync, the Iterator
    // surface (helpers + from/concat/zip/zipKeyed + the Stage 3 chunks/windows/
    // includes/join), Map/WeakMap getOrInsert, Math.sumPrecise and Symbol.metadata.
    // Spec fidelity is verified by batteries that run the SAME assertions against
    // the polyfill and against native; this asserts reachability + correctness
    // through nub's real preload chain. Isolated tmpdir + cache as elsewhere.
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let test_file = work.join("_esnext_check.mjs");
    std::fs::write(
        &test_file,
        r#"
const setOk = [...new Set([1, 2, 3]).union(new Set([4]))].join(",") === "1,2,3,4" &&
  [...new Set([1, 2]).intersection(new Set([2]))].join(",") === "2" &&
  new Set([1]).isSubsetOf(new Set([1, 2])) === true &&
  // The argument only has to be set-like: a size plus callable has/keys.
  [...new Set([1]).union({ size: 1, has: (v) => v === 5, keys: () => [5][Symbol.iterator]() })].join(",") === "1,5";
const fromAsyncOk = (await Array.fromAsync([Promise.resolve(1), 2])).join(",") === "1,2";
const iterOk = [1, 2, 3, 4][Symbol.iterator]().map((x) => x * 2).filter((x) => x > 2).toArray().join(",") === "4,6,8" &&
  Iterator.from([1, 2]).toArray().join(",") === "1,2" &&
  Iterator.concat([1], [2]).toArray().join(",") === "1,2" &&
  JSON.stringify(Iterator.zip([[1, 2], ["a", "b"]]).toArray()) === '[[1,"a"],[2,"b"]]' &&
  Iterator.zipKeyed({ a: [1], b: [2] }).toArray()[0].a === 1 &&
  JSON.stringify([1, 2, 3][Symbol.iterator]().chunks(2).toArray()) === "[[1,2],[3]]" &&
  [1, 2, 3][Symbol.iterator]().includes(2) === true &&
  [1, 2][Symbol.iterator]().join("-") === "1-2";
const m = new Map();
const mapOk = m.getOrInsert("a", 1) === 1 && m.getOrInsert("a", 9) === 1 &&
  m.getOrInsertComputed("b", () => 2) === 2;
// Exact summation: a left-to-right reduce overflows to Infinity here.
const sumOk = Math.sumPrecise([1e308, 1e308, -1e308, -1e308]) === 0 &&
  Math.sumPrecise([1, 1e100, 1, -1e100]) === 2;
const symOk = typeof Symbol.metadata === "symbol";
const parsed = JSON.parse('{"a":[{}]}', { freeze: true });
const jsonOk = Object.isFrozen(parsed.a[0]) && Object.getPrototypeOf(parsed) === null;
console.log(JSON.stringify({ setOk, fromAsyncOk, iterOk, mapOk, sumOk, symOk, jsonOk }));
"#,
    )
    .unwrap();

    let output = scratch::nub()
        .arg(test_file.to_str().unwrap())
        .current_dir(&work)
        .output()
        .expect("failed to spawn nub");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout,
        r#"{"setOk":true,"fromAsyncOk":true,"iterOk":true,"mapOk":true,"sumOk":true,"symOk":true,"jsonOk":true}"#,
        "stderr: {stderr}"
    );
}

#[test]
fn util_rate_helpers_reach_named_imports_and_require() {
    // Below Node 24.22 / 26.10 the backfill adds both helpers to the util object
    // after `node:util`'s ESM export names are fixed, so the static named import
    // here fails to link unless the resolve hook routes it through the facade. The
    // CI tier legs (18.19 through 22.15) cover both loader tiers; newer Node is
    // native and must come through untouched.
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let test_file = work.join("_util_rate.mjs");
    std::fs::write(
        &test_file,
        r#"
import { debounce, throttle } from "node:util";
import util from "util";
import { createRequire } from "node:module";
const cjs = createRequire(import.meta.url)("util");
const dynamic = await import("node:util");
const same = debounce === util.debounce && throttle === util.throttle &&
  cjs.debounce === debounce && dynamic.throttle === throttle;
const results = await Promise.all([debounce((v) => v + 1, 1)(1), throttle((v) => v * 2, 1, 1)(2)]);
console.log(JSON.stringify({ same, results }));
"#,
    )
    .unwrap();

    let output = scratch::nub()
        .arg(test_file.to_str().unwrap())
        .current_dir(&work)
        .output()
        .expect("failed to spawn nub");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout, r#"{"same":true,"results":[2,4]}"#,
        "stderr: {stderr}"
    );
}

#[test]
fn floor_builtin_polyfills() {
    // Shipped-standard builtins that are native only on a NEWER Node than the
    // 18.19 support floor, so each is a compat-tier-only hole. Spec fidelity is
    // verified separately by a battery that runs the SAME assertions against the
    // polyfill (18.19-21.x) and against NATIVE (22.15+/24/26), so native is the
    // oracle; this asserts reachability + correctness through nub's real preload
    // chain. Isolated tmpdir + cache, as `polyfills_available`.
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let test_file = work.join("_floor_check.mjs");
    std::fs::write(
        &test_file,
        r#"
const urlOk = URL.parse("https://a.example/x").href === "https://a.example/x" && URL.parse("!!") === null;
const strOk = "a\uD800b".isWellFormed() === false && "a\uD800b".toWellFormed() === "a\uFFFDb";
const grouped = Object.groupBy([1, 2, 3], (n) => (n % 2 ? "odd" : "even"));
const groupOk = Object.getPrototypeOf(grouped) === null &&
  grouped.odd.join(",") === "1,3" &&
  Map.groupBy([1, 2], (n) => n % 2).get(1).join(",") === "1";
const copyOk = [3, 1, 2].toSorted().join(",") === "1,2,3" &&
  [3, 1, 2].toReversed().join(",") === "2,1,3" &&
  [3, 1, 2].with(0, 9).join(",") === "9,1,2" &&
  [3, 1, 2].toSpliced(1, 1).join(",") === "3,2" &&
  new Int8Array([3, 1]).toSorted().constructor === Int8Array;
// transfer must perform a REAL detach, not just zero the length.
const buf = new ArrayBuffer(2);
new Uint8Array(buf).set([7, 8]);
const moved = buf.transfer();
let viewThrew = false;
try { new Uint8Array(buf); } catch { viewThrew = true; }
const abOk = [...new Uint8Array(moved)].join(",") === "7,8" && buf.detached === true &&
  viewThrew && new ArrayBuffer(0).detached === false;
const pauseOk = Atomics.pause() === undefined;
console.log(JSON.stringify({ urlOk, strOk, groupOk, copyOk, abOk, pauseOk }));
"#,
    )
    .unwrap();

    let output = scratch::nub()
        .arg(test_file.to_str().unwrap())
        .current_dir(&work)
        .output()
        .expect("failed to spawn nub");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout,
        r#"{"urlOk":true,"strOk":true,"groupOk":true,"copyOk":true,"abOk":true,"pauseOk":true}"#,
        "stderr: {stderr}"
    );
}

#[test]
fn keyed_promise_combinator_polyfills() {
    // Promise.allKeyed / Promise.allSettledKeyed (TC39 "await dictionary", Stage 3)
    // ship in no engine, so this exercises the polyfill on every Node — there is no
    // native branch to fall through to. Spec fidelity is verified separately by the
    // differential battery (18.19 through 26.5); this asserts the API is reachable
    // and correct through nub's real preload chain, on the three semantics a naive
    // implementation gets wrong: the result object's NULL prototype, own-enumerable
    // keys INCLUDING symbols, and non-enumerable installation on `Promise`.
    // Isolated tmpdir + cache for the same hermeticity reasons as
    // `polyfills_available`.
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let test_file = work.join("_keyed_check.mjs");
    std::fs::write(
        &test_file,
        r#"
const sym = Symbol("s");
const src = Object.create(
  { inherited: Promise.resolve("leaked") },
  {
    shape: { value: Promise.resolve("square"), enumerable: true },
    mass: { value: 12, enumerable: true },
    hidden: { value: Promise.resolve("leaked"), enumerable: false },
    [sym]: { value: Promise.resolve("sym"), enumerable: true },
  },
);
const dict = await Promise.allKeyed(src);
const { shape, mass } = dict;
const keyed = shape === "square" && mass === 12 && dict[sym] === "sym";
const scoped = !("hidden" in dict) && !("inherited" in dict);
const nullProto = Object.getPrototypeOf(dict) === null;
const settled = await Promise.allSettledKeyed({
  ok: Promise.resolve(1),
  bad: Promise.reject(new Error("nope")),
});
const statuses = settled.ok.status + "/" + settled.bad.status + "/" + settled.bad.reason.message;
let rejected = "";
try {
  await Promise.allKeyed({ a: Promise.reject(new Error("first")), b: Promise.resolve(2) });
} catch (e) {
  rejected = e.message;
}
// Promise.withResolvers: native on Node 22+, polyfilled on the 18.19-21.x compat
// tier where it was previously missing entirely.
const wr = Promise.withResolvers();
wr.resolve("wr-ok");
const withResolvers =
  Object.getPrototypeOf(wr) === Object.prototype &&
  Object.keys(wr).join(",") === "promise,resolve,reject" &&
  (await wr.promise) === "wr-ok";
// The additive contract: nub's additions stay invisible to enumeration.
const hidden = Object.keys(Promise).filter(
  (k) => k.endsWith("Keyed") || k === "withResolvers",
).length;
console.log(
  JSON.stringify({ keyed, scoped, nullProto, statuses, rejected, withResolvers, hidden }),
);
"#,
    )
    .unwrap();

    let output = scratch::nub()
        .arg(test_file.to_str().unwrap())
        .current_dir(&work)
        .output()
        .expect("failed to spawn nub");

    let _ = std::fs::remove_dir_all(&work);

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout,
        r#"{"keyed":true,"scoped":true,"nullProto":true,"statuses":"fulfilled/rejected/nope","rejected":"first","withResolvers":true,"hidden":0}"#,
        "stderr: {stderr}"
    );
}

/// Child processes spawned via `execSync("node ...")` inside a Nub-run
/// script should inherit Nub's TypeScript augmentation through the PATH
/// shim — `node` resolves to the shim symlink which points back to `nub`.
#[test]
fn subprocess_inherits_augmentation() {
    let (stdout, stderr, code) = run_nub("subprocess", "parent.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("child-ok:42"),
        "expected 'child-ok:42' in stdout, got: {stdout:?}\nstderr: {stderr}"
    );
}

#[test]
fn three_level_nested_ts_transpilation() {
    let (stdout, stderr, code) = run_nub("nested-spawn", "main.ts");
    assert_eq!(code, 0, "3-level nested spawn failed: {stderr}");
    assert!(stdout.contains("LEVEL1"), "level 1 enum missing: {stdout}");
    assert!(stdout.contains("LEVEL2"), "level 2 enum missing: {stdout}");
    assert!(stdout.contains("LEVEL3"), "level 3 enum missing: {stdout}");
    let l1 = stdout.find("LEVEL1").unwrap();
    let l2 = stdout.find("LEVEL2").unwrap();
    let l3 = stdout.find("LEVEL3").unwrap();
    assert!(
        l1 < l2 && l2 < l3,
        "levels should appear in order: {stdout}"
    );

    // NODE_OPTIONS must not grow with nesting depth (task 5.2).
    let extract_len = |tag: &str| -> usize {
        stdout
            .lines()
            .find(|l| l.starts_with(tag))
            .and_then(|l| l.split(':').nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let len1 = extract_len("opts1:");
    let len2 = extract_len("opts2:");
    let len3 = extract_len("opts3:");
    assert!(len1 > 0, "NODE_OPTIONS should be set: {stdout}");
    assert_eq!(
        len1, len2,
        "NODE_OPTIONS grew from level 1 to 2: {len1} vs {len2}"
    );
    assert_eq!(
        len2, len3,
        "NODE_OPTIONS grew from level 2 to 3: {len2} vs {len3}"
    );
}

#[test]
fn fork_ts_with_ipc() {
    let (stdout, stderr, code) = run_nub("nested-spawn", "fork-parent.ts");
    assert_eq!(code, 0, "fork .ts should work: {stderr}");
    assert!(
        stdout.contains("echo:42"),
        "IPC message round-trip: {stdout}"
    );
    assert!(
        stdout.contains("tag:forked-child"),
        "enum in forked child: {stdout}"
    );
}

#[test]
fn preload_flag_rides_node_options_only_never_argv() {
    // Dual-channel doubling regression, tier-robust. On the `nub <file>` path the
    // preload flag (fast tier `--require`, compat tier `--import`) must ride
    // NODE_OPTIONS ONLY, never also argv. A tool that rebuilds a fork's flags by
    // MERGING process.execArgv + NODE_OPTIONS (Next `next build`, jest-worker)
    // would otherwise collect the preload path TWICE and space-join the quoted
    // duplicate into one broken `--require "a b"`, killing the fork with
    // `Cannot find module 'a b'`. The invariant that kills the bug on EVERY tier:
    // the preload is present in NODE_OPTIONS, ABSENT from execArgv, so a merge
    // collects it exactly once. (Verified failing pre-fix — `preload-in-argv:true`,
    // `preload-merged-count:2` — on both the fast and compat tiers.)
    let (stdout, stderr, code) = run_nub("nested-spawn", "fork-reconstruct-parent.ts");
    assert_eq!(code, 0, "reconstruct parent should exit 0: {stderr}");
    assert!(
        stdout.contains("preload-in-argv:false"),
        "the preload flag must NOT be on argv (argv+NODE_OPTIONS double is the bug): {stdout}"
    );
    assert!(
        stdout.contains("preload-in-node-options:true"),
        "the preload flag must ride NODE_OPTIONS (how the direct child stays augmented): {stdout}"
    );
    assert!(
        stdout.contains("preload-merged-count:1"),
        "a fork that merges execArgv+NODE_OPTIONS must see the preload exactly once: {stdout}"
    );
}

#[test]
fn absolute_path_node_spawn() {
    let (stdout, stderr, code) = run_nub("nested-spawn", "abs-spawn.ts");
    assert_eq!(code, 0, "abs-path spawn should work: {stderr}");
    assert!(
        stdout.contains("abs-exit:0"),
        "child should exit 0: {stdout}"
    );
    assert!(
        stdout.contains("abs-child-ok"),
        "enum transpiled via the inherited NODE_OPTIONS preload: {stdout}"
    );
}

#[test]
fn fifty_concurrent_child_processes() {
    let (stdout, stderr, code) = run_nub("nested-spawn", "concurrent-50.ts");
    assert_eq!(code, 0, "concurrent spawn should work: {stderr}");
    assert!(
        stdout.contains("concurrent:50/50"),
        "all 50 should succeed: {stdout}"
    );
    assert!(stdout.contains("fail:0"), "zero failures: {stdout}");
}

#[test]
fn concurrent_nub_processes_no_shim_collision() {
    // All five with the one temp folder that their shims go to.
    let children: Vec<_> = (0..5)
        .map(|_| {
            scratch::nub()
                .args(["-e", "console.log('pid:' + process.pid)"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("failed to spawn nub")
        })
        .collect();

    let mut pids = Vec::new();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "nub process failed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(pid) = stdout.trim().strip_prefix("pid:") {
            pids.push(pid.to_string());
        }
    }
    assert_eq!(pids.len(), 5, "all 5 should produce distinct PIDs");
    let unique: std::collections::HashSet<&String> = pids.iter().collect();
    assert_eq!(unique.len(), 5, "PIDs should be unique: {pids:?}");
}

#[test]
#[cfg(windows)]
fn running_windows_nub_cleans_hardlinked_path_shim() {
    let nub = scratch::nub_binary();
    let root = nub.parent().unwrap().join(format!(
        "nub-running-hardlink-cleanup-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();

    // Keep TEMP on the executable's volume and verify this filesystem actually
    // supports hardlinks, so the child exercises publication from its mapped
    // nub.exe rather than the cross-volume copy fallback.
    let probe = root.join("hardlink-probe.exe");
    if let Err(error) = std::fs::hard_link(&nub, &probe) {
        eprintln!("skipping mapped-executable cleanup: hardlinks unavailable: {error}");
        std::fs::remove_dir_all(root).unwrap();
        return;
    }
    std::fs::remove_file(probe).unwrap();

    let script = root.join("probe.cjs");
    std::fs::write(
        &script,
        r#"const fs = require('node:fs');
const path = require('node:path');
const shim = path.join(process.env.PATH.split(path.delimiter)[0], 'node.exe');
const shimStat = fs.statSync(shim, { bigint: true });
const sourceStat = fs.statSync(process.env.TEST_SOURCE_EXE, { bigint: true });
console.log(`shim-hardlink:${shimStat.dev === sourceStat.dev && shimStat.ino === sourceStat.ino}`);
"#,
    )
    .unwrap();
    let output = scratch::command(&nub)
        .arg(&script)
        .current_dir(&root)
        .env("TEMP", &root)
        .env("TMP", &root)
        .env("TEST_SOURCE_EXE", &nub)
        .output()
        .expect("spawn Nub from a same-volume TEMP");
    assert_eq!(
        output.status.code(),
        Some(0),
        "mapped-executable probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("shim-hardlink:true"),
        "mapped-executable probe did not use a hardlinked PATH shim: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let leaked: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .filter(|name| name.to_string_lossy().starts_with("nub-node-shim-"))
        .collect();
    assert!(
        leaked.is_empty(),
        "running nub.exe leaked PATH shim directories: {leaked:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// Nub must not inject a `nub` global or any `NUB_*` environment
/// variables — the brand stops at the binary boundary.
#[test]
fn brand_boundary_no_globals_no_env() {
    let (stdout, stderr, code) = run_nub("vanilla-ts", "brand_check.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("nub-global:undefined"),
        "expected no globalThis.nub, got: {stdout:?}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("nub-env:0"),
        "expected no NUB_* env vars, got: {stdout:?}\nstderr: {stderr}"
    );
}

/// Workspace -r runs scripts across all packages.
#[test]
fn workspace_recursive_run() {
    let fixture = fixtures_dir().join("monorepo");
    let output = scratch::nub()
        .args(["run", "-r", "build"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(stdout.contains("built-a"), "missing built-a in: {stdout}");
    assert!(stdout.contains("built-b"), "missing built-b in: {stdout}");
    assert!(stdout.contains("built-c"), "missing built-c in: {stdout}");
}

/// `-w` / `--workspace-root` runs the script in the workspace ROOT package, not
/// the member you're standing in (run.md: "targets *only* the root, regardless of
/// cwd"). Regression for the standalone-`-w` bug where it silently fell through to
/// single-package execution and ran the cwd member's script instead.
#[test]
fn workspace_root_flag_runs_root_script_from_member() {
    let dir = scratch::dir().join("nub-wroot");
    let _ = std::fs::remove_dir_all(&dir);
    let foo = dir.join("packages").join("foo");
    std::fs::create_dir_all(&foo).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"root","private":true,"workspaces":["packages/*"],"scripts":{"who":"echo ROOT_RAN"}}"#,
    )
    .unwrap();
    std::fs::write(
        foo.join("package.json"),
        r#"{"name":"foo","scripts":{"who":"echo FOO_RAN"}}"#,
    )
    .unwrap();

    // From inside the member, `-w who` must run the ROOT's `who`.
    let output = scratch::nub()
        .args(["run", "-w", "who"])
        .current_dir(&foo)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(
        stdout.contains("ROOT_RAN"),
        "`-w` from a member must run the workspace ROOT's script; got stdout: {stdout:?}"
    );
    assert!(
        !stdout.contains("FOO_RAN"),
        "`-w` must NOT run the member's own script; got stdout: {stdout:?}"
    );
}

/// `-w` on `exec` runs the root's own binary, in the root.
#[cfg(unix)]
#[test]
fn workspace_root_flag_runs_the_roots_binary_from_a_member() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch::dir().join("nub-wroot-bin");
    let _ = std::fs::remove_dir_all(&dir);
    let foo = dir.join("packages/foo");
    for (package, manifest, says) in [
        (
            &dir,
            r#"{"name":"root","workspaces":["packages/*"]}"#,
            "ROOT",
        ),
        (&foo, r#"{"name":"foo"}"#, "FOO"),
    ] {
        let bin = package.join("node_modules/.bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(package.join("package.json"), manifest).unwrap();
        std::fs::write(bin.join("who"), format!("#!/bin/sh\necho {says} in $PWD\n")).unwrap();
        std::fs::set_permissions(bin.join("who"), PermissionsExt::from_mode(0o755)).unwrap();
    }
    let who = |args: &[&str]| {
        let output = scratch::nub()
            .args(args)
            .env("NUB_SELF_SHIM", "0")
            .current_dir(&foo)
            .output()
            .expect("failed to spawn nub");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let of_member = who(&["exec", "who"]);
    let of_root = [who(&["exec", "-w", "who"]), who(&["-w", "exec", "who"])];
    let _ = std::fs::remove_dir_all(&dir);

    let foo = dir.join("packages/foo");
    assert_eq!(of_member, format!("FOO in {}", foo.display()));
    for said in of_root {
        assert_eq!(said, format!("ROOT in {}", dir.display()));
    }
}

/// `npm_config_reporter=silent` must suppress the `$ <cmd>` run preamble, matching
/// pnpm (which honors `npm_config_reporter=silent` for the same banner). Only
/// `reporter` keys it — `npm_config_loglevel=silent` does NOT suppress in pnpm,
/// so nub must not honor it either.
#[test]
fn npm_config_reporter_silent_suppresses_run_preamble() {
    let dir = scratch::dir().join("nub-rep-silent");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"p","scripts":{"a":"echo RAN_A"}}"#,
    )
    .unwrap();

    let silent = scratch::nub()
        .args(["run", "a"])
        .env("npm_config_reporter", "silent")
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let loud = scratch::nub()
        .args(["run", "a"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let loglevel = scratch::nub()
        .args(["run", "a"])
        .env("npm_config_loglevel", "silent")
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let explicit = scratch::nub()
        .args(["run", "--reporter=append-only", "a"])
        .env("npm_config_reporter", "silent")
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let _ = std::fs::remove_dir_all(&dir);

    let silent_err = String::from_utf8_lossy(&silent.stderr);
    let loud_err = String::from_utf8_lossy(&loud.stderr);
    let loglevel_err = String::from_utf8_lossy(&loglevel.stderr);
    let explicit_err = String::from_utf8_lossy(&explicit.stderr);

    // The script still runs in every case (the var only gates the preamble).
    assert!(String::from_utf8_lossy(&silent.stdout).contains("RAN_A"));
    // reporter=silent drops the `$ echo RAN_A` preamble; the default keeps it.
    assert!(
        !silent_err.contains("$ echo"),
        "npm_config_reporter=silent must suppress the `$ <cmd>` preamble; stderr: {silent_err:?}"
    );
    assert!(
        loud_err.contains("$ echo"),
        "the default run must echo the `$ <cmd>` preamble; stderr: {loud_err:?}"
    );
    assert!(
        loglevel_err.contains("$ echo"),
        "npm_config_loglevel=silent must NOT suppress the preamble (pnpm parity); stderr: {loglevel_err:?}"
    );
    assert!(
        explicit_err.contains("$ echo"),
        "--reporter overrides npm_config_reporter; stderr: {explicit_err:?}"
    );
}

/// `nub run "/regexp/"` runs every script whose name matches the pattern, in
/// package.json order — pnpm's regex script selector. An exact name still runs
/// just that one; a regex matching nothing is a missing-script error.
#[test]
fn run_regex_selector_runs_all_matching_scripts() {
    let dir = scratch::dir().join("nub-run-regex");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"p","scripts":{"build:x":"echo DID_X","lint":"echo DID_LINT","build:y":"echo DID_Y"}}"#,
    )
    .unwrap();

    let out = scratch::nub()
        .args(["run", "/^build:/"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "regex run output:\n{combined}");
    assert!(combined.contains("DID_X"), "build:x must run:\n{combined}");
    assert!(combined.contains("DID_Y"), "build:y must run:\n{combined}");
    assert!(
        !combined.contains("DID_LINT"),
        "the non-matching `lint` script must NOT run:\n{combined}"
    );

    // A regex that matches nothing is a missing-script failure (exit 1).
    let none = scratch::nub()
        .args(["run", "/^nope:/"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        none.status.code(),
        Some(1),
        "a regex selector matching no script must exit 1"
    );
}

/// A regex multi-script run propagates a failing script's exit code (default
/// bail), matching pnpm — `pnpm run "/^build:/"` exits 3 when a matched script
/// exits 3.
#[test]
fn run_regex_selector_propagates_failure_exit_code() {
    let dir = scratch::dir().join("nub-run-regex-fail");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"p","scripts":{"build:x":"echo X","build:y":"exit 3","build:z":"echo Z"}}"#,
    )
    .unwrap();

    let out = scratch::nub()
        .args(["run", "/^build:/"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a failing matched script's exit code (3) must be the overall exit; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Top-level `--node` runs with zero augmentation: nub's automatic `.env`
/// loading is off (vanilla Node doesn't read `.env`), while the default run
/// loads it. Differential proof that the compat flag drops the augmentation
/// layer. (Provisioning stays on, but that's network-gated and not asserted here.)
// @lat: [[compat-mode-tests#Compat mode#Flag form drops the augmentation layer]]
#[test]
fn node_compat_flag_disables_augmentation() {
    let dir = scratch::dir().join("nub-compat");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"t"}"#).unwrap();
    std::fs::write(dir.join(".env"), "COMPAT_PROBE=loaded\n").unwrap();
    std::fs::write(
        dir.join("app.js"),
        "console.log('probe:' + (process.env.COMPAT_PROBE ?? 'unset'))",
    )
    .unwrap();

    let run = |extra: &[&str]| {
        let mut args: Vec<&str> = extra.to_vec();
        args.push("app.js");
        let out = scratch::nub()
            .args(&args)
            .current_dir(&dir)
            .output()
            .expect("failed to spawn nub");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (default_out, default_err) = run(&[]);
    let (compat_out, compat_err) = run(&["--node"]);
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        default_out.contains("probe:loaded"),
        "default run should auto-load .env; got {default_out:?} (stderr {default_err:?})"
    );
    assert!(
        compat_out.contains("probe:unset"),
        "`--node` must NOT auto-load .env (vanilla Node behavior); got {compat_out:?} (stderr {compat_err:?})"
    );
}

/// `--experimental-webstorage` must ride ARGV and never the inherited NODE_OPTIONS.
/// The flag does not exist before Node 22.4 — above nub's 18.19 support floor — and
/// NODE_OPTIONS is inherited by the whole process subtree, so a descendant on an older
/// Node aborts at startup with exit 9 on a flag it cannot parse. That is reachable, not
/// theoretical: a host on the 22.4–24 band running Electron 34 or older (embedded Node
/// 20.18.1) hit exactly this, and issue #7 was the same flag reaching an older child
/// through a nested `.nvmrc`. Argv reaches the spawned process and nothing below it.
///
/// This is the WIRING test: the version-band unit tests in `feature_matrix` and the
/// `flags::should_inject_experimental_webstorage` policy tests all pass just as well
/// with the injection wired to the wrong channel, because none of them observe which
/// channel a real spawn actually used. Both halves are asserted together — absent from
/// NODE_OPTIONS is only meaningful alongside present on argv, since a flag that stopped
/// being injected at all would satisfy the first half on its own.
#[test]
fn webstorage_flag_rides_argv_and_never_node_options() {
    if !node_at_least((22, 4, 0)) {
        eprintln!("skipping: webstorage needs Node >= 22.4 (target is older)");
        return;
    }
    let (maj, _, _) = target_node_version();
    if maj >= 25 {
        eprintln!("skipping: 25+ has Web Storage native, so nub injects no flag to place");
        return;
    }
    let dir = scratch::dir().join("nub-ws-channel");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"ws-channel"}"#).unwrap();
    std::fs::write(
        dir.join("probe.js"),
        "console.log('OPTS=' + (process.env.NODE_OPTIONS || ''));\n\
         console.log('ARGV=' + process.execArgv.join(' '));",
    )
    .unwrap();

    let out = scratch::nub()
        .args(["probe.js"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let opts = stdout
        .lines()
        .find_map(|l| l.strip_prefix("OPTS="))
        .unwrap_or_else(|| panic!("probe printed no OPTS line; stdout={stdout:?}"));
    let argv = stdout
        .lines()
        .find_map(|l| l.strip_prefix("ARGV="))
        .unwrap_or_else(|| panic!("probe printed no ARGV line; stdout={stdout:?}"));

    assert!(
        argv.contains("--experimental-webstorage"),
        "nub must still inject the flag on the 22.4–24 band, on argv; argv={argv:?}"
    );
    assert!(
        !opts.contains("--experimental-webstorage"),
        "the flag must NOT be in NODE_OPTIONS — that string is inherited by the whole \
         subtree and aborts any descendant below Node 22.4; NODE_OPTIONS={opts:?}"
    );
}

/// sessionStorage works OUT OF THE BOX (the maintainer, 2026-06-15): nub always injects
/// `--experimental-webstorage` on the 22.4–24 flag-needed band (and 25+ has it
/// native), so `sessionStorage` is a working global with no opt-in. localStorage
/// stays the user's explicit opt-in: nub NEVER synthesizes a `--localstorage-file`,
/// so without one the store never materializes. With no file, nub NEUTRALIZES the
/// `localStorage` global by DELETING it (absent, matching vanilla Node 24) instead
/// of leaving Node's throwing getter on the band — so `typeof localStorage ===
/// "undefined"` feature-detection is safe and nothing throws (the maintainer, 2026-06-15).
/// A user who passes their own `--localstorage-file=<path>` gets a working,
/// persistent store, and nub never stands one up on its own.
#[test]
fn sessionstorage_works_by_default_localstorage_needs_user_file() {
    if !node_at_least((22, 4, 0)) {
        eprintln!("skipping: webstorage needs Node >= 22.4 (target is older)");
        return;
    }
    let dir = scratch::dir().join("nub-ws-itest");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"ws-test"}"#).unwrap();
    let cache = dir.join("cache");
    let user_store = dir.join("mine.sqlite");

    // sessionStorage needs only the flag (no file) — works on the whole 22.4+ range.
    // Also assert localStorage neutralizes to `typeof === "undefined"` (no throw): on
    // the band nub deletes Node's throwing getter, so `typeof localStorage` is
    // "undefined". `typeof` is read FIRST — on the raw band even `typeof localStorage`
    // throws, so this line proves the neutralize ran. (The absent-vs-present shape is
    // pinned separately by `neutralized_localstorage_is_absent_not_present_undefined`.)
    std::fs::write(
        dir.join("probe.js"),
        "console.log('LS:' + typeof localStorage); sessionStorage.setItem('k', 'v'); console.log('SS:' + sessionStorage.getItem('k'));",
    )
    .unwrap();
    std::fs::write(
        dir.join("set.js"),
        "localStorage.setItem('token', 'abc123'); console.log('SET_OK');",
    )
    .unwrap();
    std::fs::write(
        dir.join("get.js"),
        "console.log('GOT:' + (localStorage.getItem('token') ?? 'MISSING'));",
    )
    .unwrap();

    let run = |args: &[&str]| {
        let out = scratch::nub()
            .args(args)
            .current_dir(&dir)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("failed to spawn nub");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code().unwrap_or(-1),
        )
    };

    // Default run, no --localstorage-file: sessionStorage is a working global out of
    // the box (nub injects --experimental-webstorage on the band; native on 25+).
    let (probe_out, probe_err, probe_code) = run(&["probe.js"]);
    assert_eq!(
        probe_code, 0,
        "sessionStorage probe failed: stderr={probe_err}"
    );
    assert!(
        probe_out.contains("SS:v"),
        "sessionStorage must work out of the box (no --localstorage-file); got {probe_out:?} stderr: {probe_err:?}"
    );
    // On the flag-needed band (22.4–24), nub neutralizes the throwing getter →
    // `typeof localStorage === "undefined"`. On native 25+ Node already returns
    // undefined for an unconfigured localStorage, so "LS:undefined" holds across the
    // whole supported range (no throw either way).
    assert!(
        probe_out.contains("LS:undefined"),
        "localStorage must read `undefined` (not throw) with no --localstorage-file; got {probe_out:?} stderr: {probe_err:?}"
    );
    // nub must NOT have created a localStorage store of its own under the cache.
    assert!(
        !cache.join("nub").join("webstorage").exists(),
        "nub must not stand up a default webstorage store"
    );

    // Opt in with a user-supplied --localstorage-file: the global comes alive and
    // persists across invocations into the user's named store.
    let store_arg = format!("--localstorage-file={}", user_store.display());
    let (set_out, set_err, set_code) = run(&[&store_arg, "set.js"]);
    assert_eq!(
        set_code, 0,
        "set with a user store failed: stderr={set_err}\nstdout={set_out}"
    );
    assert!(
        set_out.contains("SET_OK"),
        "user --localstorage-file must enable localStorage; stdout={set_out:?} stderr={set_err:?}"
    );
    let (get_out, get_err, get_code) = run(&[&store_arg, "get.js"]);
    assert_eq!(
        get_code, 0,
        "get failed: stderr={get_err}\nstdout={get_out}"
    );
    assert!(
        get_out.contains("GOT:abc123"),
        "value must persist into the user's store; got {get_out:?} stderr={get_err:?}"
    );
    assert!(
        user_store.is_file(),
        "the user's --localstorage-file must be the store: {user_store:?} not found"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// On the flag-needed band (22.4–24.x), the neutralized `localStorage` must be
/// ABSENT (`'localStorage' in globalThis === false`), matching vanilla Node 24 —
/// NOT present-but-undefined. A present-but-undefined global broke isomorphic
/// libraries that gate on `'localStorage' in window/globalThis` (vitest's happy-dom
/// `getWindowKeys`): the present property made them SKIP installing their own
/// store, so user code read nub's `undefined` and crashed (#166). nub now `delete`s
/// the throwing getter inside the neutralize gate, restoring the absent shape so
/// such libraries install their own. `sessionStorage` stays working (the flag is
/// still injected). Gated to the band nub actually neutralizes on: on 25+ Node has
/// webstorage native and nub injects nothing, so the global is natively present and
/// this assertion would not apply.
#[test]
fn neutralized_localstorage_is_absent_not_present_undefined() {
    let (maj, min, _) = target_node_version();
    let on_band = (maj == 22 && min >= 4) || maj == 23 || maj == 24;
    if !on_band {
        eprintln!("skipping: neutralize path only runs on the 22.4–24 band (target is off-band)");
        return;
    }
    let dir = scratch::dir().join("nub-ws-absent");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"ws-absent"}"#).unwrap();

    // `'localStorage' in globalThis` is read FIRST, then `typeof`. On the raw band a
    // working/throwing getter would make `in` true; the neutralize `delete` makes it
    // false. sessionStorage proves the webstorage flag stays injected (it needs only
    // the flag, no file). Each token is tagged so a failure is self-debugging.
    std::fs::write(
        dir.join("probe.js"),
        "console.log('IN:' + ('localStorage' in globalThis));\n\
         console.log('TYPEOF:' + typeof localStorage);\n\
         sessionStorage.setItem('k', 'v');\n\
         console.log('SS:' + sessionStorage.getItem('k'));",
    )
    .unwrap();

    let out = scratch::nub()
        .args(["probe.js"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "probe must not throw: stdout={stdout:?} stderr={stderr:?}"
    );
    // The contract that fixes #166: the neutralized global is ABSENT, so a library
    // gating on `'localStorage' in globalThis` installs its own store.
    assert!(
        stdout.contains("IN:false"),
        "neutralized localStorage must be ABSENT (`'localStorage' in globalThis === false`), \
         matching vanilla Node 24, not present-undefined; stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("TYPEOF:undefined"),
        "`typeof localStorage` must be \"undefined\" (no throw); stdout={stdout:?} stderr={stderr:?}"
    );
    // sessionStorage must STILL work — the webstorage flag stays injected; only the
    // throwing localStorage getter is deleted.
    assert!(
        stdout.contains("SS:v"),
        "sessionStorage must still work after the localStorage delete; stdout={stdout:?} stderr={stderr:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A user-set `NODE_OPTIONS=--localstorage-file=<their path>` must reach Node
/// untouched: nub never injects its own store and never strips the user's, so the
/// user's file gets the data and nub's cache dir stays empty of any webstorage
/// store. (Pure passthrough — nub adds no webstorage flags of its own.)
#[test]
fn user_node_options_localstorage_file_is_not_clobbered() {
    if !node_at_least((22, 4, 0)) {
        eprintln!("skipping: webstorage needs Node >= 22.4 (target is older)");
        return;
    }
    let dir = scratch::dir().join("nub-ws-userfile");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"ws-userfile"}"#).unwrap();
    let cache = dir.join("cache");
    let user_store = dir.join("mine.sqlite");

    std::fs::write(
        dir.join("set.js"),
        "localStorage.setItem('k', 'userland'); console.log('SET_OK');",
    )
    .unwrap();

    let out = scratch::nub()
        .args(["set.js"])
        .current_dir(&dir)
        .env("XDG_CACHE_HOME", &cache)
        .env(
            "NODE_OPTIONS",
            format!("--localstorage-file={}", user_store.display()),
        )
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "set failed: stderr={stderr}\nstdout={stdout}"
    );
    assert!(
        stdout.contains("SET_OK"),
        "stdout: {stdout:?} stderr: {stderr:?}"
    );

    // The user's file got the data.
    assert!(
        user_store.is_file(),
        "user's --localstorage-file must be the store: {user_store:?} not found (stderr {stderr:?})"
    );
    // nub did NOT also stand up its own workspace store under the cache.
    let nub_ws = cache.join("nub").join("webstorage");
    assert!(
        !nub_ws.exists(),
        "nub must NOT clobber the user's NODE_OPTIONS store with its own; found {nub_ws:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The localStorage neutralization must reach GRANDCHILDREN, not just the direct
/// child (F1). Each `node` in the chain re-installs Node's throwing `localStorage`
/// getter, because each receives `--experimental-webstorage` itself: the flag rides
/// ARGV (never NODE_OPTIONS, whose 22.4 floor aborted below-floor descendants), so a
/// plain `node` picks it up by re-entering nub through the PATH shim. The neutralize
/// signal (`__NUB_NEUTRALIZE_LOCALSTORAGE`) is a plain env var that inherits, and nub
/// re-sets it wherever it sets the flag, so the preload re-neutralizes at every level.
/// Two regressions this pins: the preload once DELETED that var after reading it, so
/// the child and grandchild inherited the throwing getter with no signal; and the flag
/// and its signal must move together, since a level that gets one without the other
/// throws. This fixture has nub run a parent that spawns a plain `node` child that
/// spawns a plain `node` grandchild, all without `--localstorage-file`, and asserts
/// `typeof localStorage === "undefined"` (no throw) at all three levels.
#[test]
fn localstorage_neutralization_reaches_grandchildren() {
    if !node_at_least((22, 4, 0)) {
        eprintln!("skipping: webstorage needs Node >= 22.4 (target is older)");
        return;
    }
    let dir = scratch::dir().join("nub-ws-grandchild");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"ws-grandchild"}"#).unwrap();

    // grandchild.js: deepest level. On the raw flag-needed band even
    // `typeof localStorage` throws, so reading it without a throw proves the
    // neutralize ran here too. Tag the level so a failure is self-debugging.
    std::fs::write(
        dir.join("grandchild.js"),
        "console.log('GRANDCHILD:' + typeof localStorage + ':' + typeof sessionStorage);",
    )
    .unwrap();
    // child.js: prints its own level, then spawns the grandchild as a plain `node`
    // (the nub-as-node PATH shim is in PATH, but a bare `node` here re-runs the
    // preload via inherited NODE_OPTIONS — exactly the subtree we must cover).
    std::fs::write(
        dir.join("child.js"),
        "console.log('CHILD:' + typeof localStorage + ':' + typeof sessionStorage);\n\
         const cp = require('node:child_process');\n\
         const r = cp.spawnSync('node', [require('node:path').join(__dirname, 'grandchild.js')], { stdio: 'inherit' });\n\
         process.exit(r.status ?? 1);",
    )
    .unwrap();
    // parent.js: top level run by nub. Spawns the child as a plain `node`.
    std::fs::write(
        dir.join("parent.js"),
        "console.log('PARENT:' + typeof localStorage + ':' + typeof sessionStorage);\n\
         const cp = require('node:child_process');\n\
         const r = cp.spawnSync('node', [require('node:path').join(__dirname, 'child.js')], { stdio: 'inherit' });\n\
         process.exit(r.status ?? 1);",
    )
    .unwrap();

    let out = scratch::nub()
        .args(["parent.js"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "grandchild chain must not throw at any level: stdout={stdout:?} stderr={stderr:?}"
    );
    for level in ["PARENT", "CHILD", "GRANDCHILD"] {
        // `localStorage` neutralized AND `sessionStorage` live, asserted together at
        // each level. The second half is a POSITIVE CONTROL and is what makes the
        // first half mean anything: on this band a process that never received
        // `--experimental-webstorage` also reports `localStorage` as "undefined", so
        // the neutralize assertion alone passes just as well when the flag failed to
        // arrive at all. `sessionStorage` is "object" only when the flag DID arrive.
        assert!(
            stdout.contains(&format!("{level}:undefined:object")),
            "at the {level} level `typeof localStorage` must be \"undefined\" (neutralized, not thrown) and `typeof sessionStorage` must be \"object\" (proving --experimental-webstorage actually reached this level); stdout={stdout:?} stderr={stderr:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// nub injects its positive flags into the child argv (ahead of the user's) AND
/// into NODE_OPTIONS; Node resolves argv last-wins and argv-beats-NODE_OPTIONS. So
/// a user's explicit DISABLE must still win and nothing must crash, across the
/// channel asymmetry. This drives the built nub on the PATH Node through the
/// nastiest verified-safe combos in one shot (probe transcripts in
/// `flags::compute_inject_flags`'s conflict-semantics table):
///   1. user `--no-experimental-vm-modules` in NODE_OPTIONS while nub injects
///      `--experimental-vm-modules` into argv — the raw-Node bug is that argv beats
///      env, so nub's positive would OVERRIDE the disable (verified ENABLED on
///      stock Node 22.15). The subtraction must make the user's disable win →
///      vm.SourceTextModule undefined.
///   2. user `--no-enable-source-maps` (argv) vs nub's always-injected
///      `--enable-source-maps` — the user's disable must win → sourceMapsEnabled
///      false.
///   3. a POSITIVE user `--experimental-vm-modules` alongside nub's own — a
///      duplicate boolean is idempotent; must exit 0 with the feature ENABLED.
///   4. a value-bearing user `--disable-warning=DeprecationWarning` alongside nub's
///      `=ExperimentalWarning` — repeatable/additive; must exit 0, nub not stomping.
///
/// All four must exit 0 (the directive's "no crash" half) AND land the expected
/// feature state (the "user disablement wins" half).
#[test]
fn injected_flags_never_crash_and_never_override_a_user_disable() {
    // vm-modules exists across the whole supported floor, so this needs no version
    // gate; source-maps likewise. Skip only if no usable Node (shouldn't happen).
    if target_node_version() < (18, 19, 0) {
        eprintln!("skipping: needs a supported Node");
        return;
    }
    let dir = scratch::dir().join("nub-flagconflict");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"flag-conflict"}"#).unwrap();

    // Reports both feature states on one line so a single run answers each combo.
    std::fs::write(
        dir.join("state.js"),
        "const vm = require('vm');\n\
         const vmOn = typeof vm.SourceTextModule === 'function';\n\
         console.log('VM:' + (vmOn ? 'on' : 'off') + ' SRC:' + (process.sourceMapsEnabled === true ? 'on' : 'off'));",
    )
    .unwrap();

    let run = |args: &[&str], node_options: Option<&str>| {
        let mut cmd = scratch::nub();
        cmd.args(args).current_dir(&dir);
        if let Some(opts) = node_options {
            cmd.env("NODE_OPTIONS", opts);
        }
        let out = cmd.output().expect("failed to spawn nub");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code().unwrap_or(-1),
        )
    };

    // (1) user disable in NODE_OPTIONS must beat nub's argv positive.
    let (out, err, code) = run(&["state.js"], Some("--no-experimental-vm-modules"));
    assert_eq!(code, 0, "combo 1 crashed: stderr={err}\nstdout={out}");
    assert!(
        out.contains("VM:off"),
        "user --no-experimental-vm-modules (NODE_OPTIONS) must win over nub's argv inject; got {out:?}"
    );

    // (2) user --no-enable-source-maps (argv) must beat nub's always-inject.
    let (out, err, code) = run(&["--no-enable-source-maps", "state.js"], None);
    assert_eq!(code, 0, "combo 2 crashed: stderr={err}\nstdout={out}");
    assert!(
        out.contains("SRC:off"),
        "user --no-enable-source-maps must win over nub's always-injected source maps; got {out:?}"
    );

    // (3) positive duplicate of an injected boolean — harmless, feature ON.
    let (out, err, code) = run(&["--experimental-vm-modules", "state.js"], None);
    assert_eq!(
        code, 0,
        "combo 3 (duplicate positive flag) must not crash: stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("VM:on"),
        "a duplicate positive --experimental-vm-modules stays enabled; got {out:?}"
    );

    // (4) value-bearing user flag with a DIFFERENT value coexists with nub's.
    // Gated to >= 20.11: below that `--disable-warning` does not exist in Node at
    // all, so the USER's own flag here is itself a "bad option" (nub correctly
    // band-gates its own copy out on 18.19–20.10 — verified) and this combo isn't
    // expressible on the floor.
    if node_at_least((20, 11, 0)) {
        let (out, err, code) = run(&["--disable-warning=DeprecationWarning", "state.js"], None);
        assert_eq!(
            code, 0,
            "combo 4 (different --disable-warning value) must not crash: stderr={err}\nstdout={out}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Workspace topological ordering: core (no deps) before utils (depends
/// on core) before app (depends on utils).
#[test]
fn workspace_topological_order() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "build"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );

    let core_pos = stdout.find("core-built").expect("missing core-built");
    let utils_pos = stdout.find("utils-built").expect("missing utils-built");
    let app_pos = stdout.find("app-built").expect("missing app-built");
    assert!(core_pos < utils_pos, "core should build before utils");
    assert!(utils_pos < app_pos, "utils should build before app");
}

/// --parallel runs all packages concurrently, not sequentially.
///
/// Uses a structural concurrency assertion: each `slow-stamp` script writes
/// millisecond-precision start/end timestamps to files in a temp directory.
/// After the parallel run, the test verifies that the three execution windows
/// overlap (at least two packages were running at the same time), which is
/// impossible in a truly serial execution.  The serial control run
/// (--workspace-concurrency=1) is checked to produce non-overlapping windows
/// so the assertion is meaningful — it would catch a regression where
/// --parallel silently ran packages one at a time.
///
/// This replaces the previous wall-clock delta approach (parallel ≥1s faster
/// than serial) which was flaky on contended Windows CI runners.
#[test]
fn workspace_parallel_timing() {
    use std::fs;

    let fixture = fixtures_dir().join("monorepo-deps");
    // Qualify the stamp dir by PID as well as nanos: two CI matrix jobs sharing
    // /tmp that sampled the same nanosecond would otherwise collide. Pre-clean so
    // a stale dir from a prior run can't poison a stamp read.
    let stamp_dir = scratch::dir().join(format!(
        "nub-parallel-timing-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let _ = fs::remove_dir_all(&stamp_dir);
    fs::create_dir_all(&stamp_dir).expect("failed to create stamp dir");

    // Helper: read a u64 millisecond timestamp from a stamp file.
    let read_stamp = |name: &str| -> u64 {
        let path = stamp_dir.join(name);
        fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("missing stamp file {name}: {e}"))
            .trim()
            .parse::<u64>()
            .unwrap_or_else(|e| panic!("bad stamp in {name}: {e}"))
    };

    // Helper: returns true if two [start, end] intervals overlap.
    let overlaps = |s1: u64, e1: u64, s2: u64, e2: u64| s1 < e2 && s2 < e1;

    // ── Parallel run ──────────────────────────────────────────────────────────
    let output = scratch::nub()
        .args(["run", "-r", "--parallel", "slow-stamp"])
        .current_dir(&fixture)
        .env("NUB_STAMP_DIR", &stamp_dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "parallel run failed\nstderr: {stderr}\nstdout: {stdout}"
    );
    assert!(stdout.contains("core-done"), "core missing: {stdout}");
    assert!(stdout.contains("utils-done"), "utils missing: {stdout}");
    assert!(stdout.contains("app-done"), "app missing: {stdout}");

    let core_s = read_stamp("core-start");
    let core_e = read_stamp("core-end");
    let utils_s = read_stamp("utils-start");
    let utils_e = read_stamp("utils-end");
    let app_s = read_stamp("app-start");
    let app_e = read_stamp("app-end");

    // At least two of the three execution windows must overlap, proving that
    // packages ran concurrently.  On a loaded runner one pair might complete
    // before another starts, but all three running strictly in sequence is
    // impossible when --parallel is working.
    let any_overlap = overlaps(core_s, core_e, utils_s, utils_e)
        || overlaps(core_s, core_e, app_s, app_e)
        || overlaps(utils_s, utils_e, app_s, app_e);
    assert!(
        any_overlap,
        "parallel run: no execution windows overlap — packages ran sequentially\n\
         core:  {}..{}\n\
         utils: {}..{}\n\
         app:   {}..{}",
        core_s, core_e, utils_s, utils_e, app_s, app_e
    );

    // ── Serial control run (concurrency=1) ───────────────────────────────────
    // Clear stamp files so we can re-read fresh values.
    for name in [
        "core-start",
        "core-end",
        "utils-start",
        "utils-end",
        "app-start",
        "app-end",
    ] {
        let _ = fs::remove_file(stamp_dir.join(name));
    }

    let serial = scratch::nub()
        .args([
            "run",
            "-r",
            "--parallel",
            "--workspace-concurrency=1",
            "slow-stamp",
        ])
        .current_dir(&fixture)
        .env("NUB_STAMP_DIR", &stamp_dir)
        .output()
        .expect("failed to spawn nub");
    assert_eq!(
        serial.status.code(),
        Some(0),
        "serial control run failed\nstderr: {}\nstdout: {}",
        String::from_utf8_lossy(&serial.stderr),
        String::from_utf8_lossy(&serial.stdout)
    );

    let core_s = read_stamp("core-start");
    let core_e = read_stamp("core-end");
    let utils_s = read_stamp("utils-start");
    let utils_e = read_stamp("utils-end");
    let app_s = read_stamp("app-start");
    let app_e = read_stamp("app-end");

    // With concurrency=1 no two windows should overlap — this validates that
    // the overlap assertion above is meaningful and not trivially always true.
    let serial_overlap = overlaps(core_s, core_e, utils_s, utils_e)
        || overlaps(core_s, core_e, app_s, app_e)
        || overlaps(utils_s, utils_e, app_s, app_e);
    assert!(
        !serial_overlap,
        "concurrency=1 control: windows overlap — expected strictly sequential\n\
         core:  {}..{}\n\
         utils: {}..{}\n\
         app:   {}..{}",
        core_s, core_e, utils_s, utils_e, app_s, app_e
    );

    let _ = fs::remove_dir_all(&stamp_dir);
}

/// --workspace-concurrency=1 forces sequential execution even with --parallel.
#[test]
fn workspace_concurrency_one_forces_sequential() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let start = std::time::Instant::now();
    let output = scratch::nub()
        .args([
            "run",
            "-r",
            "--parallel",
            "--workspace-concurrency=1",
            "slow",
        ])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let elapsed = start.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(
        stdout.contains("core-done")
            && stdout.contains("utils-done")
            && stdout.contains("app-done"),
        "all packages should run: {stdout}"
    );
    assert!(
        elapsed.as_secs() >= 3,
        "concurrency=1 should take ~3s, took {}s — not sequential",
        elapsed.as_secs()
    );
}

/// --stream prefix format: "packages/<dir> <script>$" for commands,
/// "packages/<dir> <script>:" for output.
#[test]
fn workspace_stream_prefix_format() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--stream", "build"])
        .current_dir(&fixture)
        .env_remove("FORCE_COLOR")
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("packages/core build$ "),
        "command echo on stderr with $: {stderr}"
    );
    assert!(
        stdout.contains("packages/core build: core-built"),
        "output on stdout with colon: {stdout}"
    );
}

/// Default `-r` runs the FULL pre<x> → <x> → post<x> lifecycle for each
/// member, not just the main script. The default path is streamed/concurrent
/// (a two-member chunk forces the worker-thread route, distinct from the
/// single-package path the other lifecycle tests cover); regressing it back to
/// "main only" silently mis-builds any monorepo with prebuild/postbuild — the
/// exact failure mode that killed `node --run`. Asserts strict pre < main <
/// post ordering within the package.
#[test]
fn workspace_recursive_runs_full_lifecycle_in_order() {
    let fixture = fixtures_dir().join("monorepo-lifecycle");
    let output = scratch::nub()
        .args(["run", "-r", "build"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );

    let pre = stdout
        .find("builder-pre")
        .expect("prebuild was skipped (main-only regression)");
    let main = stdout.find("builder-main").expect("missing build output");
    let post = stdout
        .find("builder-post")
        .expect("postbuild was skipped (main-only regression)");
    assert!(pre < main, "prebuild must precede build: {stdout}");
    assert!(main < post, "postbuild must follow build: {stdout}");
}

/// --if-present skips packages missing the named script.
#[test]
fn workspace_if_present() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--if-present", "test"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // app has no "test" script — should be silently skipped
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.contains("core-tested"), "missing core-tested");
    assert!(stdout.contains("utils-tested"), "missing utils-tested");
    assert!(
        !stdout.contains("app-tested"),
        "app-tested should not appear"
    );
}

/// --filter by name selects a single package.
#[test]
fn workspace_filter_by_name() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "--filter", "@mono/utils", "build"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout.contains("utils-built"));
    assert!(!stdout.contains("core-built"), "core should not run");
    assert!(!stdout.contains("app-built"), "app should not run");
}

/// --filter with the trailing-ellipsis `pkg...` selects the package + its
/// dependencies. Dep graph: app → utils → core, so `@mono/app...` runs all
/// three. Verified byte-identical to `pnpm --filter @mono/app... run build`
/// (pnpm 10.15.1). The leading form `...@mono/app` means the opposite — app +
/// its *dependents* — which here is app alone (nothing depends on app); see
/// the ellipsis-direction fix in commit 9113866.
#[test]
fn workspace_filter_with_deps() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "--filter", "@mono/app...", "build"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    // @mono/app... = app + its deps (utils, core)
    assert!(stdout.contains("core-built"), "core is a transitive dep");
    assert!(stdout.contains("utils-built"), "utils is a direct dep");
    assert!(stdout.contains("app-built"), "app itself");
}

/// Repeated --filter unions the selections (A29). Each `--filter` must
/// contribute; the old `Option<String>` kept only the last, so `--filter core
/// --filter utils` ran utils alone. Verified byte-identical to `pnpm --filter
/// @mono/core --filter @mono/utils run build` (pnpm 10.15.1).
#[test]
fn workspace_multiple_filters_union() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args([
            "run",
            "--filter",
            "@mono/core",
            "--filter",
            "@mono/utils",
            "build",
        ])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout.contains("core-built"), "core was filtered in");
    assert!(stdout.contains("utils-built"), "utils was filtered in");
    assert!(
        !stdout.contains("app-built"),
        "app was not in either filter, must not run"
    );
}

// ── Section 4: Missing integration tests (v0.1-quality) ──────────

#[test]
fn jsx_execution() {
    let (stdout, stderr, code) = run_nub("jsx-test", "app.tsx");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("Hello"),
        "expected JSX output, got: {stdout}"
    );
}

#[test]
fn jsx_fragments_spread_ternary() {
    let (stdout, stderr, code) = run_nub("jsx-test", "complex.tsx");
    assert_eq!(code, 0, "complex JSX should work: {stderr}");
    assert!(
        stdout.contains("\"type\":\"Fragment\""),
        "fragment wrapper: {stdout}"
    );
    assert!(
        stdout.contains("\"label\":\"OK\""),
        "spread props on Button: {stdout}"
    );
    assert!(
        stdout.contains("\"disabled\":false"),
        "spread boolean prop: {stdout}"
    );
    assert!(
        stdout.contains("\"children\":\"visible\""),
        "ternary resolved to visible: {stdout}"
    );
    assert!(
        !stdout.contains("hidden"),
        "ternary false branch excluded: {stdout}"
    );
}

#[test]
fn jsx_classic_mode() {
    let (stdout, stderr, code) = run_nub("jsx-test/classic", "classic.tsx");
    assert_eq!(code, 0, "classic JSX should work: {stderr}");
    assert!(
        stdout.contains("\"type\":\"div\""),
        "outer div element: {stdout}"
    );
    assert!(
        stdout.contains("\"type\":\"Heading\""),
        "component resolved by name: {stdout}"
    );
    assert!(stdout.contains("\"id\":\"root\""), "div props: {stdout}");
    assert!(
        stdout.contains("\"text\":\"Classic\""),
        "component props: {stdout}"
    );
}

#[test]
fn jsx_custom_factory() {
    let (stdout, stderr, code) = run_nub("jsx-test/factory", "factory.tsx");
    assert_eq!(code, 0, "custom jsxFactory should work: {stderr}");
    assert!(
        stdout.contains("\"type\":\"div\""),
        "h() called for div: {stdout}"
    );
    assert!(
        stdout.contains("\"type\":\"Fragment\""),
        "Fragment used for <>: {stdout}"
    );
    assert!(
        !stdout.contains("React"),
        "should not reference React: {stdout}"
    );
}

#[test]
fn non_erasable_syntax() {
    let (stdout, stderr, code) = run_nub("non-erasable", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("enum:green"), "string enum: {stdout}");
    assert!(
        stdout.contains("reverse:Up"),
        "numeric reverse mapping: {stdout}"
    );
    assert!(stdout.contains("const-enum:1"), "const enum: {stdout}");
    assert!(
        stdout.contains("computed:3"),
        "computed initializer: {stdout}"
    );
    assert!(stdout.contains("namespace:42"), "namespace: {stdout}");
    assert!(
        stdout.contains("nested-ns:deeply-nested"),
        "nested namespace A.B.C: {stdout}"
    );
    assert!(
        stdout.contains("merge-class:true"),
        "namespace-class merge (class method): {stdout}"
    );
    assert!(
        stdout.contains("merge-fn:true"),
        "namespace-class merge (ns function): {stdout}"
    );
    assert!(
        stdout.contains("merge-const:1.0"),
        "namespace-class merge (ns const): {stdout}"
    );
    assert!(
        stdout.contains("param-prop:Alice:30"),
        "param props with default: {stdout}"
    );
}

#[test]
fn import_equals_require_cts() {
    let (stdout, stderr, code) = run_nub("non-erasable", "import-require.cts");
    assert_eq!(code, 0, "import = require() in .cts should work: {stderr}");
    assert!(
        stdout.contains("exists:true"),
        "fs.existsSync via import=require: {stdout}"
    );
    assert!(
        stdout.contains("ext:.cts"),
        "path.extname via import=require: {stdout}"
    );
    assert!(
        stdout.contains("import-require:ok"),
        "import=require overall: {stdout}"
    );
}

#[test]
fn commonjs_typed_package_ts_loads_as_cjs() {
    // A `.ts` in a "type": "commonjs" package uses require/module.exports; it
    // must load as CommonJS, not ESM. Before the format fix it was forced to
    // ESM and crashed with `module is not defined`.
    let (stdout, stderr, code) = run_nub("module-format", "cjs/index.ts");
    assert_eq!(code, 0, "commonjs-typed .ts should run as CJS: {stderr}");
    assert!(
        stdout.contains("typeof module=object"),
        "CJS `module` present: {stdout}"
    );
    assert!(
        stdout.contains("typeof require=function"),
        "CJS `require` present: {stdout}"
    );
    assert!(stdout.contains("n=42"), "type-stripped value: {stdout}");
}

#[test]
fn commonjs_typed_package_ts_with_type_import_runs() {
    // A type-only import is erased; oxc injects a stray `export {};` marker that
    // would break the CJS file. Nub strips it so the file still runs as CJS.
    let (stdout, stderr, code) = run_nub("module-format", "cjs/with-type-import.ts");
    assert_eq!(
        code, 0,
        "type-only import must not turn a CJS file into ESM: {stderr}"
    );
    assert!(
        stdout.contains("typeof module=object"),
        "still CommonJS: {stdout}"
    );
    assert!(stdout.contains("value=7"));
}

#[test]
fn module_typed_package_ts_loads_as_esm() {
    // A `.ts` in a "type": "module" package uses import/export + import.meta; it
    // must load as ESM (import.meta present, CJS require absent).
    let (stdout, stderr, code) = run_nub("module-format", "esm/index.ts");
    assert_eq!(code, 0, "module-typed .ts should run as ESM: {stderr}");
    assert!(
        stdout.contains("import.meta=object"),
        "ESM import.meta present: {stdout}"
    );
    assert!(
        stdout.contains("typeof require=undefined"),
        "no CJS require in ESM: {stdout}"
    );
    assert!(stdout.contains("ok=true"));
}

#[test]
fn typeless_package_ts_with_cjs_syntax_loads_as_cjs() {
    // Full Node parity (A6b): a `.ts` with require/module.exports and NO
    // package.json "type" is detected as CommonJS. It runs on Node, so it must
    // run on nub — before A6b it was forced to ESM and crashed (`module is not
    // defined`).
    let (stdout, stderr, code) = run_nub("module-format", "notype/cjs.ts");
    assert_eq!(
        code, 0,
        "typeless CJS-syntax .ts should run as CJS: {stderr}"
    );
    assert!(
        stdout.contains("typeof require=function"),
        "detected as CommonJS: {stdout}"
    );
    assert!(
        stdout.contains("typeof module=object"),
        "CJS module present: {stdout}"
    );
}

#[test]
fn typeless_package_ts_with_esm_syntax_loads_as_esm() {
    // The inverse: ESM syntax with no "type" is detected as ESM.
    let (stdout, stderr, code) = run_nub("module-format", "notype/esm.ts");
    assert_eq!(
        code, 0,
        "typeless ESM-syntax .ts should run as ESM: {stderr}"
    );
    assert!(
        stdout.contains("import.meta=object"),
        "detected as ESM: {stdout}"
    );
    assert!(
        stdout.contains("typeof require=undefined"),
        "no CJS require in ESM: {stdout}"
    );
}

#[test]
fn typeless_package_ts_with_only_a_type_import_and_await_loads_as_esm() {
    // Node drops the `import type` and then finds a top-level `await`, which CommonJS
    // can't express. Nub took the erased import as its answer and compiled the file as
    // CommonJS, which failed on the `await`.
    let (stdout, stderr, code) = run_nub("module-format", "notype/await.ts");
    assert_eq!(code, 0, "a top-level await makes the file ESM: {stderr}");
    assert!(
        stdout.contains("value=7 typeof require=undefined"),
        "detected as ESM: {stdout}"
    );
}

#[test]
fn worker_transpiles_ts_entry() {
    // A `Worker(new URL("./worker.ts", ...))` inherits nub's augmentation via the
    // inherited NODE_OPTIONS preload, so the worker thread transpiles its own .ts
    // entry — including non-erasable `enum` syntax. The preload rides a single
    // channel (NODE_OPTIONS, not argv), so it runs exactly once per thread.
    let (stdout, stderr, code) = run_nub("worker", "main.ts");
    assert_eq!(
        code, 0,
        "Worker with a .ts entry should transpile + run: {stderr}"
    );
    assert!(
        stdout.contains("main-got:worker-ts:ready"),
        "worker transpiled its .ts entry (enum lowered): {stdout}"
    );
}

#[test]
fn worker_message_roundtrip() {
    // The worker receives the parent's message via the web `self.onmessage` API
    // (A32: the polyfill wires parentPort → self message events) and replies via
    // self.postMessage. Before A32 this hung — only the outbound path was wired.
    let (stdout, stderr, code) = run_nub("worker", "roundtrip-main.ts");
    assert_eq!(code, 0, "worker round-trip should complete: {stderr}");
    assert!(
        stdout.contains("roundtrip:echo:ping"),
        "worker must receive via self.onmessage and reply: {stdout}"
    );
}

#[test]
fn worker_inbound_message_target_is_self() {
    // WHATWG DedicatedWorkerGlobalScope: an inbound `message` event's `target` and
    // `currentTarget` are `self` (browsers + Deno agree). The polyfill's worker-side
    // scope used to hand-invoke the listener with a constructed MessageEvent that
    // never went through EventTarget dispatch, so both were `null`. Both observation
    // channels — `addEventListener('message')` and `self.onmessage` — must now see
    // `=== self`, over the ONE shared event, in registration order.
    let (stdout, stderr, code) = run_nub("worker", "event-target-self-main.ts");
    assert_eq!(code, 0, "target-self worker should complete: {stderr}");
    assert!(
        stdout.contains("add:target=true:currentTarget=true:type=message:data=ping"),
        "addEventListener('message') must see target/currentTarget === self: {stdout}"
    );
    assert!(
        stdout.contains(
            "onmessage:target=true:currentTarget=true:type=message:data=ping:sawAdd=true"
        ),
        "self.onmessage must see target/currentTarget === self, after the earlier-\
         registered addEventListener listener: {stdout}"
    );
}

#[test]
fn worker_throw_surfaces_to_parent_onerror() {
    // A worker that throws at top level must surface as an ErrorEvent on the
    // parent's `Worker.onerror`, and the parent must NOT crash. Below Node 26
    // `ErrorEvent` is not a global, so the polyfill's own shim is what keeps the
    // parent alive — without it `new ErrorEvent(...)` throws a ReferenceError
    // inside the worker-error handler and takes down the whole parent thread.
    let (stdout, stderr, code) = run_nub("worker", "throwing-main.ts");
    assert_eq!(
        code, 0,
        "parent must survive a throwing worker, not crash: {stderr}"
    );
    assert!(
        stdout.contains("parent-onerror:boom from worker"),
        "parent onerror must fire with the worker error's message: {stdout}"
    );
    assert!(
        stdout.contains("parent-alive:true"),
        "parent must still be running after the worker error: {stdout}"
    );
}

#[test]
fn worker_unhandled_error_is_fatal() {
    // ORACLE conformance (node:worker_threads): a worker 'error' with NO listener
    // must be FATAL — surface visibly + nonzero exit — not silently swallowed.
    // The bug: nub's browser-shape Worker is an EventTarget, whose dispatchEvent
    // drops an unlistened event, so a failed worker load exited 0 in total silence
    // (maintainer-found). The fixture spawns a worker whose module fails to
    // resolve with no onerror; nub must now exit nonzero and print the error.
    let (stdout, stderr, code) = run_nub("worker", "unhandled-error-fatal-main.ts");
    assert_ne!(
        code, 0,
        "an unhandled worker error must be fatal (nonzero exit), not swallowed: \
         code={code} stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stdout.contains("swallowed-and-survived"),
        "process must not survive past the unhandled worker error: {stdout}"
    );
    assert!(
        stderr.contains("does-not-exist") || stderr.contains("Cannot find"),
        "the worker module-resolution error must be printed to stderr: {stderr}"
    );
}

#[test]
fn worker_error_listener_capture_identity_not_a_false_fatality() {
    // The unhandled-'error' fatality keys on EventTarget's (type, callback,
    // capture) listener identity. With a live BUBBLE 'error' listener present, a
    // capture-only removeEventListener of the same fn must NOT empty the registry
    // and spuriously throw — the handler must fire and the parent survive (exit 0).
    let (stdout, stderr, code) = run_nub("worker", "error-listener-capture-main.ts");
    assert_eq!(
        code, 0,
        "a live bubble error listener must not be treated as listener-less: \
         code={code} stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("capture-bubble-handled:boom from worker"),
        "the surviving bubble-phase error listener must fire: {stdout}"
    );
}

#[test]
fn worker_without_inbound_listener_exits_naturally() {
    // Regression (worker-polyfill delegation — worker-polyfill.md §4): the worker
    // scope once held a persistent `parentPort.on("message")` forwarder, keeping
    // every worker's event loop alive — a pure `node:worker_threads` worker that
    // posted and then idled hung forever (the compat corpus's ~37 worker
    // timeouts). The fix delegates `self` message listeners onto parentPort so
    // Node's native ref-counting governs lifetime. The fixture's parent runs a 5s
    // watchdog and prints "worker-hung" (exit 3) if the worker never exits, so a
    // regression fails fast instead of hanging the whole suite.
    let (stdout, stderr, code) = run_nub("worker", "natural-exit-main.ts");
    assert_eq!(
        code, 0,
        "a worker that posts then idles must exit naturally, not hang: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("main-got:posted") && stdout.contains("worker-exited:0"),
        "worker must deliver its message AND exit on its own: {stdout}"
    );
    assert!(
        !stdout.contains("worker-hung"),
        "worker hung — the parentPort ref-counting regression is back: {stdout}"
    );
}

#[test]
fn worker_name_option_reaches_both_sides() {
    // WHATWG: the {name} ctor option surfaces as `worker.name` (main side) AND
    // `self.name` (worker side, DedicatedWorkerGlobalScope.name). nub backs both
    // with worker_threads `name`/`threadName`. Previously {name} was dropped.
    let (stdout, stderr, code) = run_nub("worker", "name-main.ts");
    assert_eq!(code, 0, "name fixture should run: {stderr}");
    assert!(
        stdout.contains("main-worker.name:pricer"),
        "worker.name must reflect the {{name}} option on the main side: {stdout}"
    );
    assert!(
        stdout.contains("self.name:pricer"),
        "self.name must reflect the {{name}} option inside the worker: {stdout}"
    );
}

#[test]
fn worker_unnamed_self_name_is_empty() {
    // WHATWG: an UNNAMED worker's self.name must be "". On Node >=24.6/22.20,
    // native worker_threads.threadName returns the literal "WorkerThread" sentinel
    // (the thread DISPLAY name) for an unnamed worker — nub must NOT surface that
    // as self.name. The polyfill prefers the injected NUB_WORKER_NAME env (which
    // carries the exact intent, "") and filters the "WorkerThread" sentinel.
    let (stdout, stderr, code) = run_nub("worker", "unnamed-main.ts");
    assert_eq!(code, 0, "unnamed fixture should run: {stderr}\n{stdout}");
    assert!(
        stdout.contains("unnamed-self.name:[]"),
        "an unnamed worker's self.name must be the empty string, not a sentinel: {stdout}"
    );
}

#[test]
fn worker_from_data_url() {
    // WHATWG inline-worker mechanism: a `data:` URL worker. Node runs it directly
    // (worker_threads v14.9) and nub's worker-side scope (self/postMessage) is
    // installed via the preload, so the inline worker can reply over `self`.
    let (stdout, stderr, code) = run_nub("worker", "data-url-main.ts");
    assert_eq!(code, 0, "data: URL worker should run: {stderr}\n{stdout}");
    assert!(
        stdout.contains("data-url:from-data-url"),
        "data: URL worker must execute its inline source and reply: {stdout}"
    );
}

#[test]
fn worker_starts_under_a_per_process_node_flag() {
    // A flag such as `--max-old-space-size` reaches the parent's execArgv, which the
    // global Worker forwards as an explicit list. Node refuses it there, so it must
    // be dropped the way inheritance drops it, while one the caller passes throws.
    let fixture = fixtures_dir().join("worker");
    let output = scratch::nub()
        .args(["--max-old-space-size=200", "per-process-flag-main.ts"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim(),
        "per-process-flag:started:ERR_WORKER_INVALID_EXEC_ARGV",
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn worker_from_blob_url() {
    // WHATWG standard inline mechanism: a `blob:` URL worker via
    // URL.createObjectURL(new Blob([src])). nub wraps createObjectURL so the
    // Blob's source is captured synchronously for the (sync) Worker constructor,
    // then spawns it with eval. Previously the constructor threw on non-file input.
    let (stdout, stderr, code) = run_nub("worker", "blob-url-main.ts");
    assert_eq!(code, 0, "blob: URL worker should run: {stderr}\n{stdout}");
    assert!(
        stdout.contains("blob-url:from-blob-url"),
        "blob: URL worker must execute its captured source and reply: {stdout}"
    );
}

#[test]
fn worker_blob_wrapping_preserves_file_instanceof_blob() {
    // Regression: nub subclasses globalThis.Blob to support blob: workers. `File`
    // is a bootstrap global extending the NATIVE Blob, so the swap must re-point
    // File's prototype chain or `new File(...) instanceof Blob` silently turns
    // false — an additivity violation vs vanilla Node (File IS-A Blob).
    let (stdout, stderr, code) = run_nub("worker", "blob-file-instanceof.ts");
    assert_eq!(code, 0, "blob/File fixture should run: {stderr}\n{stdout}");
    // `File` is a Node global only from v20; on the 18.x floor it is absent (as in
    // vanilla Node), so the fixture reports a skip there. When File exists it MUST
    // remain a Blob after nub's Blob wrap.
    assert!(
        stdout.contains("file-instanceof-blob:true")
            || stdout.contains("file-instanceof-blob:skip-no-File-global"),
        "File must remain an instanceof Blob after the Blob wrap (matches plain Node): {stdout}"
    );
    assert!(
        stdout.contains("blob-instanceof-blob:true") && stdout.contains("blob-size:5"),
        "a Blob made through the wrapper must keep instanceof + the full Blob API: {stdout}"
    );
}

#[test]
fn worker_blob_url_revoke_forwards_caller_arity() {
    // Regression: the revokeObjectURL wrap called the native function with a fixed
    // arity of one, so `URL.revokeObjectURL()` passed `undefined` through instead of
    // reaching Node's zero-arg ERR_MISSING_ARGS check — nub returned silently where
    // vanilla Node throws.
    let (stdout, stderr, code) = run_nub("worker", "blob-url-revoke-arity.ts");
    assert_eq!(
        code, 0,
        "revoke-arity fixture should run: {stderr}\n{stdout}"
    );
    // Node's own zero-arg guard landed in v20.12.0; on the 18.19 floor and the
    // 20.11 compat leg plain Node returns silently, so forwarding real arity
    // must return silently there too.
    let expected = if node_at_least((20, 12, 0)) {
        "revoke-no-args:ERR_MISSING_ARGS"
    } else {
        "revoke-no-args:no-throw"
    };
    assert!(
        stdout.contains(expected),
        "URL.revokeObjectURL() with no arguments must match plain Node ({expected}): {stdout}"
    );
    assert!(
        stdout.contains("revoke-one-arg:ok"),
        "the ordinary one-argument revoke must still succeed: {stdout}"
    );
}

#[test]
fn worker_error_event_carries_source_location() {
    // WHATWG ErrorEvent must carry filename/lineno/colno from where the error was
    // raised. nub fills these from the worker error's stack (they were hardcoded
    // ""/0/0 before). The fixture asserts a real filename + a nonzero lineno.
    let (stdout, stderr, code) = run_nub("worker", "error-location-main.ts");
    assert_eq!(
        code, 0,
        "error-location fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("err-loc:filename=true:lineno=true"),
        "ErrorEvent must expose the worker error's filename + a nonzero lineno: {stdout}"
    );
}

#[test]
fn worker_fires_online_and_exit_lifecycle_events() {
    // ADDITIVE node-mirroring: `online` and `exit` fire on the parent handle as
    // EventTarget `Event` objects (disjoint from NavigatorOnLine's `online` on the
    // worker GLOBAL — no collision), and `exit` carries the worker's exit code as
    // a property. (Reverses the prior pure-web stance that omitted `exit`.)
    let (stdout, stderr, code) = run_nub("worker", "lifecycle-events-main.ts");
    assert_eq!(
        code, 0,
        "lifecycle-events fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("online-fired:true"),
        "an `online` event must fire on the parent handle: {stdout}"
    );
    assert!(
        stdout.contains("exit-is-event:true:code=0"),
        "an `exit` Event must fire carrying the worker's exit code: {stdout}"
    );
}

#[test]
fn worker_eval_true_runs_inline_source() {
    // ADDITIVE node-mirroring: `new Worker(code, { eval: true })` runs the first
    // arg as raw source (mirrors node:worker_threads), gated strictly on the
    // option. On the fast tier the worker-side `self` scope is installed, so the
    // inline source replies over `self.postMessage`.
    let (stdout, stderr, code) = run_nub("worker", "eval-source-main.ts");
    assert_eq!(code, 0, "eval:true worker should run: {stderr}\n{stdout}");
    assert!(
        stdout.contains("eval:42"),
        "an eval:true inline-source worker must execute and reply: {stdout}"
    );
}

#[test]
fn worker_terminate_returns_promise_of_exit_code() {
    // terminate() now RETURNS the underlying node:worker_threads
    // `Promise<exitCode>` (additive void→value widening) instead of discarding it.
    let (stdout, stderr, code) = run_nub("worker", "terminate-promise-main.ts");
    assert_eq!(
        code, 0,
        "terminate-promise fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("terminate-thenable:true")
            && stdout.contains("terminate-code-is-number:true"),
        "terminate() must return a Promise resolving to a numeric exit code: {stdout}"
    );
}

#[test]
fn worker_on_delegates_raw_message_keeping_web_channel_primary() {
    // ADDITIVE EventEmitter delegation: `.on('message', fn)` delivers the RAW
    // value (node channel), while `addEventListener('message')` still delivers a
    // `MessageEvent` (web channel, primary + unchanged). Chainable `.on` returns
    // the wrapper, not the inner node Worker.
    let (stdout, stderr, code) = run_nub("worker", "emitter-message-main.ts");
    assert_eq!(
        code, 0,
        "emitter-message fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("web-is-messageevent:true"),
        "the web channel must still deliver a MessageEvent: {stdout}"
    );
    assert!(
        stdout.contains("node-is-messageevent:false") && stdout.contains("node-raw-echo:ping"),
        "the node channel `.on('message')` must deliver the raw value: {stdout}"
    );
    assert!(
        stdout.contains("on-chain-returns-worker:true"),
        "`.on` must return the wrapper for chaining, not the inner worker: {stdout}"
    );
}

#[test]
fn worker_error_handled_via_on_is_not_fatal() {
    // DUAL-CHANNEL FATALITY INVARIANT: a worker error handled ONLY via the node
    // channel (`.on('error')`, delivering a BARE Error) must NOT be treated as
    // unhandled. The parent must survive (exit 0), not throw the fatal that an
    // unlistened error produces — the fatality check counts error listeners on
    // BOTH the web and node channels. (Counting only the web channel here would
    // wrongly kill a parent that IS handling errors via `.on('error')`.)
    let (stdout, stderr, code) = run_nub("worker", "on-error-not-fatal-main.ts");
    assert_eq!(
        code, 0,
        "a `.on('error')`-handled worker error must not be fatal: \
         code={code} stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("on-error-bare:true:boom"),
        "`.on('error')` must receive a bare Error carrying the message: {stdout}"
    );
    assert!(
        stdout.contains("parent-alive:true"),
        "the parent must survive an error it handles via `.on('error')`: {stdout}"
    );
}

#[test]
fn worker_forwards_workerdata() {
    // Regression: workerData passed to the constructor is forwarded to the worker
    // (spread via ...options into node:worker_threads.Worker), so a worker reading
    // worker_threads.workerData sees the parent's value.
    let (stdout, stderr, code) = run_nub("worker", "workerdata-main.ts");
    assert_eq!(code, 0, "workerData fixture should run: {stderr}\n{stdout}");
    assert!(
        stdout.contains("workerdata:seed:41"),
        "the worker must read the forwarded workerData: {stdout}"
    );
}

#[test]
fn worker_transfers_and_detaches_arraybuffer() {
    // postMessage(data, [buffer]) transfers ownership: the worker receives the
    // bytes and the main-side ArrayBuffer is DETACHED (byteLength 0), per the
    // structured-clone-with-transfer algorithm.
    let (stdout, stderr, code) = run_nub("worker", "transfer-detach-main.ts");
    assert_eq!(code, 0, "transfer fixture should run: {stderr}\n{stdout}");
    assert!(
        stdout.contains("worker-saw-bytes:8:8"),
        "the transferred ArrayBuffer must arrive intact in the worker: {stdout}"
    );
    assert!(
        stdout.contains("main-detached:true"),
        "the main-side ArrayBuffer must be detached after transfer: {stdout}"
    );
}

#[test]
fn worker_messagechannel_port_roundtrip() {
    // MessageChannel/MessagePort are web globals (Node-backed); verify a port
    // transferred to a worker carries a message round-trip web-correctly under nub.
    let (stdout, stderr, code) = run_nub("worker", "messagechannel-main.ts");
    assert_eq!(
        code, 0,
        "MessageChannel fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("port-roundtrip:echo:ping-over-port"),
        "a transferred MessagePort must round-trip a message: {stdout}"
    );
}

#[test]
fn broadcastchannel_delivers_to_other_not_self() {
    // BroadcastChannel (Node global, stable v18.0): a message reaches OTHER
    // channels of the same name but NOT the sender's own channel (WHATWG §9.5).
    let (stdout, stderr, code) = run_nub("worker", "broadcastchannel-main.ts");
    assert_eq!(
        code, 0,
        "BroadcastChannel fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("bc-received:broadcast-hello"),
        "a BroadcastChannel message must reach another channel on the same name: {stdout}"
    );
    assert!(
        stdout.contains("bc-sender-got-own:false"),
        "the BroadcastChannel sender must NOT receive its own message: {stdout}"
    );
}

#[test]
fn classic_worker_importscripts_loads_synchronously() {
    // WHATWG WorkerGlobalScope.importScripts (classic workers only): a
    // {type:"classic"} worker synchronously loads + evaluates another script in
    // its scope. nub provides importScripts for classic workers (and a throwing
    // form for module workers).
    let (stdout, stderr, code) = run_nub("worker", "classic-main.ts");
    assert_eq!(
        code, 0,
        "classic importScripts fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("classic:dep-said:imported-via-importScripts"),
        "importScripts must synchronously load + run the dependency in scope: {stdout}"
    );
}

#[test]
fn module_worker_importscripts_throws() {
    // WHATWG: importScripts is classic-only and must throw in a module worker.
    // nub's DEFAULT worker type is "module" (a documented divergence from the
    // WHATWG "classic" default — aligns with nub's ESM-first posture), so a
    // default-type worker calling importScripts throws. This test pins that
    // behavior; the default-type choice is a maintainer-owned spec call.
    let (stdout, stderr, code) = run_nub("worker", "module-importscripts-throws-main.ts");
    assert_eq!(
        code, 0,
        "module-importscripts fixture should run: {stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("module-importscripts:threw"),
        "importScripts must throw in a module (default-type) worker: {stdout}"
    );
}

#[test]
fn recursive_run_self_reference_terminates_via_guard() {
    // A `"build": "nub run -r build"` script must terminate via the recursion
    // guard (npm_package_name + npm_lifecycle_event identify the re-entered
    // package), not loop forever — and the guard must cover BOTH the sequential
    // and the concurrent worker path (two members force the concurrent path, where
    // the guard was once missing). Poll with a deadline + kill on timeout, so a
    // regression fails fast instead of hanging the whole suite.
    let dir = scratch::dir().join("nub-recguard");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("packages/a")).unwrap();
    std::fs::create_dir_all(dir.join("packages/b")).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    // pkg-a recurses; the nested nub is located via $TEST_NUB_BIN (set below). The
    // re-entry runs through `node -e` (not a shell `&&` + `$VAR`) so the body is
    // identical under POSIX `sh` and Windows `cmd` — the recursion-guard contract is
    // OS-independent, so the test must exercise it on every CI leg.
    std::fs::write(
        dir.join("packages/a/package.json"),
        r#"{"name":"@w/a","scripts":{"build":"node -e \"console.log('a-built');require('child_process').execFileSync(process.env.TEST_NUB_BIN,['run','-r','build'],{stdio:'inherit'})\""}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/b/package.json"),
        r#"{"name":"@w/b","scripts":{"build":"echo b-built"}}"#,
    )
    .unwrap();

    let mut child = scratch::nub()
        .args(["run", "-r", "build"])
        .current_dir(&dir)
        .env("TEST_NUB_BIN", scratch::nub_binary())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn nub");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(s) = child.try_wait().expect("try_wait") {
            break Some(s);
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let _ = std::fs::remove_dir_all(&dir);

    let status = status.expect(
        "`nub run -r build` with a self-recursive script LOOPED past 20s — guard regressed",
    );
    assert_eq!(
        status.code(),
        Some(0),
        "recursive run should exit 0 once the guard skips the re-entry"
    );
}

#[test]
fn reporter_hide_prefix_strips_per_line_prefix() {
    // --reporter-hide-prefix emits the child's raw output on stdout (no
    // `<dir> <script>: ` lead) so CI annotation matchers parse the child's lines.
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--stream", "--reporter-hide-prefix", "build"])
        .current_dir(&fixture)
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("core-built"),
        "build output should appear: {stdout}"
    );
    for line in stdout.lines().filter(|l| l.ends_with("-built")) {
        assert!(
            !line.contains("packages/") && !line.contains("build:"),
            "output line must carry no per-line prefix under --reporter-hide-prefix: {line:?}"
        );
    }
}

/// `--reporter-hide-prefix` hides the CHILD's per-line label, not Nub's own framing.
/// pnpm 10.15.1 still emits `<dir> <script>: Done` with the flag set, and a bare
/// `Done` names no package — a workspace run ended in a stack of identical,
/// unattributable lines (#685).
#[test]
fn reporter_hide_prefix_keeps_the_label_on_nubs_status_line() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--stream", "--reporter-hide-prefix", "build"])
        .current_dir(&fixture)
        .output()
        .expect("spawn nub");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.lines().any(|l| l.contains("build: Done")),
        "the per-member status line must keep its `<dir> <script>: ` label: {stderr}"
    );
    assert!(
        !stderr.lines().any(|l| l.trim() == "Done"),
        "no unattributable bare `Done` may remain: {stderr}"
    );
}

/// `--color=always` has to reach the CHILD, not just Nub's own framing — that is the
/// whole point of asking for it. A workspace run pipes child stdio to prefix each
/// line, so the child sees no TTY and disables its own color; `FORCE_COLOR` is the
/// override tools honor. Measured parity: pnpm 10.15.1 exports `FORCE_COLOR=1` here.
/// Before #685 the flag parsed into a field nothing ever read.
#[test]
fn color_always_exports_force_color_to_the_script() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["--color=always", "run", "-r", "color-probe"])
        .current_dir(&fixture)
        .env_remove("FORCE_COLOR")
        .env_remove("NO_COLOR")
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FC=1"),
        "--color=always must export FORCE_COLOR=1 to the script: {stdout}"
    );
}

/// The opt-OUT half, and pnpm's exact spelling: `--no-color` exports `FORCE_COLOR=0`
/// (10.15.1 measured), not an unset var — a child that inherited an ambient
/// `FORCE_COLOR=1` must still be told to stop.
#[test]
fn no_color_exports_force_color_zero_to_the_script() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["--no-color", "run", "-r", "color-probe"])
        .current_dir(&fixture)
        .env("FORCE_COLOR", "1")
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FC=0"),
        "--no-color must export FORCE_COLOR=0, overriding the ambient value: {stdout}"
    );
}

/// Default `auto` forces nothing either way, so a plain run stays byte-identical to
/// pnpm's (which also leaves the child's `FORCE_COLOR` unset). This is the control
/// that keeps the two tests above from passing for the wrong reason.
#[test]
fn color_auto_leaves_the_scripts_force_color_untouched() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "color-probe"])
        .current_dir(&fixture)
        .env_remove("FORCE_COLOR")
        .env_remove("NO_COLOR")
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FC=unset"),
        "a default run must not force color on the child: {stdout}"
    );
}

/// `nub --help` advertises `NO_COLOR`, but the stream-prefix path never consulted it,
/// so a colored prefix survived the opt-out. `FORCE_COLOR=1` stands in for a TTY here
/// (the test harness has none), which is also what makes this a real control: the
/// first case proves the prefix CAN be colored, so the second failing to color is
/// attributable to `NO_COLOR` rather than to there being no color anywhere.
#[test]
fn no_color_env_suppresses_nubs_own_prefix_color() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let colored = scratch::nub()
        .args(["run", "-r", "--stream", "build"])
        .current_dir(&fixture)
        .env("FORCE_COLOR", "1")
        .env_remove("NO_COLOR")
        .output()
        .expect("spawn nub");
    assert!(
        String::from_utf8_lossy(&colored.stderr).contains('\x1b'),
        "positive control: FORCE_COLOR=1 must colorize the prefix"
    );

    let plain = scratch::nub()
        .args(["run", "-r", "--stream", "build"])
        .current_dir(&fixture)
        .env("FORCE_COLOR", "1")
        .env("NO_COLOR", "1")
        .output()
        .expect("spawn nub");
    assert!(
        !String::from_utf8_lossy(&plain.stderr).contains('\x1b'),
        "NO_COLOR must win over FORCE_COLOR: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
}

/// `FORCE_COLOR=0` means OFF. The old predicate tested only for the variable's
/// PRESENCE, so the conventional disable spelling switched color on — and that now
/// matters directly, because `--no-color` exports exactly `FORCE_COLOR=0` to
/// children, so a nested `nub` would have colorized on its parent's opt-out.
#[test]
fn force_color_zero_disables_nubs_own_prefix_color() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--stream", "build"])
        .current_dir(&fixture)
        .env("FORCE_COLOR", "0")
        .env_remove("NO_COLOR")
        .output()
        .expect("spawn nub");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains('\x1b'),
        "FORCE_COLOR=0 must disable color: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// pnpm accepts `--no-color` both before and after the verb; Nub's pre-subcommand
/// scan only sees the pre-verb position, so the post-verb spelling used to exit 2
/// with `unexpected argument`. Both must work, and both must actually disable color.
#[test]
fn no_color_is_accepted_before_and_after_the_verb() {
    let fixture = fixtures_dir().join("monorepo-deps");
    for args in [
        vec!["--no-color", "run", "-r", "--stream", "build"],
        vec!["run", "-r", "--stream", "--no-color", "build"],
    ] {
        let output = scratch::nub()
            .args(&args)
            .current_dir(&fixture)
            // FORCE_COLOR=1 makes the run colored to begin with, so the assertion
            // below can only pass because `--no-color` turned it off. Clearing
            // NO_COLOR matters for the same reason: an ambient one would satisfy it
            // without the flag doing anything.
            .env("FORCE_COLOR", "1")
            .env_remove("NO_COLOR")
            .output()
            .expect("spawn nub");
        assert!(
            output.status.success(),
            "`nub {}` must parse: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains('\x1b'),
            "`nub {}` must disable color: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// An EMPTY `FORCE_COLOR` is Node's shortest spelling of ON — `getColorDepth` lists
/// `case ''` alongside `'1'` and `'true'` (lib/internal/tty.js). Reading it as OFF
/// split Nub from the very children it hands the variable to. `'false'` is the other
/// half of the same table: Node falls through to monochrome, so Nub must too.
#[test]
fn force_color_values_follow_nodes_table() {
    let fixture = fixtures_dir().join("monorepo-deps");
    for (value, want_color) in [
        ("", true),
        ("1", true),
        ("true", true),
        ("0", false),
        ("false", false),
    ] {
        let output = scratch::nub()
            .args(["run", "-r", "--stream", "build"])
            .current_dir(&fixture)
            .env("FORCE_COLOR", value)
            .env_remove("NO_COLOR")
            .output()
            .expect("spawn nub");
        let got = String::from_utf8_lossy(&output.stderr).contains('\x1b');
        assert_eq!(
            got, want_color,
            "FORCE_COLOR={value:?} should give color={want_color}, matching Node's getColorDepth"
        );
    }
}

/// Nub resolves `NO_COLOR` over `FORCE_COLOR`; Node resolves them the other way. With
/// both set, that split a run against itself — Nub's label plain while the child
/// colorized, because the child applied Node's order to the same two variables. In
/// `auto` Nub now exports `FORCE_COLOR=0` for exactly that contradictory pair, so
/// both halves of a line agree. The `FC=` probe reads what the child actually got.
#[test]
fn contradictory_color_env_does_not_split_nub_from_its_child() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--stream", "color-probe"])
        .current_dir(&fixture)
        .env("FORCE_COLOR", "1")
        .env("NO_COLOR", "1")
        .output()
        .expect("spawn nub");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains('\x1b'),
        "NO_COLOR keeps Nub's own prefix plain: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("FC=0"),
        "the child must be pinned to Nub's answer, not left to resolve the pair \
         with Node's opposite precedence: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// The scope control for the case above. Nub only wraps a child's output on the
/// prefixed path; a plain `nub run <script>` inherits stdio and frames nothing, so
/// there is no contradiction to repair and the script must receive the environment
/// it was given. pnpm, npm and a bare shell all pass `FORCE_COLOR=1` straight
/// through here, and briefly nub did not.
#[test]
fn an_unprefixed_run_passes_the_color_env_through_untouched() {
    let fixture = fixtures_dir().join("monorepo-deps").join("packages/core");
    let output = scratch::nub()
        .args(["run", "color-probe"])
        .current_dir(&fixture)
        .env("FORCE_COLOR", "1")
        .env("NO_COLOR", "1")
        .output()
        .expect("spawn nub");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("FC=1"),
        "an inherited-stdio run must not rewrite the script's FORCE_COLOR: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// The control for the case above: with only ONE of the two set there is no
/// contradiction, so `auto` must go on forcing nothing on the child.
#[test]
fn auto_still_forces_nothing_when_only_no_color_is_set() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "color-probe"])
        .current_dir(&fixture)
        .env("NO_COLOR", "1")
        .env_remove("FORCE_COLOR")
        .output()
        .expect("spawn nub");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("FC=unset"),
        "NO_COLOR alone already disables the child; nothing needs forcing: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn ndjson_reporter_emits_valid_json_events() {
    // `--reporter=ndjson` emits one JSON object per line on stdout, covering
    // start / log / end / summary, so CI tools can parse a run structurally.
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--reporter=ndjson", "build"])
        .current_dir(&fixture)
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);

    let mut events = std::collections::HashSet::new();
    let mut lines = 0;
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        lines += 1;
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("ndjson line is not valid JSON ({e}): {line}"));
        if let Some(ev) = v.get("event").and_then(|e| e.as_str()) {
            events.insert(ev.to_string());
        }
    }
    assert!(
        lines >= 4,
        "expected ≥4 ndjson lines, got {lines}:\n{stdout}"
    );
    for ev in ["start", "log", "end", "summary"] {
        assert!(
            events.contains(ev),
            "ndjson must emit a `{ev}` event; got {events:?}\n{stdout}"
        );
    }
}

#[test]
fn cjs_require_resolves_tsconfig_paths_and_extensionless_from_ts_parent() {
    // `require()` from a `.cts` (transpiled-TS CommonJS) parent must resolve a
    // tsconfig-paths alias AND an extensionless `.ts` target — identically to
    // `import` and tsx. The parent extension must not change resolution: the
    // `.cts`/`.mts` extensionless probe order once omitted `.ts`, so a `.ts`
    // target was unreachable from a `.cts` parent (worked from `.js`/`.cjs`).
    let (stdout, stderr, code) = run_nub("cjs-ts-require", "main.cts");
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("alias:42") && stdout.contains("extless:42"),
        "both the tsconfig-paths alias and the extensionless require must resolve the .ts target: {stdout}"
    );
}

#[test]
fn data_format_loaders() {
    // Every data format exposes a DEFAULT EXPORT ONLY; consumers destructure the
    // default. Each format's parsed value is asserted via the default, including
    // nested objects, numbers, arrays, booleans, and a reserved-word key.
    let (stdout, stderr, code) = run_nub("data-loaders", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("jsonc:localhost"), "jsonc failed: {stdout}");
    assert!(
        stdout.contains("txt:Hello from txt"),
        "txt failed: {stdout}"
    );
    assert!(
        stdout.contains("yaml-host:db.example.com"),
        "yaml nested object via default: {stdout}"
    );
    assert!(
        stdout.contains("yaml-port:5432"),
        "yaml number via default: {stdout}"
    );
    assert!(
        stdout.contains("yaml-tags:production,primary"),
        "yaml array via default: {stdout}"
    );
    assert!(
        stdout.contains("yaml-default:myapp"),
        "yaml default export: {stdout}"
    );
    assert!(
        stdout.contains("toml-title:App Config"),
        "toml string via default: {stdout}"
    );
    assert!(
        stdout.contains("toml-port:8080"),
        "toml nested number via default: {stdout}"
    );
    assert!(
        stdout.contains("toml-tls:true"),
        "toml nested table: {stdout}"
    );
    assert!(
        stdout.contains("toml-debug:false"),
        "toml boolean via default: {stdout}"
    );
    assert!(
        stdout.contains("toml-pkg:data-demo"),
        "reserved-word key `package` reachable via default export (A15): {stdout}"
    );
    assert!(
        stdout.contains("json5-name:myapp"),
        "json5 string via default: {stdout}"
    );
    assert!(
        stdout.contains("json5-ver:2"),
        "json5 number via default: {stdout}"
    );
    assert!(
        stdout.contains("json5-feat:auth,logging"),
        "json5 array via default: {stdout}"
    );
}

/// The values JSON cannot carry — NaN, ±Infinity, -0, a TOML integer past 2^53,
/// a date, an own `__proto__` key — reach `import` and `require()` intact. The
/// loaders once emitted `JSON.stringify(parsed)`, which threw on the BigInt,
/// nulled NaN and turned `__proto__` into a prototype. `expected.txt` is shared
/// with the compat-tier and compiled-artifact runs, so every surface is held to
/// one answer.
#[test]
fn data_formats_keep_values_json_cannot_carry() {
    let expected =
        std::fs::read_to_string(fixtures_dir().join("data-loaders-fidelity/expected.txt"))
            .expect("read expected.txt");
    for entry in ["import.mjs", "require.cjs"] {
        let (stdout, stderr, code) = run_nub("data-loaders-fidelity", entry);
        assert_eq!(code, 0, "{entry} failed: {stderr}");
        assert_eq!(
            stdout.trim(),
            expected.trim(),
            "{entry} rendered the documents differently"
        );
    }
}

/// `nub compile` inlines the parsed document as a literal; it must be the same
/// literal the runtime evaluates. Run from an empty directory, so the answer
/// cannot come from the data files beside the entry.
#[cfg(feature = "compile")]
#[test]
fn a_compiled_data_import_keeps_values_json_cannot_carry() {
    let runtime = compile_test_runtime();
    let work = unique_test_cache();
    let cache = work.join("cache");
    std::fs::create_dir_all(&work).expect("create the work dir");
    let fixture = fixtures_dir().join("data-loaders-fidelity");
    let artifact = work.join(format!("data{}", std::env::consts::EXE_SUFFIX));
    let compile = compile_smol_artifact(
        &runtime,
        &work,
        &cache,
        &fixture.join("import.mjs"),
        &artifact,
    );
    assert!(
        compile.status.success(),
        "data fixture did not compile: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let run = run_compiled_artifact(&artifact, &work);
    assert!(
        run.status.success(),
        "compiled data fixture failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let expected =
        std::fs::read_to_string(fixture.join("expected.txt")).expect("read expected.txt");
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), expected.trim());
}

/// Run `entry` from a throwaway project. The data imports under test must load
/// through the staged native addon in CI rather than the JS parser fallbacks —
/// yaml/json5/toml are deliberately absent from this crate's test dependencies.
fn run_data_loader_probe(project: &Path, entry: &str) -> std::process::Output {
    scratch::nub()
        .arg(project.join(entry))
        .current_dir(project)
        .output()
        .expect("spawn nub")
}

/// 128 levels of nesting load; 129 are refused by the scanner before the tree is
/// materialized, and the importing module never runs. The fixture stays
/// temporary so a hostile-depth document never becomes a checked-in source file
/// another tool might eagerly parse.
#[test]
fn native_yaml_loader_bounds_nesting_at_128_levels() {
    let temp = tempfile::tempdir_in(scratch::dir()).unwrap();
    let project = temp.path();
    let nested = |depth: usize| {
        (0..depth)
            .map(|level| format!("{}next:\n", "  ".repeat(level)))
            .collect::<String>()
            + &format!("{}ok\n", "  ".repeat(depth))
    };
    std::fs::write(project.join("at-limit.yaml"), nested(128)).unwrap();
    std::fs::write(project.join("over-limit.yaml"), nested(129)).unwrap();
    std::fs::write(
        project.join("at-limit.ts"),
        "import value from './at-limit.yaml';\nconsole.log(value ? 'yaml-at-limit' : 'missing');\n",
    )
    .unwrap();
    std::fs::write(
        project.join("over-limit.ts"),
        "import './over-limit.yaml';\nconsole.log('must-not-run');\n",
    )
    .unwrap();

    let at_limit = run_data_loader_probe(project, "at-limit.ts");
    assert!(
        at_limit.status.success(),
        "128-level YAML must load: {}",
        String::from_utf8_lossy(&at_limit.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&at_limit.stdout).trim(),
        "yaml-at-limit"
    );

    let over_limit = run_data_loader_probe(project, "over-limit.ts");
    assert!(
        !over_limit.status.success(),
        "over-limit YAML must fail normally rather than loading"
    );
    let stderr = String::from_utf8_lossy(&over_limit.stderr);
    assert!(
        stderr.contains("YAML parse error") && stderr.contains("128-level limit"),
        "over-limit YAML must fail before native parsing: {stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&over_limit.stdout).contains("must-not-run"),
        "the importer must not execute after a YAML-depth error"
    );
}

/// A JSONC document whose entire body is `null` is a valid module, not a load
/// error: its default export is JSON null, which the importer sees as
/// `undefined`. The native parser must keep the JS fallback's answer here.
#[test]
fn a_jsonc_null_document_imports_as_undefined() {
    let temp = tempfile::tempdir_in(scratch::dir()).unwrap();
    let project = temp.path();
    std::fs::write(project.join("null.jsonc"), "null\n").unwrap();
    std::fs::write(
        project.join("null.ts"),
        "import value from './null.jsonc';\nconsole.log(typeof value);\n",
    )
    .unwrap();

    let output = run_data_loader_probe(project, "null.ts");
    assert!(
        output.status.success(),
        "a JSONC null document must import: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "undefined");
}

#[test]
fn native_tsconfig_and_package_metadata_accept_a_leading_utf8_bom() {
    // The configured tsconfig is validated by the CLI, then re-read by the native
    // resolver; its package `extends` metadata is re-read there too. Keep all
    // three files BOM-prefixed so either missed native boundary loses the alias.
    let temp = tempfile::tempdir_in(scratch::dir()).unwrap();
    let project = temp.path();
    let bom = "\u{feff}";
    std::fs::create_dir_all(project.join("node_modules/tsconfig-base")).unwrap();
    std::fs::write(
        project.join("nub.jsonc"),
        r#"{ "tsconfig": "./tsconfig.runtime.jsonc" }"#,
    )
    .unwrap();
    std::fs::write(
        project.join("tsconfig.runtime.jsonc"),
        format!(
            r#"{bom}{{ "extends": "tsconfig-base", "compilerOptions": {{ "baseUrl": ".", "paths": {{ "bom-alias": ["./alias.ts"] }} }} }}"#
        ),
    )
    .unwrap();
    std::fs::write(
        project.join("node_modules/tsconfig-base/package.json"),
        format!(r#"{bom}{{ "name": "tsconfig-base", "tsconfig": "./base.json" }}"#),
    )
    .unwrap();
    std::fs::write(project.join("node_modules/tsconfig-base/base.json"), "{}").unwrap();
    std::fs::write(
        project.join("alias.ts"),
        "export const value = 'bom-alias-ok';\n",
    )
    .unwrap();
    // This one is read only by the JS module-format fallback. A BOM must not
    // make it silently treat an ambiguous .ts file as CommonJS.
    std::fs::create_dir_all(project.join("format")).unwrap();
    std::fs::write(
        project.join("format/package.json"),
        format!(r#"{bom}{{ "type": "module" }}"#),
    )
    .unwrap();
    std::fs::write(
        project.join("main.ts"),
        "import { value } from 'bom-alias';\nconsole.log(value);\n",
    )
    .unwrap();
    std::fs::write(
        project.join("format/main.ts"),
        "console.log(typeof module);\n",
    )
    .unwrap();

    let run = |entry: &str| {
        scratch::nub()
            .arg(project.join(entry))
            .current_dir(project)
            .output()
            .expect("spawn nub")
    };
    let alias = run("main.ts");
    assert!(
        alias.status.success(),
        "BOM'd tsconfig/package metadata must preserve the alias: {}",
        String::from_utf8_lossy(&alias.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&alias.stdout).trim(),
        "bom-alias-ok"
    );

    let format = run("format/main.ts");
    assert!(
        format.status.success(),
        "BOM'd package type must remain readable: {}",
        String::from_utf8_lossy(&format.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&format.stdout).trim(), "undefined");
}

#[test]
fn data_named_import_is_a_load_error() {
    // Data loaders are default-only: a named import of a data module has no
    // matching export and fails at module instantiation. Node reports it as a
    // SyntaxError ("does not provide an export named 'database'") and the process
    // exits non-zero — nothing from the importing module runs.
    let (stdout, stderr, code) = run_nub("data-loaders-named", "main.ts");
    assert_ne!(
        code, 0,
        "named import of a data module must fail; stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("does not provide an export named 'database'"),
        "expected the missing-named-export load error; stderr: {stderr}"
    );
    assert!(
        !stdout.contains("should-not-print"),
        "the importing module must not execute when the named import fails: {stdout}"
    );
}

#[test]
fn import_text_attribute_any_extension() {
    // nub's Import Text: `import s from "./f" with { type: "text" }` yields the raw
    // file contents as a default-export string, on ANY extension. The attribute is
    // checked ahead of extension dispatch, so it wins over both nub's data loaders
    // (a `.yaml` read as text is NOT parsed) and Node-native JSON (a `.json` read
    // as text is the raw string). Matches Node's upstream `textStrategy` semantics.
    //
    // Requires a Node whose V8 parses the `with { type: "text" }` import-attribute
    // syntax the fixture uses (Node 18.20+/20.10+/22+). The 18.19 support floor's V8
    // 10.2 rejects it at parse time — a hard parser floor, not a nub gap (see #290).
    if !node_supports_import_attributes() {
        eprintln!(
            "SKIP import_text_attribute_any_extension on Node {:?}: V8 can't parse the \
             `with {{ type: \"text\" }}` import-attribute syntax below 18.20/20.10/22 (#290)",
            target_node_version()
        );
        return;
    }
    let (stdout, stderr, code) = run_nub("import-text", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains(r##"md:"# Release notes\n\n- first\n- second\n""##),
        "text of a non-data extension (.md) returned verbatim as a string: {stdout}"
    );
    assert!(
        stdout.contains("yaml-is-string:true") && stdout.contains("yaml-unparsed:true"),
        "a .yaml imported with type:text is the RAW text, not the parsed object: {stdout}"
    );
    assert!(
        stdout.contains("json-is-string:true")
            && stdout.contains(r#"json-unparsed:"{\"name\":\"demo\",\"version\":2}\n""#),
        "a .json imported with type:text is the RAW string, not Node-native JSON: {stdout}"
    );
}

#[test]
fn import_text_named_import_is_a_load_error() {
    // A text import exposes ONLY a default export; a named import has no matching
    // export and fails at module instantiation (Node SyntaxError), exactly as for
    // the data loaders. Nothing in the importing module runs.
    //
    // Gated on `with`-attribute parse support: below 18.20/20.10/22 the fixture's
    // `with { type: "text" }` is a parse-time SyntaxError, masking the named-export
    // load error this test asserts — the same 18.19 V8 floor as above (#290).
    if !node_supports_import_attributes() {
        eprintln!(
            "SKIP import_text_named_import_is_a_load_error on Node {:?}: V8 can't parse the \
             `with {{ type: \"text\" }}` import-attribute syntax below 18.20/20.10/22 (#290)",
            target_node_version()
        );
        return;
    }
    let (stdout, stderr, code) = run_nub("import-text-named", "main.ts");
    assert_ne!(
        code, 0,
        "named import of a text module must fail; stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("does not provide an export named 'heading'"),
        "expected the missing-named-export load error; stderr: {stderr}"
    );
    assert!(
        !stdout.contains("should-not-print"),
        "the importing module must not execute when the named import fails: {stdout}"
    );
}

#[test]
fn env_loading_direct_file() {
    let (stdout, stderr, code) = run_nub("env-test", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("FOO=bar-from-env"),
        "expected FOO=bar-from-env, got: {stdout}"
    );
}

#[test]
fn auto_dotenv_preserves_unquoted_json_value() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"issue13"}"#).unwrap();
    std::fs::write(dir.join(".env"), "FOO={\"field\":\"line1\\nline2\"}\n").unwrap();
    std::fs::write(
        dir.join("app.js"),
        "console.log(JSON.stringify(process.env.FOO));\n",
    )
    .unwrap();

    let out = scratch::nub()
        .arg("app.js")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(stdout.trim(), r#""{\"field\":\"line1\\nline2\"}""#);
}

#[test]
fn env_file_flag_preserves_unquoted_json_value_without_auto_dotenv() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("issue13.env"),
        "FOO={\"field\":\"line1\\nline2\"}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("app.js"),
        "console.log(JSON.stringify(process.env.FOO));\n",
    )
    .unwrap();

    let out = scratch::nub()
        .arg("--env-file=issue13.env")
        .arg("app.js")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(stdout.trim(), r#""{\"field\":\"line1\\nline2\"}""#);
}

#[test]
fn env_file_flag_delivers_dollar_values_unexpanded_like_node() {
    // The deliberate asymmetry (wiki/research/env-file-loading.md, Synthesis):
    // auto-discovered `.env*` expand `${VAR}`, the Node-compat `--env-file` flag
    // does NOT — Node's own parser never expands, and `test/parallel/test-dotenv.js`
    // asserts the literal value. Expanding here silently truncated any value
    // holding a literal `$` (the `PASSWORD=foo$bar` footgun).
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // UNSET covers the undefined reference (expansion would erase it); DEFINED
    // covers a reference to a key this same file sets (expansion would resolve
    // it), which is the case a same-file-only expander still gets wrong.
    std::fs::write(
        dir.join("literal.env"),
        "DEFINED=hello\nUNSET=\"{ port: $MISSING_VAR}\"\nUSES_DEFINED=\"port $DEFINED end\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("app.js"),
        "console.log(JSON.stringify([process.env.UNSET, process.env.USES_DEFINED]));\n",
    )
    .unwrap();

    let out = scratch::nub()
        .arg("--env-file=literal.env")
        .arg("app.js")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(
        stdout.trim(),
        r#"["{ port: $MISSING_VAR}","port $DEFINED end"]"#,
        "--env-file values must arrive byte-for-byte as Node delivers them, \
         with no ${{VAR}} expansion; got {stdout:?}"
    );
}

#[test]
fn no_env_file_suppresses_auto_dotenv_but_keeps_augmentation() {
    // `--no-env-file` means "load zero env files": the auto-discovered `.env`
    // must not reach the child, while the OTHER augmentation stays ON — a `.ts`
    // entrypoint (type-annotated source) still runs.
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"noenvfile"}"#).unwrap();
    std::fs::write(dir.join(".env"), "SECRET=from-dotenv\n").unwrap();
    std::fs::write(
        dir.join("main.ts"),
        "const answer: number = 7;\n\
         console.log('TS=' + answer);\n\
         console.log('SECRET=[' + (process.env.SECRET ?? '') + ']');\n",
    )
    .unwrap();

    let out = scratch::nub()
        .arg("--no-env-file")
        .arg("main.ts")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("TS=7"),
        "non-env augmentation (TS enum) must still run under --no-env-file: {stdout}"
    );
    assert!(
        stdout.contains("SECRET=[]"),
        "--no-env-file must suppress the auto-loaded `.env`: {stdout}"
    );
}

#[test]
fn no_env_file_wins_over_explicit_env_file() {
    // Precedence (decided 2026-07-07): `--no-env-file` beats `--env-file` — the
    // explicit file is ignored too, so the child gets ZERO env-file vars.
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"noenvfile-wins"}"#).unwrap();
    std::fs::write(dir.join(".env"), "SECRET=from-dotenv\n").unwrap();
    std::fs::write(dir.join("custom.env"), "FROMCUSTOM=custom-val\n").unwrap();
    std::fs::write(
        dir.join("app.js"),
        "console.log('SECRET=[' + (process.env.SECRET ?? '') + ']');\n\
         console.log('FROMCUSTOM=[' + (process.env.FROMCUSTOM ?? '') + ']');\n",
    )
    .unwrap();

    let out = scratch::nub()
        .args(["--no-env-file", "--env-file=custom.env", "app.js"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("SECRET=[]"),
        "auto `.env` must stay suppressed under --no-env-file: {stdout}"
    );
    assert!(
        stdout.contains("FROMCUSTOM=[]"),
        "--no-env-file must ignore the explicit --env-file (precedence): {stdout}"
    );
}

#[test]
fn no_env_file_wins_over_env_file_if_exists() {
    // `--no-env-file` beats `--env-file-if-exists` too — the whole `--env-file*`
    // family feeds one collected map that the kill-switch suppresses. The named
    // file exists (so `-if-exists` would otherwise load it), proving suppression.
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"noenvfile-ifexists"}"#).unwrap();
    std::fs::write(dir.join("present.env"), "FROMCUSTOM=custom-val\n").unwrap();
    std::fs::write(
        dir.join("app.js"),
        "console.log('FROMCUSTOM=[' + (process.env.FROMCUSTOM ?? '') + ']');\n",
    )
    .unwrap();

    let out = scratch::nub()
        .args([
            "--no-env-file",
            "--env-file-if-exists=present.env",
            "app.js",
        ])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("FROMCUSTOM=[]"),
        "--no-env-file must ignore an existing --env-file-if-exists target: {stdout}"
    );
}

/// The `Nubx` clap grammar carries no env-file flags, so `run_nubx` consumes
/// `--no-env-file` in the leading region itself — otherwise clap rejects it as
/// unknown. Pins that the flag survives that hand-off and still suppresses the
/// auto `.env` for the launched bin. Runs the binary AS `nubx` (argv0 dispatch) to
/// exercise `run_nubx`. Unix-only (symlink + mode bits).
#[cfg(unix)]
#[test]
fn no_env_file_is_honored_on_standalone_nubx() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let nubx = dir.join("nubx");
    std::os::unix::fs::symlink(scratch::nub_binary(), &nubx).expect("symlink nub -> nubx");
    std::fs::write(dir.join("package.json"), r#"{"name":"nubx-noenvfile"}"#).unwrap();
    std::fs::write(dir.join(".env"), "SECRET=from-dotenv\n").unwrap();

    // A local bin — the only tier nubx resolves — reporting what it inherited.
    let bin_dir = dir.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("showenv");
    nub_core::test_support::write_executable(
        &bin,
        "#!/usr/bin/env node\nconsole.log('SECRET=[' + (process.env.SECRET ?? '') + ']');\n",
    );

    let out = scratch::command(&nubx)
        .args(["--no-env-file", "showenv"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn nubx");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("SECRET=[]"),
        "standalone nubx --no-env-file must suppress auto `.env`: {stdout}"
    );
}

fn remove_ambient_watch_control_vars(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(nub_core::workspace::env::is_denied_env_file_key)
        {
            cmd.env_remove(key);
        }
    }
    cmd.env_remove("__NUB_WATCH_ENV_GUARD");
}

fn spawn_watch_probe(cmd: &mut Command) -> std::process::Child {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    cmd.spawn().expect("spawn nub watch")
}

fn finish_watch_probe(child: &mut std::process::Child) {
    #[cfg(unix)]
    // SAFETY: `spawn_watch_probe` makes the child the leader of a fresh process
    // group. A negative pid targets only that probe's Nub + Node subtree.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
    let _ = child.wait();
}

/// Wait for a RESTART to produce `needle`, re-applying `poke` as it polls.
///
/// Node's `--watch` supervisor builds its watch set asynchronously, and an
/// `--env-file` is consumed before user code runs — so the first snapshot
/// proves the child STARTED, not that the env file is being watched yet. A
/// single write can land in that gap, be missed entirely, and then nothing
/// ever restarts: the wait burns its full budget and the test fails having
/// only ever seen the startup snapshot. Measured at 7 failures / 200 runs on
/// `bac8e7be4d` before this.
///
/// Re-applying the same write closes the race without weakening anything —
/// the restarted child must still report the new values to satisfy the
/// caller's assertions. Only the reload waits need this; a wait for the
/// FIRST snapshot has no such race and uses `wait_for_watch_snapshot`.
fn wait_for_watch_reload(
    path: &Path,
    needle: &str,
    child: &mut std::process::Child,
    stderr: &Path,
    mut poke: impl FnMut(),
) -> String {
    // The poke bound is the correctness argument, not a tuning knob. `poke`
    // re-writes the file Node is watching, so each one RESTARTS the child;
    // poking forever on a fixed interval livelocks as soon as the child cannot
    // boot and append within one interval, because the next poke kills it first.
    // Measured by sweeping boot cost against this loop: a 900ms boot returns in
    // 2.14s, a 1000ms boot never returns. Raising the budget cannot fix that —
    // above the cliff no budget succeeds, below it the wait returns in 1-2s. So
    // bound the pokes instead, and let a slow child simply finish afterwards.
    const MAX_POKES: usize = 3;
    let mut pokes = 0;
    for i in 0..300 {
        if let Ok(snapshot) = std::fs::read_to_string(path)
            && snapshot.contains(needle)
        {
            return snapshot;
        }
        if let Ok(Some(status)) = child.try_wait() {
            finish_watch_probe(child);
            panic!(
                "watch probe exited {status} before writing {needle:?}; stderr: {:?}",
                std::fs::read_to_string(stderr).ok()
            );
        }
        // Every ~1s, not every tick: enough to outlast watcher registration
        // without spamming the filesystem the watcher is reading.
        if i % 10 == 9 && pokes < MAX_POKES {
            poke();
            pokes += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    finish_watch_probe(child);
    panic!(
        "watch probe never reloaded to {needle:?}; last snapshot: {:?}; stderr: {:?}",
        std::fs::read_to_string(path).ok(),
        std::fs::read_to_string(stderr).ok()
    );
}

fn wait_for_watch_snapshot(
    path: &Path,
    needle: &str,
    child: &mut std::process::Child,
    stderr: &Path,
) -> String {
    for _ in 0..150 {
        if let Ok(snapshot) = std::fs::read_to_string(path)
            && snapshot.contains(needle)
        {
            return snapshot;
        }
        if let Ok(Some(status)) = child.try_wait() {
            finish_watch_probe(child);
            panic!(
                "watch probe exited {status} before writing {needle:?}; stderr: {:?}",
                std::fs::read_to_string(stderr).ok()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    finish_watch_probe(child);
    panic!(
        "watch probe never wrote {needle:?}; last snapshot: {:?}; stderr: {:?}",
        std::fs::read_to_string(path).ok(),
        std::fs::read_to_string(stderr).ok()
    );
}

fn node_supports_watch_env_files() -> bool {
    target_node_version() >= (20, 6, 0)
}

fn node_reloads_watched_env_files() -> bool {
    target_node_version() >= (22, 0, 0)
}

/// The guard marker is internal cross-process state. If it is absent or corrupt,
/// the preload must clear every known denied key and abort before user code can
/// observe a raw env-file value.
#[test]
fn watch_env_guard_fails_closed_on_malformed_state() {
    let guard = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/watch-env-guard.cjs");
    let script = r#"
      try {
        require(process.argv[1]);
        throw new Error('guard unexpectedly accepted malformed state');
      } catch (error) {
        const denied = ['NODE_OPTIONS','NODE_TLS_REJECT_UNAUTHORIZED','NODE_EXTRA_CA_CERTS','NODE_REPL_EXTERNAL_MODULE'];
        const visible = Object.keys(process.env).filter((key) => denied.includes(key.toUpperCase()));
        process.stdout.write(JSON.stringify({ code: error.code, visible, markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD') }));
      }
    "#;
    let mut cmd = scratch::command(target_node_path());
    cmd.args(["-e", script]).arg(guard);
    remove_ambient_watch_control_vars(&mut cmd);
    cmd.env("__NUB_WATCH_ENV_GUARD", "{not-json")
        .env("NODE_OPTIONS", "--no-warnings")
        .env("NODE_TLS_REJECT_UNAUTHORIZED", "0")
        .env("NODE_EXTRA_CA_CERTS", "/file-derived-ca.pem")
        .env("NODE_REPL_EXTERNAL_MODULE", "./file-derived-repl.cjs");
    let output = cmd.output().expect("run malformed watch env guard probe");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["code"], "ERR_NUB_WATCH_ENV_GUARD", "{value}");
    assert_eq!(value["visible"], serde_json::json!([]), "{value}");
    assert_eq!(value["markerPresent"], false, "{value}");
}

/// Missing marker state on the main thread is not a compat-worker re-entry. It
/// must clear every denied key and abort before user code can observe a value.
#[test]
fn watch_env_guard_missing_main_state_clears_denied_and_aborts() {
    let guard = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/watch-env-guard.cjs");
    let script = r#"
      try {
        require(process.argv[1]);
        throw new Error('guard unexpectedly accepted missing main-thread state');
      } catch (error) {
        const denied = ['NODE_OPTIONS','NODE_TLS_REJECT_UNAUTHORIZED','NODE_EXTRA_CA_CERTS','NODE_REPL_EXTERNAL_MODULE'];
        const visible = Object.keys(process.env).filter((key) => denied.includes(key.toUpperCase()));
        process.stdout.write(JSON.stringify({ code: error.code, visible, markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD') }));
      }
    "#;
    let mut cmd = scratch::command(target_node_path());
    cmd.args(["-e", script]).arg(guard);
    remove_ambient_watch_control_vars(&mut cmd);
    cmd.env("NODE_OPTIONS", "--no-warnings")
        .env("NODE_TLS_REJECT_UNAUTHORIZED", "0")
        .env("NODE_EXTRA_CA_CERTS", "/file-derived-ca.pem")
        .env("NODE_REPL_EXTERNAL_MODULE", "./file-derived-repl.cjs");
    let output = cmd.output().expect("run missing watch env guard probe");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["code"], "ERR_NUB_WATCH_ENV_GUARD", "{value}");
    assert_eq!(value["visible"], serde_json::json!([]), "{value}");
    assert_eq!(value["markerPresent"], false, "{value}");
}

/// An ordinary Worker can also re-run the guard off the main thread. With no
/// marker, it must preserve the already-sanitized ambient environment.
#[test]
fn watch_env_guard_non_main_reentry_preserves_sanitized_ambient() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let guard = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/watch-env-guard.cjs");
    let worker = dir.join("worker.cjs");
    std::fs::write(
        &worker,
        "const { parentPort } = require('node:worker_threads');\n\
         parentPort.postMessage({\n\
           nodeOptions: process.env.NODE_OPTIONS,\n\
           tls: process.env.NODE_TLS_REJECT_UNAUTHORIZED,\n\
           ca: process.env.NODE_EXTRA_CA_CERTS,\n\
           repl: process.env.NODE_REPL_EXTERNAL_MODULE,\n\
           markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD')\n\
         });\n",
    )
    .unwrap();
    let script = r#"
      const { Worker } = require('node:worker_threads');
      const worker = new Worker(process.argv[1], { execArgv: ['--require', process.argv[2]] });
      worker.once('message', (value) => process.stdout.write(JSON.stringify(value)));
      worker.once('error', (error) => { throw error; });
    "#;
    let mut cmd = scratch::command(target_node_path());
    cmd.args(["-e", script]).arg(&worker).arg(&guard);
    remove_ambient_watch_control_vars(&mut cmd);
    cmd.env("NODE_OPTIONS", "--no-warnings")
        .env("NODE_TLS_REJECT_UNAUTHORIZED", "1")
        .env("NODE_EXTRA_CA_CERTS", "/ambient-ca.pem")
        .env("NODE_REPL_EXTERNAL_MODULE", "./ambient-repl.cjs");
    let output = cmd.output().expect("run Worker watch env guard probe");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["nodeOptions"], "--no-warnings", "{value}");
    assert_eq!(value["tls"], "1", "{value}");
    assert_eq!(value["ca"], "/ambient-ca.pem", "{value}");
    assert_eq!(value["repl"], "./ambient-repl.cjs", "{value}");
    assert_eq!(value["markerPresent"], false, "{value}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// On the compat tier, `module.register()` creates a loader worker that re-runs
/// NODE_OPTIONS preloads after the main guard consumed its marker. Both the next
/// user preload and the loader hook must observe the restored ambient values.
#[test]
fn watch_env_guard_compat_loader_worker_preserves_ambient() {
    if !node_at_least((20, 6, 0)) || node_at_least((22, 15, 0)) {
        eprintln!("skipping: target Node is outside the compat loader-worker tier");
        return;
    }

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let guard = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/watch-env-guard.cjs");
    let user_snapshot = dir.join("user-preload.json");
    let loader_snapshot = dir.join("loader.json");
    std::fs::write(
        dir.join("user-preload.cjs"),
        format!(
            "if (!require('node:worker_threads').isMainThread) {{\n\
               require('fs').writeFileSync({path:?}, JSON.stringify({{\n\
                 nodeOptions: process.env.NODE_OPTIONS,\n\
                 tls: process.env.NODE_TLS_REJECT_UNAUTHORIZED,\n\
                 ca: process.env.NODE_EXTRA_CA_CERTS,\n\
                 repl: process.env.NODE_REPL_EXTERNAL_MODULE,\n\
                 markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD')\n\
               }}));\n\
             }}\n",
            path = user_snapshot.to_string_lossy()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("loader.mjs"),
        format!(
            "import fs from 'node:fs';\n\
             fs.writeFileSync({path:?}, JSON.stringify({{\n\
               nodeOptions: process.env.NODE_OPTIONS,\n\
               tls: process.env.NODE_TLS_REJECT_UNAUTHORIZED,\n\
               ca: process.env.NODE_EXTRA_CA_CERTS,\n\
               repl: process.env.NODE_REPL_EXTERNAL_MODULE,\n\
               markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD')\n\
             }}));\n\
             export async function resolve(specifier, context, nextResolve) {{\n\
               return nextResolve(specifier, context);\n\
             }}\n",
            path = loader_snapshot.to_string_lossy()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("bootstrap.mjs"),
        "import { register } from 'node:module';\n\
         register('./loader.mjs', import.meta.url);\n",
    )
    .unwrap();
    std::fs::write(dir.join("entry.cjs"), "// loader probe entry\n").unwrap();

    let ambient_node_options = format!("--require={}", dir.join("user-preload.cjs").display());
    let effective_node_options = format!("--require={} {ambient_node_options}", guard.display());
    let state = serde_json::json!({
        "denylist": nub_core::workspace::env::denied_env_file_keys(),
        "ambientKeys": nub_core::workspace::env::denied_env_file_keys(),
        "nodeOptions": ambient_node_options,
    });
    let mut cmd = scratch::command(target_node_path());
    cmd.args(["--import", "./bootstrap.mjs", "entry.cjs"])
        .current_dir(&dir);
    remove_ambient_watch_control_vars(&mut cmd);
    cmd.env(
        "__NUB_WATCH_ENV_GUARD",
        serde_json::to_string(&state).unwrap(),
    )
    .env("NODE_OPTIONS", effective_node_options)
    .env("NODE_TLS_REJECT_UNAUTHORIZED", "1")
    .env("NODE_EXTRA_CA_CERTS", "/ambient-ca.pem")
    .env("NODE_REPL_EXTERNAL_MODULE", "./ambient-repl.cjs");
    let output = cmd.output().expect("run compat loader-worker guard probe");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for (label, path) in [
        ("user preload", &user_snapshot),
        ("loader hook", &loader_snapshot),
    ] {
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            value["nodeOptions"], ambient_node_options,
            "{label}: {value}"
        );
        assert_eq!(value["tls"], "1", "{label}: {value}");
        assert_eq!(value["ca"], "/ambient-ca.pem", "{label}: {value}");
        assert_eq!(value["repl"], "./ambient-repl.cjs", "{label}: {value}");
        assert_eq!(value["markerPresent"], false, "{label}: {value}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Raw auto-discovered env files are re-read on every Node watch restart. A
/// runtime-control key added after Nub starts must stay filtered for the whole
/// watcher lifetime, while an ordinary sibling still live-reloads.
#[test]
fn watch_filters_late_runtime_control_env_keys_but_reloads_ordinary_vars() {
    if !node_reloads_watched_env_files() {
        eprintln!("skipping: target Node does not restart on --env-file edits");
        return;
    }

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"watch-env-filter"}"#).unwrap();
    std::fs::write(dir.join(".env"), "ORDINARY=one\n").unwrap();
    let snapshots = dir.join("snapshots.ndjson");
    let stderr = dir.join("stderr.txt");
    let attacker = dir.join("attacker-ran.txt");
    std::fs::write(
        dir.join("attacker.cjs"),
        format!(
            "require('fs').appendFileSync({path:?}, 'ran\\n');\n",
            path = attacker.to_string_lossy()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("probe.cjs"),
        format!(
            "const fs = require('fs');\n\
             const denied = ['NODE_OPTIONS','NODE_TLS_REJECT_UNAUTHORIZED','NODE_EXTRA_CA_CERTS','NODE_REPL_EXTERNAL_MODULE'];\n\
             const visible = Object.keys(process.env).filter((key) => denied.includes(key.toUpperCase()));\n\
             const snapshot = {{ ordinary: process.env.ORDINARY, denied: visible, markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD') }};\n\
             fs.appendFileSync({path:?}, JSON.stringify(snapshot) + '\\n');\n",
            path = snapshots.to_string_lossy()
        ),
    )
    .unwrap();

    let stderr_file = std::fs::File::create(&stderr).unwrap();
    let mut cmd = scratch::nub();
    cmd.args(["--watch", "probe.cjs"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    remove_ambient_watch_control_vars(&mut cmd);
    let mut child = spawn_watch_probe(&mut cmd);

    let first = wait_for_watch_snapshot(&snapshots, r#""ordinary":"one""#, &mut child, &stderr);
    assert!(first.contains(r#""denied":[]"#), "first child: {first}");
    assert!(
        first.contains(r#""markerPresent":false"#),
        "first child: {first}"
    );

    let env_file = dir.join(".env");
    let reloaded_env = "NODE_OPTIONS=--require ./attacker.cjs\n\
         NODE_TLS_REJECT_UNAUTHORIZED=0\n\
         NODE_EXTRA_CA_CERTS=/definitely/not/a/ca.pem\n\
         node_repl_external_module=./attacker.cjs\n\
         ORDINARY=two\n";
    std::fs::write(&env_file, reloaded_env).unwrap();
    let snapshots_text = wait_for_watch_reload(
        &snapshots,
        r#""ordinary":"two""#,
        &mut child,
        &stderr,
        || {
            let _ = std::fs::write(&env_file, reloaded_env);
        },
    );
    finish_watch_probe(&mut child);

    for line in snapshots_text.lines() {
        assert!(line.contains(r#""denied":[]"#), "snapshot: {line}");
        assert!(
            line.contains(r#""markerPresent":false"#),
            "snapshot: {line}"
        );
    }
    assert!(
        !attacker.exists(),
        "file-sourced NODE_OPTIONS preload must never execute"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #479: an explicit `--env-file` forwards to the watched Node, so an edit both
/// triggers the restart (no `--watch-path` needed) and is re-read by the
/// restarted child — matching `node --env-file --watch` — instead of freezing at
/// the startup snapshot.
#[test]
fn watch_reloads_explicit_env_file_across_restarts() {
    if !node_reloads_watched_env_files() {
        eprintln!("skipping: target Node does not restart on --env-file edits");
        return;
    }

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Named outside the `.env*` cascade (and no package.json), so the explicit
    // channel alone is what reloads — auto-discovery never enters the picture.
    std::fs::write(dir.join("custom.env"), "ORDINARY=one\n").unwrap();
    let snapshots = dir.join("snapshots.ndjson");
    let stderr = dir.join("stderr.txt");
    std::fs::write(
        dir.join("probe.cjs"),
        format!(
            "const fs = require('fs');\n\
             const snapshot = {{ ordinary: process.env.ORDINARY, added: process.env.ADDED ?? null }};\n\
             fs.appendFileSync({path:?}, JSON.stringify(snapshot) + '\\n');\n",
            path = snapshots.to_string_lossy()
        ),
    )
    .unwrap();

    let stderr_file = std::fs::File::create(&stderr).unwrap();
    let mut cmd = scratch::nub();
    cmd.args(["--env-file=custom.env", "--watch", "probe.cjs"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    remove_ambient_watch_control_vars(&mut cmd);
    let mut child = spawn_watch_probe(&mut cmd);

    let first = wait_for_watch_snapshot(&snapshots, r#""ordinary":"one""#, &mut child, &stderr);
    assert!(first.contains(r#""added":null"#), "first child: {first}");

    // Changed values AND keys added after startup must both reach the
    // restarted child (the #479 failure froze the startup snapshot).
    let env_file = dir.join("custom.env");
    let reloaded_env = "ORDINARY=two\nADDED=three\n";
    std::fs::write(&env_file, reloaded_env).unwrap();
    let reloaded = wait_for_watch_reload(
        &snapshots,
        r#""ordinary":"two""#,
        &mut child,
        &stderr,
        || {
            let _ = std::fs::write(&env_file, reloaded_env);
        },
    );
    finish_watch_probe(&mut child);

    assert!(
        reloaded.contains(r#""added":"three""#),
        "reloaded: {reloaded}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Node's own parser reads `EMPTY= ` as taking the next line, so in `a.env` it
/// swallows `OVERRIDDEN=a` and the `CONFIG` line, then reads the quoted value's
/// inner `PORT=9999` as an assignment; Node 20 also keeps the tab before
/// `TABBED`'s value. The watched child must see Nub's values anyway on every
/// Node that takes `--env-file`, while `OVERRIDDEN`, which `b.env` sets and Node
/// therefore reads correctly, keeps reloading from the file.
#[test]
fn watch_delivers_values_node_misparses_and_keeps_the_rest_live() {
    if !node_supports_watch_env_files() {
        eprintln!("skipping: target Node has no --env-file");
        return;
    }

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.env"),
        "PORT=3000\nTABBED=\tx\nEMPTY= \nOVERRIDDEN=a\nBLANK=\t\nCONFIG=\"header\nPORT=9999\nfooter\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("b.env"), "OVERRIDDEN=b\n").unwrap();
    let snapshots = dir.join("snapshots.ndjson");
    let stderr = dir.join("stderr.txt");
    std::fs::write(
        dir.join("probe.cjs"),
        format!(
            "const fs = require('fs');\n\
             const pick = ['PORT', 'TABBED', 'EMPTY', 'BLANK', 'CONFIG', 'OVERRIDDEN'];\n\
             const snapshot = Object.fromEntries(pick.map((k) => [k, process.env[k] ?? null]));\n\
             fs.appendFileSync({path:?}, JSON.stringify(snapshot) + '\\n');\n",
            path = snapshots.to_string_lossy()
        ),
    )
    .unwrap();

    let stderr_file = std::fs::File::create(&stderr).unwrap();
    let mut cmd = scratch::nub();
    cmd.args([
        "--env-file=a.env",
        "--env-file=b.env",
        "--watch",
        "probe.cjs",
    ])
    .current_dir(&dir)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::from(stderr_file));
    remove_ambient_watch_control_vars(&mut cmd);
    let mut child = spawn_watch_probe(&mut cmd);

    let first = wait_for_watch_snapshot(&snapshots, r#""OVERRIDDEN":"b""#, &mut child, &stderr);
    let expected = r#"{"PORT":"3000","TABBED":"x","EMPTY":"","BLANK":"","CONFIG":"header\nPORT=9999\nfooter","OVERRIDDEN":"b"}"#;
    assert_eq!(first.trim(), expected, "first child");
    if !node_reloads_watched_env_files() {
        finish_watch_probe(&mut child);
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let b_env = dir.join("b.env");
    std::fs::write(&b_env, "OVERRIDDEN=b2\n").unwrap();
    let reloaded = wait_for_watch_reload(
        &snapshots,
        r#""OVERRIDDEN":"b2""#,
        &mut child,
        &stderr,
        || {
            let _ = std::fs::write(&b_env, "OVERRIDDEN=b2\n");
        },
    );
    finish_watch_probe(&mut child);

    let last = reloaded.lines().last().unwrap_or_default();
    assert_eq!(
        last,
        expected.replace(r#""b""#, r#""b2""#),
        "reloaded child"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ambient runtime-control values remain shell-wins. The cleanup preload must run
/// before the user's ambient preload and restore the sanitized NODE_OPTIONS text
/// rather than exposing Nub's temporary guard token.
#[test]
fn watch_preserves_ambient_runtime_control_env_values() {
    if !node_supports_watch_env_files() {
        eprintln!("skipping: target Node predates --env-file support");
        return;
    }

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"watch-env-ambient"}"#).unwrap();
    std::fs::write(
        dir.join(".env"),
        "NODE_OPTIONS=--require ./attacker.cjs\n\
         NODE_TLS_REJECT_UNAUTHORIZED=0\n\
         NODE_EXTRA_CA_CERTS=/file-ca.pem\n\
         NODE_REPL_EXTERNAL_MODULE=./file-repl.cjs\n",
    )
    .unwrap();
    let preload_snapshot = dir.join("preload.json");
    let entry_snapshot = dir.join("entry.json");
    let stderr = dir.join("stderr.txt");
    let attacker = dir.join("attacker-ran.txt");
    std::fs::write(
        dir.join("attacker.cjs"),
        format!(
            "require('fs').writeFileSync({path:?}, 'ran');\n",
            path = attacker.to_string_lossy()
        ),
    )
    .unwrap();
    let snapshot_source = |path: &Path| {
        format!(
            "require('fs').writeFileSync({path:?}, JSON.stringify({{\n\
               nodeOptions: process.env.NODE_OPTIONS,\n\
               tls: process.env.NODE_TLS_REJECT_UNAUTHORIZED,\n\
               ca: process.env.NODE_EXTRA_CA_CERTS,\n\
               repl: process.env.NODE_REPL_EXTERNAL_MODULE,\n\
               commonPreloaded: Object.keys(require.cache).some((key) => key.endsWith('preload-common.cjs')),\n\
               markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD')\n\
             }}));\n",
            path = path.to_string_lossy()
        )
    };
    std::fs::write(
        dir.join("user-preload.cjs"),
        snapshot_source(&preload_snapshot),
    )
    .unwrap();
    std::fs::write(dir.join("probe.cjs"), snapshot_source(&entry_snapshot)).unwrap();
    // Resolve through the watch supervisor's cwd so the preload and env file
    // share one directory spelling in Node's Windows watcher.
    let node_options = "--require=./user-preload.cjs".to_string();

    let stderr_file = std::fs::File::create(&stderr).unwrap();
    let mut cmd = scratch::nub();
    cmd.args(["--watch", "probe.cjs"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    remove_ambient_watch_control_vars(&mut cmd);
    cmd.env("NODE_OPTIONS", &node_options)
        .env("NODE_TLS_REJECT_UNAUTHORIZED", "1")
        .env("NODE_EXTRA_CA_CERTS", "/ambient-ca.pem")
        .env("NODE_REPL_EXTERNAL_MODULE", "./ambient-repl.cjs");
    let mut child = spawn_watch_probe(&mut cmd);

    wait_for_watch_snapshot(&entry_snapshot, "nodeOptions", &mut child, &stderr);
    finish_watch_probe(&mut child);
    for (label, path) in [
        ("user preload", &preload_snapshot),
        ("entry", &entry_snapshot),
    ] {
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(value["nodeOptions"], node_options, "{label}: {value}");
        assert_eq!(value["tls"], "1", "{label}: {value}");
        assert_eq!(value["ca"], "/ambient-ca.pem", "{label}: {value}");
        assert_eq!(value["repl"], "./ambient-repl.cjs", "{label}: {value}");
        assert_eq!(
            value["commonPreloaded"],
            label == "entry",
            "{label}: {value}"
        );
        assert_eq!(value["markerPresent"], false, "{label}: {value}");
    }
    assert!(!attacker.exists(), "file NODE_OPTIONS must lose to ambient");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Auto-discovered watch env files are passed relative to the watcher's cwd.
/// This is required by Node 20.11 on Linux, which rejects an existing absolute
/// `--env-file` path. Cover the ancestor-project case where the relative path
/// must traverse upward rather than being the simple root-level `.env` form.
#[test]
fn watch_loads_auto_env_file_from_ancestor_project_root() {
    if !node_supports_watch_env_files() {
        eprintln!("skipping: target Node predates --env-file support");
        return;
    }

    let root = unique_test_cache();
    let member = root.join("packages").join("app");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"watch-env-ancestor"}"#,
    )
    .unwrap();
    std::fs::write(root.join(".env"), "FROM_ROOT=from-root\n").unwrap();
    let snapshot = member.join("snapshot.txt");
    let stderr = member.join("stderr.txt");
    std::fs::write(
        member.join("probe.cjs"),
        format!(
            "require('fs').writeFileSync({path:?}, process.env.FROM_ROOT || 'missing');\n",
            path = snapshot.to_string_lossy()
        ),
    )
    .unwrap();

    let stderr_file = std::fs::File::create(&stderr).unwrap();
    let mut cmd = scratch::nub();
    cmd.args(["--watch", "probe.cjs"])
        .current_dir(&member)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    remove_ambient_watch_control_vars(&mut cmd);
    let mut child = spawn_watch_probe(&mut cmd);

    let snapshot_text = wait_for_watch_snapshot(&snapshot, "from-root", &mut child, &stderr);
    finish_watch_probe(&mut child);
    assert_eq!(snapshot_text, "from-root");
    let _ = std::fs::remove_dir_all(&root);
}

/// Deliberately UNGATED on the Node version — that gate is exactly what let this
/// regression ship. Every other watch env-file test skips below 20.6, so no CI
/// leg exercised the auto-discovered cascade on the compat tier, where nub was
/// handing the watched Node a `--env-file` it does not understand: Node aborted
/// with `bad option` before executing a line. Assert only that the value ARRIVES,
/// not how — forwarding above the floor, injection below it — so the test pins
/// the user-visible contract without freezing the delivery mechanism.
#[test]
fn watch_delivers_auto_env_values_on_every_supported_node() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"watch-env-floor"}"#).unwrap();
    // A plain value and an expansion-dependent one: below the floor both travel
    // by injection, above it the plain one rides Node's `--env-file` while the
    // expanded one is injected. Both must land either way.
    std::fs::write(
        dir.join(".env"),
        "PLAIN=plain\nEXPANDED=${PLAIN}-expanded\n",
    )
    .unwrap();
    let snapshot = dir.join("snapshot.txt");
    let stderr = dir.join("stderr.txt");
    std::fs::write(
        dir.join("probe.cjs"),
        format!(
            "require('fs').writeFileSync({path:?}, \
             `${{process.env.PLAIN || 'missing'}}|${{process.env.EXPANDED || 'missing'}}`);\n",
            path = snapshot.to_string_lossy()
        ),
    )
    .unwrap();

    let stderr_file = std::fs::File::create(&stderr).unwrap();
    let mut cmd = scratch::nub();
    cmd.args(["--watch", "probe.cjs"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    remove_ambient_watch_control_vars(&mut cmd);
    // It decides which `.env.[mode]` slots load, as `NODE_ENV` does.
    cmd.env_remove("APP_ENV");
    let mut child = spawn_watch_probe(&mut cmd);

    let snapshot_text =
        wait_for_watch_snapshot(&snapshot, "plain|plain-expanded", &mut child, &stderr);
    finish_watch_probe(&mut child);
    assert_eq!(
        snapshot_text, "plain|plain-expanded",
        "auto-discovered .env values must reach the watched child on every supported Node"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `nub watch` must drop a `.env`-set `NODE_ENV` exactly like the direct runner
/// does (#263): forwarding the raw file to Node bypassed the load-time drop, so
/// the watched child saw a mode the same project run without `--watch` never
/// would. An AMBIENT `NODE_ENV` is the user's own and still passes through — the
/// distinction the guard's ambient set already draws for the denylist.
#[test]
fn watch_drops_dotenv_node_env_but_keeps_the_ambient_one() {
    for ambient in [None, Some("test")] {
        let dir = unique_test_cache();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"watch-node-env"}"#).unwrap();
        std::fs::write(dir.join(".env"), "NODE_ENV=production\nSENTINEL=ok\n").unwrap();
        let snapshot = dir.join("snapshot.txt");
        let stderr = dir.join("stderr.txt");
        // SENTINEL proves the cascade was loaded at all, so an absent NODE_ENV
        // reads as "dropped" and never as "the .env was ignored wholesale".
        std::fs::write(
            dir.join("probe.cjs"),
            format!(
                "require('fs').writeFileSync({path:?}, \
                 `${{process.env.SENTINEL || 'missing'}}|${{process.env.NODE_ENV || 'unset'}}`);\n",
                path = snapshot.to_string_lossy()
            ),
        )
        .unwrap();

        let stderr_file = std::fs::File::create(&stderr).unwrap();
        let mut cmd = scratch::nub();
        cmd.args(["--watch", "probe.cjs"])
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(stderr_file));
        remove_ambient_watch_control_vars(&mut cmd);
        cmd.env_remove("APP_ENV");
        cmd.envs(ambient.map(|value| ("NODE_ENV", value)));
        let mut child = spawn_watch_probe(&mut cmd);

        let expected = format!("ok|{}", ambient.unwrap_or("unset"));
        let snapshot_text = wait_for_watch_snapshot(&snapshot, &expected, &mut child, &stderr);
        finish_watch_probe(&mut child);
        assert_eq!(
            snapshot_text, expected,
            "ambient={ambient:?}: a .env NODE_ENV must be dropped and an ambient one kept"
        );
        // The notice tracks the #263 DROP, not shell-wins. With no ambient value
        // the `.env` line is dropped and must be explained — dropping it silently
        // leaves the user nothing to go on when their mode does not apply. With an
        // ambient value the `.env` line loses to ordinary shell-wins precedence
        // before the drop is ever reached, so there is nothing to report and the
        // notice must stay quiet. Both directions match the direct runner exactly,
        // which is the whole point; the negative half also guards the contract
        // `dotenv_node_env_is_ignored` already pins for a non-watch run.
        let stderr_text = std::fs::read_to_string(&stderr).unwrap_or_default();
        let warned = stderr_text.contains("ignoring NODE_ENV set in .env");
        assert_eq!(
            warned,
            ambient.is_none(),
            "ambient={ambient:?}: the notice must appear only when the .env NODE_ENV \
             was actually dropped; stderr was {stderr_text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Unix permits a mixed-case ambient key alongside the canonical spelling Node
/// consumes at startup. The mixed-case value must survive, while a canonical raw
/// env-file value is occupied in the supervisor and then removed in the child.
#[cfg(unix)]
#[test]
fn watch_mixed_case_ambient_key_does_not_unblock_canonical_env_file_key() {
    if !node_supports_watch_env_files() {
        eprintln!("skipping: target Node predates --env-file support");
        return;
    }

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"watch-env-case"}"#).unwrap();
    let invalid_ca = dir.join("file-derived-invalid-ca.pem");
    std::fs::write(
        dir.join(".env"),
        format!("NODE_EXTRA_CA_CERTS={}\n", invalid_ca.display()),
    )
    .unwrap();
    let snapshot = dir.join("snapshot.json");
    let stderr = dir.join("stderr.txt");
    std::fs::write(
        dir.join("probe.cjs"),
        format!(
            "const denied = Object.fromEntries(Object.keys(process.env)\n\
               .filter((key) => key.toUpperCase() === 'NODE_EXTRA_CA_CERTS')\n\
               .map((key) => [key, process.env[key]]));\n\
             require('fs').writeFileSync({path:?}, JSON.stringify({{ denied, lookalike: process.env['NODE_OPTION\\u017f'], markerPresent: Object.hasOwn(process.env, '__NUB_WATCH_ENV_GUARD') }}));\n\
             process.kill(process.ppid, 'SIGTERM');\n",
            path = snapshot.to_string_lossy()
        ),
    )
    .unwrap();

    let stderr_file = std::fs::File::create(&stderr).unwrap();
    let mut cmd = scratch::nub();
    cmd.args(["--watch", "probe.cjs"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    remove_ambient_watch_control_vars(&mut cmd);
    cmd.env("node_extra_ca_certs", "ambient-lower")
        .env("NODE_OPTION\u{017f}", "ordinary-unicode");
    let mut child = spawn_watch_probe(&mut cmd);

    let snapshot_text = wait_for_watch_snapshot(&snapshot, "ambient-lower", &mut child, &stderr);
    finish_watch_probe(&mut child);
    let value: serde_json::Value = serde_json::from_str(&snapshot_text).unwrap();
    assert_eq!(value["denied"]["node_extra_ca_certs"], "ambient-lower");
    assert!(
        value["denied"].get("NODE_EXTRA_CA_CERTS").is_none(),
        "canonical file key must be absent: {value}"
    );
    assert_eq!(value["lookalike"], "ordinary-unicode");
    assert_eq!(value["markerPresent"], false);
    let stderr_text = std::fs::read_to_string(&stderr).unwrap();
    assert!(
        !stderr_text.contains(invalid_ca.to_string_lossy().as_ref()),
        "Node consumed the canonical file-derived CA before cleanup: {stderr_text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The cleanup marker is JSON and Node exposes environment values as strings, so
/// a non-UTF-8 ambient NODE_OPTIONS value cannot be restored losslessly. Refuse
/// the guarded raw-file path instead of silently replacing the shell value.
#[cfg(unix)]
#[test]
fn watch_env_guard_rejects_non_utf8_ambient_node_options() {
    use std::os::unix::ffi::OsStringExt;

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"watch-env-bytes"}"#).unwrap();
    std::fs::write(dir.join(".env"), "ORDINARY=one\n").unwrap();
    std::fs::write(dir.join("probe.cjs"), "throw new Error('must not run');\n").unwrap();

    let mut cmd = scratch::nub();
    cmd.args(["--watch", "probe.cjs"]).current_dir(&dir);
    remove_ambient_watch_control_vars(&mut cmd);
    cmd.env(
        "NODE_OPTIONS",
        std::ffi::OsString::from_vec(vec![b'-', b'-', 0xff]),
    );
    let output = cmd.output().expect("run nub watch preflight");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("watch env-file filtering requires NODE_OPTIONS to be valid UTF-8"),
        "stderr: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Unix environment may hold a value that is not UTF-8. Commands that read
/// their settings from the environment skip it rather than panic.
#[cfg(unix)]
#[test]
fn pm_commands_run_with_a_non_utf8_value_in_the_environment() {
    use std::os::unix::ffi::OsStringExt;

    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    let project = dir.join("app");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("package.json"),
        r#"{"name":"env-bytes","version":"1.0.0","scripts":{"hi":"echo hi"}}"#,
    )
    .unwrap();
    for args in [&["install"][..], &["run", "hi"]] {
        let output = scratch::nub()
            .args(args)
            .current_dir(&project)
            .env("npm_config_registry", "http://127.0.0.1:1/")
            .env("ENV_BYTES", std::ffi::OsString::from_vec(vec![b'a', 0xff]))
            .output()
            .expect("spawn nub");
        assert!(
            output.status.success(),
            "nub {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--no-env-file` on the watch path: the `.env*` files are neither handed to the
/// watched Node as `--env-file` args nor injected via `Command::env`, so the child
/// sees none of them. The watch loop never exits on its own, so the probe writes
/// its findings to a sentinel file on its first run; the test polls, then kills
/// the watcher. Unix-only (uses a process kill), mirroring the NODE_COMPAT watch
/// test.
#[cfg(unix)]
#[test]
fn no_env_file_suppresses_dotenv_under_watch() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"noenvfile-watch"}"#).unwrap();
    std::fs::write(dir.join(".env"), "WATCH_ENV=from_dotenv\n").unwrap();
    let out_file = dir.join("probe-out.txt");
    std::fs::write(
        dir.join("probe.js"),
        format!(
            "const fs=require('fs');\n\
             fs.writeFileSync({out:?}, 'WATCH_ENV='+(process.env.WATCH_ENV||'')+'\\n');\n",
            out = out_file.to_string_lossy()
        ),
    )
    .unwrap();

    let mut child = scratch::nub()
        .args(["--watch", "--no-env-file", "probe.js"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn nub watch");

    let mut snapshot = None;
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(&out_file)
            && s.contains("WATCH_ENV=")
        {
            snapshot = Some(s);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();

    let snapshot = snapshot.expect("`nub watch` probe never ran (no sentinel file)");
    assert!(
        snapshot.contains("WATCH_ENV=\n"),
        "--no-env-file `nub watch` must NOT hand `.env` to Node: {snapshot:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn env_precedence_with_app_env_mode() {
    // `APP_ENV` selects the mode (`.env.development` here); `NODE_ENV` no longer
    // does (dropped as a mode source — it is the app's own dev/prod variable).
    let (stdout, stderr, code) =
        run_nub_with_env("env-test", "precedence.ts", &[("APP_ENV", "development")]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("SHARED=local-wins"),
        ".env.local beats .env.development: {stdout}"
    );
    assert!(
        stdout.contains("LOCAL_VAR=from-local"),
        ".env.local loaded: {stdout}"
    );
    assert!(
        stdout.contains("DEV_VAR=from-dev"),
        ".env.development loaded: {stdout}"
    );
    assert!(
        stdout.contains("FOO=bar-from-env"),
        ".env still loaded (lowest priority): {stdout}"
    );
}

#[test]
fn shell_env_overrides_dotenv() {
    let (stdout, stderr, code) = run_nub_with_env("env-test", "main.ts", &[("FOO", "shell-wins")]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("FOO=shell-wins"),
        "shell env must override .env: {stdout}"
    );
}

#[test]
fn npm_run_threads_node_execpath() {
    // A13/A38: npm_node_execpath is threaded from Node discovery — no
    // `node -e process.execPath` subprocess per `nub run`. End-to-end check that
    // `nub run` still exposes it as the resolved Node binary path (guards the
    // build_script_command wiring, not just the npm_env helper).
    let fixture_path = fixtures_dir().join("env-test");
    let output = scratch::nub()
        .args(["run", "node-execpath"])
        .current_dir(&fixture_path)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    let path = stdout
        .lines()
        .find_map(|l| l.strip_prefix("execpath="))
        .unwrap_or("")
        .trim();
    assert!(
        path.ends_with("node") || path.ends_with("node.exe"),
        "npm_node_execpath must be the resolved Node binary, got {path:?}\n{stdout}"
    );
}

/// `.env` loading under `nub run` is NODE-SCOPED, not process-scoped: nub no
/// longer eager-injects `.env` into the whole script process. Differential
/// behavior vs npm/pnpm (which never load `.env`) and the bug it fixes:
///
///   1. SECURITY — a NON-node tool (`printenv`) in a script must NOT see a
///      `.env` secret. The eager injection leaked it into every binary a
///      script called (aws/terraform/curl/…); matching npm, it must be empty.
///   2. CORRECTNESS — a NODE tool (`node -e …`) in the same script MUST still
///      see `.env`, because the node-hijack loads it at the node child's own
///      startup. This is nub's advantage over Bun's blunt "load nothing".
///   3. Mode-cascade, node-scoped (bun#9635) — `APP_ENV=production node …` must
///      read `.env.production`, not `.env.development`/`.env`. The old eager-outer
///      load froze the wrong env-file values into the process before the inline
///      mode could correct them; node-scoped loading reads the right file. (Mode
///      is `APP_ENV`; `NODE_ENV` is no longer a file selector.)
///
/// Unix-only: the `printenv` probe and inline `APP_ENV=…` script syntax are
/// POSIX `sh`; the node-scoping itself is platform-agnostic (build_script_command
/// drops the load on every OS), validated here on the runner that can express it.
#[cfg(unix)]
#[test]
fn run_script_env_is_node_scoped_not_process_scoped() {
    let fixture = fixtures_dir().join("env-scope");
    let run = |script: &str, env: &[(&str, &str)]| {
        let mut cmd = scratch::nub();
        cmd.args(["run", script]).current_dir(&fixture);
        for &(k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("spawn nub");
        (
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
            out.status.code().unwrap_or(-1),
        )
    };

    // 1. Non-node tool: `.env` secret must NOT leak (matches npm). `printenv
    //    SECRET` prints the value + newline when set, and exits non-zero with NO
    //    output when unset — so an empty stdout (and the non-zero exit) is itself
    //    proof the secret never reached the process env of a non-node binary.
    let (leak_out, _leak_err, _leak_code) = run("leak-nonnode", &[]);
    assert!(
        !leak_out.contains("leaked123"),
        "`.env` secret leaked into a NON-node tool — security regression: stdout={leak_out:?}"
    );

    // 2. Node tool in the same project: `.env` still reaches it via the hijack.
    let (node_out, node_err, node_code) = run("node-secret", &[]);
    assert_eq!(node_code, 0, "node-secret script failed: {node_err}");
    assert!(
        node_out.contains("SECRET=leaked123"),
        "a node tool under `nub run` must still get `.env` (node-scoped load): stdout={node_out:?}"
    );

    // 3. Mode-cascade: inline `APP_ENV=production` ⇒ the node child loads
    //    `.env.production`, not the base `.env` (and not `.env.development`).
    let (cascade_out, cascade_err, cascade_code) = run("cascade", &[]);
    assert_eq!(cascade_code, 0, "cascade script failed: {cascade_err}");
    assert!(
        cascade_out.contains("ENVFILE=from-production"),
        "APP_ENV=production must read `.env.production` (bun#9635 cascade fix); got {cascade_out:?}"
    );
}

/// nubx/`exec` on a bin that isn't in node_modules/.bin must SUGGEST the PM dlx
/// command and exit non-zero — never run a `dlx`/`npx` network fetch (exec.md
/// 2026-05-26: that hits the registry and can block on an install prompt in CI).
#[test]
fn exec_missing_bin_suggests_without_fetching() {
    let tmp = scratch::dir().join("nub-exec-miss");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("package.json"), r#"{"name":"x"}"#).unwrap();
    let output = scratch::nub()
        .args(["exec", "definitely-not-a-real-bin-xyz"])
        .current_dir(&tmp)
        .output()
        .expect("failed to spawn nub");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(
        output.status.code(),
        Some(0),
        "a bin-miss must exit non-zero: {stderr}"
    );
    assert!(
        stderr.contains("is not installed"),
        "should suggest installing: {stderr}"
    );
    // No lockfile and no declared PM pin → suggest nub's own surface (nubx),
    // not a blind `npx`. npx is the wrong tool to recommend in a nub context.
    assert!(
        stderr.contains("nubx definitely-not-a-real-bin-xyz"),
        "should suggest the nubx ad-hoc command for an un-pinned project: {stderr}"
    );
    assert!(
        !stderr.to_lowercase().contains("delegating"),
        "must NOT delegate / run a network fetch: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The not-installed-bin hint names the PM the project actually uses. With no
/// lockfile yet, a declared `packageManager` pin (here pnpm) wins over npm — the
/// fix for the old blind-npm fallback that suggested the wrong tool in a
/// pnpm/nub context.
#[test]
fn exec_missing_bin_honors_declared_pm_without_lockfile() {
    let tmp = scratch::dir().join("nub-exec-pin");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        tmp.join("package.json"),
        r#"{"name":"x","packageManager":"pnpm@9.0.0"}"#,
    )
    .unwrap();
    let output = scratch::nub()
        .args(["exec", "definitely-not-a-real-bin-xyz"])
        .current_dir(&tmp)
        .output()
        .expect("failed to spawn nub");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("pnpm dlx definitely-not-a-real-bin-xyz")
            && stderr.contains("pnpm add -D definitely-not-a-real-bin-xyz"),
        "a pnpm-pinned project (no lockfile) must get pnpm suggestions, not npm: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn exec_runs_node_and_non_node_bins() {
    // A40: `nub exec` resolves node_modules/.bin and runs the entry
    // shebang-aware. A node tool (`#!…node`) runs via augmented `node`; a
    // non-node `#!/bin/sh` tool execs directly (the old `node <path>` would
    // choke — node strips the shebang and runs `echo` as JS). Unix-only: the
    // fixtures are POSIX shebang scripts created at runtime (node_modules is
    // gitignored); the Windows .cmd/.exe path is unit-tested via find_bin and
    // validated on the windows-latest CI leg.
    let tmp = scratch::dir().join("nub-exec-a40");
    let bin = tmp.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin).unwrap();
    let write_exec = |name: &str, body: &str| {
        let p = bin.join(name);
        nub_core::test_support::write_executable(&p, body);
    };
    write_exec(
        "greet",
        "#!/usr/bin/env node\nconsole.log('exec-greet:' + process.argv.slice(2).join('|'));\n",
    );
    // A non-node tool still gets nub's augmentation env so any `node` IT spawns
    // stays transpile-enabled (this is what keeps TS configs working under `nubx
    // vite` etc.). It echoes NODE_OPTIONS to prove apply_exec_augmentation fired.
    write_exec(
        "shtool",
        "#!/bin/sh\necho \"exec-sh:$*\"\necho \"opts:$NODE_OPTIONS\"\n",
    );

    let out = scratch::nub()
        .args(["exec", "greet", "a", "b"])
        .current_dir(&tmp)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "exec greet: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("exec-greet:a|b"),
        "node .bin tool runs with args: {stdout}"
    );

    let out2 = scratch::nub()
        .args(["exec", "shtool", "x", "y"])
        .current_dir(&tmp)
        .output()
        .expect("failed to spawn nub");
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert_eq!(
        out2.status.code(),
        Some(0),
        "exec shtool: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(
        stdout2.contains("exec-sh:x y"),
        "non-node .bin execs directly (not via node): {stdout2}"
    );
    // The augmentation env reaches the non-node launcher: NODE_OPTIONS carries
    // nub's preload (`--require`/`--import …preload.…`), so a `node` the tool spawns
    // re-enters nub and stays TS-aware.
    assert!(
        stdout2.contains("opts:") && stdout2.contains("preload"),
        "a non-node .bin must inherit nub's NODE_OPTIONS preload (TS in subprocesses): {stdout2}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

/// `nub exec`/`nubx` must set the same role-aware `npm_config_user_agent` as
/// `nub run` (regression guard for the exec-path gap where a launched bin saw a
/// blank UA and `create-*` scaffolders fell back to detecting nub as npm).
/// Covers BOTH `launch_bin` branches — a node `.bin` (spawned via `node <bin>`)
/// and a non-node `.bin` (execed directly with `apply_exec_augmentation`) — plus
/// role-awareness (fresh nub-identity leads `nub/`, a pnpm incumbent leads
/// `pnpm/`) and the compat gate (`--node` leaves it unset, matching vanilla
/// `node <file>`). Unix-only for the same reason as the sibling A40 test: the
/// fixtures are POSIX shebang scripts; the Windows `.cmd` path rides CI.
#[cfg(unix)]
#[test]
fn exec_bin_reports_role_aware_user_agent() {
    let nub_version = env!("CARGO_PKG_VERSION");
    let base = scratch::dir().join("nub-exec-ua");
    let _ = std::fs::remove_dir_all(&base);

    // A project dir with a local node .bin and non-node .bin, each printing the
    // UA the launched tool sees. `manifest_extra`/`lockfile` set the PM identity.
    let make_project = |name: &str, manifest_extra: &str, lockfile: Option<(&str, &str)>| {
        let dir = base.join(name);
        let bin = dir.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        let write_exec = |path: std::path::PathBuf, body: &str| {
            nub_core::test_support::write_executable(&path, body);
        };
        write_exec(
            bin.join("printua"),
            "#!/usr/bin/env node\nprocess.stdout.write(process.env.npm_config_user_agent || '<unset>');\n",
        );
        write_exec(
            bin.join("shprintua"),
            "#!/bin/sh\nprintf '%s' \"${npm_config_user_agent:-<unset>}\"\n",
        );
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{ "name": "{name}", "version": "1.0.0"{manifest_extra} }}"#),
        )
        .unwrap();
        if let Some((lock_name, lock_body)) = lockfile {
            std::fs::write(dir.join(lock_name), lock_body).unwrap();
        }
        dir
    };
    let exec_ua = |dir: &std::path::Path, extra_args: &[&str], bin: &str| -> String {
        let mut args = vec!["exec"];
        args.extend_from_slice(extra_args);
        args.push(bin);
        let out = scratch::nub()
            .args(&args)
            .current_dir(dir)
            .output()
            .expect("failed to spawn nub exec");
        assert_eq!(
            out.status.code(),
            Some(0),
            "nub exec {bin} exited non-zero: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Fresh / nub-identity → nub-first, on BOTH branches.
    let fresh = make_project("fresh", "", None);
    let fresh_prefix = format!("nub/{nub_version} npm/?");
    let node_ua = exec_ua(&fresh, &[], "printua");
    assert!(
        node_ua.starts_with(&fresh_prefix) && node_ua.contains(" node/v"),
        "node .bin exec must lead `{fresh_prefix}` with the node/v tail: {node_ua:?}"
    );
    let sh_ua = exec_ua(&fresh, &[], "shprintua");
    assert!(
        sh_ua.starts_with(&fresh_prefix),
        "non-node .bin exec (apply_exec_augmentation) must lead `{fresh_prefix}`: {sh_ua:?}"
    );

    // pnpm incumbent → incumbent-first, nub second (role-aware, same as run).
    let pnpm = make_project(
        "pnpm",
        r#", "packageManager": "pnpm@9.1.0""#,
        Some(("pnpm-lock.yaml", "lockfileVersion: \"9.0\"\n")),
    );
    let pnpm_ua = exec_ua(&pnpm, &[], "printua");
    let pnpm_prefix = format!("pnpm/9.1.0 nub/{nub_version}");
    assert!(
        pnpm_ua.starts_with(&pnpm_prefix),
        "a pnpm-incumbent exec must lead `{pnpm_prefix}`: {pnpm_ua:?}"
    );

    // Compat (`--node`) is vanilla: no augmentation, so no UA — matching `node <file>`.
    let compat_ua = exec_ua(&fresh, &["--node"], "printua");
    assert_eq!(
        compat_ua, "<unset>",
        "`nub exec --node` must not set npm_config_user_agent (vanilla): {compat_ua:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn env_disabled_under_node_flag() {
    let fixture_path = fixtures_dir().join("env-test");
    let output = scratch::nub()
        .args(["run", "--node", "check-env"])
        .current_dir(&fixture_path)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("FOO=undefined"),
        "--node should not load .env: {stdout}"
    );
}

#[test]
fn pre_post_lifecycle_scripts() {
    let fixture = fixtures_dir().join("env-test");
    let output = scratch::nub()
        .args(["run", "greet"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    // Order by line index, matching each lifecycle line after a `.trim()` so the
    // standalone `hello` is found under both LF (POSIX) and CRLF (Windows `cmd
    // echo`, which emits `hello\r\n`). `== "hello"` excludes `pre-hello`/`post-hello`.
    let line_of = |want: &str| {
        stdout
            .lines()
            .position(|l| l.trim() == want)
            .unwrap_or_else(|| panic!("missing {want} output: {stdout}"))
    };
    let pre = line_of("pre-hello");
    let main = line_of("hello");
    let post = line_of("post-hello");
    assert!(pre < main, "pregreet must run before greet: {stdout}");
    assert!(main < post, "greet must run before postgreet: {stdout}");
}

#[test]
fn single_package_run_echoes_command_to_stderr_unless_silent() {
    // A27: single-package `nub run` echoes `$ <command>` (like npm/pnpm and Nub's
    // workspace path), on stderr so it never pollutes the script's stdout. The
    // previously-inert `--silent` flag suppresses it.
    let fixture = fixtures_dir().join("env-test");

    let out = scratch::nub()
        .args(["run", "greet"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("$ echo hello"),
        "command must be echoed to stderr: {stderr:?}"
    );
    assert!(
        !stdout.contains("$ echo"),
        "the echo must stay on stderr, not stdout: {stdout:?}"
    );

    // --silent (global flag) suppresses the echo; the script still runs.
    let out_silent = scratch::nub()
        .args(["--silent", "run", "greet"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stderr_silent = String::from_utf8_lossy(&out_silent.stderr);
    assert_eq!(out_silent.status.code(), Some(0));
    assert!(
        !stderr_silent.contains("$ echo"),
        "--silent must suppress the echo: {stderr_silent:?}"
    );
    assert!(
        String::from_utf8_lossy(&out_silent.stdout).contains("hello"),
        "the script must still run under --silent"
    );

    // Ahead of the command a switch takes a value too, and the last one decides.
    for (switches, silent) in [
        (&["--silent=false"][..], false),
        (&["-s", "--silent=false"], false),
        (&["--silent=false", "-s=true"], true),
        (&["--reporter=silent"], true),
    ] {
        let out = scratch::nub()
            .args(switches)
            .args(["run", "greet"])
            .current_dir(&fixture)
            .output()
            .expect("failed to spawn nub");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{switches:?}: {stderr}");
        assert_eq!(!stderr.contains("$ echo"), silent, "{switches:?}: {stderr}");
    }

    // #146: forwarded CLI args appear in the echoed preamble, spliced + escaped
    // exactly as executed, so the displayed command matches the effective one. A
    // metachar arg is shell-quoted in the echo (and reaches the script as one
    // literal token), proving the echo reflects the real escaped command. Script
    // bodies run through a POSIX `sh` on every platform now — the system `/bin/sh`
    // on Unix, the bundled busybox-w32 `sh` on Windows (not cmd.exe) — so the
    // single-quote escaping and the echoed output are identical cross-platform.
    // The post-target `--` is forwarded verbatim (Option A) — byte-identical to
    // `pnpm 10 run greet -- "brave new world"`.
    let out_args = scratch::nub()
        .args(["run", "greet", "--", "brave new world"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stderr_args = String::from_utf8_lossy(&out_args.stderr);
    let stdout_args = String::from_utf8_lossy(&out_args.stdout);
    assert_eq!(out_args.status.code(), Some(0), "stderr: {stderr_args}");
    let want_preamble = "$ echo hello -- 'brave new world'";
    let want_output = "hello -- brave new world";
    assert!(
        stderr_args.contains(want_preamble),
        "the preamble must include the escaped forwarded args: {stderr_args:?}"
    );
    assert!(
        stdout_args.contains(want_output),
        "the forwarded args must still reach the script unchanged: {stdout_args:?}"
    );
}

#[test]
fn float16_array_and_helpers_work() {
    // Float16Array + its TypedArray methods + Math.f16round + DataView
    // get/setFloat16. Native on Node 24+; from nub's @petamoriken/float16
    // polyfill on the 22.x floor (D5/A25). Exercises the feature through nub
    // regardless of which path is active.
    let (stdout, stderr, code) = run_nub("float16", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("map:3,5,7"), "TypedArray .map: {stdout}");
    assert!(
        stdout.contains("filter:2.5,3.5"),
        "TypedArray .filter: {stdout}"
    );
    assert!(stdout.contains("f16round:1.5"), "Math.f16round: {stdout}");
    assert!(
        stdout.contains("dataview:1.5"),
        "DataView get/setFloat16: {stdout}"
    );
}

#[test]
fn exec_forwards_flags_to_bin_not_nub() {
    // A flag after the bin belongs to the bin: `nub exec <bin> --version` must run
    // the bin with `--version`, not have nub's argv pre-parse consume `--version`
    // as its own flag (which printed nub's version and never ran the bin). The
    // three-position rule — regression for the pre-parse flag-stealing.
    let fixture = fixtures_dir().join("exec-args");
    let output = scratch::nub()
        .args(["exec", "argecho", "--version", "--help", "foo"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains(r#"ARGS:["--version","--help","foo"]"#),
        "flags after the bin must reach the bin, not nub: stdout={stdout:?} stderr={stderr:?}"
    );
}

#[test]
fn bareword_local_or_common_script_leads_with_the_run_hint() {
    // D3: `nub <bareword>` never auto-runs a script (a deliberate divergence from
    // pnpm/bun). When the name is an actual script or a conventional script name,
    // the bareword leads with the targeted `nub run <name>` hint. (A bareword that
    // is NOT a known/common script errors too — a PM verb redirects to the real PM,
    // anything else gets the generic message; see the PM-management verbs section.)
    let fixture = fixtures_dir().join("env-test"); // defines a `greet` script

    // (a) an actual script in package.json → targeted hint, never auto-run.
    let out = scratch::nub()
        .arg("greet")
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        out.status.code(),
        Some(0),
        "a known-script bareword must error, never auto-run: {err}"
    );
    assert!(
        err.contains("did you mean `nub run greet`"),
        "known script → run hint: {err:?}"
    );

    // (b) a conventional script name not defined here → still the targeted hint.
    let out_dev = scratch::nub()
        .arg("dev")
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    assert!(
        String::from_utf8_lossy(&out_dev.stderr).contains("did you mean `nub run dev`"),
        "common script name → run hint"
    );
}

/// Behind options of `run`, too, as in pnpm's `-r test`. A name that Node can load stays Node's:
/// `-r` is its `--require`.
#[test]
fn a_script_behind_options_of_run_leads_with_the_run_hint() {
    let dir = scratch::dir().join("app");
    let write = |file: &str, text: &str| {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let scripts = |name: &str| format!(r#"{{ "name": "{name}", "scripts": {{ "{name}": "" }} }}"#);
    write(
        "package.json",
        r#"{ "name": "app", "workspaces": ["packages/*"],
            "scripts": { "app": "", "e2e": "", "tap": "" } }"#,
    );
    write("packages/a/package.json", &scripts("unit"));
    write("packages/b/package.json", &scripts("other"));
    write("elsewhere/package.json", &scripts("solo"));
    // Before 22.15, Node loads them once more in the thread of the loader.
    let print =
        |name: &str| format!("if (require('worker_threads').isMainThread) console.log('{name}')");
    write("node_modules/tap/index.js", &print("tap"));
    write("setup.js", &print("setup"));
    write("app.js", "console.log('app')");
    write("global/other/index.js", &print("other"));
    let nub = |line: &str| {
        let mut command = scratch::nub();
        command.args(line.split(' ')).current_dir(&dir);
        command.env("NODE_PATH", dir.join("global"));
        let out = command.output().expect("spawn nub");
        let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
        (text(&out.stdout), text(&out.stderr), out.status.success())
    };

    for (line, meant) in [
        ("-r e2e", "nub -r run e2e"),
        ("-r unit -- --watch", "nub -r run unit"),
        ("--filter unit unit", "nub --filter unit run unit"),
        (
            "--silent --filter=./packages/* e2e",
            "nub --silent '--filter=./packages/*' run e2e",
        ),
        ("-C elsewhere solo", "nub -C elsewhere run solo"),
        ("--if-present e2e", "nub --if-present run e2e"),
    ] {
        let meant = meant.replace('\'', if cfg!(windows) { "\"" } else { "'" });
        let (stdout, stderr, passes) = nub(line);
        assert!(!passes && stdout.is_empty(), "nub {line}: {stdout}");
        assert!(
            stderr.contains(&format!("did you mean `{meant}`?")),
            "nub {line}: {stderr}"
        );
    }
    for (line, printed) in [
        ("-r ./setup.js app.js", "setup\napp\n"),
        ("-r tap app.js", "tap\napp\n"),
        ("-r other app.js", "other\napp\n"),
        ("-C development app", "app\n"),
    ] {
        assert_eq!(nub(line).0, printed, "nub {line}");
    }
    for line in ["-r unknown", "--inspect-port=0 e2e"] {
        let (_, stderr, passes) = nub(line);
        assert!(
            !passes && !stderr.contains("did you mean"),
            "nub {line}: {stderr}"
        );
    }
    // Yarn's Plug'n'Play knows packages that no folder has.
    write(".pnp.cjs", "");
    assert!(!nub("-r e2e").1.contains("did you mean"));
}

/// Appended script args are escaped the way npm does (A42), so a multi-word arg
/// stays one arg and shell metacharacters stay literal — not split, expanded, or
/// re-parsed. Verified byte-identical to `npm run … --` with npm 11.9.0.
#[test]
fn script_args_preserve_npm_quoting() {
    let fixture = fixtures_dir().join("script-args");
    let output = scratch::nub()
        .args(["run", "echoargs", "hello world", "$HOME", "a;b"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    // printargs.js prints one `[arg]` line per received argv entry.
    assert!(
        stdout.contains("[hello world]"),
        "multi-word arg must arrive as one token, not split: {stdout:?}"
    );
    assert!(
        !stdout.contains("[hello]"),
        "'hello world' must not be split into two args: {stdout:?}"
    );
    assert!(
        stdout.contains("[$HOME]"),
        "$HOME must stay literal, not be expanded by the shell: {stdout:?}"
    );
    assert!(
        stdout.contains("[a;b]"),
        "';' must stay literal, not act as a command separator: {stdout:?}"
    );
}

#[test]
fn eval_passthrough() {
    let output = scratch::nub()
        .args(["-e", "console.log(42)"])
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout.contains("42"), "expected 42 in stdout: {stdout:?}");
}

#[test]
fn print_passthrough() {
    let output = scratch::nub()
        .args(["-p", "1+1"])
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout.contains("2"), "expected 2 in stdout: {stdout:?}");
}

#[test]
fn eval_without_argument_errors_like_node() {
    // `-e`/`--eval` with no code argument must error and exit non-zero (Node:
    // "<prog>: -e requires an argument", exit 9) — not show help and exit 0.
    let output = scratch::nub()
        .arg("-e")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("failed to spawn nub");
    assert_ne!(
        output.status.code(),
        Some(0),
        "missing -e arg must not exit 0"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("requires an argument"),
        "expected Node's missing-argument error: {stderr:?}"
    );
}

#[test]
fn eval_preserves_node_eval_identity() {
    // `nub -e` must keep Node's `[eval]` process identity byte-for-byte — no
    // tempfile path may leak into argv / require.main / __filename / __dirname /
    // module.id / the Error stack. (Regression: nub used to run the eval code from
    // a temp `.ts` file, which leaked that path into every one of these surfaces.)
    let probe = "console.log(JSON.stringify({\
        argvLen: process.argv.length,\
        argv1: process.argv[1],\
        requireMain: require.main,\
        filename: __filename,\
        dirname: __dirname,\
        moduleId: module.id,\
        stackHasEval: new Error().stack.includes('[eval]'),\
        stackHasTmp: /\\.tmp|\\.ts:/.test(new Error().stack)\
    }))";
    let output = scratch::nub()
        .args(["-e", probe])
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let last = stdout.lines().last().unwrap_or("");
    // Node's `-e` identity: argv has only [node] (len 1), argv[1] absent,
    // require.main undefined (serializes to absent in JSON.stringify), __filename
    // and module.id are "[eval]", __dirname is ".", stack names `[eval]`.
    assert!(
        last.contains("\"argvLen\":1"),
        "argv must hold only the node path, no script: {stdout:?}"
    );
    assert!(
        !last.contains("argv1") && !last.contains("requireMain"),
        "argv[1] and require.main must be undefined (omitted by JSON.stringify): {stdout:?}"
    );
    assert!(
        last.contains("\"filename\":\"[eval]\"") && last.contains("\"moduleId\":\"[eval]\""),
        "__filename and module.id must be [eval]: {stdout:?}"
    );
    assert!(
        last.contains("\"dirname\":\".\""),
        "__dirname must be \".\": {stdout:?}"
    );
    assert!(
        last.contains("\"stackHasEval\":true") && last.contains("\"stackHasTmp\":false"),
        "stack frames must name [eval], never a tempfile: {stdout:?}"
    );
}

#[test]
fn eval_module_input_type_does_not_crash() {
    // `nub --input-type=module -e '<code>'` must run like Node (import.meta is
    // available, prints a `file://…/[eval…]` URL) — NOT throw
    // ERR_INPUT_TYPE_NOT_ALLOWED. (Regression: the tempfile path made Node see a
    // real file, which can't carry --input-type, so it hard-errored.)
    let output = scratch::nub()
        .args(["--input-type=module", "-e", "console.log(import.meta.url)"])
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr:?}");
    assert!(
        stdout.contains("file://") && stdout.contains("[eval"),
        "import.meta.url under --input-type=module must be the [eval] URL: {stdout:?} / {stderr:?}"
    );
}

#[test]
fn print_without_argument_reads_stdin_like_node() {
    // `-p`/`--print` with no code reads the program from stdin (Node behavior).
    // Empty stdin evaluates to `undefined` and exits 0 — not help, not an error.
    let output = scratch::nub()
        .arg("-p")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("failed to spawn nub");
    assert_eq!(
        output.status.code(),
        Some(0),
        "empty-stdin -p should exit 0"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("undefined"),
        "empty stdin -p → undefined: {stdout:?}"
    );
}

#[test]
fn piped_stdin_without_a_script_arg_executes_like_node() {
    // `echo 'code' | nub` (no subcommand, no script positional, non-TTY stdin)
    // must EXECUTE the piped program, exactly as `node` does — not print help.
    // The implicit `-` reuses the explicit `nub -` stdin path. (Cargo's test
    // harness already runs us with a non-TTY stdin, so the pipe is genuine.)
    use std::io::Write as _;
    let mut child = scratch::nub()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn nub");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"console.log(40 + 2)")
        .unwrap();
    let output = child.wait_with_output().expect("failed to wait on nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "piped stdin should exit 0");
    assert!(
        stdout.trim() == "42",
        "piped stdin must run the program (expected `42`, not help): {stdout:?}"
    );
}

#[test]
fn lifecycle_hooks() {
    let fixture = fixtures_dir().join("lifecycle");
    let output = scratch::nub()
        .args(["run", "greet"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    let pre_pos = stdout.find("pre-greet").expect("missing pre-greet");
    let main_pos = stdout.find("main-greet").expect("missing main-greet");
    let post_pos = stdout.find("post-greet").expect("missing post-greet");
    assert!(pre_pos < main_pos, "pre should come before main");
    assert!(main_pos < post_pos, "main should come before post");
}

#[test]
fn run_without_script_lists_available_scripts() {
    // `nub run` with no script name mirrors `pnpm run` with no args: exit 0,
    // listing the package's scripts on stdout (D3). This is distinct from
    // nub's "no implicit script shortcuts" stance, which only bans bareword
    // `nub test`/`nub start`; the explicit no-arg `run` verb legitimately
    // mirrors pnpm so CI that branches on `pnpm run`'s exit code matches.
    let fixture = fixtures_dir().join("lifecycle");
    let output = scratch::nub()
        .arg("run")
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    assert_eq!(
        output.status.code(),
        Some(0),
        "`nub run` with no script must exit 0 like `pnpm run`"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Available scripts"),
        "should list scripts on stdout: {stdout}"
    );
    assert!(
        stdout.contains("greet"),
        "should include the greet script: {stdout}"
    );
}

#[test]
fn run_without_script_in_scriptless_package_exits_zero() {
    // No scripts at all: `nub run` prints pnpm's exact "There are no scripts
    // specified." message and exits 0 (D3 / pnpm parity).
    let tmp = tempfile::tempdir_in(scratch::dir()).expect("tempdir");
    std::fs::write(
        tmp.path().join("package.json"),
        r#"{"name":"scriptless","version":"1.0.0"}"#,
    )
    .expect("write package.json");
    let output = scratch::nub()
        .arg("run")
        .current_dir(tmp.path())
        .output()
        .expect("failed to spawn nub");
    assert_eq!(output.status.code(), Some(0), "must exit 0 with no scripts");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("There are no scripts specified."),
        "should print pnpm's no-scripts message: {stdout}"
    );
}

#[test]
fn subcommand_help_prints_help() {
    // `nub run --help`, `nub run -h`, and `nub help run` all print the run
    // subcommand's help to stdout (A7: clap's help was discarded → silent).
    for args in [
        vec!["run", "--help"],
        vec!["run", "-h"],
        vec!["help", "run"],
    ] {
        let output = scratch::nub()
            .args(&args)
            .output()
            .expect("failed to spawn nub");
        assert_eq!(output.status.code(), Some(0), "{args:?} should exit 0");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Run a `package.json` script"),
            "{args:?} should print run's help: {stdout:?}"
        );
        assert!(
            stdout.contains("--filter"),
            "{args:?} should show run's flags: {stdout:?}"
        );
    }
}

#[test]
fn engine_verb_help_routes_consistently() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    let mut long_help: Option<String> = None;

    for args in [
        vec!["help", "add"],
        vec!["add", "-h"],
        vec!["add", "--help"],
    ] {
        let output = scratch::nub()
            .args(&args)
            .current_dir(&dir)
            .output()
            .expect("failed to spawn nub engine help");
        assert_eq!(output.status.code(), Some(0), "{args:?} should exit 0");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            stdout.contains("nub add"),
            "{args:?} should print add help: {stdout}"
        );
        assert!(
            stdout.contains("--global"),
            "{args:?} should include add flags: {stdout}"
        );
        if args.as_slice() == ["help", "add"] {
            long_help = Some(stdout);
        } else if args.as_slice() == ["add", "--help"] {
            assert_eq!(
                Some(&stdout),
                long_help.as_ref(),
                "nub help add should match nub add --help exactly"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nubx_basic() {
    let fixture = fixtures_dir().join("nubx-test");
    // nubx is argv0 dispatch — the binary is the same, just invoked as "nubx"
    // We can't easily test argv0 dispatch from cargo test, so test via
    // `nub exec` which is the same code path.
    let output = scratch::nub()
        .args(["exec", "hello"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("hello-from-bin"),
        "expected hello-from-bin, got: {stdout}"
    );
}

/// BUG#2: a package.json that exists but can't be READ (EACCES) must surface a
/// coded permission error, not the misleading "no package.json found" that every
/// Option-returning manifest reader collapses an unreadable file into. Unix-only:
/// Windows ACLs don't map onto a chmod, and the OS error kind differs.
#[cfg(unix)]
#[test]
fn unreadable_package_json_surfaces_coded_permission_error() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = scratch::dir().join("nub-eacces");
    std::fs::create_dir_all(&dir).unwrap();
    let pkg = dir.join("package.json");
    std::fs::write(&pkg, r#"{"scripts":{"build":"echo hi"}}"#).unwrap();
    std::fs::set_permissions(&pkg, std::fs::Permissions::from_mode(0o000)).unwrap();

    let output = scratch::nub()
        .args(["run", "build"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub run");
    // Restore perms so cleanup can remove the tree regardless of assertions.
    std::fs::set_permissions(&pkg, std::fs::Permissions::from_mode(0o644)).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ERR_NUB_MANIFEST_UNREADABLE"),
        "an EACCES manifest read must carry the branded code, got: {stderr}"
    );
    assert!(
        !stderr.contains("no package.json found"),
        "must not misdiagnose an unreadable manifest as missing: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `nub run` with no package.json anywhere must carry the same `ERR_NUB_*`
/// framing the install path surfaces for the same root cause — not a bare
/// `Error: no package.json found`. (Error-format consistency between the run and
/// install dispatch on the missing-manifest case.)
#[test]
fn run_missing_manifest_carries_branded_code() {
    let dir = scratch::dir().join("nub-run-nomanifest");
    std::fs::create_dir_all(&dir).unwrap();
    let output = scratch::nub()
        .args(["run", "build"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "missing manifest must fail");
    assert!(
        stderr.contains("ERR_NUB_NO_MANIFEST"),
        "a missing package.json must carry the branded code (matching the install path), got: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// BUG#3: a Node-provisioning failure (here, a pin to a version nodejs.org will
/// 404 on) must carry nub's branded code, not print a bare `Error:` (anyhow
/// Display). Network-touching; pinned via `.node-version` so the file runner's
/// auto-provision path fires.
#[test]
fn provision_failure_carries_branded_code() {
    let dir = scratch::dir().join("nub-provfail");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".node-version"), "99.0.0\n").unwrap();
    std::fs::write(dir.join("app.js"), "console.log('x')\n").unwrap();

    let output = scratch::nub()
        .arg(dir.join("app.js"))
        .current_dir(&dir)
        .output()
        .expect("spawn nub <file>");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(
        output.status.code(),
        Some(0),
        "a bogus pin must fail: {stderr}"
    );
    assert!(
        stderr.contains("ERR_NUB_NODE_PROVISION_FAILED"),
        "a provisioning failure must carry the branded code, got: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `nubx --help` / `nubx --version` must show help / the version — NOT error
/// with "missing binary name". The exec/nubx split bailed on the absent bin
/// positional before ever checking for the meta-flags, so the two invocations
/// every CLI is expected to answer (matching `nub --help` / `nub --version`)
/// failed. argv0 dispatch decides nubx-mode by the binary's file_stem, so the
/// faithful test runs the same binary through a `nubx`-named path.
#[test]
fn nubx_help_and_version_do_not_error_on_missing_bin() {
    // Use a thread-unique suffix (PID + monotonic counter) so parallel test
    // threads never share the same alias path. PID alone is not enough: cargo
    // test runs threads in one process.
    use std::sync::atomic::{AtomicU64, Ordering};
    static NUBX_N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-nubx-meta-{}-{}",
        std::process::id(),
        NUBX_N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let nubx = dir.join(if cfg!(windows) { "nubx.exe" } else { "nubx" });
    #[cfg(unix)]
    std::os::unix::fs::symlink(scratch::nub_binary(), &nubx).expect("symlink nub → nubx");
    #[cfg(windows)]
    nub_core::test_support::copy_executable(&scratch::nub_binary(), &nubx);

    for flag in ["-h", "--help"] {
        let help = scratch::command(&nubx)
            .arg(flag)
            .output()
            .expect("spawn nubx help");
        let help_out = format!(
            "{}{}",
            String::from_utf8_lossy(&help.stdout),
            String::from_utf8_lossy(&help.stderr)
        );
        assert_eq!(
            help.status.code(),
            Some(0),
            "nubx {flag} must exit 0: {help_out}"
        );
        assert!(
            !help_out.contains("missing binary name"),
            "nubx {flag} must show help, not the missing-bin error: {help_out}"
        );
        assert!(
            help_out.contains("Usage: nubx "),
            "nubx {flag} must name the command as it is typed: {help_out}"
        );
    }

    // Checks that prove an alias dispatched look for the same text, and the
    // formula's runs only after a release.
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for check in [
        ".github/scripts/gen-homebrew-formula.sh",
        ".github/workflows/ci.yml",
        "tests/verb-dispatch/probe.mjs",
        "tests/verb-dispatch/win-e2e.mjs",
    ] {
        let text = std::fs::read_to_string(repo.join(check)).unwrap();
        assert!(
            text.contains("Usage: nubx "),
            "{check} must look for what `nubx --help` prints"
        );
    }

    let ver = scratch::command(&nubx)
        .arg("--version")
        .output()
        .expect("spawn nubx --version");
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert_eq!(ver.status.code(), Some(0), "nubx --version must exit 0");
    assert!(
        !String::from_utf8_lossy(&ver.stderr).contains("missing binary name")
            && ver_out.trim_start().starts_with('v'),
        "nubx --version must print `v<semver>`, got stdout={ver_out:?}"
    );

    // A leading flag that ISN'T a meta-flag still reaches the missing-bin error
    // (e.g. `nubx --node` with no bin) — the fix must not swallow that.
    let bare = scratch::command(&nubx)
        .arg("--node")
        .output()
        .expect("spawn nubx --node");
    assert_ne!(
        bare.status.code(),
        Some(0),
        "nubx --node with no bin must still error"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Section 6b: unified `nubx` (resolution chain + registry consent gate) ──
//
// `nubx <thing>` resolves file → script → bin locally, reaching the registry
// only on a full local miss — and that implicit registry tier never executes
// remote code silently: fail-closed in CI / non-TTY, `-y` is the escape hatch.
// (cargo test runs with stdin NOT a terminal, so the gate sees a non-TTY; the CI
// vs non-TTY branch is pinned per test by controlling the `CI` env var.)

/// Symlink (Unix) / copy (Windows) the test binary to a `nubx`-named path in a
/// fresh temp dir so argv0 dispatch enters nubx mode. Returns `(alias, dir)`; the
/// caller removes `dir` when done.
fn nubx_alias() -> (PathBuf, PathBuf) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-nubx-uni-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let nubx = dir.join(if cfg!(windows) { "nubx.exe" } else { "nubx" });
    #[cfg(unix)]
    std::os::unix::fs::symlink(scratch::nub_binary(), &nubx).expect("symlink nub → nubx");
    #[cfg(windows)]
    nub_core::test_support::copy_executable(&scratch::nub_binary(), &nubx);
    (nubx, dir)
}

/// Non-TTY (no CI): an implicit registry fallthrough fails closed — refuses to
/// download, names the missing tool, and points at `-y`. No network is touched:
/// the gate fires before any fetch.
#[test]
fn nubx_registry_fallthrough_fails_closed_without_tty() {
    let (nubx, dir) = nubx_alias();
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let out = scratch::command(&nubx)
        .arg("definitely-not-installed-xyzzy")
        .current_dir(&project)
        .env_remove("CI") // force the non-TTY branch, not the CI branch
        .output()
        .expect("spawn nubx");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "must fail closed: {stderr}");
    assert!(
        stderr.contains("definitely-not-installed-xyzzy")
            && stderr.to_lowercase().contains("terminal"),
        "non-TTY fallthrough must refuse and mention the terminal: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// CI: an implicit registry fallthrough fails closed with the CI-specific
/// message (a CI job should declare the tool, or pass `-y`). No network touched.
#[test]
fn nubx_registry_fallthrough_fails_closed_in_ci() {
    let (nubx, dir) = nubx_alias();
    let out = scratch::command(&nubx)
        .arg("definitely-not-installed-xyzzy")
        .current_dir(&dir)
        .env("CI", "1")
        .output()
        .expect("spawn nubx");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        out.status.code(),
        Some(0),
        "must fail closed in CI: {stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("ci"),
        "CI fallthrough must name CI: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pre-recorded consent must NOT bypass the CI fail-closed gate. The ledger's
/// "skip the prompt" hit applies only in an interactive terminal — in CI the gate
/// fails closed unconditionally, so a restored/shared `consent.json` can't let a
/// fetch run silently where no human can confirm. (The P2-A regression guard.)
#[test]
fn nubx_preseeded_consent_still_fails_closed_in_ci() {
    let (nubx, dir) = nubx_alias();
    // Seed an immortal (pinned) consent for the spec, as a shared/restored cache
    // would carry it.
    let ledger_dir = scratch::home().join(".cache/nub/dlx");
    std::fs::create_dir_all(&ledger_dir).unwrap();
    std::fs::write(
        ledger_dir.join("consent.json"),
        r#"{"preseeded-tool-zzz":{"specs":["preseeded-tool-zzz"],"recorded_at":9999999999,"pinned":true}}"#,
    )
    .unwrap();
    let out = scratch::command(&nubx)
        .arg("preseeded-tool-zzz")
        .current_dir(&dir)
        .env("CI", "1")
        .output()
        .expect("spawn nubx");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        out.status.code(),
        Some(0),
        "a pre-seeded ledger must not bypass CI fail-closed: {stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("ci"),
        "must still refuse in CI despite the seeded consent: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `-y` is the escape hatch: it passes the consent gate even non-interactively,
/// so the run proceeds to a fetch (which then fails on the unreachable registry).
/// The proof is the ABSENCE of the gate's refusal message — `-y` got through.
/// Registry points at a dead local port so no real network is hit.
#[test]
fn nubx_yes_flag_bypasses_the_consent_gate() {
    let (nubx, dir) = nubx_alias();
    let out = scratch::command(&nubx)
        .args(["-y", "definitely-not-installed-xyzzy"])
        .current_dir(&dir)
        .env("CI", "1") // even in CI, -y proceeds
        .env("npm_config_registry", "http://127.0.0.1:1/")
        .env("npm_config_fetch_retries", "0") // dead port: fail fast, no backoff
        .output()
        .expect("spawn nubx -y");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "the dead-registry fetch fails");
    assert!(
        !stderr.contains("refusing to download"),
        "-y must bypass the gate (no refusal message): {stderr}"
    );
    // A FAILED fetch must NOT record consent — otherwise a one-time `y` on a
    // not-yet-published spec becomes a standing silent run-grant.
    let ledger = scratch::home().join(".cache/nub/dlx/consent.json");
    let recorded = std::fs::read_to_string(&ledger).unwrap_or_default();
    assert!(
        !recorded.contains("definitely-not-installed-xyzzy"),
        "a failed fetch must not record consent: {recorded}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The dlx/nubx split: `nub dlx <tool>` is the EXPLICIT download command —
/// invoking it is the consent, so it is NOT gated and runs in CI / non-TTY. It
/// proceeds straight to a fetch (here failing on the dead registry), never
/// printing nubx's refusal. (Run via the normal `nub` binary — dlx is an engine
/// verb, not argv0 dispatch.)
#[test]
fn nub_dlx_is_not_consent_gated() {
    let dir = scratch::dir().join("nub-dlx-ungated");
    std::fs::create_dir_all(&dir).unwrap();
    let out = scratch::nub()
        .args(["dlx", "definitely-not-installed-xyzzy"])
        .current_dir(&dir)
        .env("CI", "1")
        .env("npm_config_registry", "http://127.0.0.1:1/")
        .env("npm_config_fetch_retries", "0") // dead port: fail fast, no backoff
        .output()
        .expect("spawn nub dlx");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("refusing to download"),
        "nub dlx must not be consent-gated: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The removed unified tiers: `nubx <name>` resolves BINS ONLY. A `package.json`
/// script and a verbatim file of the same name must both be ignored — the token is
/// a bin/package name, so it falls through to the consent-gated registry (and
/// fails closed under CI). Files are `nub <file>`; scripts are `nub run <script>`.
#[test]
fn nubx_ignores_local_files_and_scripts() {
    let (nubx, dir) = nubx_alias();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"t","scripts":{"greet":"node -e \"console.log('FROM-SCRIPT')\""}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("greet"), "console.log('FROM-FILE')\n").unwrap();
    let out = scratch::command(&nubx)
        .arg("greet")
        .current_dir(&dir)
        .env("CI", "1")
        .output()
        .expect("spawn nubx greet");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains("FROM-FILE") && !stdout.contains("FROM-SCRIPT"),
        "nubx must not resolve a local file or script: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !out.status.success() && stderr.contains("refusing to download"),
        "the token must reach the gated registry tier and fail closed in CI: \
         status={:?} stderr={stderr}",
        out.status.code()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Section 7: pnpm workspace behavior tests ────────────────────

/// --bail: when a workspace package fails, stop execution.
#[test]
fn workspace_bail_on_failure() {
    let fixture = fixtures_dir().join("monorepo-fail");
    let output = scratch::nub()
        .args(["run", "-r", "build"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    assert_ne!(
        output.status.code(),
        Some(0),
        "should exit non-zero when a package fails"
    );
}

/// Exit code forwarding: `nub run` returns the script's *exact* non-zero exit
/// code, not a generic 1. A scale-test once read nub as reporting 0 while the
/// turbo it ran exited 1 — that was a shell-capture artifact in the harness, but
/// the contract it doubted (the child's code flows through `sh -c` → `child.wait`
/// → `exit_code_from_status` → `process::exit`) had no test pinning the *value*.
#[test]
fn exit_code_forwarding() {
    let fixture = fixtures_dir().join("lifecycle");
    let output = scratch::nub()
        .args(["run", "fail42"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    assert_eq!(
        output.status.code(),
        Some(42),
        "nub run must forward the script's exact exit code, not collapse it to 1"
    );
}

/// --reverse: dependents before dependencies.
#[test]
fn workspace_reverse_order() {
    let fixture = fixtures_dir().join("monorepo-deps");
    let output = scratch::nub()
        .args(["run", "-r", "--reverse", "build"])
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let app_pos = stdout.find("app-built").expect("missing app-built");
    let core_pos = stdout.find("core-built").expect("missing core-built");
    assert!(
        app_pos < core_pos,
        "with --reverse, app should build BEFORE core"
    );
}

/// Nub's augmentation must not freeze or modify built-in prototypes.
/// Object.prototype, Array.prototype, and String.prototype must remain
/// extensible — any monkey-patching would break code that extends them.
#[test]
fn no_prototype_monkey_patching() {
    let (stdout, stderr, code) = run_nub("vanilla-ts", "frozen_check.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("extensible:true,true,true"),
        "expected all prototypes extensible, got: {stdout:?}\nstderr: {stderr}"
    );
}

#[test]
fn transpile_cache_writes_atomically() {
    // A11: cache entries are written temp-file-then-rename. After a transpile the
    // cache dir must hold the finished 64-hex entry and zero leftover *.tmp files
    // (a leftover would mean a write that didn't atomically rename into place).
    // Full atomicity under concurrency is a race not forced here; this locks the
    // rename path deterministically — entry present, no temp residue.
    let (stdout, stderr, code) = run_nub("vanilla-ts", "main.ts");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("OK"), "fixture should run: {stdout}");

    let transpile_dir = scratch::home().join(".cache/nub/transpile");
    let (mut entries, mut tmp_files) = (0usize, 0usize);
    for entry in std::fs::read_dir(&transpile_dir).expect("transpile cache dir should exist") {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        if name.ends_with(".tmp") {
            tmp_files += 1;
        } else if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            entries += 1;
        }
    }

    assert!(
        entries >= 1,
        "expected at least one transpile cache entry, found {entries}"
    );
    assert_eq!(
        tmp_files, 0,
        "atomic write must leave no .tmp residue, found {tmp_files}"
    );
}

#[test]
fn corrupt_cache_entry_self_heals() {
    // A corrupt transpile-cache entry (truncation, on-disk damage, tampering)
    // must NOT be served verbatim to V8 — that crashes with a frame pointing at
    // the user's source and never recovers. Each entry carries an integrity
    // prefix (sha256(body)[..16]); cacheGet treats a mismatch as a miss and
    // re-transpiles + overwrites, so the entry self-heals.
    let (stdout, stderr, code) = run_nub("vanilla-ts", "main.ts");
    assert_eq!(code, 0, "first run: {stderr}");
    assert!(stdout.contains("OK"), "fixture should run: {stdout}");

    // Corrupt every transpile entry with garbage that has no valid integrity prefix.
    let transpile_dir = scratch::home().join(".cache/nub/transpile");
    let mut corrupted = 0usize;
    for entry in std::fs::read_dir(&transpile_dir).expect("transpile cache dir") {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            std::fs::write(&path, b"\x00 not valid javascript @#$ ESC[").unwrap();
            corrupted += 1;
        }
    }
    assert!(corrupted >= 1, "expected at least one entry to corrupt");

    // Re-run: must re-transpile and produce correct output, NOT crash on the garbage.
    let (stdout2, stderr2, code2) = run_nub("vanilla-ts", "main.ts");
    assert_eq!(
        code2, 0,
        "corrupt entry must self-heal (re-transpile), not crash: {stderr2}\n{stdout2}"
    );
    assert!(
        stdout2.contains("OK"),
        "output must be correct after a corrupt entry self-heals: {stdout2}"
    );
}

#[test]
fn env_file_flag_reaches_child_and_shell_wins() {
    // A19: --env-file vars are applied to the spawned child via Command::env (no
    // process-env mutation / no unsafe set_var). Verifies the var reaches the
    // child, and that shell env still wins over --env-file.
    let fixture = fixtures_dir().join("env-file-flag");
    let env_file = scratch::dir().join("nub-a19.env");
    std::fs::write(&env_file, "A19=from_flag\n").unwrap();

    // (a) the var reaches the spawned child
    let out = scratch::nub()
        .arg(format!("--env-file={}", env_file.display()))
        .arg(fixture.join("print.ts"))
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("VAR=from_flag"),
        "--env-file var must reach the child: {stdout}"
    );

    // (b) shell env wins over --env-file (same key set in both)
    let out2 = scratch::nub()
        .arg(format!("--env-file={}", env_file.display()))
        .arg(fixture.join("print.ts"))
        .current_dir(&fixture)
        .env("A19", "from_shell")
        .output()
        .expect("failed to spawn nub");
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let _ = std::fs::remove_file(&env_file);
    assert!(
        stdout2.contains("VAR=from_shell"),
        "shell env must win over --env-file: {stdout2}"
    );
}

/// Multiple `--env-file` flags load every file, in order, LAST-writer-wins for a
/// shared key — matching Node (`doc/api/cli.md`: "subsequent files override
/// pre-existing variables defined in previous files"). This is the replacement for
/// the removed `--env <mode>` flag: to load a specific env file, name it.
#[test]
fn multiple_env_file_flags_load_all_last_wins() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), "{}\n").unwrap();
    std::fs::write(dir.join("a.env"), "KEY=from_a\nA_ONLY=a\n").unwrap();
    std::fs::write(dir.join("b.env"), "KEY=from_b\nB_ONLY=b\n").unwrap();
    std::fs::write(
        dir.join("print.mjs"),
        "console.log(`KEY=${process.env.KEY} A_ONLY=${process.env.A_ONLY} B_ONLY=${process.env.B_ONLY}`);\n",
    )
    .unwrap();

    let run = |first: &str, second: &str| {
        let out = scratch::nub()
            .arg(format!("--env-file={first}"))
            .arg(format!("--env-file={second}"))
            .arg("print.mjs")
            .current_dir(&dir)
            .env_remove("KEY")
            .output()
            .expect("failed to spawn nub");
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // a then b: both files' vars present; b wins the shared KEY (last-wins).
    let ab = run("a.env", "b.env");
    assert!(
        ab.contains("KEY=from_b") && ab.contains("A_ONLY=a") && ab.contains("B_ONLY=b"),
        "both files must load, later file wins the shared key: {ab}"
    );
    // Reversed order flips the winner, proving it is order-dependent last-wins.
    let ba = run("b.env", "a.env");
    assert!(
        ba.contains("KEY=from_a"),
        "reversed order must make the last file (a.env) win: {ba}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// #263, end-to-end through the binary — the differential that broke `next build`.
/// A `.env` FILE must NOT leak its `NODE_ENV` into the spawned child (dotenv/
/// @next/env/Vite parity). An AMBIENT `NODE_ENV` passes through untouched but does
/// NOT select `.env.<mode>` files — `NODE_ENV` is no longer a mode source; only
/// `APP_ENV` selects. Child ambient is set via `Command::env`, so the test never
/// mutates its own process env (hermetic).
#[test]
fn dotenv_node_env_stripped_and_app_env_selects_env_file() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("package.json"), "{}\n").unwrap();
    std::fs::write(proj.join(".env"), "NODE_ENV=development\nFROM_BASE=base\n").unwrap();
    std::fs::write(proj.join(".env.production"), "FROM_PROD=prod\n").unwrap();
    std::fs::write(
        proj.join("print.mjs"),
        "console.log(`NE=[${process.env.NODE_ENV || ''}] BASE=[${process.env.FROM_BASE || ''}] PROD=[${process.env.FROM_PROD || ''}]`);\n",
    )
    .unwrap();

    let run = |node_env: Option<&str>, app_env: Option<&str>| {
        let mut cmd = scratch::nub();
        cmd.arg(proj.join("print.mjs").to_str().unwrap())
            .current_dir(&proj)
            .env_remove("APP_ENV");
        cmd.envs(node_env.map(|v| ("NODE_ENV", v)));
        if let Some(v) = app_env {
            cmd.env("APP_ENV", v);
        }
        let out = cmd.output().expect("failed to spawn nub");
        (
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
            out.status.code().unwrap_or(-1),
        )
    };

    // (a) no mode set: the `.env` NODE_ENV is dropped (not "development"), so `.env`
    //     — not `.env.production` — is selected, and nub warns once.
    let (out_a, err_a, code_a) = run(None, None);
    assert_eq!(code_a, 0, "run must succeed; stderr: {err_a}");
    assert!(
        out_a.contains("NE=[]"),
        "`.env` NODE_ENV must not leak into the child: {out_a}"
    );
    assert!(
        out_a.contains("BASE=[base]"),
        "`.env` siblings must still load: {out_a}"
    );
    assert!(
        out_a.contains("PROD=[]"),
        "no mode must select `.env`, never `.env.production`: {out_a}"
    );
    assert!(
        err_a.contains("ignoring NODE_ENV set in .env"),
        "nub must warn that a `.env` NODE_ENV was ignored: {err_a}"
    );

    // (b) ambient NODE_ENV=production (APP_ENV unset): passes through untouched AND
    //     selects `.env.production` as the clamped fallback (`production` is
    //     canonical — Next.js/Bun parity). No spurious warning (the ambient value
    //     wins over the `.env` value before the strip).
    let (out_b, err_b, code_b) = run(Some("production"), None);
    assert_eq!(code_b, 0, "run must succeed; stderr: {err_b}");
    assert!(
        out_b.contains("NE=[production]"),
        "ambient NODE_ENV must pass through: {out_b}"
    );
    assert!(
        out_b.contains("PROD=[prod]"),
        "canonical ambient NODE_ENV must select `.env.production` (clamped fallback): {out_b}"
    );
    assert!(
        !err_b.contains("ignoring NODE_ENV set in .env"),
        "no warning when an ambient NODE_ENV wins over the `.env` value: {err_b}"
    );

    // (b2) ambient NODE_ENV=staging: NON-canonical, so it is ignored for file
    //      selection — only `.env` loads, never `.env.production`. Use APP_ENV for
    //      arbitrary modes.
    let (out_b2, err_b2, code_b2) = run(Some("staging"), None);
    assert_eq!(code_b2, 0, "run must succeed; stderr: {err_b2}");
    assert!(
        out_b2.contains("NE=[staging]"),
        "ambient NODE_ENV must pass through: {out_b2}"
    );
    assert!(
        out_b2.contains("PROD=[]"),
        "non-canonical NODE_ENV must NOT select a `.env.<mode>` file: {out_b2}"
    );

    // (c) APP_ENV=production selects `.env.production` (the mode mechanism), while
    //     the `.env` file's own NODE_ENV is still stripped + warned.
    let (out_c, err_c, code_c) = run(None, Some("production"));
    assert_eq!(code_c, 0, "run must succeed; stderr: {err_c}");
    assert!(
        out_c.contains("PROD=[prod]"),
        "APP_ENV=production must select `.env.production`: {out_c}"
    );
    assert!(
        out_c.contains("NE=[]"),
        "`.env` NODE_ENV must still not leak into the child: {out_c}"
    );

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn env_file_if_exists_skips_absent_file_and_loads_present_one() {
    // Node v22 parity: `--env-file-if-exists` loads the file when present but is a
    // SILENT no-op when absent (vs `--env-file`, which errors on a missing file).
    // Otherwise identical to `--env-file` — same merge into the spawned child.
    let fixture = fixtures_dir().join("env-file-flag");

    // (a) absent file → no error, run succeeds, the var stays unset.
    let missing = scratch::dir().join("nub-ifexists-missing.env");
    let _ = std::fs::remove_file(&missing); // ensure it does not exist
    let out = scratch::nub()
        .arg(format!("--env-file-if-exists={}", missing.display()))
        .arg(fixture.join("print.ts"))
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "absent --env-file-if-exists must be a no-op, not an error; stderr: {stderr}"
    );
    assert!(
        stdout.contains("VAR=unset"),
        "absent if-exists file injects nothing: {stdout}"
    );
    assert!(
        !stderr.contains("cannot read env file"),
        "absent if-exists file must not warn: {stderr}"
    );

    // (b) present file → loads and reaches the child, exactly like --env-file.
    let present = scratch::dir().join("nub-ifexists-present.env");
    std::fs::write(&present, "A19=from_ifexists\n").unwrap();
    let out2 = scratch::nub()
        .arg(format!("--env-file-if-exists={}", present.display()))
        .arg(fixture.join("print.ts"))
        .current_dir(&fixture)
        .output()
        .expect("failed to spawn nub");
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let _ = std::fs::remove_file(&present);
    assert_eq!(out2.status.code(), Some(0));
    assert!(
        stdout2.contains("VAR=from_ifexists"),
        "present --env-file-if-exists var must reach the child: {stdout2}"
    );
}

/// As on Node, a file named with `--env-file` has to be there: nothing runs
/// without the values it was asked for.
#[test]
fn an_env_file_that_cannot_be_read_stops_every_command() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("folder")).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{ "name": "app", "scripts": { "app": "node app.js" } }"#,
    )
    .unwrap();
    std::fs::write(dir.join("app.js"), "console.log('ran');\n").unwrap();
    let nub = |args: &[&str]| {
        let mut command = scratch::nub();
        command
            .args(args)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        remove_ambient_watch_control_vars(&mut command);
        // A `watch` that starts never ends by itself.
        let mut child = spawn_watch_probe(&mut command);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut code = None;
        while code.is_none() && std::time::Instant::now() < deadline {
            code = child.try_wait().unwrap().and_then(|status| status.code());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if code.is_none() {
            finish_watch_probe(&mut child);
        }
        let out = child.wait_with_output().unwrap();
        let [stdout, stderr] = [out.stdout, out.stderr].map(|s| String::from_utf8(s).unwrap());
        (code, stdout, stderr)
    };

    for command in [
        &["app.js"][..],
        &["--node", "app.js"],
        &["run", "app"],
        &["exec", "app"],
        &["watch", "app.js"],
        &["--watch", "app.js"],
    ] {
        for (option, said) in [
            ("--env-file=none.env", ["none.env", "--env-file-if-exists"]),
            ("--env-file=folder", ["folder", "cannot read"]),
            ("--env-file-if-exists=folder", ["folder", "cannot read"]),
            ("--env-file=", ["--env-file", "needs the path"]),
        ] {
            let (code, stdout, stderr) = nub(&[&[option], command].concat());
            assert_eq!(code, Some(9), "{option} {command:?}: {stdout}{stderr}");
            assert_eq!(stdout, "", "{option} {command:?}");
            for said in said {
                assert!(stderr.contains(said), "{option} {command:?}: {stderr}");
            }
        }
    }
    for args in [
        ["--no-env-file", "--env-file=none.env", "app.js"],
        ["--env-file=none.env", "--no-env-file", "app.js"],
    ] {
        let (code, stdout, stderr) = nub(&args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        assert_eq!(stdout, "ran\n", "{args:?}");
        assert!(!stderr.contains("none.env"), "{args:?}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Node reads a pipe, so a secret can come from a command and never be a file.
#[cfg(unix)]
#[test]
fn an_env_file_can_be_a_pipe() {
    let dir = unique_test_cache();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), "{}\n").unwrap();
    let app = "console.log(process.env.FROM_PIPE);\n";
    std::fs::write(dir.join("app.js"), app).unwrap();
    let nub = scratch::nub_binary();
    let nub = nub.display();
    let line = format!("echo FROM_PIPE=piped | '{nub}' --env-file=/dev/stdin app.js");
    let out = scratch::command("sh")
        .args(["-c", &line])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn sh");
    let _ = std::fs::remove_dir_all(&dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "piped\n", "{stderr}");
}

#[test]
fn transpile_cache_eviction_evicts_oldest_over_cap() {
    // A16: exercises the eviction logic directly (the fixture imports
    // runtime/cache-evict.mjs and sweeps a temp dir with a small cap), so it
    // verifies LRU-by-mtime eviction, the low-water target, and that the
    // `.sweep` sentinel + `*.tmp` files are skipped — without the 512 MiB
    // shipped cap making it untestable. It covers both shapes: the flat
    // transpile dir and nub's own nested V8 compile-cache dir, whose version
    // subdirectories are pruned once eviction empties them.
    let (stdout, stderr, code) = run_nub("cache-evict", "sweep-test.mjs");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("EVICT-OK"), "eviction behavior: {stdout}");
}

#[test]
fn cache_evict_module_takes_no_static_builtin_imports() {
    // The deferred sweep reaches cache-evict.mjs through an UNAWAITED dynamic
    // `import()`, so its import graph is in flight while the user's entry is still
    // loading. A static `node:fs`/`node:path` import there leaves a PENDING builtin
    // job in the ESM loadCache, and on Node 20.10–20.18 a transpiled CommonJS
    // entry's `require()` of the same builtin then takes the ESM translator's sync
    // path and trips `assert(this.module instanceof ModuleWrap)` —
    // ERR_INTERNAL_ASSERTION in ~25% of runs (#706). The race is timing-dependent
    // and so cannot be asserted directly; guard the invariant that removes it.
    let src = std::fs::read_to_string(
        Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("../../runtime/cache-evict.mjs"),
    )
    .expect("read runtime/cache-evict.mjs");
    let offenders: Vec<&str> = src
        .lines()
        .filter(|l| l.trim_start().starts_with("import ") && l.contains("\"node:"))
        .collect();
    assert!(
        offenders.is_empty(),
        "cache-evict.mjs must fetch builtins synchronously, not by static import: {offenders:?}"
    );
}

#[test]
fn data_url_with_extension_shaped_tail_imports() {
    // A `data:` URL's payload is inline, so a trailing `//x.ts` is SOURCE, not a
    // filename. Deriving an extension from it routed the load hooks into the
    // transpile/data branches, where `fileURLToPath` threw ERR_INVALID_URL_SCHEME
    // on a module plain Node imports without complaint.
    let (stdout, stderr, code) = run_nub("data-url", "extension-tail.mjs");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("DATA-URL-OK"),
        "data: URL dispatch: {stdout}"
    );
}

// ── `nub run` full flag set (run.md) ────────────────────────────────────────
// Helper: spawn `nub run <args...>` in a fixture and return (stdout, stderr, code).
fn run_in(fixture: &str, args: &[&str]) -> (String, String, i32) {
    let dir = fixtures_dir().join(fixture);
    let mut cmd = scratch::nub();
    cmd.arg("run").args(args).current_dir(&dir);
    let out = cmd.output().expect("failed to spawn nub run");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

/// `--ignore-scripts` runs only the main script body, skipping `pre<x>`/`post<x>`.
/// This is a real CI/security affordance, not an alias: the builder package
/// defines all three, so the contract is that pre/post are absent while main
/// still runs.
#[test]
fn run_ignore_scripts_skips_pre_and_post_hooks() {
    let (stdout, stderr, code) = run_in("monorepo-lifecycle", &["-r", "--ignore-scripts", "build"]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("builder-main"),
        "main script must still run: {stdout}"
    );
    assert!(
        !stdout.contains("builder-pre"),
        "prebuild must be skipped: {stdout}"
    );
    assert!(
        !stdout.contains("builder-post"),
        "postbuild must be skipped: {stdout}"
    );
}

/// `--resume-from <pkg>` drops the topological *predecessors* of `<pkg>`, keeping
/// `<pkg>` and everything scheduled after it. In core ← utils ← app, resuming
/// from utils must run utils + app but NOT the already-succeeded core — the CI
/// restart-after-failure contract.
#[test]
fn run_resume_from_drops_topological_predecessors() {
    let (stdout, stderr, code) = run_in(
        "monorepo-deps",
        &["-r", "--resume-from", "@mono/utils", "build"],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("utils-built"),
        "resume target must run: {stdout}"
    );
    assert!(
        stdout.contains("app-built"),
        "successor of the resume target must run: {stdout}"
    );
    assert!(
        !stdout.contains("core-built"),
        "predecessor of the resume target must be dropped: {stdout}"
    );
}

/// `--resume-from` on a DIAMOND (build order a → {b, c} → d; d depends on b,c
/// which depend on a). Resuming from `c` drops the predecessor chunk (`a`) but
/// keeps `c` AND its co-wave peer `b` (same topological wave), then `d`. A flat
/// linear slice would wrongly drop `b`; the chunk-not-flat semantic
/// (`cli.rs` resume-chunk drop) keeps it. Guards against a future flat-slice
/// regression.
#[test]
fn run_resume_from_keeps_co_wave_peers_on_a_diamond() {
    let (stdout, stderr, code) = run_in(
        "monorepo-diamond",
        &["-r", "--resume-from", "@diamond/c", "build"],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        !stdout.contains("a-built"),
        "the predecessor chunk (a) must be dropped: {stdout}"
    );
    assert!(
        stdout.contains("b-built"),
        "the co-wave peer b must run (chunk, not flat slice): {stdout}"
    );
    assert!(
        stdout.contains("c-built"),
        "the resume target c must run: {stdout}"
    );
    assert!(
        stdout.contains("d-built"),
        "the successor d must run: {stdout}"
    );
    let d = stdout.find("d-built").expect("d-built present");
    assert!(
        stdout.find("b-built").unwrap() < d && stdout.find("c-built").unwrap() < d,
        "d (dependent) must run after both b and c: {stdout}"
    );
}

/// `--workspace <name>` is npm-style member selection (long-only; `-w` stays
/// pnpm's `--workspace-root`). It desugars to a name filter. The load-bearing
/// part is the value-consuming coupling: `--workspace @mono/utils build` must
/// bind `@mono/utils` as the member and `build` as the script — NOT mis-bind
/// `@mono/utils` as the script name.
#[test]
fn run_workspace_selects_member_and_does_not_steal_the_script_positional() {
    let (stdout, stderr, code) = run_in("monorepo-deps", &["--workspace", "@mono/utils", "build"]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("utils-built"),
        "the named member's `build` script must run: {stdout}"
    );
    assert!(
        !stdout.contains("core-built") && !stdout.contains("app-built"),
        "only the selected member runs: {stdout}"
    );
}

/// `--aggregate-output` buffers each package's output and flushes it as one
/// contiguous block, so concurrent packages never interleave their lines. The
/// contract: within the combined output, every line of one package precedes
/// every line of the other (no A-then-B-then-A tearing). Uses `--parallel` to
/// force concurrent execution where streamed output would interleave.
#[test]
fn run_aggregate_output_keeps_each_packages_lines_contiguous() {
    let (stdout, stderr, code) = run_in(
        "monorepo-deps",
        &["-r", "--parallel", "--aggregate-output", "slow"],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    // Each package prints exactly one "<pkg>-done" line; with aggregation the
    // three lines are each emitted as part of an uninterrupted per-package block.
    // The strong, non-flaky invariant: all three packages reported, and no
    // package's block is split by another's (checked via the done-marker order
    // being a permutation, which buffered output guarantees and interleaving
    // could violate by emitting partial blocks). We assert presence + that the
    // markers appear once each (buffered blocks don't duplicate).
    for marker in ["core-done", "utils-done", "app-done"] {
        assert_eq!(
            stdout.matches(marker).count(),
            1,
            "{marker} should appear exactly once: {stdout}"
        );
    }
}

/// Stronger `--aggregate-output` non-tear: 3 packages each emit 10 lines with a
/// `sleep` between them, run concurrently (`--workspace-concurrency 3`). Without
/// aggregation those lines would interleave (a-1, b-1, c-1, a-2, …); the
/// `AGGREGATE_FLUSH_LOCK` must flush each package's 10 lines as one uninterrupted
/// block. Verified: the package-id sequence must collapse to exactly 3 runs (one
/// per package), not the interleaved many-run pattern. Guards against removing the
/// mutex.
#[test]
fn run_aggregate_output_blocks_do_not_tear_under_concurrency() {
    let (stdout, stderr, code) = run_in(
        "monorepo-aggregate",
        &[
            "-r",
            "--workspace-concurrency",
            "3",
            "--aggregate-output",
            "build",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");

    // Reduce stdout to the ordered package-id of each `AGG-<pkg>-<n>` output line.
    let seq: Vec<char> = stdout
        .lines()
        .filter_map(|l| l.find("AGG-").and_then(|i| l[i + 4..].chars().next()))
        .collect();
    assert_eq!(
        seq.len(),
        30,
        "expected 30 marker lines (3 pkgs × 10): {stdout}"
    );
    for p in ['a', 'b', 'c'] {
        assert_eq!(
            seq.iter().filter(|&&c| c == p).count(),
            10,
            "package {p} must emit all 10 lines: {stdout}"
        );
    }
    // One contiguous block per package ⇒ exactly 3 runs (2 transitions).
    let runs = seq.windows(2).filter(|w| w[0] != w[1]).count() + 1;
    assert_eq!(
        runs, 3,
        "each package's 10 lines must be one contiguous block (no tearing); got {runs} runs: {seq:?}\n{stdout}"
    );
}

/// `--script-shell <path>` must actually invoke the named shell. Proven with a
/// fake shell that prints a marker before delegating to `/bin/sh` — robust across
/// platforms, unlike bash-vs-sh `$BASH_VERSION` (macOS `/bin/sh` is bash-as-sh and
/// DOES set it, so it can't distinguish). The Windows `--script-shell` path is
/// CI-verified on windows-latest (Docker on the dev box is Linux only).
#[cfg(unix)]
#[test]
fn run_script_shell_invokes_the_named_shell() {
    let dir = scratch::dir().join("nub-script-shell");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"sstest","scripts":{"build":"echo body-ran"}}"#,
    )
    .unwrap();
    let fake = dir.join("fakeshell");
    nub_core::test_support::write_executable(
        &fake,
        "#!/bin/sh\necho FAKESHELL-USED\nexec /bin/sh \"$@\"\n",
    );

    // With --script-shell <fake>: the marker appears AND the body still runs.
    let out = scratch::nub()
        .args(["run", "--script-shell", fake.to_str().unwrap(), "build"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("FAKESHELL-USED"),
        "--script-shell must invoke the named shell: {stdout}"
    );
    assert!(
        stdout.contains("body-ran"),
        "the body must run via the named shell: {stdout}"
    );

    // Without --script-shell: the default shell runs the body — no fake-shell marker.
    let out2 = scratch::nub()
        .args(["run", "build"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        !stdout2.contains("FAKESHELL-USED"),
        "default run must not use the fake shell: {stdout2}"
    );
    assert!(
        stdout2.contains("body-ran"),
        "default run still runs the body: {stdout2}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// npm/pnpm parity: a tool in `node_modules/.bin` shadows a same-named tool on the
/// system PATH. This regression-locks a fix — the augmentation layer used to compose
/// the PATH as `shim:system:.bin:system`, putting `node_modules/.bin` *after* the
/// system PATH, so a system tool won the name collision (the opposite of npm/pnpm).
/// The fix composes `shim:.bin:system`, so the local tool wins. Unix-only because the
/// fixture relies on an executable shebang script; the PATH-ordering logic itself is
/// platform-agnostic (it's pure string composition in `cli.rs`).
#[cfg(unix)]
#[test]
fn run_prefers_local_node_modules_bin_over_system_path() {
    let dir = scratch::dir().join("nub-bin-shadow");
    let _ = std::fs::remove_dir_all(&dir);
    let local_bin = dir.join("node_modules").join(".bin");
    let sys_bin = dir.join("sys");
    std::fs::create_dir_all(&local_bin).unwrap();
    std::fs::create_dir_all(&sys_bin).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"shadowtest","scripts":{"go":"collide"}}"#,
    )
    .unwrap();
    // Same tool name, different output, in the local .bin and on the system PATH.
    let mk = |path: &std::path::Path, marker: &str| {
        nub_core::test_support::write_executable(path, &format!("#!/bin/sh\necho {marker}\n"));
    };
    mk(&local_bin.join("collide"), "LOCAL-BIN");
    mk(&sys_bin.join("collide"), "SYSTEM-BIN");

    let path = format!(
        "{}:{}",
        sys_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = scratch::nub()
        .args(["run", "go"])
        .current_dir(&dir)
        .env("PATH", path)
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("LOCAL-BIN"),
        "node_modules/.bin must shadow the system tool (npm/pnpm parity): {stdout}"
    );
    assert!(
        !stdout.contains("SYSTEM-BIN"),
        "the system tool must not win the name collision: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// npm/pnpm set `$NODE` to the node binary running the script so `$NODE child.js`
/// invokes "the same Node." nub points it at the PATH-shim node (→ nub) so an
/// absolute-path `$NODE` re-enters nub and the child stays augmented (it used to be
/// unset). Proven with an `enum` child: plain Node strip-only mode REJECTS it
/// (non-erasable), so `$NODE enum-child.ts` succeeding proves `$NODE` reached nub's
/// transpiler, not a raw Node — a discriminator that stays meaningful even on a Node
/// version with native type-stripping. Unix-only (the assertion shells out through
/// `sh`); the env-var wiring is platform-agnostic.
#[cfg(unix)]
#[test]
fn run_points_node_env_at_an_augmenting_shim() {
    let dir = scratch::dir().join("nub-node-env");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // An enum is non-erasable: plain `node enum.ts` (strip-only) errors; nub transforms it.
    std::fs::write(
        dir.join("enum.ts"),
        "enum E { A, B }\nconsole.log(`ENUM-OK ${E.B}`);\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"nodeenv","scripts":{"show":"echo NODE=[$NODE]","run-ts":"\"$NODE\" enum.ts"}}"#,
    )
    .unwrap();

    // 1. $NODE is set (was empty before this fix).
    let show = scratch::nub()
        .args(["run", "-s", "show"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let show_out = String::from_utf8_lossy(&show.stdout);
    assert!(
        !show_out.contains("NODE=[]"),
        "$NODE must be set under `nub run`: {show_out}"
    );

    // 2. `$NODE enum.ts` transpiles — proves $NODE re-enters nub, not a raw Node
    //    (which would reject the enum in strip-only mode).
    let out = scratch::nub()
        .args(["run", "-s", "run-ts"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("ENUM-OK 1"),
        "$NODE must run TypeScript children via nub's transpiler: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The argv0=`node` route must build the effective-config snapshot exactly once,
/// anchored to its own cwd, and a project config it never consumes must not gate
/// it. Unix-only: the hijack is reached via an argv0=`node` symlink.
#[cfg(unix)]
#[test]
fn node_argv0_initializes_one_project_config_snapshot() {
    let dir = scratch::dir().join("nub-node-config-snapshot");
    let _ = std::fs::remove_dir_all(&dir);
    let proj = dir.join("proj");
    let shim_dir = dir.join("nub-node-shim-test");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&shim_dir).unwrap();
    std::fs::write(proj.join("nub.jsonc"), r#"{ "conditions": [] }"#).unwrap();
    let node_shim = shim_dir.join("node");
    std::os::unix::fs::symlink(scratch::nub_binary(), &node_shim).expect("symlink nub to node");
    let log = dir.join("snapshot.log");

    let output = scratch::command(&node_shim)
        .arg("--version")
        .current_dir(&proj)
        .env("__NUB_TEST_CONFIG_SNAPSHOT_LOG", &log)
        .output()
        .expect("spawn node argv0 route");
    assert_eq!(
        output.status.code(),
        Some(0),
        "a project config must not block node argv0; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let lines: Vec<_> = std::fs::read_to_string(&log)
        .expect("node argv0 route must initialize the config snapshot")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "the successful node argv0 route must initialize exactly one snapshot from its final cwd: {lines:?}"
    );
    let logged = lines[0]
        .strip_prefix("cwd=")
        .and_then(|rest| rest.strip_suffix(" project=loaded"))
        .unwrap_or_else(|| panic!("unexpected snapshot log line: {}", lines[0]));
    // Compare resolved directories, not path spellings, which Windows can have two of
    // (`RUNNER~1`): WHICH directory the snapshot resolved from is the contract under test.
    assert_eq!(
        Path::new(logged).canonicalize().expect("logged cwd exists"),
        proj.canonicalize().expect("project dir exists"),
        "the snapshot must be anchored to the argv0 route's own cwd"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The `node` PATH-shim hijack honors `--node` as an augmentation opt-out.
/// `node foo.js` (no flag) runs FULLY augmented — `.env` is eager-loaded into the
/// child. `node --node foo.js` strips the flag and runs the pinned Node VANILLA —
/// clean `NODE_OPTIONS`/`execArgv`, no `.env`. `--node` after a `--` separator is
/// a literal program arg, not consumed.
/// The shim lives in a `nub-node-shim-*` dir so `which_node` skips it (no
/// recursion back into the shim when nub re-spawns the real Node). Unix-only
/// (the hijack is reached via an argv0=`node` symlink).
#[cfg(unix)]
#[test]
fn node_hijack_node_flag_opts_out_of_augmentation() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-hijack-node-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // A `node`-named symlink to the nub binary triggers Argv0::Node (the hijack).
    // The `nub-node-shim-` prefix makes which_node skip this dir, so the child
    // Node nub spawns is the real one, not a recursion back through the shim.
    let shim_dir = dir.join("nub-node-shim-test");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let node_shim = shim_dir.join("node");
    std::os::unix::fs::symlink(scratch::nub_binary(), &node_shim).expect("symlink nub → node");

    // A project (package.json present) so the `.env` auto-load path is live, and
    // a `.env` whose var we can probe for the augmented-vs-vanilla difference.
    let proj = dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("package.json"), r#"{"name":"hijack"}"#).unwrap();
    std::fs::write(proj.join(".env"), "HIJACK_ENV=from_dotenv\n").unwrap();
    // Reports whether augmentation is active: NODE_OPTIONS carries nub's preload
    // when augmented, and `.env` is only loaded when augmented.
    std::fs::write(
        proj.join("probe.js"),
        "console.log('NODE_OPTIONS=' + (process.env.NODE_OPTIONS || ''));\n\
         console.log('execArgv=' + process.execArgv.join(' '));\n\
         console.log('HIJACK_ENV=' + (process.env.HIJACK_ENV || ''));\n",
    )
    .unwrap();

    let run = |args: &[&str]| {
        scratch::command(&node_shim)
            .args(args)
            .current_dir(&proj)
            .output()
            .expect("spawn node shim")
    };

    // 1. Augmented (no --node): nub eager-loads `.env` into the child env. (`.env`
    //    loading is the robust augmentation discriminator here — flag/preload
    //    injection is version-banded AND needs the `runtime/` asset dir adjacent
    //    to the binary, which a bare `target/debug/nub` test build lacks, so we
    //    don't assert on NODE_OPTIONS/execArgv for the AUGMENTED case.)
    let aug = run(&["probe.js"]);
    let aug_out = String::from_utf8_lossy(&aug.stdout);
    assert_eq!(
        aug.status.code(),
        Some(0),
        "augmented run failed: {}",
        String::from_utf8_lossy(&aug.stderr)
    );
    assert!(
        aug_out.contains("HIJACK_ENV=from_dotenv"),
        "augmented `node probe.js` must eager-load `.env`: {aug_out}"
    );

    // 2. `--node` opt-out: vanilla Node — clean NODE_OPTIONS/execArgv, no `.env`.
    let vanilla = run(&["--node", "probe.js"]);
    let van_out = String::from_utf8_lossy(&vanilla.stdout);
    assert_eq!(
        vanilla.status.code(),
        Some(0),
        "`node --node probe.js` failed: {}",
        String::from_utf8_lossy(&vanilla.stderr)
    );
    assert!(
        !van_out.contains("preload"),
        "`node --node` must run vanilla — no preload in NODE_OPTIONS/execArgv: {van_out}"
    );
    assert!(
        van_out.contains("NODE_OPTIONS=\n") || van_out.contains("NODE_OPTIONS=$"),
        "`node --node` must not inject NODE_OPTIONS: {van_out:?}"
    );
    assert!(
        van_out.contains("execArgv=\n"),
        "`node --node` must have empty execArgv: {van_out:?}"
    );
    assert!(
        van_out.contains("HIJACK_ENV=\n") || van_out.contains("HIJACK_ENV=$"),
        "`node --node` must NOT load `.env` (compat mode): {van_out:?}"
    );

    // 3. `node --node -v` works — the flag is stripped, `-v` reaches real Node.
    let ver = run(&["--node", "-v"]);
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert_eq!(
        ver.status.code(),
        Some(0),
        "`node --node -v` must exit 0: {}",
        String::from_utf8_lossy(&ver.stderr)
    );
    assert!(
        ver_out.trim_start().starts_with('v'),
        "`node --node -v` must print the Node version: {ver_out:?}"
    );

    // 4. `node -- --node probe.js` — `--node` AFTER `--` is a literal arg, NOT a
    //    nub opt-out. The run stays augmented and Node sees `--node` as argv.
    std::fs::write(
        proj.join("argv.js"),
        "console.log('ARGV=' + process.argv.slice(2).join(','));\n\
         console.log('HIJACK_ENV=' + (process.env.HIJACK_ENV || ''));\n",
    )
    .unwrap();
    let literal = run(&["--", "argv.js", "--node"]);
    let lit_out = String::from_utf8_lossy(&literal.stdout);
    assert_eq!(
        literal.status.code(),
        Some(0),
        "`node -- argv.js --node` failed: {}",
        String::from_utf8_lossy(&literal.stderr)
    );
    assert!(
        lit_out.contains("ARGV=--node"),
        "`--node` after `--` must reach the program as a literal arg: {lit_out}"
    );
    assert!(
        lit_out.contains("HIJACK_ENV=from_dotenv"),
        "a post-`--` `--node` must NOT opt out — the run stays augmented (`.env` loads): {lit_out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A truthy `NODE_COMPAT` env var is the tree-wide augmentation opt-out — the
/// persistent form of `--node`. It must force vanilla Node on BOTH a direct
/// `nub <file>` run and the `node`-PATH-hijack (so `NODE_COMPAT=1 node foo.js`
/// runs plain), while leaving the default (unset) augmented. `.env` eager-load
/// is the discriminator (only loaded when augmented). Unix-only (the hijack is
/// reached via an argv0=`node` symlink).
// @lat: [[compat-mode-tests#Compat mode#Environment form applies tree-wide, including the node hijack]]
#[cfg(unix)]
#[test]
fn node_compat_env_forces_vanilla_tree_wide() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-nodecompat-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let shim_dir = dir.join("nub-node-shim-test");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let node_shim = shim_dir.join("node");
    std::os::unix::fs::symlink(scratch::nub_binary(), &node_shim).expect("symlink nub → node");

    let proj = dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("package.json"), r#"{"name":"nodecompat"}"#).unwrap();
    std::fs::write(proj.join(".env"), "COMPAT_ENV=from_dotenv\n").unwrap();
    std::fs::write(
        proj.join("probe.js"),
        "console.log('NODE_OPTIONS=' + (process.env.NODE_OPTIONS || ''));\n\
         console.log('execArgv=' + process.execArgv.join(' '));\n\
         console.log('COMPAT_ENV=' + (process.env.COMPAT_ENV || ''));\n",
    )
    .unwrap();

    // Drive the file run two ways: the hijacked `node` symlink, and `nub` itself.
    let run = |bin: &std::path::Path, args: &[&str], compat: Option<&str>| {
        let mut cmd = scratch::command(bin);
        cmd.args(args).current_dir(&proj);
        if let Some(v) = compat {
            cmd.env("NODE_COMPAT", v);
        }
        cmd.output().expect("spawn")
    };

    let assert_vanilla = |out: &std::process::Output, ctx: &str| {
        let s = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{ctx} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !s.contains("preload"),
            "{ctx} must run vanilla (no preload): {s}"
        );
        assert!(
            s.contains("NODE_OPTIONS=\n") || s.contains("NODE_OPTIONS=$"),
            "{ctx} must not inject NODE_OPTIONS: {s:?}"
        );
        assert!(
            s.contains("execArgv=\n"),
            "{ctx} must have empty execArgv: {s:?}"
        );
        assert!(
            s.contains("COMPAT_ENV=\n") || s.contains("COMPAT_ENV=$"),
            "{ctx} must NOT load `.env` (compat mode): {s:?}"
        );
    };

    // 1. Default (NODE_COMPAT unset) via the hijack stays AUGMENTED — `.env` loads.
    let aug = run(&node_shim, &["probe.js"], None);
    let aug_out = String::from_utf8_lossy(&aug.stdout);
    assert_eq!(
        aug.status.code(),
        Some(0),
        "default hijack run failed: {}",
        String::from_utf8_lossy(&aug.stderr)
    );
    assert!(
        aug_out.contains("COMPAT_ENV=from_dotenv"),
        "default (no NODE_COMPAT) `node probe.js` must stay augmented (`.env` loads): {aug_out}"
    );

    // 2. NODE_COMPAT=1 via the hijack forces vanilla.
    assert_vanilla(
        &run(&node_shim, &["probe.js"], Some("1")),
        "NODE_COMPAT=1 node probe.js",
    );

    // 3. NODE_COMPAT=1 on a direct `nub <file>` run forces vanilla too.
    assert_vanilla(
        &run(&scratch::nub_binary(), &["probe.js"], Some("1")),
        "NODE_COMPAT=1 nub probe.js",
    );

    // 4. Truthy variants (`true`, case-insensitive) also force compat; falsy (`0`)
    //    does not (stays augmented).
    assert_vanilla(
        &run(&node_shim, &["probe.js"], Some("TRUE")),
        "NODE_COMPAT=TRUE",
    );
    let falsy = run(&node_shim, &["probe.js"], Some("0"));
    let falsy_out = String::from_utf8_lossy(&falsy.stdout);
    assert!(
        falsy_out.contains("COMPAT_ENV=from_dotenv"),
        "NODE_COMPAT=0 must be falsy — run stays augmented (`.env` loads): {falsy_out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A compat LAUNCH — `--node`, or a plain `node` through the persistent shim —
/// covers that process and the bare `node` processes beneath it. It is not the
/// user's `NODE_COMPAT`: a `nub` command started inside the tree is its own
/// invocation and augments, along with its own subtree (#1005).
/// `process.versions.nub` is the discriminator, present only while augmentation
/// is active. Unix-only (both shims are reached through an argv0=`node` link).
// @lat: [[compat-mode-tests#Compat mode#A compat launch does not opt out a nested nub invocation]]
#[cfg(unix)]
#[test]
fn compat_launch_does_not_opt_out_a_nested_nub_invocation() {
    let dir = unique_test_cache().join("compat-launch");
    let _ = std::fs::remove_dir_all(&dir);

    // The per-invocation hijack shim, which augments by default.
    let hijack_dir = dir.join("nub-node-shim-test");
    std::fs::create_dir_all(&hijack_dir).unwrap();
    let hijack_node = hijack_dir.join("node");
    std::os::unix::fs::symlink(scratch::nub_binary(), &hijack_node).expect("symlink nub → node");

    // The persistent shim, recognized by its `nub/node-shim` directory shape. A
    // hard link, not a symlink: Linux reads `current_exe` from `/proc/self/exe`,
    // which follows a symlink back to the `nub` binary.
    let persistent_dir = dir.join("nub").join("node-shim");
    std::fs::create_dir_all(&persistent_dir).unwrap();
    let persistent_node = persistent_dir.join("node");
    if std::fs::hard_link(scratch::nub_binary(), &persistent_node).is_err() {
        nub_core::test_support::copy_executable(&scratch::nub_binary(), &persistent_node);
    }

    let proj = dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("package.json"), r#"{"name":"compat-launch"}"#).unwrap();
    std::fs::write(
        proj.join("probe.js"),
        "console.log('PROBE=' + (process.versions.nub ? 'augmented' : 'vanilla'));\n",
    )
    .unwrap();
    // Reports its own mode, then runs its arguments as a child command.
    std::fs::write(
        proj.join("launcher.cjs"),
        r#"const { spawnSync } = require('node:child_process');
const mode = process.versions.nub ? 'augmented' : 'vanilla';
require('node:fs').writeSync(1, `LAUNCHER=${mode}\n`);
const [command, ...args] = process.argv.slice(2);
const child = spawnSync(command, args, { stdio: 'inherit' });
if (child.error) throw child.error;
process.exit(child.status ?? 1);
"#,
    )
    .unwrap();

    // The hijack shim leads PATH, standing in for a shim an outer invocation
    // left behind: a bare `node` beneath a compat launch lands on it.
    let ambient_path = std::env::var_os("PATH").unwrap();
    let mut path_entries = vec![hijack_dir];
    path_entries.extend(std::env::split_paths(&ambient_path));
    let path = std::env::join_paths(path_entries).unwrap();

    let run = |program: &Path, args: &[&str]| {
        let out = scratch::command(program)
            .args(args)
            .current_dir(&proj)
            .env("PATH", &path)
            .output()
            .expect("spawn");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{program:?} {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let nub = scratch::nub_binary();
    let nub = nub.to_str().unwrap();

    // 1. A plain `node` from the persistent shim is vanilla; `nub probe.js`
    //    beneath it augments.
    let out = run(&persistent_node, &["launcher.cjs", nub, "probe.js"]);
    assert!(
        out.contains("LAUNCHER=vanilla"),
        "the persistent shim must run `node` vanilla: {out}"
    );
    assert!(
        out.contains("PROBE=augmented"),
        "`nub probe.js` beneath the persistent shim's `node` must augment: {out}"
    );

    // 2. The same beneath an explicit `--node` run.
    let out = run(Path::new(nub), &["--node", "launcher.cjs", nub, "probe.js"]);
    assert!(
        out.contains("LAUNCHER=vanilla"),
        "`nub --node` must run its own file vanilla: {out}"
    );
    assert!(
        out.contains("PROBE=augmented"),
        "`nub probe.js` beneath a `--node` run must augment: {out}"
    );

    // 3. A bare `node` beneath the `--node` run continues it, even through a
    //    shim that augments by default.
    let out = run(
        Path::new(nub),
        &["--node", "launcher.cjs", "node", "probe.js"],
    );
    assert!(
        out.contains("PROBE=vanilla"),
        "a bare `node` beneath a `--node` run must stay vanilla: {out}"
    );

    // 4. The nested `nub` starts a fresh invocation: a bare `node` beneath IT
    //    augments, rather than inheriting the outer compat launch.
    let nested = [
        "--node",
        "launcher.cjs",
        nub,
        "launcher.cjs",
        "node",
        "probe.js",
    ];
    let out = run(Path::new(nub), &nested);
    assert!(
        out.contains("LAUNCHER=augmented") && out.contains("PROBE=augmented"),
        "a nested `nub` and the `node` beneath it must both augment: {out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `nub watch` has no `--node` flag, but a truthy `NODE_COMPAT` (the ambient
/// tree-wide opt-out) must still force vanilla — no flag injection, no preload,
/// no eager `.env*`. The watch loop never exits on its own, so the probe writes
/// its augmentation findings to a sentinel file on its first run; the test polls
/// for the file, then kills the watcher. Unix-only (uses a process kill).
#[cfg(unix)]
#[test]
fn node_compat_env_forces_vanilla_under_watch() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-watchcompat-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"watchcompat"}"#).unwrap();
    std::fs::write(dir.join(".env"), "WATCH_ENV=from_dotenv\n").unwrap();
    let out_file = dir.join("probe-out.txt");
    // Write the augmentation snapshot to the sentinel file (not stdout — avoids
    // racing `--watch`'s own control output through the pipe).
    std::fs::write(
        dir.join("probe.js"),
        format!(
            "const fs=require('fs');\n\
             fs.writeFileSync({out:?},\n\
               'NODE_OPTIONS='+(process.env.NODE_OPTIONS||'')+'\\n'+\n\
               'execArgv='+process.execArgv.join(' ')+'\\n'+\n\
               'WATCH_ENV='+(process.env.WATCH_ENV||'')+'\\n');\n",
            out = out_file.to_string_lossy()
        ),
    )
    .unwrap();

    let mut child = scratch::nub()
        .args(["watch", "probe.js"])
        .current_dir(&dir)
        .env("NODE_COMPAT", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn nub watch");

    // Poll for the sentinel (the watched run executed); cap the wait so a failure
    // doesn't hang the suite.
    let mut snapshot = None;
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(&out_file)
            && s.contains("WATCH_ENV=")
        {
            snapshot = Some(s);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();

    let snapshot = snapshot.expect("`nub watch` probe never ran (no sentinel file)");
    assert!(
        !snapshot.contains("preload"),
        "NODE_COMPAT=1 `nub watch` must run vanilla — no preload: {snapshot}"
    );
    assert!(
        snapshot.contains("NODE_OPTIONS=\n"),
        "NODE_COMPAT=1 `nub watch` must not inject NODE_OPTIONS: {snapshot:?}"
    );
    // execArgv carries only the watch flags themselves (`--watch`,
    // `--watch-preserve-output`) — never an injected augmentation flag like
    // `--enable-source-maps` / `--experimental-*` / `--require` / `--import`.
    let exec_argv = snapshot
        .lines()
        .find_map(|l| l.strip_prefix("execArgv="))
        .unwrap_or("");
    for tok in exec_argv.split_whitespace() {
        assert!(
            tok == "--watch" || tok == "--watch-preserve-output",
            "NODE_COMPAT=1 `nub watch` execArgv must hold only watch flags, found {tok:?}: {snapshot:?}"
        );
    }
    assert!(
        snapshot.contains("WATCH_ENV=\n"),
        "NODE_COMPAT=1 `nub watch` must NOT eager-load `.env` (compat mode): {snapshot:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The npm/pnpm aliases map to their canonical flags (`-F` is `--filter`, `-s`
/// is `--silent`, `--workspaces` is `--recursive`). One run exercises all three
/// at once (no per-alias test): `-F` selects a member (proving the alias plus
/// its value-consuming binding), `-s` suppresses the `$ <cmd>` preamble echo,
/// and the combination runs cleanly.
#[test]
fn run_npm_aliases_map_to_canonical_flags() {
    let (stdout, stderr, code) = run_in("monorepo-deps", &["-F", "@mono/core", "-s", "build"]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("core-built"),
        "`-F` must select the member: {stdout}"
    );
    assert!(
        !stdout.contains("utils-built"),
        "`-F` must restrict to the matched member: {stdout}"
    );
    assert!(
        !stderr.contains("$ echo core-built"),
        "`-s` must suppress the preamble echo: {stderr}"
    );

    // `--workspaces` is the npm spelling of `--recursive`: it runs every member.
    let (stdout2, stderr2, code2) = run_in("monorepo-deps", &["--workspaces", "build"]);
    assert_eq!(code2, 0, "stderr: {stderr2}");
    assert!(
        stdout2.contains("core-built")
            && stdout2.contains("utils-built")
            && stdout2.contains("app-built"),
        "`--workspaces` must run every member like `-r`: {stdout2}"
    );
}

// ── PM-management verbs (A2 passthrough disabled) ────────────────────────────

/// A deliberately-excluded engine verb (`deploy`) errors non-zero with its
/// honest status ("not yet supported") and a real-PM fallback. Nothing is
/// dispatched — stdout stays empty.
#[test]
fn bareword_pm_verb_errors_with_the_real_pm_command() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"app"}"#).unwrap();
    std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap(); // lockfile → pnpm
    let out = scratch::nub()
        .args(["deploy", "out"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub deploy");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not yet supported") && stderr.contains("pnpm deploy"),
        "the error must state the status and the real-PM fallback: {stderr}"
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "an excluded PM verb is an error, not a dispatch"
    );
    assert!(
        out.stdout.is_empty(),
        "nothing may be forwarded to a PM: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A verb nub has never heard of (`frobnicate`) errors with the generic
/// not-a-command message and the script/file hints — there is no passthrough
/// fallback to a PM anymore.
#[test]
fn bareword_unknown_verb_errors() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    let out = scratch::nub()
        .args(["frobnicate", "--wat"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub frobnicate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("\"frobnicate\" is not a nub command"),
        "an unknown verb must error, not dispatch: {stderr}"
    );
    // An unknown bareword is most likely a dependency binary the user meant to
    // exec (`nub turbo login`), so the hint must point at `nub exec`/`nubx`
    // alongside the script/file fallbacks.
    assert!(
        stderr.contains("nub exec frobnicate") && stderr.contains("nubx frobnicate"),
        "the hint must suggest nub exec / nubx: {stderr}"
    );
    assert_ne!(out.status.code(), Some(0));
}

/// `nub pm which` with no pin errors clearly (names the unpinned state + the
/// `nub pm use` remedy) and exits non-zero — exercised through the binary so
/// the dispatch routing (`pm` → `run_pm` → `which`) is covered end-to-end.
#[test]
fn pm_which_without_a_pin_errors_through_the_binary() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"app"}"#).unwrap();
    let out = scratch::nub()
        .args(["pm", "which"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub pm which");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        out.status.code(),
        Some(0),
        "no-pin which must exit non-zero"
    );
    assert!(
        stderr.contains("no package manager is pinned") && stderr.contains("nub pm use"),
        "the error must name the unpinned state and the remedy: {stderr}"
    );
}

/// A range in `packageManager` resolves for pnpm and Yarn alike, warning only
/// where pnpm itself would drop it. The registry is a dead local port, so the
/// error naming it proves nub went on to resolve the range.
#[test]
fn pm_which_resolves_a_range_in_package_manager() {
    let which = |spec: &str| {
        let dir = unique_test_cache();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"packageManager":"{spec}"}}"#),
        )
        .unwrap();
        let out = scratch::nub()
            .args(["pm", "which"])
            .current_dir(&dir)
            .env("NPM_CONFIG_REGISTRY", "http://127.0.0.1:1/")
            .output()
            .expect("spawn nub pm which");
        let _ = std::fs::remove_dir_all(&dir);
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    let stderr = which("pnpm@^10");
    assert!(
        stderr.contains(r#"packageManager "pnpm@^10" is not an exact version"#)
            && stderr.contains("devEngines.packageManager")
            && stderr.contains("127.0.0.1:1"),
        "a pnpm 10 range must warn, then resolve: {stderr}"
    );

    let stderr = which("yarn@^4");
    assert!(
        !stderr.contains("is not an exact version")
            && !stderr.contains("no package manager is pinned")
            && stderr.contains("127.0.0.1:1"),
        "a Yarn range must resolve without a warning: {stderr}"
    );
}

/// The package-manager download reads the registry from the same places the
/// install engine does: the `.npmrc` `NPM_CONFIG_USERCONFIG` names, and
/// `NPM_CONFIG_REGISTRY` in either case. Each points at a dead local port, so
/// the error proves which registry was asked (and nothing reaches the network).
#[test]
fn pm_download_follows_userconfig_and_uppercase_registry_env() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("package.json"), r#"{"name":"app"}"#).unwrap();
    let rc = work.join("ci-npmrc");
    std::fs::write(&rc, "registry=http://127.0.0.1:1/userconfig/\n").unwrap();

    let run = |envs: &[(&str, &str)]| {
        let out = scratch::nub()
            .args(["pm", "use", "pnpm@10.0.0"])
            .current_dir(&proj)
            .envs(envs.iter().copied())
            .output()
            .expect("spawn nub pm use");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, stderr) = run(&[("NPM_CONFIG_USERCONFIG", rc.to_str().unwrap())]);
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("127.0.0.1:1/userconfig"),
        "NPM_CONFIG_USERCONFIG's registry must be used: {stderr}"
    );

    let (code, stderr) = run(&[("NPM_CONFIG_REGISTRY", "http://127.0.0.1:1/upper/")]);
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("127.0.0.1:1/upper"),
        "NPM_CONFIG_REGISTRY must be used: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A loopback registry answering each `(path, body)` route, 404 elsewhere. The
/// routes are built from the bound port so a manifest can point its tarball
/// back here. The accept loop rides a detached thread for the test process.
fn serve_registry_routes(routes: impl FnOnce(u16) -> Vec<(String, Vec<u8>)>) -> String {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let routes: std::collections::HashMap<String, Vec<u8>> = routes(port).into_iter().collect();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { break };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head);
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let reply = match routes.get(&path) {
                Some(body) => {
                    let mut r = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    r.extend_from_slice(body);
                    r
                }
                None => b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_vec(),
            };
            let _ = conn.write_all(&reply);
        }
    });
    format!("http://127.0.0.1:{port}/")
}

/// One package-manager release a test registry serves: its package name, the
/// bin entry's name and path, and the version.
#[cfg(unix)]
#[derive(Clone, Copy)]
struct PmRelease {
    name: &'static str,
    version: &'static str,
    bin_name: &'static str,
    bin: &'static str,
}

#[cfg(unix)]
impl PmRelease {
    fn new(name: &'static str, version: &'static str, bin: &'static str) -> Self {
        Self {
            name,
            version,
            bin_name: name,
            bin,
        }
    }

    fn bin_json(&self) -> String {
        format!(r#"{{"{}":"{}"}}"#, self.bin_name, self.bin)
    }

    /// The release tarball (`package/package.json` plus its bin), packed with
    /// the system `tar`, and its `sha512-` SRI.
    fn pack(&self, work: &Path) -> (Vec<u8>, String) {
        use base64::Engine as _;
        use sha2::Digest as _;
        let root = work.join(format!(
            "pack-{}-{}",
            self.name.replace('/', "_"),
            self.version
        ));
        let pkg = root.join("package");
        std::fs::create_dir_all(pkg.join("bin")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            format!(
                r#"{{"name":"{}","version":"{}","bin":{}}}"#,
                self.name,
                self.version,
                self.bin_json()
            ),
        )
        .unwrap();
        std::fs::write(pkg.join(self.bin), "console.log('stub')\n").unwrap();
        let tgz = root.with_extension("tgz");
        let status = scratch::command("tar")
            .args([
                "czf",
                tgz.to_str().unwrap(),
                "-C",
                root.to_str().unwrap(),
                "package",
            ])
            .status()
            .expect("spawn tar");
        assert!(status.success());
        let bytes = std::fs::read(&tgz).unwrap();
        let sri = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(&bytes))
        );
        (bytes, sri)
    }

    fn manifest(&self, port: u16, sri: &str) -> String {
        format!(
            r#"{{"name":"{name}","version":"{version}","bin":{bin},
                 "dist":{{"tarball":"http://127.0.0.1:{port}/{name}-{version}.tgz","integrity":"{sri}"}}}}"#,
            name = self.name,
            version = self.version,
            bin = self.bin_json(),
        )
    }
}

/// The routes npm serves for `releases`: each version manifest and tarball, and
/// one packument per package listing its versions, the last one `latest`.
#[cfg(unix)]
fn pm_registry_routes(
    port: u16,
    releases: Vec<(PmRelease, Vec<u8>, String)>,
) -> Vec<(String, Vec<u8>)> {
    let mut routes = Vec::new();
    let mut packuments: std::collections::BTreeMap<&str, Vec<(&str, String)>> = Default::default();
    for (release, tgz, sri) in releases {
        let manifest = release.manifest(port, &sri);
        routes.push((
            format!("/{}/{}", release.name, release.version),
            manifest.clone().into_bytes(),
        ));
        routes.push((format!("/{}-{}.tgz", release.name, release.version), tgz));
        packuments
            .entry(release.name)
            .or_default()
            .push((release.version, manifest));
    }
    for (name, versions) in packuments {
        let latest = versions.last().unwrap().0;
        let entries: Vec<String> = versions
            .iter()
            .map(|(v, m)| format!(r#""{v}":{m}"#))
            .collect();
        let packument = format!(
            r#"{{"name":"{name}","dist-tags":{{"latest":"{latest}"}},"versions":{{{}}}}}"#,
            entries.join(",")
        );
        routes.push((format!("/{name}"), packument.into_bytes()));
    }
    routes
}

/// A test registry serving `releases`, packed under `work`.
#[cfg(unix)]
fn serve_pm_releases(work: &Path, releases: &[PmRelease]) -> String {
    let packed: Vec<_> = releases
        .iter()
        .map(|r| {
            let (tgz, sri) = r.pack(work);
            (*r, tgz, sri)
        })
        .collect();
    serve_registry_routes(|port| pm_registry_routes(port, packed))
}

/// `nub pm` against a project whose `.npmrc` names the test registry, with a cache of
/// that project's own.
fn pm_cmd(dir: &Path, args: &[&str]) -> std::process::Output {
    scratch::nub()
        .arg("pm")
        .args(args)
        .current_dir(dir)
        .envs(scratch::home_env(dir))
        .output()
        .expect("spawn nub pm")
}

/// An unhashed pnpm 11 pin (the pair pnpm 11 reads silently) is checked on a
/// cold download against the integrity `pnpm-lock.yaml` records, wherever
/// `lockfileDir` keeps it, so a registry serving a different tarball with matching
/// metadata is refused.
#[cfg(unix)]
#[test]
fn pm_cold_pnpm_11_download_checks_the_lockfile_integrity() {
    let work = unique_test_cache();
    std::fs::create_dir_all(&work).unwrap();
    let release = PmRelease::new("pnpm", "11.0.0", "bin/pnpm.cjs");
    let (tgz, sri) = release.pack(&work);
    let recorded_sri = sri.clone();
    let registry =
        serve_registry_routes(|port| pm_registry_routes(port, vec![(release, tgz, sri)]));
    let sri = recorded_sri;
    let which = |recorded: &str, lockfile_dir: &str| {
        let dir = unique_test_cache();
        std::fs::create_dir_all(dir.join(lockfile_dir)).unwrap();
        std::fs::write(
            dir.join("pnpm-workspace.yaml"),
            format!("lockfileDir: ./{lockfile_dir}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"packageManager":"pnpm@11.0.0","devEngines":{"packageManager":{"name":"pnpm","version":"11.0.0","onFail":"warn"}}}"#,
        )
        .unwrap();
        std::fs::write(dir.join(".npmrc"), format!("registry={registry}\n")).unwrap();
        std::fs::write(
            dir.join(lockfile_dir).join("pnpm-lock.yaml"),
            format!(
                "---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {{}}\n    \
                 packageManagerDependencies:\n      pnpm:\n        specifier: 11.0.0\n        \
                 version: 11.0.0\n\npackages:\n\n  pnpm@11.0.0:\n    resolution: {{integrity: {recorded}}}\n\n\
                 snapshots:\n\n  pnpm@11.0.0: {{}}\n\n---\nlockfileVersion: '9.0'\n"
            ),
        )
        .unwrap();
        let out = pm_cmd(&dir, &["which"]);
        let _ = std::fs::remove_dir_all(&dir);
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let tampered = "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
    for lockfile_dir in ["", "locks"] {
        let (code, stderr) = which(&sri, lockfile_dir);
        assert_eq!(code, Some(0), "the recorded tarball must install: {stderr}");

        let (code, stderr) = which(tampered, lockfile_dir);
        assert_ne!(code, Some(0));
        assert!(
            stderr.contains("against the integrity pnpm-lock.yaml records"),
            "a tarball the lockfile doesn't record must be refused: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// With no `pnpm-lock.yaml` to carry the digest, `nub pm use pnpm@11.x` keeps
/// the `+sha512` hash on the pin, so a cold download still has one to check.
#[cfg(unix)]
#[test]
fn pm_use_keeps_the_hash_when_the_lockfile_cannot_record_pnpm() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    let registry = serve_pm_releases(&dir, &[PmRelease::new("pnpm", "11.0.0", "bin/pnpm.cjs")]);
    std::fs::write(dir.join("package.json"), r#"{"name":"app"}"#).unwrap();
    std::fs::write(dir.join(".npmrc"), format!("registry={registry}\n")).unwrap();
    let out = pm_cmd(&dir, &["use", "pnpm@11.0.0"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert!(
        manifest["packageManager"]
            .as_str()
            .is_some_and(|p| p.starts_with("pnpm@11.0.0+sha512.")),
        "the pin must keep its hash: {manifest}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A cold `nub pm which` reads the registry by the project's config policy, as
/// an install would: a pnpm 11 project takes `PNPM_CONFIG_REGISTRY`. The port is
/// dead, so the error naming it proves which registry was asked.
#[test]
fn pm_which_reads_the_registry_by_the_project_config_policy() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"packageManager":"pnpm@11.0.0","devEngines":{"packageManager":{"name":"pnpm","version":"11.0.0","onFail":"warn"}}}"#,
    )
    .unwrap();
    let out = scratch::nub()
        .args(["pm", "which"])
        .current_dir(&dir)
        .env("PNPM_CONFIG_REGISTRY", "http://127.0.0.1:1/pnpm11/")
        .output()
        .expect("spawn nub pm which");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("127.0.0.1:1/pnpm11"),
        "a pnpm 11 project's PNPM_CONFIG_REGISTRY must be used: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An exact `devEngines.packageManager` version that is not the pnpm 11 pair is
/// the user's constraint: `nub pm update` keeps it and its `onFail`.
#[cfg(unix)]
#[test]
fn pm_update_keeps_an_exact_dev_engines_constraint() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    let registry = serve_pm_releases(&dir, &[PmRelease::new("npm", "10.9.2", "bin/npm-cli.js")]);
    let constraint = serde_json::json!({ "name": "npm", "version": "10.9.2", "onFail": "error" });
    std::fs::write(
        dir.join("package.json"),
        serde_json::json!({ "devEngines": { "packageManager": constraint } }).to_string(),
    )
    .unwrap();
    std::fs::write(dir.join(".npmrc"), format!("registry={registry}\n")).unwrap();
    let out = pm_cmd(&dir, &["update"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert_eq!(
        manifest["devEngines"]["packageManager"], constraint,
        "update must leave the exact constraint and its onFail alone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An exact pin is answered by that version or refused: a registry whose
/// version manifest reports another one is not installed as the pin.
#[cfg(unix)]
#[test]
fn pm_refuses_a_registry_answering_an_exact_pin_with_another_version() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    let other = PmRelease::new("pnpm", "11.0.1", "bin/pnpm.cjs");
    let (tgz, sri) = other.pack(&dir);
    let registry = serve_registry_routes(|port| {
        let manifest = other.manifest(port, &sri);
        vec![
            ("/pnpm/11.0.0".to_string(), manifest.into_bytes()),
            ("/pnpm-11.0.1.tgz".to_string(), tgz),
        ]
    });
    std::fs::write(
        dir.join("package.json"),
        r#"{"packageManager":"pnpm@11.0.0"}"#,
    )
    .unwrap();
    std::fs::write(dir.join(".npmrc"), format!("registry={registry}\n")).unwrap();
    let out = pm_cmd(&dir, &["which"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        stderr.contains("answered pnpm@11.0.0 with version 11.0.1"),
        "a different version must be refused: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `store status` fails on a dependency link missing from a shared store entry,
/// which leaves the package unloadable from every project linked to that entry.
#[cfg(unix)]
#[test]
fn store_status_reports_a_dependency_link_missing_from_a_store_entry() {
    use base64::Engine as _;
    use sha2::Digest as _;
    let dir = unique_test_cache();
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let packages = [("dep-a", r#"{"dep-b":"1.0.0"}"#), ("dep-b", "{}")];
    let packed: Vec<_> = packages
        .iter()
        .map(|(name, deps)| {
            let pkg = dir.join(format!("pack-{name}/package"));
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("package.json"),
                format!(r#"{{"name":"{name}","version":"1.0.0","dependencies":{deps}}}"#),
            )
            .unwrap();
            let tgz = dir.join(format!("{name}.tgz"));
            let status = scratch::command("tar")
                .arg("czf")
                .arg(&tgz)
                .arg("-C")
                .arg(pkg.parent().unwrap())
                .arg("package")
                .status()
                .expect("spawn tar");
            assert!(status.success());
            let bytes = std::fs::read(&tgz).unwrap();
            let sri = format!(
                "sha512-{}",
                base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(&bytes))
            );
            (*name, *deps, bytes, sri)
        })
        .collect();
    let registry = serve_registry_routes(|port| {
        packed
            .into_iter()
            .flat_map(|(name, deps, tgz, sri)| {
                let packument = format!(
                    r#"{{"name":"{name}","dist-tags":{{"latest":"1.0.0"}},
                        "time":{{"1.0.0":"2020-01-01T00:00:00.000Z"}},"versions":{{"1.0.0":
                        {{"name":"{name}","version":"1.0.0","dependencies":{deps},
                        "dist":{{"tarball":"http://127.0.0.1:{port}/{name}-1.0.0.tgz","integrity":"{sri}"}}}}}}}}"#
                );
                [
                    (format!("/{name}"), packument.into_bytes()),
                    (format!("/{name}-1.0.0.tgz"), tgz),
                ]
            })
            .collect()
    });
    std::fs::write(
        project.join("package.json"),
        r#"{"dependencies":{"dep-a":"1.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(project.join(".npmrc"), format!("registry={registry}\n")).unwrap();
    let nub = |args: &[&str]| {
        scratch::nub()
            .args(args)
            .current_dir(&project)
            .env("NUB_SELF_SHIM", "0")
            // CI turns the shared store off, and it is the store under test.
            .env("CI", "false")
            .output()
            .expect("spawn nub")
    };
    let out = nub(&["install"]);
    assert!(
        out.status.success(),
        "install: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = nub(&["store", "status"]);
    assert!(
        out.status.success(),
        "a fresh install is consistent: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let store = scratch::home().join(".cache/nub/pm/store/v1");
    let entry = std::fs::read_dir(&store)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("dep-a@1.0.0"))
        })
        .unwrap_or_else(|| panic!("no dep-a entry in the shared store at {}", store.display()));
    let link = entry.join("node_modules/dep-b");
    let target = std::fs::read_link(&link).expect("dep-a's entry links dep-b");
    std::fs::remove_file(&link).unwrap();

    let out = nub(&["store", "status"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(&format!("{}: missing dependency link", link.display())),
        "the missing link is named by its store path: {stdout}"
    );
    assert!(
        stderr.contains("1 broken dependency link"),
        "summary counts the link: {stderr}"
    );

    std::os::unix::fs::symlink(target, &link).unwrap();
    assert!(nub(&["store", "status"]).status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Yarn range spanning Classic and Berry takes the newest match across both
/// packages, and provisions a Berry pick as Berry.
#[cfg(unix)]
#[test]
fn pm_yarn_range_spanning_classic_and_berry_takes_the_newest() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    let registry = serve_pm_releases(
        &dir,
        &[
            PmRelease::new("yarn", "1.22.22", "bin/yarn.js"),
            PmRelease::new("yarn", "2.4.3", "bin/yarn.js"),
            PmRelease {
                name: "@yarnpkg/cli-dist",
                version: "4.19.0",
                bin_name: "yarn",
                bin: "bin/yarn.js",
            },
        ],
    );
    std::fs::write(
        dir.join("package.json"),
        r#"{"packageManager":"yarn@>=1 <5"}"#,
    )
    .unwrap();
    std::fs::write(dir.join(".npmrc"), format!("registry={registry}\n")).unwrap();
    let out = pm_cmd(&dir, &["which"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stdout.contains("yarn-berry/4.19.0/"),
        "the newest match, 4.19.0 from @yarnpkg/cli-dist, must provision as Berry: {stdout}{stderr}"
    );

    // Offline, the same range finds that Berry release in the cache.
    std::fs::write(dir.join(".npmrc"), "registry=http://127.0.0.1:1/\n").unwrap();
    let out = pm_cmd(&dir, &["which"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.code() == Some(0) && stdout.contains("yarn-berry/4.19.0/"),
        "the cached Berry release must answer the range offline: {stdout}{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The `pnpm` shim prints the warning `nub pm which` does for a range pnpm 10+
/// ignores in `packageManager`. The registry is a dead port: the warning comes
/// before any download.
#[cfg(unix)]
#[test]
fn pm_shim_warns_about_a_range_in_package_manager() {
    let dir = unique_test_cache();
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(scratch::nub_binary(), bin.join("pnpm")).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"packageManager":"pnpm@^10"}"#).unwrap();
    let out = scratch::command(bin.join("pnpm"))
        .arg("--version")
        .current_dir(&dir)
        .env("NPM_CONFIG_REGISTRY", "http://127.0.0.1:1/")
        .output()
        .expect("spawn the pnpm shim");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(r#"packageManager "pnpm@^10" is not an exact version"#),
        "the shim must warn about the range: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Section 8: exec/nubx workspace flags (-r / --filter / --parallel) ───
//
// Unix-only: the `.bin` entries are POSIX-shebang node scripts created at
// runtime (node_modules is gitignored), same constraint the `exec_runs_*` tests
// note. The Windows `.cmd`/`.exe` resolution is covered by `find_bin`'s unit
// tests + the windows-latest CI leg.

/// Build a two-member workspace under a fresh temp dir. Each member gets a local
/// `node_modules/.bin/<bin>` node shebang script whose body is `make_body(member)`,
/// so a test can give each member a distinguishable bin. Returns the root dir.
#[cfg(unix)]
fn make_exec_workspace(tag: &str, bin: &str, make_body: impl Fn(&str) -> String) -> PathBuf {
    let root = scratch::dir().join(format!("nub-execws-{tag}"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    for member in ["a", "b"] {
        let dir = root.join("packages").join(member);
        let bin_dir = dir.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"@org/{member}"}}"#),
        )
        .unwrap();
        let bin_file = bin_dir.join(bin);
        nub_core::test_support::write_executable(&bin_file, &make_body(member));
    }
    root
}

/// `nub exec -r <bin>` runs the bin once in every member — the golden recursive
/// path. Each member's local `.bin` greeter prints its own member name, proving
/// the bin ran per-member (not once at the root).
#[cfg(unix)]
#[test]
fn exec_recursive_runs_the_bin_in_each_member() {
    let root = make_exec_workspace("rec", "greet", |member| {
        format!("#!/usr/bin/env node\nconsole.log('ran-in:{member}');\n")
    });
    let out = scratch::nub()
        .args(["exec", "-r", "greet"])
        .current_dir(&root)
        .output()
        .expect("spawn nub exec -r");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(
        stdout.contains("ran-in:a"),
        "member a must run the bin: {stdout}"
    );
    assert!(
        stdout.contains("ran-in:b"),
        "member b must run the bin: {stdout}"
    );
}

/// `--filter <name>` narrows a recursive exec to the one matching member; the
/// other member's bin must NOT run.
#[cfg(unix)]
#[test]
fn exec_filter_narrows_to_one_member() {
    let root = make_exec_workspace("filt", "greet", |member| {
        format!("#!/usr/bin/env node\nconsole.log('ran-in:{member}');\n")
    });
    let out = scratch::nub()
        .args(["exec", "--filter", "@org/a", "greet"])
        .current_dir(&root)
        .output()
        .expect("spawn nub exec --filter");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("ran-in:a"),
        "the filtered member must run: {stdout}"
    );
    assert!(
        !stdout.contains("ran-in:b"),
        "the unfiltered member must NOT run: {stdout}"
    );
}

/// A member missing the bin is a per-member error (exec has no `--if-present`),
/// not a silent skip: the overall run exits non-zero, the error names the missing
/// bin, and the member that DOES have the bin still runs.
#[cfg(unix)]
#[test]
fn exec_recursive_member_missing_bin_is_an_error_not_a_skip() {
    // Build with the bin in both members, then delete it from `b`.
    let root = make_exec_workspace("miss", "greet", |member| {
        format!("#!/usr/bin/env node\nconsole.log('ran-in:{member}');\n")
    });
    std::fs::remove_file(root.join("packages/b/node_modules/.bin/greet")).unwrap();
    let out = scratch::nub()
        .args(["exec", "-r", "greet"])
        .current_dir(&root)
        .output()
        .expect("spawn nub exec -r");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&root);
    assert_ne!(
        out.status.code(),
        Some(0),
        "a missing bin must fail the run: {stderr}"
    );
    assert!(
        stderr.contains("missing bin \"greet\""),
        "the failure must name the missing bin (not skip silently): {stderr}"
    );
    assert!(
        stdout.contains("ran-in:a"),
        "the member that HAS the bin must still run: {stdout}"
    );
}

/// A plain `nub exec <bin>` (no -r/--filter/--parallel) stays the single-package
/// path: the workspace branch must NOT engage. Run from a member with a local
/// bin; only that member's bin runs, and exactly once.
#[cfg(unix)]
#[test]
fn exec_without_workspace_flags_is_unchanged() {
    let root = make_exec_workspace("plain", "greet", |member| {
        format!("#!/usr/bin/env node\nconsole.log('ran-in:{member}');\n")
    });
    let out = scratch::nub()
        .args(["exec", "greet"])
        .current_dir(root.join("packages/a"))
        .output()
        .expect("spawn nub exec");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert_eq!(
        stdout.matches("ran-in:").count(),
        1,
        "plain exec runs the bin once in the cwd member only: {stdout}"
    );
    assert!(
        stdout.contains("ran-in:a"),
        "must run member a's own bin: {stdout}"
    );
}

/// argv split: `nubx --filter @org/a greet --flag` binds `@org/a` to the filter
/// (a value-consuming flag, not the bin positional) and forwards `--flag` to the
/// bin. Routed through `nub exec` (the identical split path nubx uses).
#[cfg(unix)]
#[test]
fn exec_filter_value_does_not_steal_the_bin_and_forwards_trailing_flags() {
    let root = make_exec_workspace("argv", "greet", |_member| {
        "#!/usr/bin/env node\nconsole.log('args:' + process.argv.slice(2).join('|'));\n".to_string()
    });
    let out = scratch::nub()
        .args(["exec", "--filter", "@org/a", "greet", "--fix", "x"])
        .current_dir(&root)
        .output()
        .expect("spawn nub exec --filter ... greet --fix");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(
        stdout.contains("args:--fix|x"),
        "trailing flags after the bin must reach the bin: {stdout}"
    );
}

/// Per-member cwd (the correctness core of this phase): a node bin runs IN its
/// member's directory, so it sees that member's auto-loaded `.env` — not the
/// workspace root's. The bin is HOISTED to the root `.bin` (one file, resolved by
/// `find_bin`'s walk-up for both members), and each member's `.env` sets `WHO` to
/// a distinct value the bin echoes. Before the cwd fix, both members ran with the
/// root cwd and would have echoed the same (root/none) value.
#[cfg(unix)]
#[test]
fn exec_recursive_node_bin_uses_each_members_cwd_and_env() {
    let root = scratch::dir().join("nub-execws-cwd");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    // Hoisted bin in the ROOT .bin only — both members resolve it via walk-up.
    let root_bin = root.join("node_modules").join(".bin");
    std::fs::create_dir_all(&root_bin).unwrap();
    let bin_file = root_bin.join("whoami-env");
    nub_core::test_support::write_executable(
        &bin_file,
        "#!/usr/bin/env node\nconsole.log('who:' + (process.env.WHO ?? 'unset'));\n",
    );
    for member in ["a", "b"] {
        let dir = root.join("packages").join(member);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"@org/{member}"}}"#),
        )
        .unwrap();
        std::fs::write(dir.join(".env"), format!("WHO={member}\n")).unwrap();
    }

    let out = scratch::nub()
        .args(["exec", "-r", "whoami-env"])
        .current_dir(&root)
        .output()
        .expect("spawn nub exec -r whoami-env");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(
        stdout.contains("who:a"),
        "member a's bin must see a's cwd/.env (WHO=a): {stdout}"
    );
    assert!(
        stdout.contains("who:b"),
        "member b's bin must see b's cwd/.env (WHO=b): {stdout}"
    );
}

// ── `nub pm` / `nub node` UX-message fixes ───────────────────────────────────

/// `nub pm which` must name the TRUE pin source. A project pinned ONLY via
/// `devEngines.packageManager` (no `packageManager` field) used to be mislabeled
/// "resolved from packageManager"; the provenance now reads
/// "resolved from devEngines.packageManager". Seeds nub's PM cache with the exact
/// version so the provision under `which` is a pure cache hit — no network.
#[test]
fn pm_which_reports_dev_engines_provenance() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    // devEngines-ONLY pin (no `packageManager` field), exact version so the
    // cache-hit path fires without touching the registry.
    std::fs::write(
        proj.join("package.json"),
        r#"{"name":"app","devEngines":{"packageManager":{"name":"pnpm","version":"9.1.0"}}}"#,
    )
    .unwrap();

    // Seed <XDG_CACHE_HOME>/nub/pm/pnpm/9.1.0/package/ — the shape provision_pm's
    // cache-hit reads (a manifest naming the bin + the bin file itself).
    let cache = work.join("cache");
    let pkg = cache.join("nub/pm/pnpm/9.1.0/package");
    std::fs::create_dir_all(pkg.join("bin")).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{"name":"pnpm","bin":"bin/pnpm.cjs"}"#,
    )
    .unwrap();
    std::fs::write(pkg.join("bin/pnpm.cjs"), "// pnpm\n").unwrap();

    let out = scratch::nub()
        .args(["pm", "which"])
        .current_dir(&proj)
        .env("XDG_CACHE_HOME", &cache)
        .output()
        .expect("spawn nub pm which");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&work);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("bin/pnpm.cjs"),
        "the cached pnpm bin path goes to stdout: {stdout:?}"
    );
    assert!(
        stderr.contains("resolved from devEngines.packageManager"),
        "a devEngines-only pin must report its true source, not packageManager: {stderr:?}"
    );
    assert!(
        !stderr.contains("resolved from packageManager"),
        "the old hard-coded packageManager label must be gone: {stderr:?}"
    );
}

/// A truncated / invalid `package.json` must be diagnosed as a JSON parse failure
/// (naming the file), not as "no package manager is pinned" — the misleading
/// message it produced when resolution silently swallowed the parse error.
#[test]
fn pm_which_reports_malformed_manifest_not_unpinned() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    // Truncated mid-object — serde_json errors with a line/column.
    std::fs::write(
        proj.join("package.json"),
        "{\n  \"packageManager\": \"pnpm@9.1.0\"",
    )
    .unwrap();

    let out = scratch::nub()
        .args(["pm", "which"])
        .current_dir(&proj)
        .output()
        .expect("spawn nub pm which");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&work);

    assert_ne!(out.status.code(), Some(0), "a malformed manifest must fail");
    assert!(
        stderr.contains("package.json is not valid JSON") && stderr.contains("package.json"),
        "malformed JSON must be named as such (with the path): {stderr:?}"
    );
    assert!(
        !stderr.contains("no package manager is pinned"),
        "a parse failure must NOT be misreported as unpinned: {stderr:?}"
    );
}

/// `nub node which` against an unsatisfiable pin must give nub-correct remedy:
/// provision via `nub node install` and the pin fields nub honors — NOT the old
/// `nvm install` + nonexistent "compat mode" suggestion that contradicts nub's
/// model. Pins `.nvmrc` to a version no PATH node satisfies, with an empty store
/// and NVM_DIR so discovery exhausts every source and hits `PinnedNotFound`.
#[test]
fn node_which_unsatisfiable_pin_gives_nub_remedy_not_nvm() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    // 0.0.1 is real-shaped but no installed Node satisfies it.
    std::fs::write(proj.join(".nvmrc"), "0.0.1\n").unwrap();
    let empty_nvm = work.join("empty-nvm");
    std::fs::create_dir_all(&empty_nvm).unwrap();

    let out = scratch::nub()
        .args(["node", "which"])
        .current_dir(&proj) // empty store
        .env("NVM_DIR", &empty_nvm)
        .output()
        .expect("spawn nub node which");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&work);

    // With or without a node on PATH, an unsatisfiable pin is a pin problem.
    assert!(
        stderr.contains("pinned Node version 0.0.1 not found"),
        "{stderr:?}"
    );
    assert_ne!(out.status.code(), Some(0), "an unsatisfiable pin must fail");
    assert!(
        stderr.contains("nub node install"),
        "the remedy must point at nub's own provisioning: {stderr:?}"
    );
    assert!(
        !stderr.to_lowercase().contains("nvm install")
            && !stderr.to_lowercase().contains("compat mode"),
        "the nvm-install / compat-mode suggestions contradict nub and must be gone: {stderr:?}"
    );
}

/// A range in `.nvmrc` is not a pin. With nothing else to resolve, `nub node
/// which` must name that file rather than report a bare "no Node on PATH",
/// which points the user away from the actual problem.
#[test]
fn node_which_names_a_pin_file_holding_a_range() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join(".nvmrc"), "^22.18.0\n").unwrap();
    let empty_nvm = work.join("empty-nvm");
    std::fs::create_dir_all(&empty_nvm).unwrap();

    let out = scratch::nub()
        .args(["node", "which"])
        .current_dir(&proj)
        .env("NVM_DIR", &empty_nvm)
        .env("PATH", "")
        .output()
        .expect("spawn nub node which");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&work);

    assert_ne!(out.status.code(), Some(0), "nothing resolves: {stderr:?}");
    assert!(
        stderr.contains(".nvmrc pins \"^22.18.0\"") && stderr.contains("engines.node"),
        "the error names the file and where a range goes: {stderr:?}"
    );
    assert!(!stderr.contains("no Node found"), "{stderr:?}");
}

/// A small image can lack a library that a Node links. Installing that Node says so and
/// succeeds, since the library can come in a later step, as in a Dockerfile. Running a
/// file with it stops, with the same words in place of the loader's.
#[cfg(target_os = "linux")]
#[test]
fn a_node_that_cannot_start_is_a_warning_to_install_and_an_error_to_run() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    let bin = work.join("cache/nub/node/24.0.0/bin");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    nub_core::test_support::write_executable(
        &bin.join("node"),
        "#!/bin/sh\necho 'node: error while loading shared libraries: libfoo.so.9: cannot open' >&2\nexit 127\n",
    );
    std::fs::write(proj.join(".node-version"), "24.0.0\n").unwrap();
    std::fs::write(proj.join("main.js"), "").unwrap();
    let nub = |args: &[&str]| {
        let out = scratch::nub()
            .args(args)
            .current_dir(&proj)
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env("NVM_DIR", work.join("empty-nvm"))
            .env("PATH", "")
            .output()
            .expect("spawn nub");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), stderr)
    };
    let (installed, warning) = nub(&["node", "install", "24.0.0"]);
    let (ran, error) = nub(&["main.js"]);
    let _ = std::fs::remove_dir_all(&work);

    assert_eq!(installed, Some(0), "{warning:?}");
    assert!(
        warning.contains("nub: warning: Node 24.0.0 needs libfoo.so.9, which is not installed")
            && warning.contains("Install the package that provides libfoo.so.9."),
        "{warning:?}"
    );
    assert_eq!(ran, Some(1), "{error:?}");
    assert!(
        error.contains(
            "ERR_NUB_NODE_CANNOT_START: Node 24.0.0 (pinned via .node-version) needs libfoo.so.9"
        ) && !error.contains("error while loading"),
        "{error:?}"
    );
}

/// With no pin and no `node` on PATH, a run uses the newest Node in nub's cache,
/// so every read-only report must name that binary too, not "no Node": `nub node
/// which`, bare `nub node`, and `nub --version`. The cached version is also not
/// guarded against `uninstall`, since no pin exists to change. With an empty
/// cache, `which` fails with a remedy that works and bare `nub node` says why.
#[cfg(unix)]
#[test]
fn unpinned_status_reports_the_newest_cached_node() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    let store = work.join("cache").join("nub").join("node");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(work.join("empty-nvm")).unwrap();
    for version in ["24.0.0", "22.13.0"] {
        let bin = store.join(version).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("node"), "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(bin.join("node")).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(bin.join("node"), perms).unwrap();
    }
    let nub = |args: &[&str]| {
        let out = scratch::nub()
            .args(args)
            .current_dir(&proj)
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env("NVM_DIR", work.join("empty-nvm"))
            .env("PATH", "")
            .output()
            .expect("spawn nub");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let newest = store.join("24.0.0").join("bin").join("node");

    let (code, stdout, stderr) = nub(&["node", "which"]);
    assert_eq!(code, Some(0), "stderr: {stderr:?}");
    assert_eq!(stdout.trim(), newest.to_str().unwrap());
    assert!(
        stderr.contains("nub's cache"),
        "names the source: {stderr:?}"
    );

    let (code, stdout, stderr) = nub(&["node"]);
    assert_eq!(code, Some(0), "stderr: {stderr:?}");
    assert!(
        stdout.starts_with("node 24.0.0\n") && stdout.contains("nub's cache"),
        "{stdout:?}"
    );

    let (_, _, stderr) = nub(&["--version"]);
    assert!(
        stderr.contains("node v24.0.0 (newest in nub's cache)"),
        "{stderr:?}"
    );

    let (code, _, stderr) = nub(&["node", "uninstall", "24.0.0"]);
    assert_eq!(code, Some(0), "stderr: {stderr:?}");
    let (_, stdout, _) = nub(&["node", "which"]);
    assert!(
        stdout.contains("22.13.0"),
        "the next newest takes over: {stdout:?}"
    );

    std::fs::remove_dir_all(&store).unwrap();
    let (code, _, stderr) = nub(&["node", "which"]);
    assert_ne!(code, Some(0));
    // `24` where this machine lacks a library that `latest` needs.
    assert!(
        stderr.contains("none in nub's cache")
            && (stderr.contains("nub node install latest")
                || stderr.contains("nub node install 24")),
        "{stderr:?}"
    );
    let (code, stdout, _) = nub(&["node"]);
    let _ = std::fs::remove_dir_all(&work);
    assert_eq!(code, Some(0));
    assert!(stdout.starts_with("node: none resolved\n"), "{stdout:?}");
}

/// A skipped pin file costs only a warning on a run: with no node on PATH the
/// run still takes the unpinned fallback, here the newest Node in a warm store,
/// so no network is involved. (Unix only — the stored `node` is `#!/bin/sh`.)
#[cfg(unix)]
#[test]
fn run_with_a_range_in_nvmrc_warns_and_uses_the_store() {
    let work = unique_test_cache();
    let proj = work.join("proj");
    let bin = work
        .join("cache")
        .join("nub")
        .join("node")
        .join("24.0.0")
        .join("bin");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(work.join("empty-nvm")).unwrap();
    std::fs::write(proj.join(".nvmrc"), "^22.18.0\n").unwrap();
    std::fs::write(proj.join("app.js"), "").unwrap();
    let node = bin.join("node");
    nub_core::test_support::write_executable(&node, "#!/bin/sh\necho stored-node-ran\n");

    let out = scratch::nub()
        .arg("app.js")
        .current_dir(&proj)
        .env("XDG_CACHE_HOME", work.join("cache"))
        .env("NVM_DIR", work.join("empty-nvm"))
        .env("PATH", "")
        .output()
        .expect("spawn nub app.js");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&work);

    assert_eq!(out.status.code(), Some(0), "stderr: {stderr:?}");
    assert!(stdout.contains("stored-node-ran"), "stdout: {stdout:?}");
    assert!(
        stderr.contains("ignoring .nvmrc \"^22.18.0\""),
        "the skipped file is named: {stderr:?}"
    );
}

/// `nub run`/`nub exec` must report a ROLE-AWARE `npm_config_user_agent`, the
/// same incumbent-first UA the engine's lifecycle path sends — not a hardcoded
/// `nub/<v> npm/?`. Postinstall sniffers (only-allow, which-pm-runs) branch on
/// this token, so a pnpm project's run-script reporting `npm/?` is a real
/// compat break. Three cases, one fixture each: a pnpm incumbent
/// (`packageManager` + pnpm-lock.yaml) → `pnpm/<pin> nub/<v> …`; an npm
/// incumbent → `npm/<pin> nub/<v> …`; a fresh/nub-identity project (no
/// declaration, no lockfile) → `nub/<v> npm/? …`. The version token is the
/// declared pin; the platform tail follows in Node's vocabulary. Regression
/// guard for the hardcoded-UA bug in `npm_env`.
#[test]
fn run_script_reports_role_aware_user_agent() {
    let nub_version = env!("CARGO_PKG_VERSION");
    let base = scratch::dir().join("nub-ua-role");
    let _ = std::fs::remove_dir_all(&base);

    // package.json#scripts that echoes the UA the inner Node sees. The script
    // is plain `node` so the runner's lifecycle env (where npm_config_user_agent
    // is set) is the only source of the value.
    let ua_script = r#"node -e "console.log(process.env.npm_config_user_agent)""#;

    struct Case {
        /// Subdir + manifest `name`.
        name: &'static str,
        /// Extra `package.json` field declaring the incumbent (empty = fresh).
        manifest_extra: &'static str,
        /// Lockfile that pins the project's PM identity (none = fresh/nub).
        lockfile: Option<(&'static str, &'static str)>,
        /// The UA tokens that must lead, before the ` node/v… <os> <arch>` tail.
        expected_prefix: String,
    }
    let cases = [
        Case {
            name: "pnpm",
            manifest_extra: r#""packageManager": "pnpm@9.1.0","#,
            lockfile: Some(("pnpm-lock.yaml", "lockfileVersion: \"9.0\"\n")),
            expected_prefix: format!("pnpm/9.1.0 nub/{nub_version}"),
        },
        Case {
            name: "npm",
            manifest_extra: r#""packageManager": "npm@10.5.0","#,
            lockfile: Some((
                "package-lock.json",
                "{\"lockfileVersion\":3,\"name\":\"npm-ua\"}\n",
            )),
            expected_prefix: format!("npm/10.5.0 nub/{nub_version}"),
        },
        Case {
            name: "fresh",
            manifest_extra: "",
            lockfile: None,
            expected_prefix: format!("nub/{nub_version} npm/?"),
        },
    ];

    for Case {
        name,
        manifest_extra,
        lockfile,
        expected_prefix,
    } in &cases
    {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(
                r#"{{ "name": "{name}-ua", "version": "1.0.0", {manifest_extra} "scripts": {{ "ua": {ua_script:?} }} }}"#
            ),
        )
        .unwrap();
        if let Some((lock_name, lock_body)) = lockfile {
            std::fs::write(dir.join(lock_name), *lock_body).unwrap();
        }

        let out = scratch::nub()
            .args(["run", "ua"])
            .current_dir(&dir)
            .output()
            .expect("failed to spawn nub run ua");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "[{name}] run exited non-zero: stderr={stderr}\nstdout={stdout}"
        );
        let ua = stdout.trim();
        assert!(
            ua.starts_with(expected_prefix.as_str()),
            "[{name}] npm_config_user_agent must lead with `{expected_prefix}` (role-aware), got: {ua:?}"
        );
        // The Node token and platform tail follow the product tokens in pnpm's
        // shape, so a sniffer parses one format regardless of role.
        assert!(
            ua.contains(" node/v"),
            "[{name}] UA must carry the node/v<ver> token: {ua:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

// ── Section 9: external-subcommand fallthrough (git/cargo-style nub-<verb>) ──
//
// `nub <unknown-bareword>` resolves an executable named `nub-<verb>` (project-
// local node_modules/.bin, then PATH) and runs it with the rest of argv
// forwarded verbatim. Built-ins always win; only the prefixed name is probed.

/// A `nub-<verb>` plugin in node_modules/.bin runs on `nub <verb>` with every
/// remaining argument forwarded verbatim (flags included, since this path never
/// touches clap), and its exit code propagates.
#[cfg(not(windows))]
#[test]
fn external_subcommand_runs_local_plugin_and_forwards_argv() {
    let dir = unique_test_cache();
    let bin = dir.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin).unwrap();
    // A shell-script plugin that echoes its args and exits non-zero so we also
    // confirm the child's exit code is what propagates (not nub's own).
    let plugin = bin.join("nub-foo");
    nub_core::test_support::write_executable(
        &plugin,
        "#!/bin/sh\necho \"plugin-args: $*\"\nexit 7\n",
    );

    let out = scratch::nub()
        .args(["foo", "a", "b", "--c"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub foo");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("plugin-args: a b --c"),
        "argv must forward verbatim, flags included: {stdout}"
    );
    assert_eq!(
        out.status.code(),
        Some(7),
        "the plugin's exit code must propagate, not nub's"
    );
}

/// An unknown bareword with no matching `nub-<verb>` still errors with the
/// existing not-a-command guidance — the fallthrough adds a resolution attempt,
/// it does not swallow the error when nothing resolves.
#[test]
fn external_subcommand_absent_still_errors() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    let out = scratch::nub()
        .args(["frobnicate", "--wat"])
        .current_dir(&dir)
        // An empty PATH so a stray host `nub-frobnicate` can't exist; the prefixed
        // name still must not resolve.
        .env("PATH", "")
        .output()
        .expect("spawn nub frobnicate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("\"frobnicate\" is not a nub command"),
        "with no plugin the original error must surface: {stderr}"
    );
    assert_ne!(out.status.code(), Some(0));
}

/// A built-in verb is never shadowed by a same-named plugin: a `nub-run` in
/// node_modules/.bin does NOT intercept `nub run` — the built-in `run` dispatch
/// wins (here surfacing run's own no-script-named error, not the plugin's
/// output).
#[cfg(not(windows))]
#[test]
fn external_subcommand_never_shadows_a_builtin() {
    let dir = unique_test_cache();
    let bin = dir.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"app"}"#).unwrap();
    let plugin = bin.join("nub-run");
    nub_core::test_support::write_executable(
        &plugin,
        "#!/bin/sh\necho INTERCEPTED-BY-PLUGIN\nexit 0\n",
    );

    let out = scratch::nub()
        .args(["run", "nonexistent-script"])
        .current_dir(&dir)
        .output()
        .expect("spawn nub run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("INTERCEPTED-BY-PLUGIN"),
        "the built-in `run` verb must win over a nub-run plugin: stdout={stdout}"
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "run with a missing script must error via the built-in, not exit 0 via the plugin"
    );
}

/// A PM-engine verb is never shadowed by a same-named plugin: a `nub-add` in
/// node_modules/.bin does NOT intercept `nub add` — the engine `add` dispatch
/// wins (here surfacing the engine's no-packages-specified error, not the
/// plugin's output). Same no-shadow contract as the built-in case above, but
/// through the engine-verb branch of the pre-verb scan (lookup_verb), pinning
/// that both verb sets resist plugin capture.
#[cfg(not(windows))]
#[test]
fn external_subcommand_never_shadows_an_engine_verb() {
    let dir = unique_test_cache();
    let bin = dir.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"app"}"#).unwrap();
    let plugin = bin.join("nub-add");
    nub_core::test_support::write_executable(
        &plugin,
        "#!/bin/sh\necho INTERCEPTED-BY-PLUGIN\nexit 0\n",
    );

    let out = scratch::nub()
        .arg("add")
        .current_dir(&dir)
        .output()
        .expect("spawn nub add");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("INTERCEPTED-BY-PLUGIN"),
        "the engine `add` verb must win over a nub-add plugin: stdout={stdout}"
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "add with no packages must error via the engine, not exit 0 via the plugin"
    );
}

/// The isolated-layout phantom-dependency hint. nub's default isolated layout
/// exposes only declared packages, so an undeclared transitive that resolved
/// under a flat node_modules fails — and the runtime resolve hooks annotate
/// that specific failure with the one-line `node-linker=hoisted` opt-out.
/// Hand-built minimal layout (no real install / network): the bare-package
/// presence in `node_modules/.store` plus top-level reachability is the entire
/// discriminator, so a directory tree is enough. Guards the three branches that
/// the gate must get right (the middle one is the regression the reachability
/// check fixes): a true phantom hints, a subpath miss of a DECLARED dep does
/// not, and a genuine typo does not.
#[test]
fn phantom_dependency_miss_points_at_the_hoisted_opt_out() {
    let dir = unique_test_cache();
    let nm = dir.join("node_modules");
    let mk = |rel: &str, body: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    // A DECLARED, top-level-reachable dep (a real dir — no symlink, so the
    // fixture is cross-platform). `foo` resolves; `foo/nope` is a subpath miss.
    mk(
        "package.json",
        r#"{"name":"app","version":"1.0.0","dependencies":{"foo":"1.0.0"}}"#,
    );
    mk(
        "node_modules/foo/package.json",
        r#"{"name":"foo","version":"1.0.0","main":"index.js"}"#,
    );
    mk("node_modules/foo/index.js", "module.exports = 'foo';");
    // A graph package present ONLY in the virtual store (a phantom: installed,
    // not reachable from the project root).
    mk(
        "node_modules/.store/phantom-pkg@1.0.0/node_modules/phantom-pkg/package.json",
        r#"{"name":"phantom-pkg","version":"1.0.0","main":"index.js"}"#,
    );
    mk(
        "node_modules/.store/phantom-pkg@1.0.0/node_modules/phantom-pkg/index.js",
        "module.exports = 'phantom';",
    );
    let _ = &nm; // node_modules is created lazily by the writes above.

    mk("phantom.cjs", "require('phantom-pkg');");
    mk("subpath.cjs", "require('foo/nope');");
    mk("typo.cjs", "require('totally-absent-xyz');");

    let run = |file: &str| -> String {
        let out = scratch::nub()
            .arg(dir.join(file))
            .current_dir(&dir)
            .output()
            .expect("spawn nub");
        String::from_utf8_lossy(&out.stderr).to_string()
    };

    let phantom = run("phantom.cjs");
    assert!(
        phantom.contains("phantom dependency") && phantom.contains("node-linker=hoisted"),
        "an undeclared transitive present in .store must surface the opt-out hint: {phantom}"
    );
    assert!(
        phantom.matches("phantom dependency").count() == 1,
        "the hint must appear exactly once (no double-annotation): {phantom}"
    );

    let subpath = run("subpath.cjs");
    assert!(
        !subpath.contains("phantom dependency"),
        "a missing subpath of a DECLARED, reachable dep is not a phantom dep — no hint: {subpath}"
    );

    let typo = run("typo.cjs");
    assert!(
        !typo.contains("phantom dependency"),
        "a package absent from .store is a genuine miss, not a phantom dep — no hint: {typo}"
    );
}

/// The hint is spliced into the printed stack in place of the original message.
/// That message names the requiring file, and a `$` in its path is text, not a
/// replacement pattern. The entry is CommonJS because `require` gets the hint on
/// every Node tier.
#[test]
fn phantom_dependency_hint_keeps_a_dollar_sign_in_the_requiring_path() {
    let dir = unique_test_cache().join("a$$b");
    let mk = |rel: &str, body: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    mk("package.json", r#"{"name":"app","version":"1.0.0"}"#);
    mk(
        "node_modules/.store/ghost@1.0.0/node_modules/ghost/package.json",
        r#"{"name":"ghost","version":"1.0.0"}"#,
    );
    mk("app.cjs", "require('ghost');\n");

    let out = scratch::nub()
        .arg("app.cjs")
        .current_dir(&dir)
        .output()
        .expect("spawn nub");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("phantom dependency"), "{stderr}");
    // The `Require stack` entry is the part of the message that carries the path.
    let line = stderr
        .lines()
        .find(|line| line.starts_with("- ") && line.ends_with("app.cjs"))
        .unwrap_or_else(|| panic!("no require-stack line: {stderr}"));
    assert!(
        line.contains("a$$b"),
        "the requiring path must print verbatim: {line}"
    );
}

#[test]
fn yaml_alias_bomb_is_rejected_before_loader_materialization() {
    // Each anchor doubles the previous collection. The compact input would make
    // yaml-rust2 clone well over the preflight budget, so the native loader must
    // reject the scanner estimate rather than allocating the expanded tree.
    let (_, stderr, code) = run_nub("yaml-alias-budget", "main.ts");
    assert_ne!(code, 0, "the alias bomb must not run");
    assert!(
        stderr.contains("alias expansion would materialize more than the 100000-node limit"),
        "the pre-loader materialization budget must reject it: {stderr}"
    );
}

/// The positive control for the budget above. The fixture reuses one small
/// anchored collection 64 times and a scalar anchor 64 more — past the
/// 50-collection-alias cap the preflight used to carry, but only 448 nodes of
/// actual materialization — so a budget that counted aliases instead of pricing
/// them would refuse a document that is entirely ordinary.
#[test]
fn yaml_alias_reuse_within_the_budget_still_loads() {
    let (stdout, stderr, code) = run_nub("yaml-alias-reuse", "main.ts");
    assert_eq!(code, 0, "flat alias reuse must load; stderr: {stderr}");
    // Assert the expanded data, not just the exit code: a loader that returned
    // an empty shell would also exit 0.
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!("stdout is not the probe's JSON ({err})\nstdout: {stdout}\nstderr: {stderr}")
    });
    assert_eq!(
        value,
        serde_json::json!({
            "configs": 64,
            "regions": 64,
            "last": { "enabled": true, "names": ["one", "two"] },
            "lastRegion": "us-east-1",
        }),
        "every alias must expand to its anchored value; stderr: {stderr}"
    );
}

/// The launcher given here is this machine's, so it can't make the second platform's
/// executable: a failure that needs no network and no second Node.
#[cfg(feature = "compile")]
#[test]
fn a_compile_for_several_platforms_stops_at_the_first_failure_and_keeps_what_is_finished() {
    let runtime = compile_test_runtime();
    let dir = unique_test_cache();
    let cache = dir.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(dir.join("app.ts"), "console.log(process.platform);\n").unwrap();
    let host = nub_core::compile::TargetPlatform::host().unwrap();
    let (host, exe) = (host.triple(), host.exe_suffix());
    let other = if cfg!(target_os = "linux") {
        "darwin-arm64"
    } else {
        "linux-x64"
    };
    let compile = |platforms: &[&str]| {
        let output = scratch::nub()
            .args(["compile", "app.ts", "--smol", "--metafile", "meta.json"])
            .args(["--target", &runtime.node_target])
            .args(platforms.iter().flat_map(|name| ["--platform", *name]))
            .current_dir(&dir)
            .env("XDG_CACHE_HOME", &cache)
            .env("__NUB_LAUNCHER_TEMPLATE", &runtime.launcher)
            .env("NO_COLOR", "1")
            .output()
            .expect("spawn nub compile");
        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .filter(|name| !matches!(name.as_str(), "app.ts" | "cache"))
            .collect();
        files.sort();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        (output.status.code(), files, stderr)
    };

    let (code, files, stderr) = compile(&[&host, other, "sunos-sparc"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        files.is_empty(),
        "built before every name was checked: {files:?}"
    );

    let (code, files, stderr) = compile(&[&host, &host, other, "win32-arm64"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        files,
        [format!("app-{host}{exe}"), format!("meta-{host}.json"),],
        "{stderr}"
    );
    assert!(
        stderr.contains("for 3 platforms") && stderr.contains(&format!("stopped at app-{other}")),
        "{stderr}"
    );
    let ran = scratch::command(dir.join(format!("app-{host}{exe}")))
        .env("XDG_CACHE_HOME", &cache)
        .output()
        .expect("run the finished executable");
    assert!(
        String::from_utf8_lossy(&ran.stdout).trim() == host.split('-').next().unwrap(),
        "{ran:?}"
    );

    let (code, files, stderr) = compile(&[&host, &host]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(files.contains(&format!("app{exe}")), "{files:?}");
    assert!(files.contains(&"meta.json".to_string()), "{files:?}");
}

/// A failed compile reports itself, and does not also reach `Termination`.
///
/// The unit tests around `error_lines` and `diagnostic_lines` all stay green if
/// the `.or_else` in `cli.rs` is deleted, returns zero, or lets the error escape
/// — they test the renderer, and nothing tests that anything calls it. This
/// spawns the real binary so the wiring is what is under test.
///
/// `--platform` is the cheapest failure that reaches it: it is refused while
/// resolving arguments, so no launcher template, no Node download and no bundler
/// run are needed, and the test costs a process spawn.
///
/// The absence assertion is the load-bearing half. Returning the error instead
/// of reporting it would still exit 1 and still print the message — just under
/// `Termination`'s own `Error:` framing — so an exit-code check alone cannot
/// tell the two apart.
#[cfg(feature = "compile")]
#[test]
fn a_failed_compile_prints_the_error_tier_rather_than_escaping_to_termination() {
    let dir = unique_test_cache();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.ts"), "console.log(1);\n").unwrap();

    let output = scratch::nub()
        .args(["compile", "app.ts", "--platform", "sunos-sparc"])
        .current_dir(&dir)
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to spawn nub");
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert_eq!(
        output.status.code(),
        Some(1),
        "a refused --platform exits 1; stderr: {stderr}"
    );
    assert!(
        stderr.contains("error  unknown --platform"),
        "expected the error tier's label and two-space gap, got: {stderr:?}"
    );
    assert!(
        !stderr.contains("Error:"),
        "the error must not ALSO escape to Termination; got: {stderr:?}"
    );
}
