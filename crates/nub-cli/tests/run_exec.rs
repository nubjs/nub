//! `nub run` / `nub exec` behaviors driven through the binary against throwaway
//! fixtures: a workspace bin that is not a Node script runs in each member's
//! directory, a Windows batch file gets the arguments as they were typed, cmd
//! starts an installed command by its quoted name, a concurrent multi-script run
//! reports a script that could not start, and the global `--cwd` takes its `=`
//! spelling before the verb.

mod scratch;

use std::path::{Path, PathBuf};

fn tmp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-run-exec-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn run_nub(dir: &Path, args: &[&str]) -> (String, String, i32) {
    let out = scratch::nub()
        .args(args)
        .current_dir(dir)
        // The status-line assertions match the uncolored prefix.
        .env_remove("FORCE_COLOR")
        .output()
        .expect("failed to spawn nub");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

/// The `.bin` entries Nub's own installs write are `#!/bin/sh` shims, so they take
/// the non-Node launch path. Under `exec -r` that path must start the bin in the
/// member's directory, as the Node path and pnpm both do — not in the directory
/// the command was typed in.
#[cfg(unix)]
#[test]
fn exec_recursive_shell_bin_runs_in_each_members_directory() {
    let root = tmp_dir("exec-sh-cwd");
    write(
        &root.join("package.json"),
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    );
    for member in ["a", "b"] {
        write(
            &root.join("packages").join(member).join("package.json"),
            &format!(r#"{{"name":"@org/{member}"}}"#),
        );
    }
    // Hoisted to the root `.bin`, so both members resolve the same file.
    let bin = root.join("node_modules/.bin/where");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    nub_core::test_support::write_executable(&bin, "#!/bin/sh\necho \"cwd:$(pwd -P)\"\n");

    let (stdout, stderr, code) = run_nub(&root, &["exec", "-r", "where"]);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    for member in ["a", "b"] {
        let suffix = format!("/packages/{member}");
        assert!(
            stdout.lines().any(|line| line.ends_with(&suffix)),
            "member {member}'s bin must run in {suffix}: {stdout}"
        );
    }
}

/// A `/regexp/` selector matching several scripts runs them concurrently. A script
/// whose shell cannot even be started must say so, as the sequential path and the
/// workspace path do, rather than exit 1 with no message.
#[test]
fn concurrent_regex_run_reports_a_script_that_failed_to_start() {
    let root = tmp_dir("regex-spawn-error");
    write(
        &root.join("package.json"),
        r#"{"name":"rx","scripts":{"a1":"echo one","a2":"echo two"}}"#,
    );
    let missing_shell = root.join("no-such-shell");
    let missing_shell = missing_shell.to_str().unwrap();

    let (stdout, stderr, code) = run_nub(
        &root,
        &[
            "run",
            "--workspace-concurrency",
            "2",
            "--script-shell",
            missing_shell,
            "/^a/",
        ],
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_ne!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    for script in ["a1", "a2"] {
        assert!(
            stderr.contains(&format!("{script}: error: ")),
            "the failure to start {script} must be reported: {stderr}"
        );
    }
}

/// `--cwd` is a long flag like any other, so `--cwd=<dir>` is the same request as
/// `--cwd <dir>`, before the verb as well as after it — not a token handed to
/// Node as an unknown option.
#[test]
fn cwd_equals_spelling_before_the_verb_changes_directory() {
    let root = tmp_dir("cwd-equals");
    write(
        &root.join("app/package.json"),
        r#"{"name":"app","scripts":{"hello":"echo hello-from-app"}}"#,
    );

    for args in [
        &["--cwd=app", "run", "hello"][..],
        &["--cwd", "app", "run", "hello"][..],
    ] {
        let (stdout, stderr, code) = run_nub(&root, args);
        assert_eq!(code, 0, "{args:?}\nstdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("hello-from-app"),
            "{args:?} must run the script in app/: {stdout}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// npm programs are batch files on Windows, and `cmd` has quoting rules of its own:
/// a space in the project's folder, or a `&` in a URL, must not split the command.
/// The same holds for a `prefix` program, which gets the rest of the line.
#[cfg(windows)]
#[test]
fn a_batch_file_gets_its_arguments_unchanged() {
    let root = tmp_dir("batch args").join("John Smith & co");
    write(&root.join("package.json"), r#"{"name":"app"}"#);
    let bin = root.join("node_modules").join(".bin");
    write(&bin.join("tool.cmd"), "@node \"%~dp0tool.cjs\" %*\r\n");
    write(
        &bin.join("tool.cjs"),
        "console.log(JSON.stringify(process.argv.slice(2)));",
    );
    write(
        &root.join("print.cjs"),
        "console.log(JSON.stringify(process.argv.slice(2)));",
    );
    let typed = [
        "plain",
        "a b",
        "https://example.com/?a=1&b=2",
        "100%",
        "%PATH%",
        "a|b>c^d!",
        r#"say "hi""#,
        r"C:\dir with space\",
        "",
    ];

    let args = [&["exec", "tool"], &typed[..]].concat();
    let (stdout, stderr, code) = run_nub(&root, &args);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let seen: Vec<String> = serde_json::from_str(stdout.trim()).expect(&stdout);
    assert_eq!(seen, typed);

    write(&root.join("nub.jsonc"), r#"{"prefix": "tool --"}"#);
    let args = [&["print.cjs"], &typed[..]].concat();
    let (stdout, stderr, code) = run_nub(&root, &args);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let seen: Vec<String> = serde_json::from_str(stdout.trim()).expect(&stdout);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
    assert_eq!(seen[seen.len() - typed.len()..], typed);
}

/// `npx` has cmd look a command up on `PATH` by its quoted name, and in a batch file
/// started like that `%~dp0` is the current folder. The program also gets a `)` that
/// was typed without quotes, none of the batch file's variables, and its exit code
/// comes back.
#[cfg(windows)]
#[test]
fn cmd_starts_an_installed_command_by_its_quoted_name() {
    use std::os::windows::process::CommandExt;

    let root = tmp_dir("quoted name").join("50% (x86) & co");
    write(
        &root.join("package.json"),
        r#"{"name":"app","version":"1.0.0","dependencies":{"tool":"file:./tool"}}"#,
    );
    write(
        &root.join("tool/package.json"),
        r#"{"name":"tool","version":"1.0.0","bin":"cli.cjs"}"#,
    );
    write(
        &root.join("tool/cli.cjs"),
        "console.log(JSON.stringify([...process.argv.slice(2), String(process.env.dp0)]));\
         process.exit(7);",
    );
    let (stdout, stderr, code) = run_nub(&root, &["install"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let bin = root.join("node_modules").join(".bin");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)));
    let out = scratch::command("cmd")
        .raw_arg(r#"/d /s /c ""tool" "a b" c)d""#)
        .current_dir(root.parent().unwrap())
        .env("PATH", path.unwrap())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout.trim(), r#"["a b","c)d","undefined"]"#, "{stderr}");
    assert_eq!(out.status.code(), Some(7));
}
