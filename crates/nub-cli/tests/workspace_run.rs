//! `nub -r run <script>` and `nub remove --filter` workspace behaviors,
//! end-to-end through the binary against real fixture monorepos. These pin the
//! pnpm-parity contracts a workspaces differential found nub diverging on:
//!
//!   - a recursive run SKIPS packages that lack the script (exit 0), and only
//!     prints an informational notice — never fails — when *no* selected
//!     package has it (matching pnpm 10.x, which exits 0 there);
//!   - a genuinely failing script still propagates non-zero;
//!   - a filter that matches nothing is an exit-0 no-op, not an error;
//!   - `remove --filter` on a package with a surviving `workspace:*` dep
//!     resolves that dep locally instead of hitting the registry (the
//!     critical crash: `ERR_NUB_NO_MATCHING_VERSION` for `workspace:*`).
//!
//! The script-runner tests need no install (the scripts are bare `echo`s), so
//! they run offline. The remove-seeding test does a real install and is
//! `#[ignore]`d (network) per the install-engine convention.

mod scratch;

use std::path::{Path, PathBuf};

fn tmp_workspace(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-ws-{tag}-{}-{}",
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
        .output()
        .expect("failed to spawn nub");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

/// A three-package monorepo: `utils` (leaf, has `build` only), `api` and `web`
/// (both have `build` + `dev`). `web` additionally declares `workspace:*` on
/// `utils` so the remove-seeding test has a local dep to resolve. No external
/// deps, so the script-runner tests need no install.
fn script_workspace(tag: &str) -> PathBuf {
    let root = tmp_workspace(tag);
    write(
        &root.join("package.json"),
        r#"{"name":"e2e-root","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#,
    );
    write(
        &root.join("packages/utils/package.json"),
        r#"{"name":"utils","version":"1.0.0","scripts":{"build":"echo BUILD:utils"}}"#,
    );
    write(
        &root.join("packages/api/package.json"),
        r#"{"name":"api","version":"1.0.0","scripts":{"build":"echo BUILD:api","dev":"echo DEV:api"}}"#,
    );
    write(
        &root.join("packages/web/package.json"),
        r#"{"name":"web","version":"1.0.0","dependencies":{"utils":"workspace:*"},"scripts":{"build":"echo BUILD:web","dev":"echo DEV:web"}}"#,
    );
    root
}

#[test]
fn recursive_run_skips_packages_without_the_script_and_exits_zero() {
    let root = script_workspace("skip-missing");
    // `dev` exists in api + web but not utils. pnpm runs the two that have it
    // and exits 0; nub used to error on the missing one.
    let (stdout, stderr, code) = run_nub(&root, &["run", "-r", "dev"]);
    let combined = format!("{stdout}{stderr}");
    assert_eq!(
        code, 0,
        "missing script in one package must not fail the run\n{combined}"
    );
    assert!(
        combined.contains("DEV:api"),
        "api's dev must run\n{combined}"
    );
    assert!(
        combined.contains("DEV:web"),
        "web's dev must run\n{combined}"
    );
    assert!(
        !combined.contains("utils") || !combined.contains("missing"),
        "utils must be skipped silently, not reported as a missing-script failure\n{combined}"
    );
}

/// `--sequential` and `--parallel` reach across the workspace where there is one.
/// In a package outside any workspace they schedule its own scripts, as pnpm 9,
/// 10 and 11 do. That used to fail with "not in a workspace".
#[test]
fn sequential_and_parallel_schedule_a_lone_packages_own_scripts() {
    let root = tmp_workspace("lone-scheduling");
    write(
        &root.join("package.json"),
        r#"{"name":"lone","version":"1.0.0","private":true,"scripts":{"a:one":"echo RAN:one","a:two":"echo RAN:two","b":"echo RAN:b"}}"#,
    );
    for flag in ["--sequential", "--parallel"] {
        let (stdout, stderr, code) = run_nub(&root, &["run", flag, "/^a:/"]);
        let combined = format!("{stdout}{stderr}");
        assert_eq!(code, 0, "{flag}\n{combined}");
        assert!(
            combined.contains("RAN:one") && combined.contains("RAN:two"),
            "{flag}\n{combined}"
        );
        assert!(!combined.contains("RAN:b"), "{flag}\n{combined}");
        if flag == "--sequential" {
            assert!(
                combined.find("RAN:one") < combined.find("RAN:two"),
                "package.json order\n{combined}"
            );
        }
    }
    let (stdout, stderr, code) = run_nub(&root, &["run", "--sequential", "b"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(stdout.contains("RAN:b"), "{stdout}{stderr}");

    // With a workspace around it, the same flag still selects every member.
    let workspace = script_workspace("scheduling");
    let (stdout, stderr, code) = run_nub(&workspace, &["run", "--parallel", "dev"]);
    let combined = format!("{stdout}{stderr}");
    assert_eq!(code, 0, "{combined}");
    assert!(
        combined.contains("DEV:api") && combined.contains("DEV:web"),
        "{combined}"
    );
}

/// `--include-workspace-root` adds the root to a run across the workspace and starts
/// none itself, as in pnpm and npm.
#[test]
fn include_workspace_root_counts_only_in_a_recursive_run() {
    let root = script_workspace("include-root");
    write(
        &root.join("package.json"),
        r#"{"name":"e2e-root","version":"1.0.0","private":true,"workspaces":["packages/*"],"scripts":{"dev":"echo DEV:root"}}"#,
    );
    let api = root.join("packages/api");
    let ran = |dir: &Path, args: &[&str]| {
        let (stdout, stderr, code) = run_nub(dir, args);
        assert_eq!(code, 0, "{args:?}\n{stdout}{stderr}");
        let lines = stdout.lines();
        let mut ran: Vec<_> = lines.filter_map(|line| line.split("DEV:").nth(1)).collect();
        ran.sort_unstable();
        ran.join(" ")
    };
    let alone = ["run", "--include-workspace-root", "dev"];
    assert_eq!(ran(&root, &alone), "root");
    assert_eq!(ran(&api, &alone), "api");
    let across = ["run", "-r", "--include-workspace-root", "dev"];
    assert_eq!(ran(&api, &across), "api root web");

    #[cfg(unix)]
    {
        for (package, name) in [(&root, "root"), (&api, "api")] {
            let bin = package.join("node_modules/.bin/who");
            write(&bin, "");
            let script = format!("#!/bin/sh\necho DEV:{name}\n");
            nub_core::test_support::write_executable(&bin, &script);
        }
        assert_eq!(
            ran(&api, &["exec", "--include-workspace-root", "who"]),
            "api"
        );
        let across = ["exec", "-r", "--include-workspace-root", "who"];
        assert_eq!(ran(&api, &across), "api root root root");
    }
}

/// Under `--ignore-workspace`, a script and `exec` don't find what only the workspace's root has.
#[cfg(unix)]
#[test]
fn a_project_that_ignores_its_workspace_has_its_own_programs_alone() {
    let root = script_workspace("ignore-workspace");
    let api = root.join("packages/api");
    write(
        &api.join("package.json"),
        r#"{"name":"api","version":"1.0.0","scripts":{"own":"own","shared":"shared","who":"echo IS:api","p:1":"echo IS:1","p:2":"echo IS:2"}}"#,
    );
    write(
        &root.join("package.json"),
        r#"{"name":"e2e-root","version":"1.0.0","private":true,"workspaces":["packages/*"],"scripts":{"who":"echo IS:root"}}"#,
    );
    write(&api.join("src/index.js"), "");
    for (package, name, script) in [
        (&root, "shared", "echo IS:shared"),
        (&root, "wraps", "echo IS:wrapped; exec \"$@\""),
        (&api, "own", "echo IS:own"),
        (
            &api,
            "looks",
            "command -v shared >/dev/null && echo IS:found || echo IS:alone",
        ),
    ] {
        let bin = package.join("node_modules/.bin").join(name);
        write(&bin, "");
        nub_core::test_support::write_executable(&bin, &format!("#!/bin/sh\n{script}\n"));
    }
    let ran = |dir: &Path, args: &[&str]| {
        let (stdout, stderr, code) = run_nub(dir, args);
        let lines = stdout.lines();
        let mut ran: Vec<_> = lines.filter_map(|line| line.split("IS:").nth(1)).collect();
        ran.sort_unstable();
        assert_eq!(ran.is_empty(), code != 0, "{args:?}\n{stdout}{stderr}");
        ran.join(" ")
    };
    for (args, inside, alone) in [
        (&["run", "shared"][..], "shared", ""),
        (&["exec", "shared"], "shared", ""),
        (&["exec", "looks"], "found", "alone"),
        (&["run", "own"], "own", "own"),
        (&["exec", "own"], "own", "own"),
        (&["run", "-w", "who"], "root", "root"),
    ] {
        for dir in [&api, &api.join("src")] {
            assert_eq!(ran(dir, args), inside, "{args:?}");
            let args = [args, &["--ignore-workspace"]].concat();
            let args = [
                &args[..1],
                &args[args.len() - 1..],
                &args[1..args.len() - 1],
            ]
            .concat();
            assert_eq!(ran(dir, &args), alone, "{args:?}");
        }
    }
    let every = ["run", "--ignore-workspace", "--parallel", "/^p:/"];
    assert_eq!(ran(&api, &every), "1 2");
    let every = ["exec", "--ignore-workspace", "-r", "shared"];
    assert_eq!(ran(&api, &every), "");

    // The workspace's `nub.jsonc` still counts, so the program that it names has to be found.
    write(&root.join("nub.jsonc"), r#"{"prefix":["wraps"]}"#);
    let own = ["run", "--ignore-workspace", "own"];
    assert_eq!(ran(&api, &own), "own wrapped");
}

#[test]
fn recursive_run_discovers_object_form_workspace_packages() {
    let root = tmp_workspace("object-form");
    write(
        &root.join("package.json"),
        r#"{"name":"object-root","version":"1.0.0","private":true,"workspaces":{"packages":["packages/*"]}}"#,
    );
    write(
        &root.join("packages/api/package.json"),
        r#"{"name":"api","version":"1.0.0","scripts":{"who":"echo OBJECT:api"}}"#,
    );
    write(
        &root.join("packages/web/package.json"),
        r#"{"name":"web","version":"1.0.0","scripts":{"who":"echo OBJECT:web"}}"#,
    );

    let (stdout, stderr, code) = run_nub(&root, &["run", "-r", "who"]);
    let combined = format!("{stdout}{stderr}");
    assert_eq!(
        code, 0,
        "object-form workspaces must discover members for recursive run\n{combined}"
    );
    assert!(combined.contains("OBJECT:api"), "api must run\n{combined}");
    assert!(combined.contains("OBJECT:web"), "web must run\n{combined}");
}

#[test]
fn a_script_that_no_selected_project_has_is_an_error() {
    let root = script_workspace("none-have-it");
    let manifest = std::fs::read_to_string(root.join("package.json")).unwrap();
    let with_root: &[&str] = &["-r", "--include-workspace-root"];
    // Before 10.28.1, pnpm only failed where every project was asked.
    for (manager, fails) in [
        ("", true),
        ("npm@11.6.2", true),
        ("bun@1.4.2", true),
        ("pnpm@10.28.0", false),
        ("pnpm@10.28.1", true),
        ("pnpm@12.30.1", true),
    ] {
        let mut json: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        if !manager.is_empty() {
            json["packageManager"] = manager.into();
        }
        write(&root.join("package.json"), &json.to_string());
        if manager.starts_with("pnpm") {
            write(
                &root.join("pnpm-workspace.yaml"),
                "packages: ['packages/*']\n",
            );
        }
        for (options, script, fails, which) in [
            (&["-r"][..], "absent", fails, "selected packages"),
            (&["--filter", "api"], "absent", fails, "selected packages"),
            (with_root, "absent", true, "packages"),
            (&["-r", "--if-present"], "absent", false, ""),
            (&["-r"], "test", false, ""),
        ] {
            let (stdout, stderr, code) = run_nub(&root, &[&["run"], options, &[script]].concat());
            let why = format!("{manager} {options:?} {script}: {stdout}{stderr}");
            assert_eq!(code, i32::from(fails), "{why}");
            let text = if fails { &stderr } else { &stdout };
            let said = match which {
                "" => "None of the".to_string(),
                _ => format!("None of the {which} has a \"{script}\" script"),
            };
            assert_eq!(text.contains(&said), !which.is_empty(), "{why}");
        }
    }
}

#[test]
fn recursive_run_propagates_a_real_script_failure() {
    let root = script_workspace("real-failure");
    // Give every package a `boom` that exits non-zero so the run *ran* the
    // script and it failed — distinct from a missing-script skip.
    for pkg in ["utils", "api", "web"] {
        let manifest = root.join(format!("packages/{pkg}/package.json"));
        let raw = std::fs::read_to_string(&manifest).unwrap();
        let mut json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        json["scripts"]["boom"] = serde_json::Value::String("exit 3".into());
        std::fs::write(&manifest, serde_json::to_string(&json).unwrap()).unwrap();
    }
    let (_stdout, stderr, code) = run_nub(&root, &["run", "-r", "boom"]);
    assert_ne!(
        code, 0,
        "a failing script must propagate a non-zero exit\n{stderr}"
    );
}

/// `run --filter` reads selectors as every PM verb does (pnpm's grammar): a
/// directory selector is a glob over project directories, and the root is a
/// candidate that a selection no inclusion selector pins leaves out.
#[test]
fn run_filter_selects_by_directory_glob_and_treats_the_root_as_pnpm_does() {
    let root = script_workspace("dir-glob");
    write(
        &root.join("package.json"),
        r#"{"name":"e2e-root","private":true,"workspaces":["packages/*"],"scripts":{"build":"echo BUILD:e2e-root"}}"#,
    );
    let built = |args: &[&str]| {
        let (stdout, stderr, code) = run_nub(&root, args);
        assert_eq!(code, 0, "nub {args:?} failed\n{stdout}{stderr}");
        let mut names: Vec<String> = stdout
            .lines()
            .filter_map(|line| line.split("BUILD:").nth(1))
            .map(|name| name.trim().to_string())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        built(&["run", "--filter", "./packages/*", "build"]),
        ["api", "utils", "web"]
    );
    assert_eq!(
        built(&["run", "--filter", "{packages/[aw]*}", "build"]),
        ["api", "web"]
    );
    // No project sits at `packages` itself.
    assert!(built(&["run", "--filter", "./packages", "build"]).is_empty());
    assert_eq!(built(&["run", "-r", "build"]), ["api", "utils", "web"]);
    assert_eq!(
        built(&["run", "--filter", "!api", "build"]),
        ["utils", "web"]
    );
    assert_eq!(
        built(&["run", "--filter", "*", "build"]),
        ["api", "e2e-root", "utils", "web"]
    );
    assert_eq!(built(&["run", "--filter", ".", "build"]), ["e2e-root"]);
}

/// The packages a `build` run in `dir` reached, sorted.
fn built_in(dir: &Path, args: &[&str]) -> Vec<String> {
    let (stdout, stderr, code) = run_nub(dir, args);
    assert_eq!(code, 0, "nub {args:?} failed\n{stdout}{stderr}");
    let mut names: Vec<String> = stdout
        .lines()
        .filter_map(|line| line.split("BUILD:").nth(1))
        .map(|name| name.trim().to_string())
        .collect();
    names.sort();
    names
}

fn git(dir: &Path, args: &[&str]) {
    let identity = ["user.name=t", "user.email=t@t", "commit.gpgsign=false"];
    let out = scratch::command("git")
        .args(identity.iter().flat_map(|it| ["-c", it]))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit_all(dir: &Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "init"]);
}

/// pnpm's `[<since>]` compares against the working tree, so unstaged and
/// staged edits count, and a `{dir}` part narrows the diff by glob.
#[test]
fn a_changed_since_selector_sees_uncommitted_edits_and_globs_its_directory() {
    let root = script_workspace("changed-since");
    write(
        &root.join("package.json"),
        r#"{"name":"e2e-root","private":true,"workspaces":["packages/*"],"scripts":{"build":"echo BUILD:e2e-root"}}"#,
    );
    commit_all(&root);
    write(&root.join("packages/api/src.txt"), "unstaged");
    git(&root, &["add", "-N", "packages/api/src.txt"]);
    write(&root.join("packages/utils/src.txt"), "staged");
    git(&root, &["add", "packages/utils/src.txt"]);
    write(&root.join("notes.txt"), "root");
    git(&root, &["add", "notes.txt"]);

    assert_eq!(
        built_in(&root, &["run", "--filter", "[HEAD]", "build"]),
        ["api", "e2e-root", "utils"]
    );
    assert_eq!(
        built_in(&root, &["run", "--filter", "{./packages/*}[HEAD]", "build"]),
        ["api", "utils"]
    );
}

/// An install settles once which projects a filter selects. Here the root's `preinstall`
/// takes back the edit that `[HEAD]` found; a lockfile written as it was committed does so
/// too.
#[test]
fn an_install_links_the_projects_that_were_changed_when_it_started() {
    let root = script_workspace("changed-until");
    write(
        &root.join("package.json"),
        r#"{"name":"e2e-root","private":true,"workspaces":["packages/*"],"scripts":{"preinstall":"node restore.js"}}"#,
    );
    write(
        &root.join("restore.js"),
        "require('fs').writeFileSync('packages/api/src.txt', 'committed')",
    );
    write(
        &root.join("dep/package.json"),
        r#"{"name":"dep","version":"1.0.0"}"#,
    );
    for project in ["api", "web"] {
        write(
            &root.join(format!("packages/{project}/package.json")),
            &format!(
                r#"{{"name":"{project}","version":"1.0.0","dependencies":{{"dep":"file:../../dep"}}}}"#
            ),
        );
    }
    write(&root.join("packages/api/src.txt"), "committed");
    commit_all(&root);
    write(&root.join("packages/api/src.txt"), "edited");

    let (stdout, stderr, code) = run_nub(&root, &["install", "--filter", "[HEAD]"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    let read = std::fs::read_to_string(root.join("packages/api/src.txt")).unwrap();
    assert_eq!(read, "committed", "the hook ran");
    let linked = |project: &str| {
        root.join(format!("packages/{project}/node_modules/dep"))
            .exists()
    };
    assert!(linked("api") && !linked("web"));
}

/// A directory selector resolves against the project the command runs in,
/// the nearest `package.json` at or above the cwd, as pnpm's does, for the
/// package-manager verbs as well as `run`.
#[test]
fn filter_paths_resolve_from_the_current_project() {
    let root = script_workspace("from-member");
    write(
        &root.join("dep/package.json"),
        r#"{"name":"dep","version":"1.0.0"}"#,
    );
    for member in ["api", "web"] {
        write(
            &root.join(format!("packages/{member}/package.json")),
            &format!(
                r#"{{"name":"{member}","version":"1.0.0","dependencies":{{"dep":"file:../../dep"}},"scripts":{{"build":"echo BUILD:{member}"}}}}"#
            ),
        );
    }
    let src = root.join("packages/api/src");
    std::fs::create_dir_all(&src).unwrap();
    assert_eq!(built_in(&src, &["run", "--filter", ".", "build"]), ["api"]);
    assert!(built_in(&src, &["run", "--filter", "..", "build"]).is_empty());
    let (stdout, stderr, code) = run_nub(&src, &["install", "--filter", "."]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(
        root.join("packages/api/node_modules/dep").exists(),
        "`.` names the member the install ran in"
    );
    assert!(!root.join("packages/web/node_modules/dep").exists());
}

/// pnpm's selector flags work before the verb as well as after it, and
/// `--filter-prod` walks production dependencies only.
#[test]
fn selector_flags_before_the_verb_select_as_after_it() {
    let root = script_workspace("pre-verb-flags");
    write(
        &root.join("packages/api/package.json"),
        r#"{"name":"api","version":"1.0.0","devDependencies":{"web":"workspace:*"},"scripts":{"build":"echo BUILD:api"}}"#,
    );
    assert_eq!(
        built_in(&root, &["--filter", "api...", "run", "build"]),
        ["api", "utils", "web"]
    );
    assert_eq!(
        built_in(&root, &["--filter-prod", "api...", "run", "build"]),
        ["api"]
    );
    assert_eq!(
        built_in(&root, &["run", "--filter-prod", "api...", "build"]),
        ["api"]
    );
    assert_eq!(
        built_in(&root, &["-C", "packages/api", "run", "build"]),
        ["api"]
    );
    assert_eq!(
        built_in(&root, &["--dir", "packages/web", "run", "build"]),
        ["web"]
    );
}

/// `pnpm-workspace.yaml` is pnpm's, so a workspace another manager owns
/// ignores one, here malformed, when it selects packages.
#[test]
fn a_stray_pnpm_workspace_yaml_leaves_an_npm_workspace_selection_alone() {
    let root = script_workspace("stray-pnpm-yaml");
    write(
        &root.join("package-lock.json"),
        r#"{"name":"e2e-root","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{}}"#,
    );
    write(&root.join("pnpm-workspace.yaml"), "packages: [\n");
    assert_eq!(
        built_in(&root, &["run", "-r", "build"]),
        ["api", "utils", "web"]
    );
}

/// A workspace of `(dir, manifest fields)` members, each with a `who` script
/// that prints its directory's name.
fn members_workspace(tag: &str, root_fields: &str, members: &[(&str, &str)]) -> PathBuf {
    let root = tmp_workspace(tag).join("root");
    write(
        &root.join("package.json"),
        &format!(r#"{{"name":"root","version":"1.0.0","private":true{root_fields}}}"#),
    );
    for (dir, fields) in members {
        let name = dir.rsplit('/').next().unwrap();
        write(
            &root.join(dir).join("package.json"),
            &format!(
                r#"{{"name":"{name}","version":"1.0.0","scripts":{{"who":"echo RAN:{name}"}}{fields}}}"#
            ),
        );
    }
    root
}

/// The members `nub run <args> who` ran in, one at a time, in order.
fn ran(root: &Path, args: &[&str]) -> Vec<String> {
    let args = [&["run"], args, &["--workspace-concurrency=1", "who"]].concat();
    let (stdout, stderr, code) = run_nub(root, &args);
    assert_eq!(code, 0, "{args:?}\n{stdout}{stderr}");
    stdout
        .lines()
        .filter_map(|line| Some(line.split_once("RAN:")?.1.trim().to_string()))
        .collect()
}

/// `requiredScripts` guards the recursive run of a script it lists, among the
/// projects selected. An install doesn't look at it.
#[test]
fn a_required_script_must_be_in_every_selected_project() {
    let root = members_workspace(
        "required",
        "",
        &[("packages/a", ""), ("packages/b", ""), ("packages/c", "")],
    );
    write(
        &root.join("pnpm-workspace.yaml"),
        "packages: ['packages/*']\nrequiredScripts: [who]\n",
    );
    write(
        &root.join("packages/b/package.json"),
        r#"{"name":"b","version":"1.0.0","scripts":{"other":"echo RAN:b"}}"#,
    );

    let (stdout, stderr, code) = run_nub(&root, &["install"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    let (stdout, stderr, code) = run_nub(&root, &["run", "-r", "who"]);
    assert_eq!(code, 1, "{stdout}{stderr}");
    assert!(
        stderr.contains("Missing script \"who\" in packages: b"),
        "{stderr}"
    );
    assert!(!stdout.contains("RAN:"), "{stdout}");
    let (stdout, _, code) = run_nub(&root, &["run", "-r", "other"]);
    assert_eq!(code, 0, "a script that isn't listed: {stdout}");
    assert_eq!(ran(&root, &["--filter", "a"]), ["a"]);
}

#[test]
fn a_recursive_run_takes_projects_in_dependency_order() {
    let root = members_workspace(
        "order",
        r#","workspaces":["packages/*"]"#,
        &[
            // Needs the cycle b <-> c, so it runs after both.
            ("packages/a", r#","dependencies":{"b":"workspace:*"}"#),
            ("packages/b", r#","dependencies":{"c":"workspace:*"}"#),
            (
                "packages/c",
                r#","dependencies":{"b":"workspace:*"},"optionalDependencies":{"e":"workspace:*"}"#,
            ),
            // Named like a member, and not that member.
            (
                "packages/d",
                r#","dependencies":{"f":"npm:left-pad@1.3.0"}"#,
            ),
            // A project may depend on itself.
            ("packages/e", r#","devDependencies":{"e":"link:."}"#),
            ("packages/f", r#","peerDependencies":{"e":"*"}"#),
        ],
    );
    assert_eq!(ran(&root, &["-r"]), ["d", "e", "b", "c", "f", "a"]);
    assert_eq!(
        ran(&root, &["-r", "--no-sort"]),
        ["a", "b", "c", "d", "e", "f"]
    );
    assert_eq!(ran(&root, &["--filter", "a..."]), ["e", "b", "c", "a"]);
    assert_eq!(ran(&root, &["--filter", "...f"]), ["f"]);
    // `a` waits for `e`, which it reaches only through projects not selected.
    assert_eq!(ran(&root, &["--filter", "a", "--filter", "e"]), ["e", "a"]);
}

/// `run -r` runs in the members an install links, whatever pattern names them.
#[test]
fn a_recursive_run_finds_the_members_an_install_does() {
    let members = [
        ("packages/a", ""),
        ("packages/test", ""),
        (".config/lint", ""),
        ("../sibling", ""),
    ];
    let npm = members_workspace(
        "npm-members",
        r#","workspaces":["packages//*","!**/test/**",".config/*","../sibling"]"#,
        &members,
    );
    assert_eq!(ran(&npm, &["-r"]), ["lint", "a", "sibling"]);

    // pnpm's own file wins over the field, read as the YAML it is.
    let pnpm = members_workspace("pnpm-members", r#","workspaces":["packages/*"]"#, &members);
    write(&pnpm.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n");
    write(
        &pnpm.join("pnpm-workspace.yaml"),
        "\u{feff}\"packages\" :\n  - packages/@(a|b)\n  - .config/lint # last\n",
    );
    assert_eq!(ran(&pnpm, &["-r"]), ["lint", "a"]);
}

/// Every file under `dir`, with its bytes, not following symlinks: the
/// installed tree, its state and stamps, the lockfile and the manifests.
fn tree_snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            if kind.is_dir() {
                walk(base, &path, out);
            } else if kind.is_symlink() {
                out.push((
                    rel,
                    std::fs::read_link(&path)
                        .unwrap()
                        .into_os_string()
                        .into_encoded_bytes(),
                ));
            } else {
                out.push((rel, std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Panics naming every path added, removed or changed since `before`.
fn assert_tree_unchanged(root: &Path, before: &[(PathBuf, Vec<u8>)], context: &str) {
    let after = tree_snapshot(root);
    if after == before {
        return;
    }
    let old: std::collections::BTreeMap<_, _> = before.iter().cloned().collect();
    let new: std::collections::BTreeMap<_, _> = after.into_iter().collect();
    let mut diff = Vec::new();
    for (path, bytes) in &new {
        match old.get(path) {
            None => diff.push(format!("added    {}", path.display())),
            Some(prev) if prev != bytes => diff.push(format!("changed  {}", path.display())),
            Some(_) => {}
        }
    }
    for path in old.keys().filter(|path| !new.contains_key(*path)) {
        diff.push(format!("removed  {}", path.display()));
    }
    panic!("{context}: the tree changed\n{}", diff.join("\n"));
}

/// A filter that selects no project changes nothing and exits 0, as in
/// pnpm, since CI runs selectors like `...[origin/main]` that are empty on
/// many commits: an installed tree, its state, the lockfile and the
/// recorded engine stay byte-identical, so a Node major switch still gets
/// its rebuild later, by the next run that selects something. A zero-match
/// `run` must not repair it either. `--fail-if-no-match` makes it exit 1.
#[test]
fn a_filter_matching_no_project_changes_nothing_unless_told_to_fail() {
    let root = script_workspace("no-match-filter");
    write(
        &root.join("dep/package.json"),
        r#"{"name":"dep","version":"1.0.0"}"#,
    );
    write(
        &root.join("dep2/package.json"),
        r#"{"name":"dep2","version":"1.0.0"}"#,
    );
    write(
        &root.join("package.json"),
        r#"{"name":"e2e-root","private":true,"workspaces":["packages/*"],"dependencies":{"dep":"file:./dep"}}"#,
    );
    let (stdout, stderr, code) = run_nub(&root, &["install"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    let stamp = root.join("node_modules/.nub-engine");
    assert!(stamp.is_file(), "the install records its engine");
    std::fs::write(&stamp, "node-v1-darwin-arm64").unwrap();
    let before = tree_snapshot(&root);
    let notice = "No projects matched the filters in";

    for args in [
        &["install", "--filter", "nope"][..],
        &["install", "--force", "--filter", "nope"],
        &["add", "file:./dep2", "--filter", "nope"],
        &["remove", "dep", "--filter", "nope"],
        &["update", "--filter", "nope"],
    ] {
        let (_, stderr, code) = run_nub(&root, args);
        assert_eq!(code, 0, "nub {args:?}\n{stderr}");
        assert_tree_unchanged(&root, &before, &format!("nub {args:?}\n{stderr}"));
    }
    let (_, stderr, code) = run_nub(&root, &["install", "--filter", "nope"]);
    assert!(
        code == 0 && stderr.contains("Scope: 0 of 4 workspace projects"),
        "{stderr}"
    );
    let (_, stderr, code) = run_nub(&root, &["run", "-F", "nope", "build"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains(notice), "{stderr}");

    for args in [
        &["install", "--filter", "nope", "--fail-if-no-match"][..],
        &["run", "-F", "nope", "--fail-if-no-match", "build"],
    ] {
        let (_, stderr, code) = run_nub(&root, args);
        assert_eq!(code, 1, "nub {args:?}\n{stderr}");
        assert!(stderr.contains(notice), "nub {args:?}\n{stderr}");
    }
    assert_tree_unchanged(
        &root,
        &before,
        "the zero-match run and the failing selections",
    );
}

/// A workspace whose `packages/*` matches no member yet still has the root
/// to select from: `--filter nope` selects nothing, so no root hook runs and
/// nothing is reset, while a filter naming the root installs it.
#[test]
fn a_workspace_with_no_members_yet_selects_among_its_root() {
    let root = tmp_workspace("no-members");
    write(
        &root.join("package.json"),
        r#"{"name":"ws-root","version":"1.0.0","private":true,"dependencies":{"dep":"file:./dep"},
            "scripts":{"preinstall":"node -e \"require('fs').appendFileSync('hook.log','preinstall\\n')\""}}"#,
    );
    write(
        &root.join("pnpm-workspace.yaml"),
        "packages:\n  - 'packages/*'\n",
    );
    write(
        &root.join("dep/package.json"),
        r#"{"name":"dep","version":"1.0.0"}"#,
    );
    std::fs::create_dir_all(root.join("packages")).unwrap();
    let (stdout, stderr, code) = run_nub(&root, &["install"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    let hook_log = root.join("hook.log");
    assert_eq!(std::fs::read_to_string(&hook_log).unwrap(), "preinstall\n");
    let before = tree_snapshot(&root);

    for args in [
        &["install", "--filter", "nope"][..],
        &["install", "--force", "--filter", "nope"],
    ] {
        let (_, stderr, code) = run_nub(&root, args);
        assert_eq!(code, 0, "nub {args:?}\n{stderr}");
        assert_tree_unchanged(&root, &before, &format!("nub {args:?}\n{stderr}"));
    }
    let (_, stderr, code) = run_nub(&root, &["run", "-F", "nope", "preinstall"]);
    assert_eq!(code, 0, "{stderr}");
    assert_tree_unchanged(&root, &before, "the run selects nothing");
    let (_, stderr, code) = run_nub(
        &root,
        &["install", "--filter", "nope", "--fail-if-no-match"],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("No projects matched the filters in"),
        "{stderr}"
    );
    assert_tree_unchanged(&root, &before, "the failure runs no hook");

    // `--force`, because an install with nothing to do runs no hook.
    let (_, stderr, code) = run_nub(&root, &["install", "--force", "--filter", "ws-root"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&hook_log).unwrap(),
        "preinstall\npreinstall\n",
        "a filter naming the root installs it"
    );
}

/// `nub ls` inside a workspace member lists that member, as pnpm does.
#[test]
fn list_inside_a_member_lists_the_member() {
    let root = script_workspace("list-member");
    let (stdout, stderr, code) = run_nub(&root, &["install"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    let (stdout, stderr, code) = run_nub(&root.join("packages/web"), &["ls", "--depth=-1"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("web@1.0.0 "), "{stdout}");
}

/// Offline guard for the network-backed remove test.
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

/// The critical bug: `remove --filter web` re-resolves through the install
/// pipeline, which seeds the resolver with the local workspace packages, so
/// `web`'s surviving `workspace:*` dep on `utils` resolves locally instead of
/// failing against the registry with `ERR_NUB_NO_MATCHING_VERSION`. We add then
/// remove `is-positive` (a tiny real package) so the remove path runs with a
/// `workspace:*` dep still present in the manifest.
#[test]
#[ignore = "network: installs is-positive + resolves the workspace graph"]
fn filtered_remove_keeps_a_workspace_dep_resolvable() {
    if !registry_reachable() {
        eprintln!("skipping: registry.npmjs.org unreachable");
        return;
    }
    let root = script_workspace("remove-seeding");

    let (o1, e1, c1) = run_nub(&root, &["install"]);
    assert_eq!(
        c1, 0,
        "initial install must succeed\nstdout: {o1}\nstderr: {e1}"
    );

    let (o2, e2, c2) = run_nub(&root, &["add", "is-positive", "--filter", "web"]);
    assert_eq!(
        c2, 0,
        "add into web must succeed\nstdout: {o2}\nstderr: {e2}"
    );

    let (o3, e3, c3) = run_nub(&root, &["remove", "is-positive", "--filter", "web"]);
    assert_eq!(
        c3, 0,
        "remove must not fail re-resolving web's workspace:* dep on utils\nstdout: {o3}\nstderr: {e3}"
    );
    assert!(
        !format!("{o3}{e3}").contains("NO_MATCHING_VERSION"),
        "no registry-resolution failure for the workspace:* dep\nstdout: {o3}\nstderr: {e3}"
    );

    // Manifest + lockfile must both reflect the removal (atomic update): the
    // dep is gone from web's package.json and the lockfile carries no
    // is-positive entry, while the workspace:* dep survives.
    let web = std::fs::read_to_string(root.join("packages/web/package.json")).unwrap();
    assert!(
        !web.contains("is-positive"),
        "is-positive must be gone from web's manifest: {web}"
    );
    assert!(
        web.contains("workspace:*"),
        "the workspace:* dep on utils must survive: {web}"
    );
    let lock = std::fs::read_to_string(root.join("pnpm-lock.yaml")).unwrap();
    assert!(
        !lock.contains("is-positive"),
        "the lockfile must be updated in lockstep, not left stale"
    );
}

/// Regression for #281: a script that creates `node_modules/.bin/<tool>` and
/// then invokes it by bare name in the same run must succeed — the install-
/// then-invoke pattern. nub used to drop `node_modules/.bin` from the child's
/// PATH when the directory did not exist at spawn time; npm/pnpm prepend it
/// unconditionally. Unix-only: the fixture writes a `#!/bin/sh` shim, which is
/// runnable on Unix but not the `.cmd`-shim shape Windows resolves.
#[cfg(unix)]
#[test]
fn run_script_finds_bin_created_mid_run() {
    let root = tmp_workspace("bin-created-mid-run");
    write(
        &root.join("package.json"),
        r#"{"name":"mid-run","version":"1.0.0","scripts":{"go":"mkdir -p node_modules/.bin && printf '#!/bin/sh\nprintf IT-WORKS\n' > node_modules/.bin/mytool && chmod +x node_modules/.bin/mytool && mytool"}}"#,
    );
    // No node_modules/.bin exists at spawn — the script creates it, then calls
    // `mytool` by bare name, which resolves only if `.bin` is on PATH.
    let (stdout, stderr, code) = run_nub(&root, &["run", "go"]);
    let combined = format!("{stdout}{stderr}");
    assert_eq!(
        code, 0,
        "bare-name invocation of a mid-run-created .bin tool must succeed\n{combined}"
    );
    assert!(
        stdout.contains("IT-WORKS"),
        "the mid-run-created tool must run and print its output\n{combined}"
    );
}

/// Node switches the pipe it inherits to non-blocking, for every process that shares it. A
/// write that finds no room then fails instead of waiting.
#[cfg(unix)]
#[test]
fn output_waits_for_a_reader_that_falls_behind() {
    use std::io::{Read, Write};
    use std::os::{fd::OwnedFd, unix::net::UnixStream};

    let root = script_workspace("slow-reader");
    for (args, to_stderr) in [
        (&["run"][..], false),
        (&["run", "missing"], true),
        (&["-r", "--workspace-concurrency=1", "run", "build"], false),
    ] {
        let (stdout, stderr, code) = run_nub(&root, args);
        let expected = if to_stderr { stderr } else { stdout };
        assert!(!expected.is_empty(), "{args:?} prints nothing there");

        let (mut full, mut reader) = UnixStream::pair().unwrap();
        full.set_nonblocking(true).unwrap();
        let mut before = 0;
        while let Ok(written) = full.write(&[b'.'; 1024]) {
            before += written;
        }
        let mut nub = scratch::nub();
        nub.args(args).current_dir(&root);
        let output = OwnedFd::from(full);
        if to_stderr {
            nub.stdout(std::process::Stdio::null()).stderr(output);
        } else {
            nub.stdout(output).stderr(std::process::Stdio::null());
        }
        let mut child = nub.spawn().unwrap();
        // Holds the writing end too.
        drop(nub);
        std::thread::sleep(std::time::Duration::from_millis(500));
        let mut read = Vec::new();
        reader.read_to_end(&mut read).unwrap();
        let printed = String::from_utf8_lossy(&read[before..]);
        assert_eq!(printed, expected, "{args:?}");
        assert_eq!(child.wait().unwrap().code(), Some(code), "{args:?}");
    }
}
